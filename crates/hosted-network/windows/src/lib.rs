//! The hosted network: a Wi-Fi access point on this PC that a phone (or anything else) joins with
//! a name and a WPA2 passphrase. A probed ladder of backends, newest first: Wi-Fi Direct legacy AP
//! (`WiFiDirectAdvertisementPublisher`), then the netsh hosted network (deprecated since Windows 10
//! 1607, and only on drivers that still offer it). Each tier is selected by attempting the
//! capability, never by a version number.
//!
//! "Started" means the radio is up and the virtual adapter has a routable IPv4: an AP that never
//! serves DHCP is advertised, not verified, and the status says which.
//!
//! The netsh tier needs administrator rights. It runs as `tetherly.exe --tool hosted-network
//! netsh-start <token>` through [`api::Elevate`] (the session's elevated helper, else one prompt).
//! The name and passphrase reach that child in a file under `%LOCALAPPDATA%\Tetherly\handoff`
//! ([`handoff`]), never on a command line: a process's command line is readable by every other
//! process on the machine.

pub mod address;
pub mod api;
pub mod handoff;
pub mod netsh;
pub mod radio;
pub mod tool;
pub mod wifi_direct;
pub mod wlan;

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Where the feature's log lines go.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// The feature id, also the `--tool` name.
pub const FEATURE: &str = "hosted-network";

/// 802.11 requires a WPA2 passphrase of 8..=63 ASCII characters.
pub const MIN_PASSPHRASE: usize = 8;
pub const MAX_PASSPHRASE: usize = 63;
/// An SSID is at most 32 octets.
pub const MAX_SSID: usize = 32;

/// Why a name or passphrase was refused. The window says it in its own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalid {
    PassphraseLength(usize),
    PassphraseNotAscii,
    NameEmpty,
    NameTooLong,
    NameCharacters,
}

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Invalid::PassphraseLength(n) => {
                write!(f, "the hotspot password must be {MIN_PASSPHRASE}-{MAX_PASSPHRASE} characters (got {n})")
            }
            Invalid::PassphraseNotAscii => write!(f, "the hotspot password must be printable ASCII"),
            Invalid::NameEmpty => write!(f, "the network name is empty"),
            Invalid::NameTooLong => write!(f, "the network name is longer than {MAX_SSID} bytes"),
            Invalid::NameCharacters => write!(f, "the network name has a quote or a control character"),
        }
    }
}

/// The one passphrase rule, for every tier and for both ends of the elevated hand-over: a WPA2
/// passphrase is 8 to 63 printable ASCII characters.
pub fn validate_passphrase(password: &str) -> Result<(), Invalid> {
    let len = password.chars().count();
    if !(MIN_PASSPHRASE..=MAX_PASSPHRASE).contains(&len) {
        return Err(Invalid::PassphraseLength(len));
    }
    if !password.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        return Err(Invalid::PassphraseNotAscii);
    }
    Ok(())
}

/// 1 to 32 bytes of UTF-8 (the SSID limit), with no control characters and no `"`: netsh reads
/// its `ssid=` token itself, and a quote in it would end the value early.
pub fn validate_name(name: &str) -> Result<(), Invalid> {
    if name.trim().is_empty() {
        return Err(Invalid::NameEmpty);
    }
    if name.len() > MAX_SSID {
        return Err(Invalid::NameTooLong);
    }
    if name.chars().any(|c| c.is_control() || c == '"') {
        return Err(Invalid::NameCharacters);
    }
    Ok(())
}

/// The standard Wi-Fi join QR payload (`WIFI:T:WPA;S:<ssid>;P:<pass>;;`), with `\ ; , : "`
/// escaped as the format asks. The phone's camera offers to join it.
pub fn wifi_qr_payload(ssid: &str, password: &str) -> String {
    fn escape(v: &str) -> String {
        let mut out = String::with_capacity(v.len());
        for c in v.chars() {
            if matches!(c, '\\' | ';' | ',' | ':' | '"') {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }
    if password.is_empty() {
        return format!("WIFI:T:nopass;S:{};;", escape(ssid));
    }
    format!("WIFI:T:WPA;S:{};P:{};;", escape(ssid), escape(password))
}

/// Characters nobody confuses when typing them from the QR code's caption.
const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyzABCDEFGHJKMNPQRSTUVWXYZ23456789";

fn random_text(n: usize) -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..n).map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char).collect()
}

/// A fresh passphrase: 12 characters of [`ALPHABET`].
pub fn generate_password() -> String {
    random_text(12)
}

/// The saved name and passphrase. Made once, then kept, so a phone that joined before joins again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credentials {
    pub name: String,
    pub password: String,
}

impl Credentials {
    /// `Tetherly-` and four characters, so two PCs in one room do not advertise the same name.
    pub fn generate() -> Self {
        Credentials { name: format!("Tetherly-{}", random_text(4)), password: generate_password() }
    }

    pub fn valid(&self) -> bool {
        validate_name(&self.name).is_ok() && validate_passphrase(&self.password).is_ok()
    }
}

/// `%LOCALAPPDATA%\Tetherly`, or None when the variable is missing: then nothing is saved or
/// handed over, rather than falling back to a shared temporary directory.
pub fn data_dir() -> Option<PathBuf> {
    tetherly_windows::setup::sys::local_app_data().map(|d| d.join("Tetherly"))
}

/// `%LOCALAPPDATA%\Tetherly\hosted-network.json`. It holds the passphrase, which is per user
/// already: a per-user directory is protection enough.
pub fn credentials_path() -> Option<PathBuf> {
    data_dir().map(|d| d.join("hosted-network.json"))
}

/// The saved credentials when there are valid ones. Reads only.
pub fn saved_credentials() -> Option<Credentials> {
    credentials_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Credentials>(&t).ok())
        .filter(Credentials::valid)
}

/// The saved credentials, made and saved when there are none (or they no longer validate).
pub fn load_credentials() -> Credentials {
    match saved_credentials() {
        Some(c) => c,
        None => {
            let c = Credentials::generate();
            let _ = save_credentials(&c);
            c
        }
    }
}

/// Through a temporary file and a rename, so a crash leaves the old file or the new one whole.
pub fn save_credentials(c: &Credentials) -> std::io::Result<()> {
    let path = credentials_path().ok_or_else(|| std::io::Error::other("LOCALAPPDATA is not set"))?;
    write_atomic(&path, &serde_json::to_vec_pretty(c).map_err(std::io::Error::other)?)
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passphrase_bounds_follow_802_11() {
        assert!(validate_passphrase("1234567").is_err());
        assert!(validate_passphrase("12345678").is_ok());
        assert!(validate_passphrase(&"a".repeat(63)).is_ok());
        assert!(validate_passphrase(&"a".repeat(64)).is_err());
        assert!(validate_passphrase("pässwörd").is_err());
        assert_eq!(validate_passphrase("tab\there!!"), Err(Invalid::PassphraseNotAscii));
        assert_eq!(validate_passphrase("short"), Err(Invalid::PassphraseLength(5)));
    }

    #[test]
    fn names_are_ssids_netsh_can_take() {
        assert!(validate_name("Tetherly-ab12").is_ok());
        assert!(validate_name("Living Room").is_ok());
        assert!(validate_name("Café Wi-Fi").is_ok());
        assert!(validate_name(&"a".repeat(32)).is_ok());
        assert_eq!(validate_name(&"a".repeat(33)), Err(Invalid::NameTooLong));
        // 32 bytes is the limit, not 32 characters
        assert_eq!(validate_name(&"é".repeat(17)), Err(Invalid::NameTooLong));
        assert_eq!(validate_name(""), Err(Invalid::NameEmpty));
        assert_eq!(validate_name("   "), Err(Invalid::NameEmpty));
        assert_eq!(validate_name("say \"hi\""), Err(Invalid::NameCharacters));
        assert_eq!(validate_name("line\nbreak"), Err(Invalid::NameCharacters));
    }

    #[test]
    fn wifi_qr_escapes_the_reserved_characters() {
        assert_eq!(wifi_qr_payload("Tetherly", "12345678"), "WIFI:T:WPA;S:Tetherly;P:12345678;;");
        assert_eq!(wifi_qr_payload(r#"a;b,c:d"e\f"#, "p;w"), r#"WIFI:T:WPA;S:a\;b\,c\:d\"e\\f;P:p\;w;;"#);
        assert_eq!(wifi_qr_payload("Open", ""), "WIFI:T:nopass;S:Open;;");
        assert_eq!(wifi_qr_payload("Café Wi-Fi", "x y z 123"), "WIFI:T:WPA;S:Café Wi-Fi;P:x y z 123;;");
    }

    #[test]
    fn generated_credentials_validate() {
        for _ in 0..50 {
            let c = Credentials::generate();
            assert!(c.valid(), "{c:?}");
            assert_eq!(c.password.len(), 12);
            assert!(c.name.starts_with("Tetherly-"));
        }
        assert_ne!(generate_password(), generate_password());
    }

    #[test]
    fn credentials_write_whole() {
        let dir = std::env::temp_dir().join(format!("tetherly-hn-cred-{}", random_text(8)));
        let path = dir.join("hosted-network.json");
        let c = Credentials { name: "Kitchen \"5G\"".into(), password: "12345678".into() };
        write_atomic(&path, &serde_json::to_vec(&c).unwrap()).unwrap();
        let back: Credentials = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(back, c);
        assert!(!path.with_extension("json.tmp").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
