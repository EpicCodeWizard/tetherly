//! The Tetherly IPA: where it is, what is in it, and how to make one from the iOS build.
//!
//! The IPA is the unsigned (or ad hoc signed) `Payload/Tetherly.app` that `xtool` builds, with its
//! extension in `PlugIns`. Impactor re-signs every bundle with the user's own certificate, so the
//! bundled file needs no signature. Bundle ids are never changed here: they are read from the
//! IPA's own Info.plists, which come from tetherly-ios' `xtool.yml`.

use crate::config::{SideloadConfig, BUNDLED_IPA};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

/// What the IPA holds, read without extracting it.
#[derive(Clone, Debug, PartialEq)]
pub struct IpaInfo {
    /// `Tetherly.app`
    pub app_dir: String,
    pub bundle_id: String,
    pub display_name: String,
    pub version: Option<String>,
    /// Bundle ids of the app extensions (`PlugIns/*.appex`).
    pub extension_ids: Vec<String>,
}

impl IpaInfo {
    /// The app first, then its extensions.
    pub fn bundle_ids(&self) -> Vec<String> {
        std::iter::once(self.bundle_id.clone()).chain(self.extension_ids.iter().cloned()).collect()
    }

    /// App IDs one install uses. The free account's limit counts every bundle with its own id.
    pub fn app_id_count(&self) -> usize {
        1 + self.extension_ids.len()
    }
}

fn plist_of(bytes: &[u8]) -> Result<plist::Dictionary, String> {
    plist::Value::from_reader(std::io::Cursor::new(bytes))
        .map_err(|e| format!("Info.plist cannot be read: {e}"))?
        .into_dictionary()
        .ok_or_else(|| "Info.plist is not a dictionary".to_string())
}

fn string_of(d: &plist::Dictionary, key: &str) -> Option<String> {
    d.get(key).and_then(|v| v.as_string()).map(str::to_string)
}

/// Reads the bundle ids from an IPA.
pub fn read_info(path: &Path) -> Result<IpaInfo, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    read_info_from(file).map_err(|e| format!("{} is not a usable IPA: {e}", path.display()))
}

pub fn read_info_from<R: Read + Seek>(r: R) -> Result<IpaInfo, String> {
    let mut z = zip::ZipArchive::new(r).map_err(|e| format!("not a zip file: {e}"))?;
    let names: Vec<String> = z.file_names().map(str::to_string).collect();
    // Payload/<X>.app/Info.plist (3 segments) and Payload/<X>.app/PlugIns/<Y>.appex/Info.plist (5)
    let app_plist = names
        .iter()
        .find(|n| {
            let p: Vec<&str> = n.split('/').collect();
            p.len() == 3 && p[0] == "Payload" && p[1].ends_with(".app") && p[2] == "Info.plist"
        })
        .cloned()
        .ok_or("no Payload/<name>.app/Info.plist")?;
    let app_dir = app_plist.split('/').nth(1).unwrap_or_default().to_string();
    let mut read = |name: &str| -> Result<plist::Dictionary, String> {
        let mut buf = Vec::new();
        z.by_name(name).map_err(|e| format!("{name}: {e}"))?.read_to_end(&mut buf).map_err(|e| format!("{name}: {e}"))?;
        plist_of(&buf)
    };
    let main = read(&app_plist)?;
    let bundle_id = string_of(&main, "CFBundleIdentifier").ok_or("the app's Info.plist has no CFBundleIdentifier")?;
    let display_name = string_of(&main, "CFBundleDisplayName").or_else(|| string_of(&main, "CFBundleName")).unwrap_or_else(|| app_dir.trim_end_matches(".app").to_string());
    let version = string_of(&main, "CFBundleShortVersionString");
    let mut ext_plists: Vec<String> = names
        .iter()
        .filter(|n| {
            let p: Vec<&str> = n.split('/').collect();
            p.len() == 5 && p[0] == "Payload" && p[1] == app_dir && p[2] == "PlugIns" && p[3].ends_with(".appex") && p[4] == "Info.plist"
        })
        .cloned()
        .collect();
    ext_plists.sort();
    let mut extension_ids = Vec::new();
    for n in ext_plists {
        let d = read(&n)?;
        extension_ids.push(string_of(&d, "CFBundleIdentifier").ok_or_else(|| format!("{n} has no CFBundleIdentifier"))?);
    }
    Ok(IpaInfo { app_dir, bundle_id, display_name, version, extension_ids })
}

/// Finds the IPA to install. Order: the caller's path, `ipa_path` of sideload.json, the bundled
/// `<exe folder>\ios\Tetherly.ipa`, then (developer builds) `dev_dir\Tetherly.ipa`, the source
/// tree's `resources\ios`. An explicit path that does not exist is an error, not a fallthrough.
pub fn locate(explicit: Option<&Path>, config: &SideloadConfig, exe_dir: &Path, dev_dir: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return if p.is_file() { Ok(p.to_path_buf()) } else { Err(format!("{} does not exist", p.display())) };
    }
    if let Some(p) = &config.ipa_path {
        return if p.is_file() { Ok(p.clone()) } else { Err(format!("ipa_path in sideload.json points to {}, which does not exist", p.display())) };
    }
    let mut tried = vec![exe_dir.join("ios").join(BUNDLED_IPA)];
    if let Some(d) = dev_dir {
        tried.push(d.join(BUNDLED_IPA));
    }
    for c in &tried {
        if c.is_file() {
            return Ok(c.clone());
        }
    }
    Err(format!("Tetherly.ipa is not part of this build (looked in {})", tried.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")))
}

fn is_macho(head: &[u8]) -> bool {
    matches!(head, [0xCF, 0xFA, 0xED, 0xFE] | [0xCE, 0xFA, 0xED, 0xFE] | [0xFE, 0xED, 0xFA, 0xCF] | [0xFE, 0xED, 0xFA, 0xCE] | [0xCA, 0xFE, 0xBA, 0xBE] | [0xBE, 0xBA, 0xFE, 0xCA])
}

/// Packs a built `Tetherly.app` folder into `out` as `Payload/Tetherly.app/...`. Mach-O files
/// are stored executable (mode 755): Windows file systems carry no mode. Returns what the IPA holds.
pub fn pack_app(app_dir: &Path, out: &Path) -> Result<IpaInfo, String> {
    let name = app_dir.file_name().and_then(|n| n.to_str()).filter(|n| n.ends_with(".app")).ok_or("the folder must be named <name>.app")?.to_string();
    if !app_dir.join("Info.plist").is_file() {
        return Err(format!("{} has no Info.plist: build the iOS app first", app_dir.display()));
    }
    if let Some(p) = out.parent() {
        std::fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    let tmp = out.with_extension("ipa.part");
    {
        let f = std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        let mut z = zip::ZipWriter::new(f);
        let base = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let mut stack = vec![(app_dir.to_path_buf(), format!("Payload/{name}"))];
        z.add_directory("Payload/", base).map_err(|e| e.to_string())?;
        let mut files: Vec<(PathBuf, String)> = Vec::new();
        let mut dirs: Vec<String> = Vec::new();
        while let Some((dir, prefix)) = stack.pop() {
            dirs.push(format!("{prefix}/"));
            for e in std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
                let e = e.map_err(|e| e.to_string())?;
                let ty = e.file_type().map_err(|e| e.to_string())?;
                let child = format!("{prefix}/{}", e.file_name().to_string_lossy());
                if ty.is_dir() {
                    stack.push((e.path(), child));
                } else if ty.is_file() {
                    files.push((e.path(), child));
                }
            }
        }
        dirs.sort();
        files.sort_by(|a, b| a.1.cmp(&b.1));
        for d in dirs {
            z.add_directory(d, base).map_err(|e| e.to_string())?;
        }
        for (path, entry) in files {
            let data = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let mode = if data.len() >= 4 && is_macho(&data[..4]) { 0o755 } else { 0o644 };
            z.start_file(entry, base.unix_permissions(mode)).map_err(|e| e.to_string())?;
            z.write_all(&data).map_err(|e| e.to_string())?;
        }
        z.finish().map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, out).map_err(|e| format!("{}: {e}", out.display()))?;
    read_info(out)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A tiny IPA with the given bundle ids (app first, then extensions).
    pub fn make_ipa(path: &Path, app: &str, extensions: &[&str]) {
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let o = zip::write::SimpleFileOptions::default();
        let info = |id: &str| {
            let mut d = plist::Dictionary::new();
            d.insert("CFBundleIdentifier".into(), id.into());
            d.insert("CFBundleName".into(), "Tetherly".into());
            d.insert("CFBundleShortVersionString".into(), "1.2".into());
            let mut buf = Vec::new();
            plist::to_writer_xml(&mut buf, &plist::Value::Dictionary(d)).unwrap();
            buf
        };
        z.start_file("Payload/Tetherly.app/Info.plist", o).unwrap();
        z.write_all(&info(app)).unwrap();
        z.start_file("Payload/Tetherly.app/Tetherly", o).unwrap();
        z.write_all(&[0xCF, 0xFA, 0xED, 0xFE, 0, 0, 0, 0]).unwrap();
        for (i, id) in extensions.iter().enumerate() {
            z.start_file(format!("Payload/Tetherly.app/PlugIns/Ext{i}.appex/Info.plist"), o).unwrap();
            z.write_all(&info(id)).unwrap();
        }
        z.finish().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::testing::make_ipa;
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sideload-ipa-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn reads_the_app_and_extension_ids() {
        let d = temp("read");
        make_ipa(&d.join("t.ipa"), "com.epiccodewizard.clipbridge.dev", &["com.epiccodewizard.clipbridge.dev.share"]);
        let i = read_info(&d.join("t.ipa")).unwrap();
        assert_eq!(i.app_dir, "Tetherly.app");
        assert_eq!(i.bundle_ids(), vec!["com.epiccodewizard.clipbridge.dev", "com.epiccodewizard.clipbridge.dev.share"]);
        assert_eq!(i.app_id_count(), 2);
        assert_eq!(i.version.as_deref(), Some("1.2"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn rejects_a_zip_without_an_app() {
        let d = temp("noapp");
        let f = std::fs::File::create(d.join("x.ipa")).unwrap();
        let mut z = zip::ZipWriter::new(f);
        z.start_file("readme.txt", zip::write::SimpleFileOptions::default()).unwrap();
        z.finish().unwrap();
        assert!(read_info(&d.join("x.ipa")).unwrap_err().contains("no Payload"));
        std::fs::write(d.join("y.ipa"), b"not a zip").unwrap();
        assert!(read_info(&d.join("y.ipa")).unwrap_err().contains("not a zip"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn lookup_order_explicit_then_config_then_bundled_then_dev() {
        let d = temp("locate");
        let exe = d.join("exe");
        let dev = d.join("dev");
        std::fs::create_dir_all(exe.join("ios")).unwrap();
        std::fs::create_dir_all(&dev).unwrap();
        let cfg = SideloadConfig::default();
        // nothing anywhere
        let e = locate(None, &cfg, &exe, Some(&dev)).unwrap_err();
        assert!(e.contains("not part of this build") && e.contains("Tetherly.ipa"), "{e}");
        // dev folder only
        std::fs::write(dev.join(BUNDLED_IPA), b"x").unwrap();
        assert_eq!(locate(None, &cfg, &exe, Some(&dev)).unwrap(), dev.join(BUNDLED_IPA));
        assert!(locate(None, &cfg, &exe, None).is_err());
        // the bundled one wins over the dev one
        std::fs::write(exe.join("ios").join(BUNDLED_IPA), b"x").unwrap();
        assert_eq!(locate(None, &cfg, &exe, Some(&dev)).unwrap(), exe.join("ios").join(BUNDLED_IPA));
        // config beats bundled
        std::fs::write(d.join("mine.ipa"), b"x").unwrap();
        let cfg2 = SideloadConfig { ipa_path: Some(d.join("mine.ipa")), ..SideloadConfig::default() };
        assert_eq!(locate(None, &cfg2, &exe, Some(&dev)).unwrap(), d.join("mine.ipa"));
        // explicit beats config, and a missing explicit path is an error, not a fallthrough
        std::fs::write(d.join("other.ipa"), b"x").unwrap();
        assert_eq!(locate(Some(&d.join("other.ipa")), &cfg2, &exe, None).unwrap(), d.join("other.ipa"));
        assert!(locate(Some(&d.join("gone.ipa")), &cfg2, &exe, None).is_err());
        let bad = SideloadConfig { ipa_path: Some(d.join("gone.ipa")), ..SideloadConfig::default() };
        assert!(locate(None, &bad, &exe, None).unwrap_err().contains("ipa_path"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn packs_an_app_folder_into_a_readable_ipa_with_executable_machos() {
        let d = temp("pack");
        let app = d.join("Tetherly.app");
        std::fs::create_dir_all(app.join("PlugIns").join("Share.appex")).unwrap();
        let info = |id: &str| {
            let mut dict = plist::Dictionary::new();
            dict.insert("CFBundleIdentifier".into(), id.into());
            let mut b = Vec::new();
            plist::to_writer_xml(&mut b, &plist::Value::Dictionary(dict)).unwrap();
            b
        };
        std::fs::write(app.join("Info.plist"), info("com.x.app")).unwrap();
        std::fs::write(app.join("Tetherly"), [0xCF, 0xFA, 0xED, 0xFE, 1, 2, 3, 4]).unwrap();
        std::fs::write(app.join("PlugIns").join("Share.appex").join("Info.plist"), info("com.x.app.share")).unwrap();
        let out = d.join("out").join("Tetherly.ipa");
        let i = pack_app(&app, &out).unwrap();
        assert_eq!(i.bundle_ids(), vec!["com.x.app", "com.x.app.share"]);
        let mut z = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
        assert_eq!(z.by_name("Payload/Tetherly.app/Tetherly").unwrap().unix_mode().unwrap() & 0o777, 0o755);
        assert_eq!(z.by_name("Payload/Tetherly.app/Info.plist").unwrap().unix_mode().unwrap() & 0o777, 0o644);
        assert!(!out.with_extension("ipa.part").exists());
        assert!(pack_app(&d.join("nope"), &out).is_err());
        std::fs::remove_dir_all(d).unwrap();
    }

    /// The bundle ids in tetherly-ios' `xtool.yml` are the ones a build of the app carries; this fails
    /// when someone changes them there, because the sideload record keys and the docs mention them.
    #[test]
    fn ios_config_bundle_ids_are_the_expected_two() {
        let yml = ipa_stamp::ios_root(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")).join("xtool.yml");
        let Ok(text) = std::fs::read_to_string(&yml) else {
            eprintln!("skipped: no tetherly-ios checkout at {} (set TETHERLY_IOS_DIR)", yml.display());
            return;
        };
        let ids: Vec<&str> = text.lines().filter_map(|l| l.trim().trim_start_matches("- ").strip_prefix("bundleID:")).map(str::trim).collect();
        assert_eq!(ids, vec!["com.epiccodewizard.clipbridge.dev", "com.epiccodewizard.clipbridge.dev.share"]);
    }
}
