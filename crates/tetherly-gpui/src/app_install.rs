//! Whether Tetherly offers to install the iPhone app itself (Apple ID sign-in + sideload screen).
//!
//! Off by default: Apple changed sign-in and the sideload libraries have not caught up. Turn it on
//! for a build with `TETHERLY_APP_INSTALL=1` at compile time (CI reads the repo variable of the same
//! name). Setting the same variable when launching overrides the built-in choice, for testing.
//! When off, setup goes straight to pairing and Settings hides "Reinstall the iPhone app".

pub const ENV: &str = "TETHERLY_APP_INSTALL";

fn parse(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let runtime = std::env::var(ENV).ok().and_then(|v| parse(&v));
        let built = option_env!("TETHERLY_APP_INSTALL").and_then(parse);
        runtime.or(built).unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn parses_on_off_words() {
        for v in ["1", "true", "ON", " yes "] {
            assert_eq!(parse(v), Some(true), "{v}");
        }
        for v in ["0", "false", "Off", "no"] {
            assert_eq!(parse(v), Some(false), "{v}");
        }
        assert_eq!(parse(""), None);
        assert_eq!(parse("maybe"), None);
    }
}
