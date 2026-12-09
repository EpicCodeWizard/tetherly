//! Which bundle id the signed app gets.
//!
//! A bundle id is unique across every Apple ID, so only one team can own the plain id. Default
//! (`auto`): the owner's team, which already has the plain id in its App ID list, keeps it; every
//! other Apple ID gets `<plain id>.<TEAMID>`. No Apple ID is hardcoded: the list of the signed-in
//! team decides. The nested ids keep the main id as their prefix (the share extension becomes
//! `<main>.<TEAMID>.share`).

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleIdMode {
    /// The plain id when the team already owns it, else with the team id.
    #[default]
    Auto,
    /// Never change the ids (the owner's builds). Fails with `bundle_id_unavailable` for any team that is not the owner's.
    Plain,
    /// Always add the team id.
    TeamSuffix,
}

/// The main id the app is signed with: `(suffix_added, id)`.
pub fn decide(mode: BundleIdMode, team_app_ids: &HashSet<String>, plain: &str, team: &str) -> (bool, String) {
    let suffix = match mode {
        BundleIdMode::Plain => false,
        BundleIdMode::TeamSuffix => true,
        BundleIdMode::Auto => !team_app_ids.contains(plain),
    };
    (suffix, if suffix { format!("{plain}.{team}") } else { plain.to_string() })
}

/// Rewrites URL schemes that start with the old main id (`CFBundleURLTypes`, `CFBundleURLSchemes`),
/// so a scheme that embeds the id still matches the signed app. Returns how many were changed.
pub fn rewrite_url_schemes(info_plist: &Path, old: &str, new: &str) -> Result<usize, String> {
    if old == new {
        return Ok(0);
    }
    let mut v = plist::Value::from_file(info_plist).map_err(|e| format!("{}: {e}", info_plist.display()))?;
    let mut n = 0;
    if let Some(types) = v.as_dictionary_mut().and_then(|d| d.get_mut("CFBundleURLTypes")).and_then(|t| t.as_array_mut()) {
        for t in types {
            if let Some(schemes) = t.as_dictionary_mut().and_then(|d| d.get_mut("CFBundleURLSchemes")).and_then(|s| s.as_array_mut()) {
                for s in schemes {
                    if let plist::Value::String(x) = s {
                        if x == old || x.starts_with(&format!("{old}.")) {
                            *x = format!("{new}{}", &x[old.len()..]);
                            n += 1;
                        }
                    }
                }
            }
        }
    }
    if n > 0 {
        v.to_file_xml(info_plist).map_err(|e| format!("{}: {e}", info_plist.display()))?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = "com.epiccodewizard.clipbridge.dev";

    fn ids(list: &[&str]) -> HashSet<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn auto_keeps_the_plain_id_only_for_the_team_that_owns_it() {
        assert_eq!(decide(BundleIdMode::Auto, &ids(&[PLAIN, "other"]), PLAIN, "OWNER12345"), (false, PLAIN.to_string()));
        assert_eq!(decide(BundleIdMode::Auto, &ids(&["other"]), PLAIN, "USER123456"), (true, format!("{PLAIN}.USER123456")));
        assert!(decide(BundleIdMode::Auto, &ids(&[]), PLAIN, "USER123456").0);
        // after the first install the user's team owns the suffixed id, not the plain one: still suffixed
        assert!(decide(BundleIdMode::Auto, &ids(&[&format!("{PLAIN}.USER123456")]), PLAIN, "USER123456").0);
    }

    #[test]
    fn plain_and_team_suffix_override_the_detection() {
        assert!(!decide(BundleIdMode::Plain, &ids(&[]), PLAIN, "T").0);
        assert!(decide(BundleIdMode::TeamSuffix, &ids(&[PLAIN]), PLAIN, "T").0);
    }

    #[test]
    fn mode_names_in_json() {
        assert_eq!(serde_json::to_string(&BundleIdMode::TeamSuffix).unwrap(), "\"team_suffix\"");
        assert_eq!(serde_json::from_str::<BundleIdMode>("\"auto\"").unwrap(), BundleIdMode::Auto);
        assert_eq!(BundleIdMode::default(), BundleIdMode::Auto);
    }

    #[test]
    fn url_schemes_that_embed_the_id_follow_it() {
        let d = std::env::temp_dir().join(format!("sideload-urlscheme-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("Info.plist");
        let mut scheme = plist::Dictionary::new();
        scheme.insert("CFBundleURLSchemes".into(), plist::Value::Array(vec![PLAIN.into(), format!("{PLAIN}.link").into(), "tetherly".into(), "other.dev".into()]));
        let mut root = plist::Dictionary::new();
        root.insert("CFBundleURLTypes".into(), plist::Value::Array(vec![plist::Value::Dictionary(scheme)]));
        plist::Value::Dictionary(root).to_file_xml(&p).unwrap();
        let new = format!("{PLAIN}.USER123456");
        assert_eq!(rewrite_url_schemes(&p, PLAIN, &new).unwrap(), 2);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains(&format!("<string>{new}</string>")) && text.contains(&format!("<string>{new}.link</string>")));
        assert!(text.contains("<string>tetherly</string>") && text.contains("<string>other.dev</string>"));
        assert_eq!(rewrite_url_schemes(&p, PLAIN, PLAIN).unwrap(), 0);
        std::fs::remove_dir_all(d).unwrap();
    }
}
