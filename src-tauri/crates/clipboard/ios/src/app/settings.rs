//! settings.json, the DPAPI pairing token, app paths and the Run value, of the clipboard feature.

use std::path::{Path, PathBuf};

use base64::Engine;
use serde::{Deserialize, Deserializer, Serialize};

use crate::core::BridgeMode;

pub const DEFAULT_PORT: u16 = 47433;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Error,
    Info,
    Debug,
}

fn de_enum<'de, D: Deserializer<'de>, T>(d: D, names: &[(&str, T)]) -> Result<Option<T>, D::Error>
where
    T: Copy,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::String(s) => names.iter().find(|(n, _)| n.eq_ignore_ascii_case(&s)).map(|(_, t)| *t),
        serde_json::Value::Number(n) => n.as_u64().and_then(|i| names.get(i as usize)).map(|(_, t)| *t),
        _ => None,
    })
}

fn de_mode<'de, D: Deserializer<'de>>(d: D) -> Result<Option<BridgeMode>, D::Error> {
    de_enum(d, &[("Wired", BridgeMode::Wired), ("Wireless", BridgeMode::Wireless)])
}

fn de_level<'de, D: Deserializer<'de>>(d: D) -> Result<Option<LogLevel>, D::Error> {
    de_enum(d, &[("Error", LogLevel::Error), ("Info", LogLevel::Info), ("Debug", LogLevel::Debug)])
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct RawSettings {
    schema_version: Option<i32>,
    #[serde(deserialize_with = "de_mode")]
    mode: Option<BridgeMode>,
    port: Option<i64>,
    lan_interface: Option<String>,
    pc_name: Option<String>,
    require_pairing_on_wired: Option<bool>,
    restore_all_formats: Option<bool>,
    restore_history_flags: Option<bool>,
    launch_at_login: Option<bool>,
    #[serde(deserialize_with = "de_level")]
    log_level: Option<LogLevel>,
    protected_token: Option<String>,
    pairing_confirmed: Option<bool>,
    trace_sessions: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct OutSettings<'a> {
    schema_version: i32,
    mode: &'a str,
    port: i64,
    lan_interface: &'a Option<String>,
    pc_name: &'a Option<String>,
    require_pairing_on_wired: bool,
    restore_all_formats: bool,
    restore_history_flags: bool,
    launch_at_login: bool,
    log_level: &'a str,
    protected_token: &'a Option<String>,
    pairing_confirmed: bool,
    trace_sessions: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppSettings {
    pub schema_version: i32,
    pub mode: BridgeMode,
    pub port: i64,
    pub lan_interface: Option<String>,
    pub pc_name: Option<String>,
    pub require_pairing_on_wired: bool,
    pub restore_all_formats: bool,
    pub restore_history_flags: bool,
    pub launch_at_login: bool,
    pub log_level: LogLevel,
    pub protected_token: Option<String>,
    pub pairing_confirmed: bool,
    pub trace_sessions: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            schema_version: 1,
            mode: BridgeMode::Wired,
            port: DEFAULT_PORT as i64,
            lan_interface: None,
            pc_name: None,
            require_pairing_on_wired: false,
            restore_all_formats: true,
            restore_history_flags: true,
            launch_at_login: false,
            log_level: LogLevel::Info,
            protected_token: None,
            pairing_confirmed: false,
            trace_sessions: false,
        }
    }
}

pub fn machine_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into())
}

impl AppSettings {
    pub fn effective_pc_name(&self) -> String {
        match &self.pc_name {
            Some(n) if !n.trim().is_empty() => n.trim().to_string(),
            _ => machine_name(),
        }
    }

    pub fn port_u16(&self) -> u16 {
        self.port as u16
    }

    pub fn normalized(mut self) -> Self {
        if !(1024..=65535).contains(&self.port) {
            self.port = DEFAULT_PORT as i64;
        }
        if self.lan_interface.as_deref().is_some_and(|s| s.trim().is_empty()) {
            self.lan_interface = None;
        }
        self.pc_name = self.pc_name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        self
    }

    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))?;
        if v.is_null() {
            return Err(serde::de::Error::custom("null"));
        }
        let r: RawSettings = serde_json::from_value(v)?;
        let d = Self::default();
        Ok(Self {
            schema_version: r.schema_version.unwrap_or(d.schema_version),
            mode: r.mode.unwrap_or(d.mode),
            port: r.port.unwrap_or(d.port),
            lan_interface: r.lan_interface,
            pc_name: r.pc_name,
            require_pairing_on_wired: r.require_pairing_on_wired.unwrap_or(false),
            restore_all_formats: r.restore_all_formats.unwrap_or(true),
            restore_history_flags: r.restore_history_flags.unwrap_or(true),
            launch_at_login: r.launch_at_login.unwrap_or(false),
            log_level: r.log_level.unwrap_or(LogLevel::Info),
            protected_token: r.protected_token,
            pairing_confirmed: r.pairing_confirmed.unwrap_or(false),
            trace_sessions: r.trace_sessions.unwrap_or(false),
        }
        .normalized())
    }

    /// Indented JSON in the property order the .NET serializer writes.
    pub fn to_json(&self) -> String {
        let s = self.clone().normalized();
        let o = OutSettings {
            schema_version: s.schema_version,
            mode: if s.mode == BridgeMode::Wired { "Wired" } else { "Wireless" },
            port: s.port,
            lan_interface: &s.lan_interface,
            pc_name: &s.pc_name,
            require_pairing_on_wired: s.require_pairing_on_wired,
            restore_all_formats: s.restore_all_formats,
            restore_history_flags: s.restore_history_flags,
            launch_at_login: s.launch_at_login,
            log_level: match s.log_level {
                LogLevel::Error => "Error",
                LogLevel::Info => "Info",
                LogLevel::Debug => "Debug",
            },
            protected_token: &s.protected_token,
            pairing_confirmed: s.pairing_confirmed,
            trace_sessions: s.trace_sessions,
        };
        serde_json::to_string_pretty(&o).unwrap()
    }
}

pub struct SettingsStore {
    pub path: PathBuf,
}

impl SettingsStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// A missing file gives defaults; a corrupt one is renamed to *.corrupt and gives defaults (true).
    pub fn load(&self) -> (AppSettings, bool) {
        let Ok(text) = std::fs::read_to_string(&self.path) else { return (AppSettings::default(), false) };
        match AppSettings::from_json(&text) {
            Ok(s) => (s, false),
            Err(_) => {
                let mut c = self.path.clone().into_os_string();
                c.push(".corrupt");
                let _ = std::fs::rename(&self.path, PathBuf::from(c));
                (AppSettings::default(), true)
            }
        }
    }

    pub fn save(&self, s: &AppSettings) -> std::io::Result<()> {
        if let Some(d) = self.path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let mut tmp = self.path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(s.to_json().as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)
    }
}

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub roaming_dir: PathBuf,
    pub local_dir: PathBuf,
}

fn known_folder(id: &windows::core::GUID, env: &str) -> PathBuf {
    unsafe {
        if let Ok(p) = windows::Win32::UI::Shell::SHGetKnownFolderPath(id, windows::Win32::UI::Shell::KNOWN_FOLDER_FLAG(0), None) {
            let s = p.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
    }
    PathBuf::from(std::env::var_os(env).unwrap_or_default())
}

impl AppPaths {
    pub fn default_paths() -> Self {
        use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, FOLDERID_RoamingAppData};
        Self {
            roaming_dir: known_folder(&FOLDERID_RoamingAppData, "APPDATA").join("Tetherly").join("clipboard"),
            local_dir: known_folder(&FOLDERID_LocalAppData, "LOCALAPPDATA").join("Tetherly").join("clipboard"),
        }
    }
    pub fn settings_file(&self) -> PathBuf {
        self.roaming_dir.join("settings.json")
    }
    pub fn log_dir(&self) -> PathBuf {
        self.local_dir.join("logs")
    }
    pub fn spill_dir(&self) -> PathBuf {
        self.local_dir.join("spill")
    }
    pub fn files_dir(&self) -> PathBuf {
        self.local_dir.join("files")
    }
    pub fn traces_dir(&self) -> PathBuf {
        self.local_dir.join("traces")
    }
}

pub mod token {
    use super::*;
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Cryptography::*;

    pub const LENGTH: usize = 43;
    const ENTROPY: &[u8] = b"Tetherly.Clipboard.PairingToken.v2";
    const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

    pub fn generate() -> String {
        let raw: [u8; 32] = rand::random();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
    }

    pub fn is_valid(t: &str) -> bool {
        if t.len() != LENGTH || !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return false;
        }
        let last = ALPHABET.find(t.chars().last().unwrap()).unwrap();
        last & 0b11 == 0
    }

    fn blob(b: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: b.len() as u32, pbData: b.as_ptr() as *mut u8 }
    }

    /// DPAPI, current user, same entropy as the .NET ProtectedData call; base64 of the blob.
    pub fn protect(token: &str) -> Option<String> {
        unsafe {
            let input = blob(token.as_bytes());
            let ent = blob(ENTROPY);
            let mut out = CRYPT_INTEGER_BLOB::default();
            CryptProtectData(&input, windows::core::PCWSTR::null(), Some(&ent), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            let _ = LocalFree(Some(HLOCAL(out.pbData as *mut _)));
            Some(base64::engine::general_purpose::STANDARD.encode(v))
        }
    }

    pub fn unprotect(protected: Option<&str>) -> Option<String> {
        let p = protected.filter(|p| !p.is_empty())?;
        let raw = base64::engine::general_purpose::STANDARD.decode(p).ok()?;
        unsafe {
            let input = blob(&raw);
            let ent = blob(ENTROPY);
            let mut out = CRYPT_INTEGER_BLOB::default();
            CryptUnprotectData(&input, None, Some(&ent), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            let _ = LocalFree(Some(HLOCAL(out.pbData as *mut _)));
            let t = String::from_utf8(v).ok()?;
            is_valid(&t).then_some(t)
        }
    }
}

pub mod launch_at_login {
    use windows::Win32::System::Registry::*;
    use windows::core::HSTRING;

    pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    pub const VALUE_NAME: &str = "Tetherly clipboard";
    pub const HOST_EXE: &str = "tetherly.exe";

    /// `"<tetherly.exe>" --background --start clipboard`, or None when `exe` is not tetherly.exe.
    pub fn command_for(exe: &std::path::Path) -> Option<String> {
        let name = exe.file_name()?.to_string_lossy();
        name.eq_ignore_ascii_case(HOST_EXE).then(|| format!("\"{}\" --background --start clipboard", exe.display()))
    }

    pub fn is_enabled() -> bool {
        unsafe {
            let mut size = 0u32;
            RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(RUN_KEY), &HSTRING::from(VALUE_NAME), RRF_RT_REG_SZ, None, None, Some(&mut size)).is_ok()
        }
    }

    pub fn set(enabled: bool, exe_path: &std::path::Path) -> Result<(), String> {
        let command = match enabled {
            true => Some(command_for(exe_path).ok_or_else(|| format!("start at sign-in needs {HOST_EXE}, not {}", exe_path.display()))?),
            false => None,
        };
        unsafe {
            let mut key = HKEY::default();
            let r = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &HSTRING::from(RUN_KEY),
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE | KEY_QUERY_VALUE,
                None,
                &mut key,
                None,
            );
            if r.is_err() {
                return Err(format!("0x{:08X}", r.0));
            }
            let res = if let Some(v) = command {
                let w: Vec<u16> = v.encode_utf16().chain([0]).collect();
                let bytes = std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 2);
                RegSetValueExW(key, &HSTRING::from(VALUE_NAME), None, REG_SZ, Some(bytes))
            } else {
                let d = RegDeleteValueW(key, &HSTRING::from(VALUE_NAME));
                if d.0 == 2 { windows::Win32::Foundation::WIN32_ERROR(0) } else { d }
            };
            let _ = RegCloseKey(key);
            if res.is_err() { Err(format!("0x{:08X}", res.0)) } else { Ok(()) }
        }
    }
}

pub fn exists(p: &Path) -> bool {
    p.exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip_and_defaults() {
        let s = AppSettings::from_json(r#"{"Mode":"wireless","Port":80,"LogLevel":2,"Extra":1,"PcName":"  "}"#).unwrap();
        assert_eq!(s.mode, BridgeMode::Wireless);
        assert_eq!(s.port, DEFAULT_PORT as i64);
        assert_eq!(s.log_level, LogLevel::Debug);
        assert!(s.pc_name.is_none());
        assert!(s.restore_all_formats);
        let back = AppSettings::from_json(&s.to_json()).unwrap();
        assert_eq!(back, s);
        assert!(s.to_json().starts_with("{\n  \"SchemaVersion\": 1,\n  \"Mode\": \"Wireless\","));
        assert!(AppSettings::from_json("null").is_err());
    }

    #[test]
    fn launch_command_starts_the_one_app() {
        let t = Path::new(r"C:\Program Files\Tetherly\tetherly.exe");
        assert_eq!(launch_at_login::command_for(t).as_deref(), Some(r#""C:\Program Files\Tetherly\tetherly.exe" --background --start clipboard"#));
        assert!(launch_at_login::command_for(Path::new(r"C:\x\Tetherly.EXE")).is_some());
        assert!(launch_at_login::command_for(Path::new(r"C:\x\clipboard.exe")).is_none());
        assert!(launch_at_login::set(true, Path::new(r"C:\x\clipboard.exe")).is_err());
    }

    #[test]
    fn token_protect_round_trip() {
        let t = token::generate();
        assert!(token::is_valid(&t));
        let p = token::protect(&t).unwrap();
        assert_eq!(token::unprotect(Some(&p)).as_deref(), Some(t.as_str()));
        assert!(token::unprotect(Some("bm90IGEgYmxvYg==")).is_none());
    }
}
