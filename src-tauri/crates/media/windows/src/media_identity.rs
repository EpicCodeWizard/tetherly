//! Media flyout identity: icon files, HKCU AUMID registration and a Start-menu
//! shortcut. The flyout only resolves a name and icon through a shortcut
//! carrying the AUMID; registry-only shows "Unknown app".

use std::path::{Path, PathBuf};
use windows::core::{Interface, HSTRING};

/// Not under a "Tetherly" folder: Start and search would show these phone apps' icons (Apple
/// Music) as Tetherly's.
const SHORTCUT_FOLDER: &str = "iPhone media";
/// Where earlier builds put the shortcuts; emptied and removed as they are rewritten.
const OLD_SHORTCUT_FOLDERS: [&str; 2] = ["ancs-bridge media", r"Tetherly\Phone media"];

pub fn apple_png(size: u32) -> Vec<u8> {
    let s = size as f64 / 256.0;
    // 256-unit canvas
    let inside = |x: f64, y: f64| -> bool {
        let circle = |cx: f64, cy: f64, r: f64| (x - cx).powi(2) + (y - cy).powi(2) <= r * r;
        let body = (circle(100.0, 150.0, 76.0) || circle(156.0, 150.0, 76.0))
            && !circle(128.0, 70.0, 20.0) // dip where the stem meets the body
            && !circle(226.0, 122.0, 34.0); // the bite
                                            // leaf: ellipse rotated 40 degrees
        let (lx, ly) = (x - 146.0, y - 40.0);
        let (c, sn) = (40f64.to_radians().cos(), 40f64.to_radians().sin());
        let (u, v) = (lx * c + ly * sn, -lx * sn + ly * c);
        let leaf = (u / 13.0).powi(2) + (v / 30.0).powi(2) <= 1.0;
        body || leaf
    };
    let mut img = image::RgbaImage::new(size, size);
    const SUB: u32 = 4; // 4x4 supersampling
    for py in 0..size {
        for px in 0..size {
            let mut hits = 0;
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let x = (px as f64 + (sx as f64 + 0.5) / SUB as f64) / s;
                    let y = (py as f64 + (sy as f64 + 0.5) / SUB as f64) / s;
                    if inside(x, y) {
                        hits += 1;
                    }
                }
            }
            let a = (hits * 255 / (SUB * SUB)) as u8;
            // Apple system grey reads on light and dark flyouts
            img.put_pixel(px, py, image::Rgba([142, 142, 147, a]));
        }
    }
    let mut out = Vec::new();
    let _ = image::DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png);
    out
}

/// Single-image `.ico` embedding a 256x256 PNG (supported since Vista).
pub fn ico_from_png(png: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(22 + png.len());
    v.extend_from_slice(&[0, 0, 1, 0, 1, 0]); // ICONDIR: type icon, 1 image
    v.extend_from_slice(&[0, 0, 0, 0]); // 256x256 (0 = 256), no palette
    v.extend_from_slice(&1u16.to_le_bytes()); // planes
    v.extend_from_slice(&32u16.to_le_bytes()); // bpp
    v.extend_from_slice(&(png.len() as u32).to_le_bytes());
    v.extend_from_slice(&22u32.to_le_bytes()); // data offset
    v.extend_from_slice(png);
    v
}

pub fn file_safe(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let s = s.trim().trim_end_matches('.').to_string();
    if s.is_empty() {
        "media".into()
    } else {
        s
    }
}

fn icon_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    Path::new(&base).join("ancs-bridge").join("media")
}

fn shortcut_dir() -> PathBuf {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    Path::new(&base)
        .join(r"Microsoft\Windows\Start Menu\Programs")
        .join(SHORTCUT_FOLDER)
}

pub fn shortcut_path(name: &str) -> PathBuf {
    shortcut_dir().join(format!("{}.lnk", file_safe(name)))
}

fn app_icon_png(src: &Path) -> Option<Vec<u8>> {
    let img = image::ImageReader::open(src)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    let img = img.resize_exact(256, 256, image::imageops::FilterType::Lanczos3);
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

/// Best effort: failures are logged, never fatal.
pub fn prepare(name: &str, aumid: &str, app_icon: Option<&Path>) {
    let dir = icon_dir();
    let (stem, bytes) = match app_icon.and_then(app_icon_png) {
        Some(b) => (file_safe(name), b),
        None => ("apple".to_string(), apple_png(256)),
    };
    let png = dir.join(format!("{stem}.png"));
    let ico = dir.join(format!("{stem}.ico"));
    let res = std::fs::create_dir_all(&dir)
        .and_then(|_| std::fs::write(&png, &bytes))
        .and_then(|_| std::fs::write(&ico, ico_from_png(&bytes)));
    if let Err(e) = res {
        tracing::debug!("could not write media icon: {e}");
    }
    let png_s = png.to_string_lossy().into_owned();
    if let Err(e) = crate::registry::register_aumid_full(aumid, name, Some(&png_s)) {
        tracing::debug!("could not register media AUMID {aumid}: {e}");
    }
    let lnk = shortcut_path(name);
    if let Some(programs) = shortcut_dir().parent() {
        for folder in OLD_SHORTCUT_FOLDERS {
            let old = programs.join(folder);
            let _ = std::fs::remove_file(old.join(format!("{}.lnk", file_safe(name))));
            let _ = std::fs::remove_dir(&old); // only succeeds once it is empty
        }
        // the "Tetherly" folder the old media folder sat in, once nothing else is left in it
        let _ = std::fs::remove_dir(programs.join("Tetherly"));
    }
    if let Err(e) = std::fs::create_dir_all(shortcut_dir())
        .map_err(|e| windows::core::Error::new(windows::core::HRESULT(-1), e.to_string()))
        .and_then(|_| write_shortcut(&lnk, aumid, &ico))
    {
        tracing::warn!("could not create the media shortcut {}: {e}", lnk.display());
    }
}

fn write_shortcut(lnk: &Path, aumid: &str, ico: &Path) -> windows::core::Result<()> {
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoTaskMemAlloc, IPersistFile, CLSCTX_INPROC_SERVER,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{
        IShellLinkW, SHChangeNotify, ShellLink, SHCNE_CREATE, SHCNF_PATHW,
    };
    let exe = std::env::current_exe()
        .map_err(|e| windows::core::Error::new(windows::core::HRESULT(-1), e.to_string()))?;
    // SAFETY: standard IShellLink/IPropertyStore/IPersistFile use; the
    // PROPVARIANT owns a CoTaskMem string freed by PropVariantClear.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(exe.as_os_str()))?;
        link.SetIconLocation(&HSTRING::from(ico.as_os_str()), 0)?;
        link.SetDescription(&HSTRING::from("iPhone media via ancs-bridge"))?;
        let store: IPropertyStore = link.cast()?;
        let wide: Vec<u16> = aumid.encode_utf16().chain(Some(0)).collect();
        let p = CoTaskMemAlloc(wide.len() * 2) as *mut u16;
        if p.is_null() {
            return Err(windows::Win32::Foundation::E_OUTOFMEMORY.into());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
        let mut pv = PROPVARIANT::default();
        (*pv.Anonymous.Anonymous).vt = VT_LPWSTR;
        (*pv.Anonymous.Anonymous).Anonymous.pwszVal = windows::core::PWSTR(p);
        let r = store
            .SetValue(&PKEY_AppUserModel_ID, &pv)
            .and_then(|_| store.Commit());
        let _ = PropVariantClear(&mut pv);
        r?;
        let file: IPersistFile = link.cast()?;
        let path = HSTRING::from(lnk.as_os_str());
        file.Save(&path, true)?;
        // so the identity resolves without waiting for a re-index
        SHChangeNotify(
            SHCNE_CREATE,
            SHCNF_PATHW,
            Some(path.as_ptr() as *const core::ffi::c_void),
            None,
        );
    }
    Ok(())
}

#[cfg(test)]
pub fn remove(name: &str) {
    let _ = std::fs::remove_file(shortcut_path(name));
    let _ = std::fs::remove_dir(shortcut_dir());
    let _ = std::fs::remove_file(icon_dir().join(format!("{}.png", file_safe(name))));
    let _ = std::fs::remove_file(icon_dir().join(format!("{}.ico", file_safe(name))));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_is_a_transparent_apple() {
        let png = apple_png(256);
        let img = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(img.dimensions(), (256, 256));
        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert_eq!(img.get_pixel(255, 255)[3], 0);
        assert_eq!(img.get_pixel(128, 160)[3], 255);
        assert_eq!(img.get_pixel(222, 122)[3], 0);
        assert!(img.get_pixel(146, 40)[3] > 200);
    }

    #[test]
    fn ico_wraps_png() {
        let ico = ico_from_png(&[1, 2, 3]);
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!(u32::from_le_bytes(ico[14..18].try_into().unwrap()), 3);
        assert_eq!(u32::from_le_bytes(ico[18..22].try_into().unwrap()), 22);
        assert_eq!(&ico[22..], &[1, 2, 3]);
    }

    #[test]
    fn names_are_file_safe() {
        assert_eq!(file_safe("Spotify"), "Spotify");
        assert_eq!(file_safe("A/B: C?"), "A_B_ C_");
        assert_eq!(file_safe("  ..."), "media");
    }
}
