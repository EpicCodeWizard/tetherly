//! Phone links (`tel:`, `callto:`) anywhere in Windows open the Phone window with the number on
//! the keypad. Nothing is dialed: the user presses call.
//!
//! Registration is per user (HKCU) and rewritten at every start, so a moved exe still works:
//! a ProgID `Tetherly.PhoneLink`, the app's URL capabilities under `Software\Tetherly\Capabilities`
//! listed in `RegisteredApplications` (so it shows in Settings > Default apps), and the scheme
//! keys themselves when no other handler owns them. Windows keeps the user's choice of default
//! (UserChoice) out of reach of apps on purpose; if another app is the default, the user picks
//! Tetherly once in Settings or in the "open with" prompt.
//!
//! Hand-off: a second launch with a link writes the number to
//! `%LOCALAPPDATA%\Tetherly\dial-request.txt` and signals the running instance (instance.rs).
//! The page gets `phone://prefill` (payload `{ "number": string }`) and can also take a pending
//! number with the `phone_take_prefill` command right after its window opens.

use crate::ui::App;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::Serialize;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows::core::{HSTRING, PCWSTR};

pub const SCHEMES: &[&str] = &["tel", "callto"];
const PROGID: &str = "Tetherly.PhoneLink";
const CAPABILITIES: &str = r"Software\Tetherly\Capabilities";

/// The dialable part of a phone link: digits, `+`, `*`, `#`, and `,`/`;` pauses become nothing.
/// None when the argument is not a phone link or has no digits.
pub fn parse(arg: &str) -> Option<String> {
    let (scheme, rest) = arg.trim().split_once(':')?;
    if !SCHEMES.iter().any(|s| s.eq_ignore_ascii_case(scheme)) {
        return None;
    }
    let rest = rest.trim_start_matches('/');
    let decoded = percent_decode(rest);
    // RFC 3966 parameters (`;ext=`, `;phone-context=`) and any query end the number
    let main = decoded.split(['?', ';']).next().unwrap_or("");
    let mut out = String::new();
    for c in main.chars() {
        match c {
            '0'..='9' | '*' | '#' => out.push(c),
            '+' if out.is_empty() => out.push(c),
            _ => {}
        }
    }
    out.chars().any(|c| c.is_ascii_digit()).then_some(out)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The first phone link among the process arguments.
pub fn from_args(args: &[String]) -> Option<String> {
    args.iter().find_map(|a| parse(a))
}

fn request_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Tetherly").join("dial-request.txt")
}

/// Second launch: leave the number for the running instance.
pub fn write_request(number: &str) -> bool {
    let p = request_path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = p.with_extension("tmp");
    std::fs::write(&tmp, number).is_ok() && std::fs::rename(&tmp, &p).is_ok()
}

fn take_request() -> Option<String> {
    let p = request_path();
    let text = std::fs::read_to_string(&p).ok()?;
    let _ = std::fs::remove_file(&p);
    let n = text.trim();
    (!n.is_empty()).then(|| n.to_string())
}

static PENDING: Mutex<Option<String>> = Mutex::new(None);

#[derive(Serialize, Clone)]
struct Prefill {
    number: String,
}

/// Opens the Phone window with this number on the keypad.
pub fn deliver(app: &App, number: String) {
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some(number.clone());
    let _ = app.emit("phone://prefill", Prefill { number });
    let app = app.clone();
    let _ = std::thread::Builder::new().name("tel-open".into()).spawn(move || {
        if let Err(e) = crate::uiwin::open(&app, crate::uiwin::PHONE) {
            eprintln!("phone link: {e}");
        }
    });
}

/// From the instance listener: a second launch left a number.
pub fn on_signal(app: &App) {
    if let Some(n) = take_request() {
        deliver(app, n);
    }
}

/// The number waiting for the keypad, once.
pub fn phone_take_prefill() -> Option<String> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).take()
}


struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn create(path: &str) -> Option<Key> {
    let mut k = HKEY::default();
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut k,
            None,
        )
    };
    r.is_ok().then_some(Key(k))
}

fn set(k: &Key, name: &str, value: &str) -> bool {
    let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = unsafe { std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2) };
    let name = HSTRING::from(name);
    let pname = if name.is_empty() { PCWSTR::null() } else { PCWSTR(name.as_ptr()) };
    unsafe { RegSetValueExW(k.0, pname, None, REG_SZ, Some(bytes)).is_ok() }
}

fn put(path: &str, name: &str, value: &str) -> bool {
    create(path).is_some_and(|k| set(&k, name, value))
}

/// The default command of a scheme in HKCU, if any.
fn scheme_command(scheme: &str) -> Option<String> {
    let mut k = HKEY::default();
    let path = HSTRING::from(format!(r"Software\Classes\{scheme}\shell\open\command"));
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, &path, None, KEY_READ, &mut k).is_err() {
            return None;
        }
        let k = Key(k);
        let mut buf = [0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(k.0, PCWSTR::null(), None, None, Some(buf.as_mut_ptr().cast()), Some(&mut len)).is_ok();
        ok.then(|| String::from_utf16_lossy(&buf[..(len as usize / 2)]).trim_end_matches('\0').to_string())
    }
}

/// Writes the per-user registration. Cheap; run once per start off the UI thread.
pub fn register() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.to_string_lossy();
    let command = format!("\"{exe}\" \"%1\"");
    let icon = format!("\"{exe}\",0");
    let classes = r"Software\Classes";
    let mut ok = true;
    ok &= put(&format!(r"{classes}\{PROGID}"), "", i18n::t("phone.backend.telLinkName"));
    ok &= put(&format!(r"{classes}\{PROGID}"), "URL Protocol", "");
    ok &= put(&format!(r"{classes}\{PROGID}\DefaultIcon"), "", &icon);
    ok &= put(&format!(r"{classes}\{PROGID}\shell\open\command"), "", &command);
    ok &= put(CAPABILITIES, "ApplicationName", "Tetherly");
    ok &= put(CAPABILITIES, "ApplicationDescription", i18n::t("phone.backend.telDescription"));
    for s in SCHEMES {
        ok &= put(&format!(r"{CAPABILITIES}\URLAssociations"), s, PROGID);
        // own the scheme key only when nobody else's command is there (ours is rewritten)
        let mine = scheme_command(s).is_none_or(|c| c.to_ascii_lowercase().contains("tetherly"));
        if mine {
            let base = format!(r"{classes}\{s}");
            ok &= put(&base, "", &format!("URL:{s}"));
            ok &= put(&base, "URL Protocol", "");
            ok &= put(&format!(r"{base}\DefaultIcon"), "", &icon);
            ok &= put(&format!(r"{base}\shell\open\command"), "", &command);
        }
    }
    ok &= put(r"Software\RegisteredApplications", "Tetherly", CAPABILITIES);
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    if ok { Ok(()) } else { Err("some phone link keys could not be written".into()) }
}

pub fn spawn_register() {
    // HKCU is shared: a side-by-side test copy (TETHERLY_INSTANCE) never takes over the links
    if tetherly_windows::instance::active() {
        return;
    }
    let _ = std::thread::Builder::new().name("tel-register".into()).spawn(|| {
        if let Err(e) = register() {
            eprintln!("phone links: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn parses_phone_links() {
        assert_eq!(parse("tel:+1-555-123-4567").as_deref(), Some("+15551234567"));
        assert_eq!(parse("TEL:(555)%20123%204567").as_deref(), Some("5551234567"));
        assert_eq!(parse("callto://+44 20 7946 0958").as_deref(), Some("+442079460958"));
        assert_eq!(parse("tel:5551234;ext=12").as_deref(), Some("5551234"));
        assert_eq!(parse("tel:*67#").as_deref(), Some("*67#"));
        assert_eq!(parse("tel:1+2").as_deref(), Some("12"));
        assert_eq!(parse("tel:").as_deref(), None);
        assert_eq!(parse("https://x.y").as_deref(), None);
        assert_eq!(parse("--background").as_deref(), None);
    }
}
