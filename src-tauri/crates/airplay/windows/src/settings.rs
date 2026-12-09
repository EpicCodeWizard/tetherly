//! The receiver's settings, kept in `%APPDATA%\Tetherly\airplay.json` and edited in the
//! Tetherly window. Changes apply at the next Start (iOS reads /info once per session).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::protocol::{info, keys};

/// DNS label limit; the RAOP instance (`<12 hex>@<name>`) shortens the name to fit too.
pub const NAME_MAX_BYTES: usize = 63;
pub const DEFAULT_NAME: &str = "Tetherly";

/// Display box presets: (width, height, label).
pub const DISPLAY_PRESETS: &[(u32, u32, &str)] = &[
    (1284, 2778, "Native portrait (1284x2778)"),
    (2778, 2778, "Native in both orientations (2778x2778)"),
    (1920, 1080, "1080p (1920x1080)"),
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
    /// Decode and play the phone's audio.
    pub play_audio: bool,
    /// Persistent MAC style id: iOS caches receivers by it.
    pub device_id: String,
    /// Persistent Ed25519 seed (hex) of the advertised `pk`.
    pub key_seed: String,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            name: DEFAULT_NAME.into(),
            icon: info::DEFAULT_ICON.into(),
            model_override: String::new(),
            // native portrait on the 14 Plus class; the square box is the one to try next
            width: 1284,
            height: 2778,
            max_fps: 60,
            refresh_hz: 60,
            hevc: true,
            overscanned: false,
            play_audio: true,
            device_id: String::new(),
            key_seed: String::new(),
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
    pub fn normalized(mut self) -> Settings {
        self.name = clean_name(&self.name, NAME_MAX_BYTES);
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

pub fn fields(s: &Settings) -> Vec<Field> {
    let f = |id, label, kind, value: String, options: Vec<(String, String)>, note| Field { id, label, kind, value, options, note };
    let mut display: Vec<(String, String)> = DISPLAY_PRESETS.iter().map(|(w, h, l)| (format!("{w}x{h}"), l.to_string())).collect();
    display.push(("custom".into(), "Custom".into()));
    let preset = s.display_preset().map_or("custom".to_string(), |i| format!("{}x{}", DISPLAY_PRESETS[i].0, DISPLAY_PRESETS[i].1));
    vec![
        f("name", "Name", "text", s.name.clone(), vec![], "Shown in Screen Mirroring on the phone. Up to 63 bytes."),
        f(
            "model_override",
            "Model (advanced)",
            "text",
            s.model_override.clone(),
            info::KNOWN_MODELS.iter().map(|(m, _)| (m.to_string(), m.to_string())).collect(),
            "Leave empty for AppleTV3,2. Only Apple TV models get Screen Mirroring; a custom icon is not possible.",
        ),
        f("display", "Display", "select", preset, display, "The phone fits its screen in this box."),
        f("width", "Width", "number", s.width.to_string(), vec![], ""),
        f("height", "Height", "number", s.height.to_string(), vec![], ""),
        f("max_fps", "Max frame rate", "number", s.max_fps.to_string(), vec![], "A request to the phone, not a guarantee."),
        f("refresh_hz", "Refresh rate (Hz)", "number", s.refresh_hz.to_string(), vec![], ""),
        f("hevc", "Allow HEVC", "bool", s.hevc.to_string(), vec![], "Lets the phone send HEVC for large displays."),
        f("overscanned", "Overscanned", "bool", s.overscanned.to_string(), vec![], ""),
        f("play_audio", "Play audio", "bool", s.play_audio.to_string(), vec![], "Plays the phone's sound on this PC."),
    ]
}

fn number(v: &str, lo: u32, hi: u32) -> Result<u32, String> {
    let n: u32 = v.trim().parse().map_err(|_| format!("{v} is not a number"))?;
    if !(lo..=hi).contains(&n) {
        return Err(format!("use a value from {lo} to {hi}"));
    }
    Ok(n)
}

fn boolean(v: &str) -> Result<bool, String> {
    match v.trim() {
        "true" | "1" | "on" => Ok(true),
        "false" | "0" | "off" => Ok(false),
        _ => Err(format!("{v} is not on or off")),
    }
}

/// Applies one field change.
pub fn set(s: &mut Settings, id: &str, v: &str) -> Result<(), String> {
    match id {
        "name" => {
            if v.trim().is_empty() {
                return Err("the name cannot be empty".into());
            }
            s.name = clean_name(v, NAME_MAX_BYTES);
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
        assert!(t.play_audio);
        set(&mut t, "play_audio", "false").unwrap();
        assert!(!t.play_audio);
        assert!(fields(&t).iter().all(|f| f.id != "icon"));
        assert!(!t.hevc);
        assert!(set(&mut t, "nope", "1").is_err());
    }
}
