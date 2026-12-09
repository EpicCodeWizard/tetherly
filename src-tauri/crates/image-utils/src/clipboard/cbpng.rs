//! cbpng.dll through libloading; calls are serialised to bound memory and it is never unloaded.

use std::ffi::{c_char, c_int};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PngOutcome {
    Ok = 0,
    NotImage = 1,
    Skip = 2,
    Error = 3,
}

#[derive(Clone, Debug)]
pub struct PngResult {
    pub outcome: PngOutcome,
    pub loader: String,
    pub width: i32,
    pub height: i32,
    pub bits: i32,
    pub lossy: bool,
    pub decode_ms: i32,
    pub encode_ms: i32,
    pub decode_us: i64,
    pub encode_us: i64,
    pub error: Option<String>,
}

#[repr(C)]
struct Native {
    width: c_int,
    height: c_int,
    bands: c_int,
    bits: c_int,
    pages: c_int,
    encoder: c_int,
    lossy: c_int,
    decode_us: c_int,
    encode_us: c_int,
    loader: [u8; 64],
}

const _: () = assert!(std::mem::size_of::<Native>() == 9 * 4 + 64);

type InitFn = unsafe extern "C" fn(*const u16, c_int, c_int, *mut c_char, c_int) -> c_int;
type EncoderFn = unsafe extern "C" fn() -> c_int;
type ConvertFn = unsafe extern "C" fn(*const c_char, *const c_char, *mut Native, *mut c_char, c_int) -> c_int;

pub trait PngConverter: Send + Sync {
    fn encoder(&self) -> &str;
    fn convert(&self, input: &Path, output: &Path) -> PngResult;
}

pub struct CbPng {
    convert: ConvertFn,
    encoder: String,
    gate: Mutex<()>,
}

fn text(b: &[u8]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..n]).into_owned()
}

fn cstr(p: &Path) -> Vec<u8> {
    let mut v = p.to_string_lossy().as_bytes().to_vec();
    v.push(0);
    v
}

pub fn default_directory() -> PathBuf {
    if let Some(d) = std::env::var_os("CLIPBRIDGE_IMAGING_DIR") {
        return PathBuf::from(d);
    }
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    if let Some(d) = exe_dir.map(|d| d.join("imaging")).filter(|d| d.join("cbpng.dll").exists()) {
        return d;
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("native").join("imaging")
}

impl CbPng {
    pub fn try_load(dir: &Path, force_encoder: i32) -> Result<Self, String> {
        let path = dir.join("cbpng.dll");
        if !path.exists() {
            return Err("imaging\\cbpng.dll not found".into());
        }
        tetherly_windows::dll::check_app_dll(&path, tetherly_windows::dll::Publisher::Tetherly)?;
        unsafe {
            use libloading::os::windows::{Library, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32};
            // absolute path: its dependencies load from its own folder or System32 only
            let lib = Library::load_with_flags(&path, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(|e| e.to_string())?;
            let init: InitFn = *lib.get::<InitFn>(b"cbpng_init\0").map_err(|e| e.to_string())?;
            let encoder: EncoderFn = *lib.get::<EncoderFn>(b"cbpng_encoder\0").map_err(|e| e.to_string())?;
            let convert: ConvertFn = *lib.get::<ConvertFn>(b"cbpng_convert\0").map_err(|e| e.to_string())?;
            let wdir: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
            let mut err = [0u8; 512];
            if init(wdir.as_ptr(), force_encoder, 0, err.as_mut_ptr() as *mut c_char, err.len() as c_int) != 0 {
                return Err(format!("init failed: {}", text(&err)));
            }
            let enc = match encoder() {
                2 => "fpnge-avx2",
                1 => "fpnge-sse4",
                _ => "libvips",
            };
            // libvips and glib cannot be unloaded cleanly
            std::mem::forget(lib);
            Ok(Self { convert, encoder: enc.into(), gate: Mutex::new(()) })
        }
    }
}

impl PngConverter for CbPng {
    fn encoder(&self) -> &str {
        &self.encoder
    }

    fn convert(&self, input: &Path, output: &Path) -> PngResult {
        let mut err = [0u8; 512];
        let mut r = Native { width: 0, height: 0, bands: 0, bits: 0, pages: 0, encoder: 0, lossy: 0, decode_us: 0, encode_us: 0, loader: [0; 64] };
        let (i, o) = (cstr(input), cstr(output));
        let rc = {
            let _g = self.gate.lock().unwrap();
            unsafe {
                (self.convert)(i.as_ptr() as *const c_char, o.as_ptr() as *const c_char, &mut r, err.as_mut_ptr() as *mut c_char, err.len() as c_int)
            }
        };
        let outcome = match rc {
            0 => PngOutcome::Ok,
            1 => PngOutcome::NotImage,
            2 => PngOutcome::Skip,
            _ => PngOutcome::Error,
        };
        PngResult {
            outcome,
            loader: text(&r.loader),
            width: r.width,
            height: r.height,
            bits: r.bits,
            lossy: r.lossy != 0,
            decode_ms: r.decode_us / 1000,
            encode_ms: r.encode_us / 1000,
            decode_us: r.decode_us.max(0) as i64,
            encode_us: r.encode_us.max(0) as i64,
            error: (outcome != PngOutcome::Ok).then(|| text(&err)),
        }
    }
}
