//! BLE connection parameters, for every module (was `notifications::link_params`,
//! `notifications::ams_gatt::conn_params` and the parameter half of `remote::ble::link`).
//!
//! The link idles at 60 ms; ThroughputOptimized gives 15 ms. WinRT offers presets only (Windows
//! 11), not a specific interval, and reverts the parameters when the request is closed, so a
//! [`FastLink`] holds them until it is dropped.

/// The parameters in force on a link.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize)]
pub struct ConnParams {
    pub interval_ms: f64,
    pub latency: u16,
    pub timeout_ms: u32,
}

impl ConnParams {
    /// From the raw HCI units: interval in 1.25 ms, supervision timeout in 10 ms.
    pub fn from_raw(interval: u16, latency: u16, timeout: u16) -> Self {
        ConnParams {
            interval_ms: interval as f64 * 1.25,
            latency,
            timeout_ms: timeout as u32 * 10,
        }
    }

    /// The interval in whole microseconds (exact: the interval is a multiple of 1250 µs).
    pub fn interval_us(&self) -> u32 {
        (self.interval_ms * 1000.0).round() as u32
    }
}

/// When to ask again for the fast parameters while a request is held. iOS moves a link it did
/// not pick (ANCS about a second after attach, NT-7) to its own idle interval, and Windows does
/// not re-assert a held preference on its own; a fresh request brings the fast interval back.
/// Event driven (each parameter change), and bounded so the PC never fights the phone.
#[derive(Debug, Clone)]
pub struct Renewal {
    /// The preset's upper bound; anything slower counts as dropped.
    max_interval_ms: f64,
    window_start: Option<std::time::Instant>,
    used: u32,
}

impl Renewal {
    /// At most this many renewals per window.
    pub const BUDGET: u32 = 4;
    pub const WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

    /// `max_interval_ms`: the fast preset's upper bound (15 ms for ThroughputOptimized).
    pub fn new(max_interval_ms: f64) -> Self {
        Renewal { max_interval_ms, window_start: None, used: 0 }
    }

    /// True when `p` is slower than the preset and the budget allows one more request now.
    pub fn should_renew(&mut self, p: &ConnParams, now: std::time::Instant) -> bool {
        if p.interval_ms <= self.max_interval_ms + 0.01 {
            return false;
        }
        if self.window_start.is_none_or(|s| now.duration_since(s) >= Self::WINDOW) {
            self.window_start = Some(now);
            self.used = 0;
        }
        if self.used >= Self::BUDGET {
            return false;
        }
        self.used += 1;
        true
    }
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use super::ConnParams;
    use windows::core::IInspectable;
    use windows::Devices::Bluetooth::{
        BluetoothLEDevice, BluetoothLEPreferredConnectionParameters,
        BluetoothLEPreferredConnectionParametersRequest,
        BluetoothLEPreferredConnectionParametersRequestStatus,
    };
    use windows::Foundation::TypedEventHandler;

    /// The parameters in force, if readable.
    pub fn current(device: &BluetoothLEDevice) -> Option<ConnParams> {
        let p = device.GetConnectionParameters().ok()?;
        Some(ConnParams::from_raw(
            p.ConnectionInterval().ok()?,
            p.ConnectionLatency().ok()?,
            p.LinkTimeout().ok()?,
        ))
    }

    /// Why a fast-parameter request did not hold. Each caller words it for its own log.
    #[derive(Debug)]
    pub enum FastLinkError {
        /// The ThroughputOptimized preset does not exist (before Windows 11).
        Unavailable(windows::core::Error),
        /// `RequestPreferredConnectionParameters` failed.
        Request(windows::core::Error),
        /// The request's status could not be read.
        StatusUnreadable(windows::core::Error),
        /// The request was refused with this status.
        Refused(i32),
    }

    /// The ThroughputOptimized preset's interval range, `"7.5 to 15 ms"`.
    pub fn fast_preset_range() -> Option<String> {
        let params = BluetoothLEPreferredConnectionParameters::ThroughputOptimized().ok()?;
        match (params.MinConnectionInterval(), params.MaxConnectionInterval()) {
            (Ok(lo), Ok(hi)) => Some(format!("{} to {} ms", lo as f64 * 1.25, hi as f64 * 1.25)),
            _ => None,
        }
    }

    /// The ThroughputOptimized preset's upper bound in ms; 15 when the preset cannot be read.
    pub fn fast_preset_max_ms() -> f64 {
        BluetoothLEPreferredConnectionParameters::ThroughputOptimized()
            .and_then(|p| p.MaxConnectionInterval())
            .map(|v| v as f64 * 1.25)
            .unwrap_or(15.0)
    }

    /// [`super::Renewal`] for the fast preset.
    pub fn fast_renewal() -> super::Renewal {
        super::Renewal::new(fast_preset_max_ms())
    }

    /// Fast connection parameters held for as long as this lives.
    pub struct FastLink {
        req: BluetoothLEPreferredConnectionParametersRequest,
    }

    impl FastLink {
        /// A fresh request replacing `slot`'s (the new one is made before the old one closes, so
        /// the preference never lapses). On failure the old request stays.
        pub fn renew(device: &BluetoothLEDevice, slot: &mut Option<FastLink>) -> Result<(), FastLinkError> {
            let fresh = FastLink::request(device)?;
            drop(slot.replace(fresh));
            Ok(())
        }
    }

    impl FastLink {
        pub fn request(device: &BluetoothLEDevice) -> Result<Self, FastLinkError> {
            let params = BluetoothLEPreferredConnectionParameters::ThroughputOptimized()
                .map_err(FastLinkError::Unavailable)?;
            let req = device
                .RequestPreferredConnectionParameters(&params)
                .map_err(FastLinkError::Request)?;
            let status = req.Status().map_err(FastLinkError::StatusUnreadable)?;
            if status != BluetoothLEPreferredConnectionParametersRequestStatus::Success {
                let _ = req.Close();
                return Err(FastLinkError::Refused(status.0));
            }
            Ok(FastLink { req })
        }
    }

    impl Drop for FastLink {
        fn drop(&mut self) {
            let _ = self.req.Close();
        }
    }

    /// Calls `f` on every parameter change until dropped.
    pub struct ParamsWatch {
        device: BluetoothLEDevice,
        token: i64,
    }

    impl ParamsWatch {
        pub fn start(
            device: &BluetoothLEDevice,
            f: impl Fn(Option<ConnParams>) + Send + 'static,
        ) -> Option<Self> {
            let token = device
                .ConnectionParametersChanged(&TypedEventHandler::<BluetoothLEDevice, IInspectable>::new(
                    move |d, _| {
                        if let Some(d) = d.as_ref() {
                            f(current(d));
                        }
                        Ok(())
                    },
                ))
                .ok()?;
            Some(ParamsWatch {
                device: device.clone(),
                token,
            })
        }
    }

    impl Drop for ParamsWatch {
        fn drop(&mut self) {
            let _ = self.device.RemoveConnectionParametersChanged(self.token);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_units() {
        let p = ConnParams::from_raw(12, 0, 72);
        assert_eq!(p.interval_ms, 15.0);
        assert_eq!(p.interval_us(), 15_000);
        assert_eq!(p.timeout_ms, 720);
        assert_eq!(ConnParams::from_raw(6, 0, 0).interval_us(), 7_500);
        assert_eq!(ConnParams::from_raw(3200, 0, 0).interval_us(), 4_000_000);
    }

    #[test]
    fn renewal_only_on_a_slow_interval_and_bounded() {
        use std::time::{Duration, Instant};
        let mut r = Renewal::new(15.0);
        let t0 = Instant::now();
        let fast = ConnParams::from_raw(12, 0, 72);
        let slow = ConnParams::from_raw(48, 0, 72);
        assert!(!r.should_renew(&fast, t0));
        assert!(!r.should_renew(&ConnParams::from_raw(6, 0, 72), t0));
        for _ in 0..Renewal::BUDGET {
            assert!(r.should_renew(&slow, t0));
        }
        assert!(!r.should_renew(&slow, t0 + Duration::from_secs(1)), "budget spent");
        assert!(r.should_renew(&slow, t0 + Renewal::WINDOW), "a new window");
    }
}
