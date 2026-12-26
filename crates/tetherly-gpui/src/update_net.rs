//! The updater's network and signature half: the release manifest (latest.json in the layout of
//! every earlier release, so installed copies and new builds read the same file), the download,
//! the minisign check against the pinned key, and the installer's start. Plain std plus ureq and
//! minisign-verify, no GPUI. The release side (`cargo packager signer sign`) writes the `.sig`
//! files: base64 of a minisign signature, trusted comment `timestamp:<t>\tfile:<name>`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Where CI publishes the newest release's manifest.
pub const ENDPOINT: &str = "https://github.com/EpicCodeWizard/tetherly/releases/latest/download/latest.json";
/// The minisign public key releases are signed with (base64 of the key file, the form earlier
/// releases pinned).
pub const PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEM5RUU5NUM0NzBGNDNFNkUKUldSdVB2Und4Slh1eVZmaE53UWcyMldLdUxpVlY3dy9oaHg1KzlSTHhhNDlvbW1xMTVGMkVIdG8K";
/// No installer is anywhere near this; a bigger body is not one.
const MAX_BYTES: u64 = 1 << 30;
const TARGETS: [&str; 2] = ["windows-x86_64-nsis", "windows-x86_64"];

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub notes: Option<String>,
    pub url: String,
    pub signature: String,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .user_agent(concat!("tetherly/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// The newest release when it is newer than `current`.
pub fn check(current: &str) -> Result<Option<Release>, String> {
    let resp = agent().get(ENDPOINT).call().map_err(|e| e.to_string())?;
    if resp.status() == 204 {
        return Ok(None);
    }
    let body = resp.into_string().map_err(|e| e.to_string())?;
    let r = parse_manifest(&body)?;
    Ok(newer(&r.version, current).then_some(r))
}

/// Reads the manifest: the `platforms` map (`windows-x86_64-nsis`, then `windows-x86_64`) or the
/// flat `url` and `signature` form.
pub fn parse_manifest(body: &str) -> Result<Release, String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let s = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let version = s(&v, "version").ok_or("the manifest has no version")?;
    let notes = s(&v, "notes");
    let entry = match v.get("platforms") {
        Some(p) => TARGETS.iter().find_map(|t| p.get(*t)).ok_or("the manifest has no Windows build")?,
        None => &v,
    };
    let url = s(entry, "url").ok_or("the manifest has no url")?;
    let signature = s(entry, "signature").ok_or("the manifest has no signature")?;
    if !url.starts_with("https://") {
        return Err("the manifest's url is not https".into());
    }
    Ok(Release { version: version.trim_start_matches('v').to_string(), notes, url, signature })
}

/// Downloads the installer, calling `progress` once per percent (None while the size is unknown).
pub fn download(r: &Release, mut progress: impl FnMut(Option<u8>)) -> Result<Vec<u8>, String> {
    let resp = agent().get(&r.url).call().map_err(|e| e.to_string())?;
    let total = resp.header("Content-Length").and_then(|v| v.parse::<u64>().ok()).filter(|t| *t > 0);
    if total.is_some_and(|t| t > MAX_BYTES) {
        return Err("the download is too large".into());
    }
    let mut reader = resp.into_reader().take(MAX_BYTES + 1);
    let mut out = Vec::with_capacity(total.unwrap_or(0) as usize);
    let mut buf = vec![0u8; 256 * 1024];
    let mut last: Option<Option<u8>> = None;
    loop {
        let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        let pct = total.map(|t| (out.len() as u64 * 100 / t).min(100) as u8);
        // once per percent, not per chunk
        if last != Some(pct) {
            last = Some(pct);
            progress(pct);
        }
    }
    if out.len() as u64 > MAX_BYTES {
        return Err("the download is too large".into());
    }
    Ok(out)
}

/// The minisign signature over `data` with the pinned key, and the version it was signed for
/// against the one the (unsigned) manifest announced.
pub fn verify(data: &[u8], signature_b64: &str, announced: &str) -> Result<(), String> {
    verify_with(PUBKEY, data, signature_b64, announced)
}

/// [`verify`] against another key (base64 of a minisign public key file).
pub fn verify_with(pubkey_b64: &str, data: &[u8], signature_b64: &str, announced: &str) -> Result<(), String> {
    let pk = minisign_verify::PublicKey::decode(&b64_text(pubkey_b64)?).map_err(|e| e.to_string())?;
    let sig = minisign_verify::Signature::decode(&b64_text(signature_b64)?).map_err(|e| e.to_string())?;
    pk.verify(data, &sig, true).map_err(|e| e.to_string())?;
    // only trusted now: the global signature covers the trusted comment
    match signed_version(sig.trusted_comment()) {
        Some(v) if v.trim_start_matches('v') != announced.trim_start_matches('v') => {
            Err(format!("signed for {v}, announced as {announced}"))
        }
        _ => Ok(()),
    }
}

fn signed_version(trusted_comment: &str) -> Option<&str> {
    trusted_comment.split('\t').find_map(|f| f.strip_prefix("version:"))
}

/// Writes the verified installer to a fresh folder under %TEMP%.
pub fn save(data: &[u8], version: &str) -> Result<PathBuf, String> {
    if data.get(..2) != Some(b"MZ") {
        return Err("the download is not an installer".into());
    }
    let dir = std::env::temp_dir().join(format!("tetherly-update-{}-{}", version, std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("Tetherly_{version}_x64-setup.exe"));
    std::fs::write(&path, data).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Starts the NSIS installer the way earlier releases' updater did (passive, update mode, restart
/// after): `/P /UPDATE /R`, flags packaging/installer.nsi reads.
pub fn launch(installer: &Path) -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOW;
    use windows::core::{HSTRING, w};
    let file = HSTRING::from(installer.as_os_str());
    let r = unsafe { ShellExecuteW(None, w!("open"), &file, w!("/P /UPDATE /R"), None, SW_SHOW) };
    if r.0 as isize <= 32 {
        return Err(format!("ShellExecute failed ({})", r.0 as isize));
    }
    Ok(())
}

/// True when `a` is a newer version than `b` (semver order, `v` prefixes ignored; a pre-release
/// sorts before its release).
pub fn newer(a: &str, b: &str) -> bool {
    fn parse(v: &str) -> (Vec<u64>, Option<&str>) {
        let v = v.trim().trim_start_matches('v');
        let v = v.split('+').next().unwrap_or(v);
        let (core, pre) = match v.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (v, None),
        };
        let mut nums: Vec<u64> = core.split('.').map(|p| p.parse().unwrap_or(0)).collect();
        nums.resize(3, 0);
        (nums, pre)
    }
    let (an, ap) = parse(a);
    let (bn, bp) = parse(b);
    match an.cmp(&bn) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (ap, bp) {
            (None, Some(_)) => true,
            (Some(x), Some(y)) => x > y,
            _ => false,
        },
    }
}

/// Standard base64 (padding optional) to UTF-8 text: the key and the signatures are text files.
fn b64_text(s: &str) -> Result<String, String> {
    let bytes = b64(s).ok_or("bad base64")?;
    String::from_utf8(bytes).map_err(|_| "bad base64 text".to_string())
}

fn b64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b'\r' | b'\n' | b' ' => continue,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_as_semver() {
        assert!(newer("0.6.2", "0.6.1"));
        assert!(newer("v1.0.0", "0.9.9"));
        assert!(!newer("0.6.1", "0.6.1"));
        assert!(!newer("0.6.0", "0.6.1"));
        assert!(newer("0.7.0", "0.7.0-beta.1"));
        assert!(!newer("0.7.0-beta.1", "0.7.0"));
        assert!(newer("0.10.0", "0.9.0"));
    }

    #[test]
    fn the_pinned_key_decodes() {
        let text = b64_text(PUBKEY).unwrap();
        assert!(text.starts_with("untrusted comment: minisign public key"));
        minisign_verify::PublicKey::decode(&text).unwrap();
    }

    #[test]
    fn manifest_forms() {
        let m = r#"{"version":"v0.7.0","notes":"n","platforms":{"windows-x86_64":{"url":"https://x/a.exe","signature":"s"}}}"#;
        let r = parse_manifest(m).unwrap();
        assert_eq!((r.version.as_str(), r.url.as_str(), r.signature.as_str()), ("0.7.0", "https://x/a.exe", "s"));
        let flat = r#"{"version":"0.7.0","url":"https://x/b.exe","signature":"t"}"#;
        assert_eq!(parse_manifest(flat).unwrap().url, "https://x/b.exe");
        assert!(parse_manifest(r#"{"version":"1","url":"http://x","signature":"t"}"#).is_err());
        assert!(parse_manifest(r#"{"version":"1","platforms":{"linux-x86_64":{}}}"#).is_err());
    }

    /// A `.sig` from `cargo packager signer sign` (what the release workflow and
    /// scripts/make-release.ps1 run) verifies here. The fixtures in tests/data/updater were made
    /// with a throwaway key generated for this test, never the release key.
    #[test]
    fn a_packager_signature_verifies_and_a_changed_file_does_not() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/updater");
        let read = |n: &str| std::fs::read(dir.join(n)).unwrap();
        let text = |n: &str| String::from_utf8(read(n)).unwrap().trim().to_string();
        let (pk, data, sig) = (text("throwaway.key.pub"), read("payload.bin"), text("payload.bin.sig"));
        let decoded = b64_text(&sig).unwrap();
        assert!(decoded.contains("trusted comment: timestamp:") && decoded.contains("\tfile:payload.bin"), "{decoded}");
        verify_with(&pk, &data, &sig, "0.7.0").unwrap();
        let mut changed = data.clone();
        changed[0] ^= 1;
        assert!(verify_with(&pk, &changed, &sig, "0.7.0").is_err());
        // the release key does not accept the throwaway key's signature
        assert!(verify(&data, &sig, "0.7.0").is_err());
    }

    #[test]
    fn a_bad_signature_is_refused() {
        assert!(verify(b"MZ", "AAAA", "0.7.0").is_err());
    }

    #[test]
    fn base64_round() {
        assert_eq!(b64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(b64("aGVsbG8").unwrap(), b"hello");
        assert!(b64("a$").is_none());
    }
}
