//! Saved config (`%APPDATA%\blehid\config.toml`) and hotkey parsing.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{BleHidError, Result};

/// Capture mode: exclusive suppresses local delivery (KVM), shared does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Exclusive,
    Shared,
}

/// Glide easing curve, easings.net names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Easing {
    #[default]
    Linear,
    SineIn, SineOut, SineInOut,
    QuadIn, QuadOut, QuadInOut,
    CubicIn, CubicOut, CubicInOut,
    QuartIn, QuartOut, QuartInOut,
    QuintIn, QuintOut, QuintInOut,
    ExpoIn, ExpoOut, ExpoInOut,
    CircIn, CircOut, CircInOut,
    BackIn, BackOut, BackInOut,
    ElasticIn, ElasticOut, ElasticInOut,
    BounceIn, BounceOut, BounceInOut,
}

impl Easing {
    /// Resolve to the easing function (progress 0.0..=1.0 -> eased 0.0..~1.0).
    pub fn to_fn(self) -> fn(f32) -> f32 {
        use simple_easing as se;
        match self {
            Easing::Linear => se::linear,
            Easing::SineIn => se::sine_in,
            Easing::SineOut => se::sine_out,
            Easing::SineInOut => se::sine_in_out,
            Easing::QuadIn => se::quad_in,
            Easing::QuadOut => se::quad_out,
            Easing::QuadInOut => se::quad_in_out,
            Easing::CubicIn => se::cubic_in,
            Easing::CubicOut => se::cubic_out,
            Easing::CubicInOut => se::cubic_in_out,
            Easing::QuartIn => se::quart_in,
            Easing::QuartOut => se::quart_out,
            Easing::QuartInOut => se::quart_in_out,
            Easing::QuintIn => se::quint_in,
            Easing::QuintOut => se::quint_out,
            Easing::QuintInOut => se::quint_in_out,
            Easing::ExpoIn => se::expo_in,
            Easing::ExpoOut => se::expo_out,
            Easing::ExpoInOut => se::expo_in_out,
            Easing::CircIn => se::circ_in,
            Easing::CircOut => se::circ_out,
            Easing::CircInOut => se::circ_in_out,
            Easing::BackIn => se::back_in,
            Easing::BackOut => se::back_out,
            Easing::BackInOut => se::back_in_out,
            Easing::ElasticIn => se::elastic_in,
            Easing::ElasticOut => se::elastic_out,
            Easing::ElasticInOut => se::elastic_in_out,
            Easing::BounceIn => se::bounce_in,
            Easing::BounceOut => se::bounce_out,
            Easing::BounceInOut => se::bounce_in_out,
        }
    }
}

/// High-resolution scrolling through the HID Resolution Multiplier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum, Default)]
#[serde(rename_all = "lowercase")]
pub enum HiresScroll {
    /// Plain report map, one wheel unit per notch.
    Off,
    /// Advertise the multiplier; send fine units only after the host turns it on.
    #[default]
    Auto,
    /// Advertise the multiplier with it already on (for hosts that read but
    /// never write it); the host can still turn it off.
    Force,
}

/// Feature report value at connect: bits 0-1 wheel, bits 2-3 pan multiplier.
pub fn initial_resolution(mode: HiresScroll) -> u8 {
    match mode {
        HiresScroll::Force => 0b0101,
        HiresScroll::Off | HiresScroll::Auto => 0,
    }
}

impl std::str::FromStr for Mode {
    type Err = BleHidError;
    fn from_str(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "exclusive" => Ok(Mode::Exclusive),
            "shared" => Ok(Mode::Shared),
            other => Err(BleHidError::Config(format!("unknown mode '{other}'"))),
        }
    }
}

/// Persisted configuration (`%APPDATA%\blehid\config.toml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub device_name: String,
    /// Capture toggle hotkey, e.g. "Ctrl+Alt+F12".
    pub hotkey: String,
    /// Informational only; nothing detects it.
    pub panic: String,
    pub mode: Mode,
    pub keyboard: bool,
    pub mouse: bool,
    pub consumer: bool,
    pub touch: bool,
    /// PnP ID. The default is generic and impersonates no real product.
    pub vid: u16,
    pub pid: u16,
    pub version: u16,
    pub battery_level: u8,
    /// Preferred target, saved after each run.
    pub last_target: Option<String>,
    /// Start forwarding as soon as the target connects.
    #[serde(default)]
    pub auto_start: bool,
    /// Diagnostic: hold the LE link from our side. iOS will not be a HID host over a link it did
    /// not start, so leave off.
    #[serde(default)]
    pub maintain_link: bool,
    /// Send left Shift as Caps Lock (the iPad Globe key once Caps Lock is mapped to Globe).
    #[serde(default)]
    pub shift_as_fn: bool,
    /// Windows shortcuts as iOS expects them: Ctrl+C as Cmd+C, Ctrl+Left as Option+Left, Home as
    /// Cmd+Left (`hid::shortcuts`). Off (the default) sends every key and modifier as pressed.
    #[serde(default)]
    pub ios_shortcuts: bool,
    /// Raw wheel delta per vertical unit; higher = less sensitive.
    #[serde(default = "default_scroll_step")]
    pub scroll_step: i32,
    /// Raw delta per horizontal unit; higher = less sensitive.
    #[serde(default = "default_pan_step")]
    pub pan_step: i32,
    /// F1/F12 horizontal swipe magnitude (units). F1 left, F12 right.
    #[serde(default = "default_sidescroll_units")]
    pub sidescroll_units: i32,
    /// Glide units per report, 0.02..=127; lower = slower.
    #[serde(default = "default_sidescroll_speed")]
    pub sidescroll_speed: f32,
    #[serde(default = "default_sidescroll_easing")]
    pub sidescroll_easing: Easing,

    /// Shift+F1 / Shift+F12 vertical scroll magnitude (units).
    #[serde(default = "default_scroll_units")]
    pub scroll_units: i32,
    #[serde(default = "default_scroll_speed")]
    pub scroll_speed: f32,
    #[serde(default = "default_scroll_easing")]
    pub scroll_easing: Easing,

    /// Scroll Resolution Multiplier (smooth scrolling on hosts that use it).
    #[serde(default)]
    pub hires_scroll: HiresScroll,
    /// Ask the phone for the fast connection interval after it connects.
    #[serde(default = "default_true")]
    pub fast_link: bool,
    /// Reports in flight to the BLE thread; 1 paces exactly to what the link drains.
    #[serde(default = "default_notify_credits")]
    pub notify_credits: u8,
    /// HIGH priority class, throttling off, boosted input and Bluetooth threads.
    #[serde(default = "default_true")]
    pub tuning: bool,
}

fn default_true() -> bool {
    true
}
fn default_notify_credits() -> u8 {
    1
}

fn default_scroll_step() -> i32 {
    80
}
fn default_pan_step() -> i32 {
    200
}
fn default_sidescroll_units() -> i32 {
    8
}
fn default_sidescroll_speed() -> f32 {
    0.44
}
fn default_sidescroll_easing() -> Easing {
    Easing::CubicInOut
}
fn default_scroll_units() -> i32 {
    13
}
fn default_scroll_speed() -> f32 {
    0.15
}
fn default_scroll_easing() -> Easing {
    Easing::SineInOut
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device_name: default_device_name(),
            hotkey: "Ctrl+Alt+F12".to_string(),
            panic: "Shift+Shift".to_string(),
            mode: Mode::Exclusive,
            keyboard: true,
            mouse: true,
            consumer: false,
            touch: false,
            vid: 0x1D6B, // generic; not a real product
            pid: 0x0246,
            version: 0x0100,
            battery_level: 100,
            last_target: None,
            auto_start: false,
            maintain_link: false,
            shift_as_fn: false,
            ios_shortcuts: false,
            scroll_step: default_scroll_step(),
            pan_step: default_pan_step(),
            sidescroll_units: default_sidescroll_units(),
            sidescroll_speed: default_sidescroll_speed(),
            sidescroll_easing: default_sidescroll_easing(),
            scroll_units: default_scroll_units(),
            scroll_speed: default_scroll_speed(),
            scroll_easing: default_scroll_easing(),
            hires_scroll: HiresScroll::default(),
            fast_link: true,
            notify_credits: default_notify_credits(),
            tuning: true,
        }
    }
}

impl Config {
    /// What the GATT server and BLE thread in `bluetooth::hid` use.
    pub fn gatt(&self) -> bluetooth::hid::GattConfig {
        bluetooth::hid::GattConfig {
            consumer: self.consumer,
            mouse: self.mouse,
            hires_scroll: self.hires_scroll != HiresScroll::Off,
            initial_resolution: initial_resolution(self.hires_scroll),
            vid: self.vid,
            pid: self.pid,
            version: self.version,
            battery_level: self.battery_level,
            fast_link: self.fast_link,
            tuning: self.tuning,
        }
    }

    /// The HID report map this config serves.
    pub fn report_map(&self) -> Vec<u8> {
        bluetooth::hid::report_map::build_for(self.consumer, self.hires_scroll != HiresScroll::Off, self.mouse)
    }

    pub fn path() -> Option<PathBuf> {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))?;
        Some(base.join("blehid").join("config.toml"))
    }

    /// Defaults if absent or unreadable.
    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                tracing::warn!("config parse error ({e}); using defaults");
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    /// Writes the file. `ios_shortcuts` also applies at once to a running forwarding loop in this
    /// process ([`ios_shortcuts_live`]).
    pub fn save(&self) -> Result<()> {
        set_ios_shortcuts_live(self.ios_shortcuts);
        let Some(path) = Self::path() else {
            return Err(BleHidError::Config("no config directory available".into()));
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self)
            .map_err(|e| BleHidError::Config(format!("serialize: {e}")))?;
        std::fs::write(&path, text)?;
        Ok(())
    }
}

static IOS_SHORTCUTS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The `ios_shortcuts` setting as the forwarding loop reads it for every key: set from the
/// config when the loop starts and by every [`Config::save`], so a change needs no restart.
pub fn ios_shortcuts_live() -> bool {
    IOS_SHORTCUTS.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_ios_shortcuts_live(on: bool) {
    IOS_SHORTCUTS.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn default_device_name() -> String {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "WindowsPC".to_string());
    format!("{host} (blehid)")
}

// winuser.h MOD_* values; the hotkey is matched in the keyboard hook, not registered
pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;
pub const MOD_NOREPEAT: u32 = 0x4000;

/// A parsed global hotkey: modifier mask + a single trigger virtual-key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub modifiers: u32,
    pub vk: u16,
}

impl Hotkey {
    /// Parse a combo like "Ctrl+Alt+F12" into a modifier mask + VK code.
    pub fn parse(s: &str) -> Result<Self> {
        let mut modifiers = 0u32;
        let mut vk: Option<u16> = None;
        for raw in s.split('+') {
            let tok = raw.trim();
            if tok.is_empty() {
                continue;
            }
            match tok.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers |= MOD_CONTROL,
                "alt" => modifiers |= MOD_ALT,
                "shift" => modifiers |= MOD_SHIFT,
                "win" | "super" | "meta" | "cmd" => modifiers |= MOD_WIN,
                other => {
                    if let Some(code) = key_name_to_vk(other) {
                        if vk.is_some() {
                            return Err(BleHidError::Config(format!(
                                "hotkey '{s}' has more than one non-modifier key"
                            )));
                        }
                        vk = Some(code);
                    } else {
                        return Err(BleHidError::Config(format!(
                            "hotkey '{s}': unknown key '{tok}'"
                        )));
                    }
                }
            }
        }
        let vk = vk.ok_or_else(|| {
            BleHidError::Config(format!("hotkey '{s}' has no trigger key (e.g. F12)"))
        })?;
        Ok(Hotkey { modifiers, vk })
    }
}

fn key_name_to_vk(name: &str) -> Option<u16> {
    if let Some(rest) = name.strip_prefix('f') {
        if let Ok(n) = rest.parse::<u16>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + (n - 1));
            }
        }
    }
    if name.len() == 1 {
        let c = name.chars().next().unwrap().to_ascii_uppercase();
        if c.is_ascii_alphabetic() {
            return Some(c as u16);
        }
        if c.is_ascii_digit() {
            return Some(c as u16); // '0'..'9' == VK 0x30..0x39
        }
    }
    match name {
        "space" => Some(0x20),
        "esc" | "escape" => Some(0x1B),
        "tab" => Some(0x09),
        "enter" | "return" => Some(0x0D),
        "insert" | "ins" => Some(0x2D),
        "delete" | "del" => Some(0x2E),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "pause" => Some(0x13),
        "scrolllock" => Some(0x91),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ctrl_alt_f12() {
        let h = Hotkey::parse("Ctrl+Alt+F12").unwrap();
        assert_eq!(h.modifiers, MOD_CONTROL | MOD_ALT);
        assert_eq!(h.vk, 0x7B);
    }

    #[test]
    fn parses_win_letter() {
        let h = Hotkey::parse("Win+K").unwrap();
        assert_eq!(h.modifiers, MOD_WIN);
        assert_eq!(h.vk, b'K' as u16);
    }

    #[test]
    fn rejects_two_trigger_keys() {
        assert!(Hotkey::parse("A+B").is_err());
    }

    #[test]
    fn rejects_no_trigger() {
        assert!(Hotkey::parse("Ctrl+Alt").is_err());
    }

    #[test]
    fn mode_from_str() {
        assert_eq!("exclusive".parse::<Mode>().unwrap(), Mode::Exclusive);
        assert_eq!("SHARED".parse::<Mode>().unwrap(), Mode::Shared);
        assert!("bogus".parse::<Mode>().is_err());
    }
}
