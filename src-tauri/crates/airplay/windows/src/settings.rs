//! The receiver's settings, kept in `%APPDATA%\Tetherly\airplay.json` and edited in the
//! Tetherly window. Changes apply at the next Start (iOS reads /info once per session); audio
//! on or off also applies live through the mirror window.

use i18n::{t, tf};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::protocol::{info, keys};

/// DNS label limit; the RAOP instance (`<12 hex>@<name>`) shortens the name to fit too.
pub const NAME_MAX_BYTES: usize = 63;
/// The bare name: the fallback when the PC's name is unknown, and the old default.
pub const DEFAULT_NAME: &str = "Tetherly";
/// The default name is the PC's name with this after it, e.g. "DESKTOP-PC (Tetherly)".
pub const NAME_SUFFIX: &str = " (Tetherly)";
/// The RAOP instance is `<12 hex>@<name>`.
pub const RAOP_NAME_MAX_BYTES: usize = NAME_MAX_BYTES - 13;

/// The PC's name as setup shows it (Windows also names the Bluetooth radio after it).
pub fn pc_name() -> String {
    std::env::var("COMPUTERNAME").ok().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| "PC".into())
}

/// "<pc> (Tetherly)" within [`NAME_MAX_BYTES`].
pub fn default_name_for(pc: &str) -> String {
    fit_name(&format!("{}{NAME_SUFFIX}", pc.trim()), NAME_MAX_BYTES)
}

pub fn default_name() -> String {
    default_name_for(&pc_name())
}

/// Display box presets: (width, height, label key).
pub const DISPLAY_PRESETS: &[(u32, u32, &str)] = &[
    (1284, 2778, "screen.airplaySettings.presetPortrait"),
    (2778, 2778, "screen.airplaySettings.presetBoth"),
    (1920, 1080, "screen.airplaySettings.preset1080p"),
];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    pub name: String,
    /// One of [`info::ICONS`]; always Apple TV now (the others do not mirror video).
    pub icon: String,
    /// Advanced: replaces the icon's model string (empty: the icon's own).
    pub model_override: String,
    /// Display box offered in /info. The phone fits its screen inside, height first.
    pub width: u32,
    pub height: u32,
    /// Advisory to the phone's encoder.
    pub max_fps: u32,
    /// Advertised as a period, 1/refresh_hz seconds.
    pub refresh_hz: u32,
    /// Advertise feature bit 42 so the phone may send HEVC.
    pub hevc: bool,
    pub overscanned: bool,
    /// Play the phone's audio here. Off: the stream (iOS always sends it while mirroring) is
    /// dropped. The mirror window's Audio button overrides it live while the window is open.
    pub play_audio: bool,
    /// Persistent MAC style id: iOS caches receivers by it.
    pub device_id: String,
    /// Persistent Ed25519 seed (hex) of the advertised `pk`.
    pub key_seed: String,
    /// Set once Play audio's old default (on) was reset; a file without it predates that.
    #[serde(default)]
    pub audio_off_default: bool,
    /// The user typed the name. Off: the name follows the PC's ([`default_name`]).
    #[serde(default)]
    pub name_custom: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            name: default_name(),
            icon: info::DEFAULT_ICON.into(),
            model_override: String::new(),
            // native portrait on the 14 Plus class; the square box is the one to try next
            width: 1284,
            height: 2778,
            max_fps: 60,
            refresh_hz: 60,
            hevc: true,
            overscanned: false,
            play_audio: false,
            device_id: String::new(),
            key_seed: String::new(),
            audio_off_default: true,
            name_custom: false,
        }
    }
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("airplay.json")
}

/// Trims, drops control characters, turns dots (they would split the DNS label) into dashes
/// and cuts at `max` bytes on a character boundary.
pub fn clean_name(n: &str, max: usize) -> String {
    let mut out = String::new();
    for c in n.trim().chars() {
        if c.is_control() {
            continue;
        }
        let c = if c == '.' { '-' } else { c };
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(c);
    }
    let out = out.trim().to_string();
    if out.is_empty() { DEFAULT_NAME.into() } else { out }
}

/// [`clean_name`] that keeps a trailing [`NAME_SUFFIX`] whole: the part before it is cut instead.
pub fn fit_name(n: &str, max: usize) -> String {
    let n = n.trim();
    match n.strip_suffix(NAME_SUFFIX) {
        Some(base) if max > NAME_SUFFIX.len() && !base.trim().is_empty() => {
            let base = clean_name(base, max - NAME_SUFFIX.len());
            format!("{base}{NAME_SUFFIX}")
        }
        _ => clean_name(n, max),
    }
}

fn clean_model(m: &str) -> String {
    m.trim().chars().filter(|c| c.is_ascii_graphic()).take(32).collect()
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let v: Vec<u8> = s.split(':').filter_map(|p| u8::from_str_radix(p, 16).ok()).collect();
    (v.len() == 6 && s.split(':').count() == 6).then(|| [v[0], v[1], v[2], v[3], v[4], v[5]])
}

fn parse_seed(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

impl Settings {
    /// Values in range, identity present (generated once).
    pub fn normalized(self) -> Settings {
        self.normalized_for(&pc_name())
    }

    /// [`Settings::normalized`] on a PC named `pc`.
    fn normalized_for(mut self, pc: &str) -> Settings {
        if !self.name_custom {
            let n = self.name.trim();
            // empty, the old default or an earlier "<pc> (Tetherly)": follows the PC's name;
            // anything else in a file from before the flag was typed by the user
            if n.is_empty() || n == DEFAULT_NAME || n.ends_with(NAME_SUFFIX) {
                self.name = default_name_for(pc);
            } else {
                self.name_custom = true;
            }
        }
        self.name = fit_name(&self.name, NAME_MAX_BYTES);
        // other classes give audio-only AirPlay, so an old file's choice is not kept
        self.icon = info::DEFAULT_ICON.into();
        self.model_override = clean_model(&self.model_override);
        self.width = self.width.clamp(160, 7680);
        self.height = self.height.clamp(160, 7680);
        self.max_fps = self.max_fps.clamp(1, 120);
        self.refresh_hz = self.refresh_hz.clamp(1, 240);
        if parse_mac(&self.device_id).is_none() {
            let b = keys::random_bytes::<6>();
            // locally administered, unicast
            let m = [(b[0] & 0xfc) | 0x02, b[1], b[2], b[3], b[4], b[5]];
            self.device_id = m.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(":");
        }
        if parse_seed(&self.key_seed).is_none() {
            self.key_seed = info::hex(&keys::random_bytes::<32>());
        }
        // audio used to default on, which took the phone's sound while mirroring
        if !self.audio_off_default {
            self.play_audio = false;
            self.audio_off_default = true;
        }
        self
    }

    pub fn mac(&self) -> [u8; 6] {
        parse_mac(&self.device_id).unwrap_or([2, 0, 0, 0, 0, 1])
    }

    pub fn seed(&self) -> [u8; 32] {
        parse_seed(&self.key_seed).unwrap_or([7; 32])
    }

    pub fn icon(&self) -> &'static info::Icon {
        info::icon(&self.icon).unwrap_or(&info::ICONS[0])
    }

    /// The model advertised in TXT and /info.
    pub fn model(&self) -> String {
        if self.model_override.is_empty() { self.icon().model.to_string() } else { self.model_override.clone() }
    }

    pub fn device_type(&self) -> Option<u8> {
        self.icon().device_type
    }

    pub fn display_preset(&self) -> Option<usize> {
        DISPLAY_PRESETS.iter().position(|(w, h, _)| *w == self.width && *h == self.height)
    }
}

/// Reads the file (defaults when missing or broken) and writes back a generated identity.
pub fn load() -> Settings {
    let p = path();
    let read: Option<Settings> = std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str(&t).ok());
    let had = read.is_some();
    let s = read.unwrap_or_default();
    let n = s.clone().normalized();
    if !had || n != s {
        let _ = save(&n);
    }
    n
}

pub fn save(s: &Settings) -> Result<(), String> {
    let p = path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    // write then rename, so a crash never leaves half a file
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &p).map_err(|e| format!("cannot write {}: {e}", p.display()))
}

/// One field of the settings form.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub id: &'static str,
    pub label: &'static str,
    /// `text`, `number`, `bool` or `select`. A text field with options offers them as suggestions.
    pub kind: &'static str,
    pub value: String,
    pub options: Vec<(String, String)>,
    pub note: &'static str,
}

fn preset_label(key: &str) -> &'static str {
    match key {
        "screen.airplaySettings.presetPortrait" => t("screen.airplaySettings.presetPortrait"),
        "screen.airplaySettings.presetBoth" => t("screen.airplaySettings.presetBoth"),
        _ => t("screen.airplaySettings.preset1080p"),
    }
}

pub fn fields(s: &Settings) -> Vec<Field> {
    let f = |id, label, kind, value: String, options: Vec<(String, String)>, note| Field { id, label, kind, value, options, note };
    let mut display: Vec<(String, String)> = DISPLAY_PRESETS.iter().map(|(w, h, l)| (format!("{w}x{h}"), preset_label(l).to_string())).collect();
    display.push(("custom".into(), t("screen.airplaySettings.custom").into()));
    let preset = s.display_preset().map_or("custom".to_string(), |i| format!("{}x{}", DISPLAY_PRESETS[i].0, DISPLAY_PRESETS[i].1));
    vec![
        f("name", t("screen.airplaySettings.name"), "text", s.name.clone(), vec![], t("screen.airplaySettings.nameNote")),
        f(
            "model_override",
            t("screen.airplaySettings.model"),
            "text",
            s.model_override.clone(),
            info::KNOWN_MODELS.iter().map(|(m, _)| (m.to_string(), m.to_string())).collect(),
            t("screen.airplaySettings.modelNote"),
        ),
        f("display", t("screen.airplaySettings.display"), "select", preset, display, t("screen.airplaySettings.displayNote")),
        f("width", t("screen.airplaySettings.width"), "number", s.width.to_string(), vec![], ""),
        f("height", t("screen.airplaySettings.height"), "number", s.height.to_string(), vec![], ""),
        f("max_fps", t("screen.airplaySettings.maxFps"), "number", s.max_fps.to_string(), vec![], t("screen.airplaySettings.maxFpsNote")),
        f("refresh_hz", t("screen.airplaySettings.refreshHz"), "number", s.refresh_hz.to_string(), vec![], ""),
        f("hevc", t("screen.airplaySettings.hevc"), "bool", s.hevc.to_string(), vec![], t("screen.airplaySettings.hevcNote")),
        f("overscanned", t("screen.airplaySettings.overscanned"), "bool", s.overscanned.to_string(), vec![], ""),
        f("play_audio", t("screen.airplaySettings.playAudio"), "bool", s.play_audio.to_string(), vec![], t("screen.airplaySettings.playAudioNote")),
    ]
}

fn number(v: &str, lo: u32, hi: u32) -> Result<u32, String> {
    let n: u32 = v.trim().parse().map_err(|_| tf("screen.airplaySettings.notANumber", &[("value", &v)]))?;
    if !(lo..=hi).contains(&n) {
        return Err(tf("screen.airplaySettings.outOfRange", &[("lo", &lo), ("hi", &hi)]));
    }
    Ok(n)
}

fn boolean(v: &str) -> Result<bool, String> {
    match v.trim() {
        "true" | "1" | "on" => Ok(true),
        "false" | "0" | "off" => Ok(false),
        _ => Err(tf("screen.airplaySettings.notOnOff", &[("value", &v)])),
    }
}

/// Applies one field change.
pub fn set(s: &mut Settings, id: &str, v: &str) -> Result<(), String> {
    match id {
        "name" => {
            if v.trim().is_empty() {
                return Err(t("screen.airplaySettings.nameEmpty").into());
            }
            s.name = fit_name(v, NAME_MAX_BYTES);
            s.name_custom = s.name != default_name();
        }
        "model_override" => s.model_override = clean_model(v),
        "display" => {
            if v != "custom" {
                let (w, h) = v.split_once('x').ok_or("unknown display")?;
                s.width = number(w, 160, 7680)?;
                s.height = number(h, 160, 7680)?;
            }
        }
        "width" => s.width = number(v, 160, 7680)?,
        "height" => s.height = number(v, 160, 7680)?,
        "max_fps" => s.max_fps = number(v, 1, 120)?,
        "refresh_hz" => s.refresh_hz = number(v, 1, 240)?,
        "hevc" => s.hevc = boolean(v)?,
        "overscanned" => s.overscanned = boolean(v)?,
        "play_audio" => s.play_audio = boolean(v)?,
        _ => return Err(format!("unknown setting {id}")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(clean_name("  my.pc  ", 63), "my-pc");
        assert_eq!(clean_name("", 63), "Tetherly");
        assert_eq!(clean_name("a\u{7}b", 63), "ab");
        let long = "é".repeat(40);
        let c = clean_name(&long, 63);
        assert!(c.len() <= 63 && c.chars().all(|x| x == 'é'));
    }

    #[test]
    fn default_name_is_the_pc_and_fits() {
        assert_eq!(default_name_for("DESKTOP"), "DESKTOP (Tetherly)");
        assert_eq!(default_name_for(" my.pc "), "my-pc (Tetherly)");
        let long = default_name_for(&"x".repeat(80));
        assert_eq!(long.len(), NAME_MAX_BYTES);
        assert!(long.ends_with(NAME_SUFFIX));
        let wide = default_name_for(&"é".repeat(40));
        assert!(wide.len() <= NAME_MAX_BYTES && wide.ends_with(NAME_SUFFIX));
        // the RAOP label `<12 hex>@<name>` keeps the suffix too
        let raop = fit_name(&long, RAOP_NAME_MAX_BYTES);
        assert!(raop.len() <= RAOP_NAME_MAX_BYTES && raop.ends_with(NAME_SUFFIX));
        assert_eq!(fit_name("Living room", RAOP_NAME_MAX_BYTES), "Living room");
        assert_eq!(fit_name(NAME_SUFFIX, 63), "(Tetherly)");
    }

    #[test]
    fn old_and_default_names_follow_the_pc_custom_ones_stay() {
        let old: Settings = serde_json::from_str(r#"{"name": "Tetherly"}"#).unwrap();
        let n = old.normalized_for("DESKTOP");
        assert_eq!(n.name, "DESKTOP (Tetherly)");
        assert!(!n.name_custom);
        // the PC was renamed
        assert_eq!(n.clone().normalized_for("DESK").name, "DESK (Tetherly)");
        let typed: Settings = serde_json::from_str(r#"{"name": "Living room"}"#).unwrap();
        let t = typed.normalized_for("DESKTOP");
        assert_eq!(t.name, "Living room");
        assert!(t.name_custom);
        assert_eq!(t.clone().normalized_for("DESK").name, "Living room");
        let mut u = Settings::default().normalized();
        set(&mut u, "name", "Office (Tetherly)").unwrap();
        assert!(u.name_custom);
        assert_eq!(u.clone().normalized_for("DESK").name, "Office (Tetherly)");
        set(&mut u, "name", &default_name()).unwrap();
        assert!(!u.name_custom);
    }

    #[test]
    fn identity_generated_once_and_fields_round_trip() {
        let s = Settings::default().normalized();
        assert_eq!(s.mac()[0] & 3, 2);
        assert_eq!(s.clone().normalized(), s);
        let mut t = s.clone();
        set(&mut t, "display", "2778x2778").unwrap();
        assert_eq!((t.width, t.height), (2778, 2778));
        set(&mut t, "width", "1000").unwrap();
        assert_eq!(fields(&t).iter().find(|f| f.id == "display").unwrap().value, "custom");
        assert!(set(&mut t, "max_fps", "500").is_err());
        assert!(set(&mut t, "hevc", "maybe").is_err());
        set(&mut t, "hevc", "false").unwrap();
        assert_eq!((t.model(), t.device_type()), ("AppleTV3,2".to_string(), None));
        assert!(set(&mut t, "icon", "tv").is_err(), "no icon choice any more");
        let old = Settings { icon: "tv".into(), ..t.clone() }.normalized();
        assert_eq!(old.device_type(), None);
        set(&mut t, "model_override", " AppleTV6,2 ").unwrap();
        assert_eq!(t.model(), "AppleTV6,2");
        assert!(!t.play_audio, "audio is off by default");
        set(&mut t, "play_audio", "true").unwrap();
        assert!(t.play_audio);
        set(&mut t, "play_audio", "false").unwrap();
        assert!(!t.play_audio);
        assert!(fields(&t).iter().all(|f| f.id != "icon"));
        assert!(!t.hevc);
        assert!(set(&mut t, "nope", "1").is_err());
    }

    #[test]
    fn old_audio_on_is_reset_once() {
        let old: Settings = serde_json::from_str(r#"{"play_audio": true}"#).unwrap();
        let n = old.normalized();
        assert!(!n.play_audio && n.audio_off_default);
        let mut t = n.clone();
        set(&mut t, "play_audio", "true").unwrap();
        let back: Settings = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert!(back.normalized().play_audio, "a choice made after the reset is kept");
    }
}
