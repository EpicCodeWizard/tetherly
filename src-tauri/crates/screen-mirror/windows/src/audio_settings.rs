//! Output device and volume for the phone's audio (screen audio over the cable and AirPlay
//! audio), kept in `%APPDATA%\Tetherly\phone-audio.json`. Both apply while playing: the volume
//! at the next packet, a device change by reopening the output ([`crate::audio_player`]).

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{DEVICE_STATE_ACTIVE, IMMDeviceEnumerator, MMDeviceEnumerator, eRender};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::core::GUID;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    /// Endpoint id (`IMMDevice::GetId`); empty: the Windows default output (followed on change).
    pub device: String,
    /// 0..=100 percent.
    pub volume: u32,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { device: String::new(), volume: 100 }
    }
}

impl Settings {
    pub fn normalized(mut self) -> Settings {
        self.volume = self.volume.min(100);
        self.device = self.device.trim().to_string();
        self
    }
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("phone-audio.json")
}

/// The saved settings, also made live (a player started later picks them up).
pub fn load() -> Settings {
    let s = std::fs::read(path())
        .ok()
        .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
        .unwrap_or_default()
        .normalized();
    apply(&s);
    s
}

pub fn save(s: &Settings) -> Result<(), String> {
    let p = path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(&p, json).map_err(|e| format!("saving {}: {e}", p.display()))?;
    apply(s);
    Ok(())
}

pub fn set(s: &mut Settings, id: &str, value: &str) -> Result<(), String> {
    match id {
        "device" => s.device = value.trim().to_string(),
        "volume" => {
            let v: f64 = value
                .trim()
                .trim_end_matches('%')
                .parse()
                .map_err(|_| "volume: a number from 0 to 100".to_string())?;
            if !v.is_finite() {
                return Err("volume: a number from 0 to 100".into());
            }
            s.volume = v.round().clamp(0.0, 100.0) as u32;
        }
        _ => return Err(format!("unknown setting: {id}")),
    }
    Ok(())
}

const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14 };

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Output {
    /// What the `device` setting stores.
    pub id: String,
    pub name: String,
}

/// Every active Windows output. Empty on failure: the picker then offers the default only.
pub fn outputs() -> Vec<Output> {
    unsafe {
        // any worker thread; an apartment already set is fine
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let r: windows::core::Result<Vec<Output>> = (|| {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let col = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let mut out = Vec::new();
            for i in 0..col.GetCount()? {
                let Ok(d) = col.Item(i) else { continue };
                let Ok(id) = d.GetId() else { continue };
                let sid = id.to_string().unwrap_or_default();
                CoTaskMemFree(Some(id.0 as *const _));
                let mut name = String::new();
                if let Ok(ps) = d.OpenPropertyStore(STGM_READ)
                    && let Ok(mut v) = ps.GetValue(&PKEY_DEVICE_FRIENDLY_NAME)
                {
                    let raw = &v.Anonymous.Anonymous;
                    if raw.vt == VT_LPWSTR && !raw.Anonymous.pwszVal.is_null() {
                        name = raw.Anonymous.pwszVal.to_string().unwrap_or_default();
                    }
                    let _ = PropVariantClear(&mut v);
                }
                if name.is_empty() {
                    name = sid.clone();
                }
                out.push(Output { id: sid, name });
            }
            Ok(out)
        })();
        r.unwrap_or_default()
    }
}

/// The picker's choices: the default output first, a saved device that is not connected kept.
pub fn choices(s: &Settings, outs: Vec<Output>) -> Vec<Output> {
    let mut v = vec![Output { id: String::new(), name: "Default output".into() }];
    if !s.device.is_empty() && !outs.iter().any(|o| o.id == s.device) {
        v.push(Output { id: s.device.clone(), name: "Saved device (not connected)".into() });
    }
    v.extend(outs);
    v
}

struct Live {
    volume: AtomicU32,
    device: Mutex<String>,
    generation: AtomicU64,
}

static LIVE: Live = Live { volume: AtomicU32::new(100), device: Mutex::new(String::new()), generation: AtomicU64::new(0) };

pub fn apply(s: &Settings) {
    LIVE.volume.store(s.volume.min(100), Ordering::Relaxed);
    let mut d = LIVE.device.lock().unwrap_or_else(|e| e.into_inner());
    if *d != s.device {
        *d = s.device.clone();
        LIVE.generation.fetch_add(1, Ordering::Relaxed);
    }
}

/// Percent to linear gain with a perceptual taper (50% is about -12 dB).
pub fn gain_of(volume: u32) -> f32 {
    let v = volume.min(100) as f32 / 100.0;
    v * v
}

pub fn live_gain() -> f32 {
    if muted() {
        return 0.0;
    }
    gain_of(LIVE.volume.load(Ordering::Relaxed))
}

static MUTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Silences the phone's audio at once without stopping the stream (the mirror window's audio
/// button), for the screen mirror, screen audio and AirPlay alike.
pub fn set_muted(on: bool) {
    MUTED.store(on, Ordering::Relaxed);
}

pub fn muted() -> bool {
    MUTED.load(Ordering::Relaxed)
}

/// The chosen device and a number that changes whenever it does.
pub fn live_device() -> (Option<String>, u64) {
    let d = LIVE.device.lock().unwrap_or_else(|e| e.into_inner()).clone();
    ((!d.is_empty()).then_some(d), LIVE.generation.load(Ordering::Relaxed))
}

pub fn live_generation() -> u64 {
    LIVE.generation.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_parses_and_clamps() {
        let mut s = Settings::default();
        set(&mut s, "volume", "55%").unwrap();
        assert_eq!(s.volume, 55);
        set(&mut s, "volume", "250").unwrap();
        assert_eq!(s.volume, 100);
        set(&mut s, "volume", "-3").unwrap();
        assert_eq!(s.volume, 0);
        assert!(set(&mut s, "volume", "loud").is_err());
        assert!(set(&mut s, "volume", "NaN").is_err());
        assert!(set(&mut s, "nope", "1").is_err());
        set(&mut s, "device", "  {id}  ").unwrap();
        assert_eq!(s.device, "{id}");
    }

    #[test]
    fn taper_and_choices() {
        assert_eq!(gain_of(100), 1.0);
        assert_eq!(gain_of(0), 0.0);
        assert!((gain_of(50) - 0.25).abs() < 1e-6);
        let outs = vec![Output { id: "a".into(), name: "Speakers".into() }];
        let s = Settings { device: "gone".into(), volume: 10 };
        let c = choices(&s, outs.clone());
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].id, "");
        assert_eq!(c[1].id, "gone");
        let c = choices(&Settings::default(), outs);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn device_change_bumps_the_generation() {
        let g0 = live_generation();
        apply(&Settings { device: "x-test-device".into(), volume: 40 });
        assert_ne!(live_generation(), g0);
        let g1 = live_generation();
        apply(&Settings { device: "x-test-device".into(), volume: 41 });
        assert_eq!(live_generation(), g1, "volume alone keeps the output open");
        apply(&Settings::default());
    }
}
