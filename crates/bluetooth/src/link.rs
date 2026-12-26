//! BLE connection parameters, for every module.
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
/// not pick (ANCS about a second after attach) to its own idle interval, and Windows does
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

    /// Only the budget: the caller decides when a request is due.
    pub fn budget_only() -> Self {
        Renewal::new(f64::NEG_INFINITY)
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

/// Pure: the stable preset is worth asking for only to lift a supervision timeout shorter than
/// its own (iOS's 720 ms). A link already at the preset's timeout or longer (iOS often runs 9600
/// ms) is left alone: asking would cut the timeout (a 4000 ms request on a 9600 ms link) and make
/// iOS renegotiate for nothing. Unknown parameters (no link yet) ask nothing; the change event
/// that follows the link coming up decides.
pub fn stable_needed(current: Option<ConnParams>, preset_timeout_ms: u32) -> bool {
    current.is_some_and(|p| p.timeout_ms > 0 && p.timeout_ms < preset_timeout_ms)
}

/// Apple's Accessory Design Guidelines for a peripheral's parameter request (raw HCI units:
/// interval 1.25 ms, timeout 10 ms). iOS refuses or renegotiates anything else, and a PC that
/// keeps asking for refused values churns the link (ThroughputOptimized's 7.5 ms minimum breaks
/// the first rule).
pub fn apple_compliant(min: u16, max: u16, latency: u16, timeout: u16) -> bool {
    let (min_ms, max_ms, to_ms) = (min as f64 * 1.25, max as f64 * 1.25, timeout as f64 * 10.0);
    min_ms >= 15.0
        && min_ms + 15.0 <= max_ms
        && max_ms <= 2000.0
        && latency <= 30
        && (2000.0..=6000.0).contains(&to_ms)
        && max_ms * (latency as f64 + 1.0) * 3.0 < to_ms
}

/// The phone's LE supervision timeout as last read, in ms (0: unknown or no link).
static LE_TIMEOUT_MS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Below this an LE link is fragile: a classic page holds the radio for up to 5.12 s, and a
/// controller that serves the page for longer than the supervision timeout drops the LE link
/// (iOS starts links at 720 ms until the stable preset lands, see [`stable_needed`]).
pub const LE_FRAGILE_BELOW_MS: u32 = 2000;

/// Records the LE link's parameters (None or zeros: no link) for [`le_fragile`].
pub fn note_le_params(p: Option<ConnParams>) {
    LE_TIMEOUT_MS.store(p.map_or(0, |p| p.timeout_ms), std::sync::atomic::Ordering::Relaxed);
}

/// Pure: whether a supervision timeout this short should hold classic connects back.
pub fn fragile(timeout_ms: u32) -> bool {
    timeout_ms > 0 && timeout_ms < LE_FRAGILE_BELOW_MS
}

/// The LE link to the phone is up with a short supervision timeout right now.
pub fn le_fragile() -> bool {
    fragile(LE_TIMEOUT_MS.load(std::sync::atomic::Ordering::Relaxed))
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

    /// The first WinRT preset iOS accepts as asked (Balanced, then PowerOptimized), with its
    /// name. For links that must stay up for hours: a 2 to 6 s supervision timeout instead of
    /// iOS's own 720 ms, and no request iOS would renegotiate.
    pub fn stable_preset() -> Option<(&'static str, BluetoothLEPreferredConnectionParameters)> {
        let ok = |p: &BluetoothLEPreferredConnectionParameters| -> bool {
            matches!(
                (p.MinConnectionInterval(), p.MaxConnectionInterval(), p.ConnectionLatency(), p.LinkTimeout()),
                (Ok(a), Ok(b), Ok(l), Ok(t)) if super::apple_compliant(a, b, l, t)
            )
        };
        [("balanced", BluetoothLEPreferredConnectionParameters::Balanced()), ("power optimized", BluetoothLEPreferredConnectionParameters::PowerOptimized())]
            .into_iter()
            .find_map(|(n, p)| p.ok().filter(ok).map(|p| (n, p)))
    }

    /// `"balanced: 30 to 50 ms, latency 0, timeout 5000 ms"`, or why none is used.
    pub fn stable_preset_text() -> String {
        match stable_preset() {
            Some((n, p)) => format!(
                "{n}: {} to {} ms, latency {}, timeout {} ms",
                p.MinConnectionInterval().unwrap_or(0) as f64 * 1.25,
                p.MaxConnectionInterval().unwrap_or(0) as f64 * 1.25,
                p.ConnectionLatency().unwrap_or(0),
                p.LinkTimeout().unwrap_or(0) as u32 * 10
            ),
            None => "no preset within Apple's rules: none requested".into(),
        }
    }

    /// The stable preset's supervision timeout in ms; 0 when no preset is used.
    pub fn stable_timeout_ms() -> u32 {
        stable_preset().and_then(|(_, p)| p.LinkTimeout().ok()).map(|t| t as u32 * 10).unwrap_or(0)
    }

    /// [`super::stable_needed`] for this link now.
    pub fn stable_needed_now(device: &BluetoothLEDevice) -> bool {
        super::stable_needed(current(device), stable_timeout_ms())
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
        /// The stable preset ([`stable_preset`]) held instead of the fast one; `Refused(-1)` when
        /// no preset is within Apple's rules.
        pub fn request_stable(device: &BluetoothLEDevice) -> Result<Self, FastLinkError> {
            let (_, params) = stable_preset().ok_or(FastLinkError::Refused(-1))?;
            Self::request_with(device, &params)
        }

        pub fn renew_stable(device: &BluetoothLEDevice, slot: &mut Option<FastLink>) -> Result<(), FastLinkError> {
            let fresh = FastLink::request_stable(device)?;
            drop(slot.replace(fresh));
            Ok(())
        }

        pub fn request(device: &BluetoothLEDevice) -> Result<Self, FastLinkError> {
            let params = BluetoothLEPreferredConnectionParameters::ThroughputOptimized()
                .map_err(FastLinkError::Unavailable)?;
            Self::request_with(device, &params)
        }

        fn request_with(device: &BluetoothLEDevice, params: &BluetoothLEPreferredConnectionParameters) -> Result<Self, FastLinkError> {
            let req = device
                .RequestPreferredConnectionParameters(params)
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
    fn only_a_short_supervision_timeout_holds_classic_connects() {
        assert!(fragile(720), "iOS's first timeout");
        assert!(!fragile(4000), "the stable preset");
        assert!(!fragile(9600));
        assert!(!fragile(0), "no link");
    }

    #[cfg(windows)]
    #[test]
    fn stable_preset_is_within_apple_rules() {
        // reads the WinRT presets only; no radio
        println!("stable preset: {}", super::stable_preset_text());
        if let Some((_, p)) = super::stable_preset() {
            assert!(apple_compliant(p.MinConnectionInterval().unwrap(), p.MaxConnectionInterval().unwrap(), p.ConnectionLatency().unwrap(), p.LinkTimeout().unwrap()));
        }
    }

    #[test]
    fn apple_rules() {
        // ThroughputOptimized-like 7.5 to 15 ms: under the 15 ms floor
        assert!(!apple_compliant(6, 12, 0, 200));
        // 15 to 30 ms, 2 s: within
        assert!(apple_compliant(12, 24, 0, 200));
        // min + 15 ms > max
        assert!(!apple_compliant(24, 30, 0, 500));
        // iOS's own 720 ms timeout is under the 2 s floor
        assert!(!apple_compliant(24, 40, 0, 72));
        // 30 to 50 ms, 5 s: within
        assert!(apple_compliant(24, 40, 0, 500));
        // timeout too short for the latency
        assert!(!apple_compliant(24, 40, 30, 200));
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

#[cfg(test)]
mod stable_tests {
    use super::*;

    #[test]
    fn the_stable_preset_only_lifts_a_short_timeout() {
        // iOS's own 720 ms: lift it
        assert!(stable_needed(Some(ConnParams::from_raw(24, 0, 72)), 4000));
        // iOS already at 9600 ms: asking 4000 would cut it
        assert!(!stable_needed(Some(ConnParams::from_raw(48, 0, 960)), 4000));
        assert!(!stable_needed(Some(ConnParams::from_raw(48, 0, 400)), 4000));
        // no link yet, or no preset
        assert!(!stable_needed(None, 4000));
        assert!(!stable_needed(Some(ConnParams::from_raw(0, 0, 0)), 4000));
        assert!(!stable_needed(Some(ConnParams::from_raw(24, 0, 72)), 0));
    }
}
