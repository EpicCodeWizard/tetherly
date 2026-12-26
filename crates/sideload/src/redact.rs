//! Keeps secrets out of `sideload.log` and out of progress events.
//!
//! Three layers, applied in this order to every line before it is written or emitted:
//! 1. exact secrets the caller knows (the password just typed, a 2FA code),
//! 2. `name: value` and `name=value` pairs whose name is a credential or an anisette header,
//! 3. any long opaque run of token characters (base64, hex), which is what tokens look like.

use regex::Regex;
use std::sync::OnceLock;

pub const MASK: &str = "[redacted]";

/// Header and field names whose value is a credential or machine identity.
const NAMES: &str = r"x-apple-i-md(?:-[a-z0-9]+)*|x-apple-gs-token|x-apple-i-identity-id|x-apple-identity-token|x-apple-i-srl-no|x-apple-i-client-time|x-mme-device-id|x-mme-client-info|adi_pb|gsidmstoken|xcode_gs_token|adsid|password|passwd|pwd|security-?code|auth_?token|app_?token|session_?token|access_?token|refresh_?token|token|pet|spim|cpim";

fn pairs() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        // name, optional quote, separator (: or =), optional quote, then the value up to a delimiter
        Regex::new(&format!(r#"(?i)\b({NAMES})(["']?\s*[:=]\s*["']?)([^\s"',;}}\]\)]+)"#)).expect("pair pattern")
    })
}

fn opaque() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"[A-Za-z0-9+/_=-]{40,}").expect("opaque pattern"))
}

/// Redacts `text`. `secrets` are replaced wherever they occur (anything shorter than 4 bytes is
/// ignored: it would mask ordinary words).
pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        if s.len() >= 4 {
            out = out.replace(s.as_str(), MASK);
        }
    }
    let out = pairs().replace_all(&out, |c: &regex::Captures| format!("{}{}{MASK}", &c[1], &c[2]));
    opaque().replace_all(&out, MASK).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_secrets_are_masked_everywhere() {
        let r = redact("login for a@b.c with hunter2xyz then hunter2xyz again", &["hunter2xyz".into()]);
        assert!(!r.contains("hunter2xyz"));
        assert!(r.contains("a@b.c"));
    }

    #[test]
    fn short_secrets_are_ignored() {
        assert_eq!(redact("go to the end", &["go".into(), "to".into()]), "go to the end");
    }

    #[test]
    fn anisette_headers_are_masked_in_every_notation() {
        for line in [
            "X-Apple-I-MD: AAAABQAAABAbc123",
            r#"{"X-Apple-I-MD-M": "Zm9vYmFy+/ab"}"#,
            "x-apple-i-md-rinfo=17106176",
            "X-Apple-GS-Token: ABCdef123",
            r#"headers {"X-Apple-I-Identity-Id": "000123-45-6789"}"#,
            "X-Mme-Device-Id: 3F2A9C",
        ] {
            let r = redact(line, &[]);
            assert!(r.contains(MASK), "{line} -> {r}");
            for leak in ["AAAABQAAABAbc123", "Zm9vYmFy", "17106176", "ABCdef123", "000123-45-6789", "3F2A9C"] {
                assert!(!r.contains(leak), "{leak} leaked from {line}: {r}");
            }
        }
    }

    #[test]
    fn password_and_token_fields_are_masked() {
        let r = redact(r#"body {"password":"p4ss","GsIdmsToken":"abcdef"} security-code=123456 token: xyz987"#, &[]);
        assert!(!r.contains("p4ss"));
        assert!(!r.contains("123456"));
        assert!(!r.contains("abcdef"));
        assert!(!r.contains("xyz987"));
    }

    #[test]
    fn long_opaque_runs_are_masked_but_paths_and_ids_survive() {
        let tok = "QWxhZGRpbjpvcGVuIHNlc2FtZSBhbmQgbW9yZSBkYXRhIGhlcmU9";
        assert!(!redact(&format!("got {tok} ok"), &[]).contains(tok));
        let keep = r"C:\Users\x\AppData\Local\Tetherly\sideload\keys\ABCDE12345\key.pem com.example.app.share 00008110-001234567890801E";
        assert_eq!(redact(keep, &[]), keep);
    }

    #[test]
    fn ordinary_progress_text_is_untouched() {
        let t = "upload 1048576 of 20971520 bytes; installing 45%";
        assert_eq!(redact(t, &[]), t);
    }
}
