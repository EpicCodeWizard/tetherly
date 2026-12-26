//! ds_probe (x64): list devices, `--capture <substr>`, or `--dll <camerafy_ds.dll> [--mf-section]`.

#![allow(non_snake_case)]

use super::windows;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::*};
use windows::Win32::Foundation::*;
use windows::Win32::Media::DirectShow::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::*;
use windows::core::*;

const CLSID_SAMPLE_GRABBER: GUID = GUID::from_u128(0xC1F400A0_3F08_11D3_9F0B_006008039E37);
const CLSID_NULL_RENDERER: GUID = GUID::from_u128(0xC1F400A4_3F08_11D3_9F0B_006008039E37);

#[interface("0579154A-2B53-4994-B0D0-E773148EFF85")]
unsafe trait ISampleGrabberCB: IUnknown {
    fn SampleCB(&self, time: f64, sample: *mut c_void) -> HRESULT;
    fn BufferCB(&self, time: f64, buf: *mut u8, len: i32) -> HRESULT;
}

#[interface("6B652FFF-11FE-4fce-92AD-0266B5D7C78F")]
unsafe trait ISampleGrabber: IUnknown {
    fn SetOneShot(&self, one: BOOL) -> HRESULT;
    fn SetMediaType(&self, mt: *const AM_MEDIA_TYPE) -> HRESULT;
    fn GetConnectedMediaType(&self, mt: *mut AM_MEDIA_TYPE) -> HRESULT;
    fn SetBufferSamples(&self, b: BOOL) -> HRESULT;
    fn GetCurrentBuffer(&self, size: *mut i32, buf: *mut i32) -> HRESULT;
    fn GetCurrentSample(&self, s: *mut *mut c_void) -> HRESULT;
    fn SetCallback(&self, cb: *mut c_void, which: i32) -> HRESULT;
}

#[derive(Default)]
struct Counts {
    nv12: bool,
    w: usize,
    h: usize,
    luma_sum: f64,
    mapped: u64,
}

#[implement(ISampleGrabberCB)]
struct Counter {
    frames: AtomicU64,
    first: AtomicU64,
    last: AtomicU64,
    c: Mutex<Counts>,
}

impl ISampleGrabberCB_Impl for Counter_Impl {
    unsafe fn SampleCB(&self, _: f64, _: *mut c_void) -> HRESULT {
        S_OK
    }
    unsafe fn BufferCB(&self, _: f64, p: *mut u8, len: i32) -> HRESULT {
        let t = camera_ipc::qpc::now();
        if self.frames.load(Relaxed) == 0 {
            self.first.store(t, Relaxed);
        }
        self.last.store(t, Relaxed);
        self.frames.fetch_add(1, Relaxed);
        let mut c = self.c.lock().unwrap();
        if !p.is_null() {
            use windows::Win32::System::Memory::{
                MEM_MAPPED, MEMORY_BASIC_INFORMATION, VirtualQuery,
            };
            let mut mbi = MEMORY_BASIC_INFORMATION::default();
            if unsafe {
                VirtualQuery(
                    Some(p as *const c_void),
                    &mut mbi,
                    std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
                )
            } != 0
                && mbi.Type == MEM_MAPPED
            {
                c.mapped += 1;
            }
        }
        if !p.is_null() && c.w != 0 && c.h != 0 {
            // mean luma of a sparse grid: proves pixels arrived, not just samples
            let (mut sum, mut n) = (0u64, 0u64);
            let bpp = if c.nv12 { 1 } else { 2 };
            for y in (0..c.h).step_by(37) {
                for x in (0..c.w).step_by(41) {
                    let o = (y * c.w + x) * bpp;
                    if o < len as usize {
                        sum += unsafe { *p.add(o) } as u64;
                        n += 1;
                    }
                }
            }
            c.luma_sum += if n != 0 { sum as f64 / n as f64 } else { 0.0 };
        }
        S_OK
    }
}

struct Device {
    name: String,
    display: String,
    moniker: IMoniker,
}

fn enumerate() -> Vec<Device> {
    let mut out = Vec::new();
    unsafe {
        let Ok(de) = CoCreateInstance::<_, ICreateDevEnum>(
            &CLSID_SystemDeviceEnum,
            None,
            CLSCTX_INPROC_SERVER,
        ) else {
            return out;
        };
        let mut em = None;
        if de
            .CreateClassEnumerator(&CLSID_VideoInputDeviceCategory, &mut em, 0)
            .is_err()
        {
            return out;
        }
        let Some(em) = em else { return out };
        loop {
            let mut m = [None];
            if em.Next(&mut m, None) != S_OK {
                break;
            }
            let Some(m) = m[0].take() else { break };
            let mut name = String::new();
            if let Ok(bag) = m.BindToStorage::<_, _, IPropertyBag>(None, None) {
                let mut v = VARIANT::default();
                if bag.Read(w!("FriendlyName"), &mut v, None).is_ok() {
                    name = BSTR::try_from(&v)
                        .map(|b| b.to_string())
                        .unwrap_or_default();
                }
            }
            let display = m.GetDisplayName(None, None).ok().map(|p| {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const c_void));
                s
            });
            out.push(Device {
                name,
                display: display.unwrap_or_default(),
                moniker: m,
            });
        }
    }
    out
}

/// "@device:sw:{...}\{...}" -> "@device_sw_{...}\{...}", the form ffmpeg prints.
fn ffmpeg_alt(d: &str) -> String {
    let mut s: Vec<char> = d.chars().collect();
    if d.starts_with("@device:") {
        s[7] = '_';
        if let Some(i) = s.iter().skip(8).position(|&c| c == ':') {
            s[i + 8] = '_';
        }
    }
    s.into_iter().collect()
}

fn first_pin(f: &IBaseFilter, dir: PIN_DIRECTION) -> Option<IPin> {
    unsafe {
        let e = f.EnumPins().ok()?;
        loop {
            let mut p = [None];
            if e.Next(&mut p, None) != S_OK {
                return None;
            }
            let p = p[0].take()?;
            if p.QueryDirection().ok() == Some(dir) {
                return Some(p);
            }
        }
    }
}

fn filter_from_dll(path: &str) -> Result<IBaseFilter> {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    const CLSID_DS_FILTER: GUID = GUID::from_u128(0xE63A4255_4E3B_48D8_8B63_461FD7470F7A);
    type GetClassObject =
        unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    unsafe {
        let w = camera_ipc::names::wide(path);
        let m = LoadLibraryW(PCWSTR(w.as_ptr()))?;
        let f =
            GetProcAddress(m, s!("DllGetClassObject")).ok_or_else(|| Error::from(E_NOINTERFACE))?;
        let f: GetClassObject = std::mem::transmute(f);
        let mut cf: *mut c_void = std::ptr::null_mut();
        f(&CLSID_DS_FILTER, &IClassFactory::IID, &mut cf).ok()?;
        let cf = IClassFactory::from_raw(cf);
        cf.CreateInstance(None)
    }
}

/// Creates the media source's section (CAMERAFY_MF_LOCAL_TEST name) for the probe's lifetime.
fn create_mf_section() -> Option<(HANDLE, *mut u8)> {
    use windows::Win32::System::Memory::*;
    let name = camera_ipc::names::wide(&camera_ipc::names::mf_section());
    unsafe {
        let s = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            None,
            PAGE_READWRITE | SEC_COMMIT,
            (camera_ipc::REGION_BYTES >> 32) as u32,
            camera_ipc::REGION_BYTES as u32,
            PCWSTR(name.as_ptr()),
        )
        .ok()?;
        let v = MapViewOfFile(s, FILE_MAP_ALL_ACCESS, 0, 0, 0);
        if v.Value.is_null() {
            return None;
        }
        camera_ipc::init_region(v.Value as *mut u8);
        Some((s, v.Value as *mut u8))
    }
}

pub fn run(args: &[String]) -> i32 {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut want = String::new();
    let mut dll = String::new();
    let mut mf_section = false;
    let mut seconds = 3u32;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--capture" && i + 1 < args.len() {
            i += 1;
            want = args[i].clone();
        } else if args[i] == "--dll" && i + 1 < args.len() {
            i += 1;
            dll = args[i].clone();
        } else if args[i] == "--mf-section" {
            mf_section = true;
        } else if args[i] == "--seconds" && i + 1 < args.len() {
            i += 1;
            seconds = args[i].parse().unwrap_or(3);
        }
        i += 1;
    }
    let _section = if mf_section {
        let s = create_mf_section();
        println!(
            "media source section {}: {}",
            camera_ipc::names::mf_section(),
            if s.is_some() { "created" } else { "FAILED" }
        );
        std::thread::sleep(std::time::Duration::from_millis(500));
        s
    } else {
        None
    };
    if !dll.is_empty() {
        return match filter_from_dll(&dll) {
            Ok(f) => graph(f, &dll, seconds),
            Err(e) => {
                println!(
                    "FAIL: cannot create the filter from {dll}: {}",
                    camera_windows::log::hr_text(e.code().0)
                );
                1
            }
        };
    }
    let devs = enumerate();
    println!(
        "ds_probe ({}-bit): {} video input device(s)",
        std::mem::size_of::<usize>() * 8,
        devs.len()
    );
    for d in &devs {
        println!("  \"{}\"\n      {}", d.name, ffmpeg_alt(&d.display));
    }
    if want.is_empty() {
        return 0;
    }
    // exact name first: "<x> Webcam" is a prefix of "<x> Webcam (Tether)"
    let chosen = devs
        .iter()
        .find(|d| d.name == want)
        .or_else(|| devs.iter().find(|d| d.name.contains(&want)));
    let Some(chosen) = chosen else {
        println!("FAIL: no device matching \"{want}\"");
        return 1;
    };
    match unsafe { chosen.moniker.BindToObject::<_, _, IBaseFilter>(None, None) } {
        Ok(src) => graph(src, &chosen.name, seconds),
        Err(e) => {
            println!("FAIL: {}", camera_windows::log::hr_text(e.code().0));
            1
        }
    }
}

fn graph(src: IBaseFilter, label: &str, seconds: u32) -> i32 {
    let r = (|| -> Result<(u64, f64, bool, usize, usize, f64, u64)> {
        unsafe {
            let g: IGraphBuilder =
                CoCreateInstance(&CLSID_FilterGraph, None, CLSCTX_INPROC_SERVER)?;
            let grab_f: IBaseFilter =
                CoCreateInstance(&CLSID_SAMPLE_GRABBER, None, CLSCTX_INPROC_SERVER)?;
            let null_f: IBaseFilter =
                CoCreateInstance(&CLSID_NULL_RENDERER, None, CLSCTX_INPROC_SERVER)?;
            g.AddFilter(&src, w!("source"))?;
            g.AddFilter(&grab_f, w!("grabber"))?;
            g.AddFilter(&null_f, w!("renderer"))?;
            let grab: ISampleGrabber = grab_f.cast()?;
            let mut mt = AM_MEDIA_TYPE {
                majortype: MEDIATYPE_Video,
                ..Default::default()
            };
            grab.SetMediaType(&mt).ok()?;
            let counter: ISampleGrabberCB = Counter {
                frames: AtomicU64::new(0),
                first: AtomicU64::new(0),
                last: AtomicU64::new(0),
                c: Mutex::new(Counts::default()),
            }
            .into();
            grab.SetCallback(counter.as_raw(), 1).ok()?;
            let out = first_pin(&src, PINDIR_OUTPUT).ok_or_else(|| Error::from(E_FAIL))?;
            let gin = first_pin(&grab_f, PINDIR_INPUT).ok_or_else(|| Error::from(E_FAIL))?;
            g.ConnectDirect(&out, &gin, None)
                .inspect_err(|e| println!("FAIL: ConnectDirect 0x{:08X}", e.code().0))?;
            let gout = first_pin(&grab_f, PINDIR_OUTPUT).ok_or_else(|| Error::from(E_FAIL))?;
            let nin = first_pin(&null_f, PINDIR_INPUT).ok_or_else(|| Error::from(E_FAIL))?;
            g.ConnectDirect(&gout, &nin, None)?;
            grab.GetConnectedMediaType(&mut mt).ok()?;
            let obj = counter.as_impl();
            {
                let mut c = obj.c.lock().unwrap();
                c.nv12 = mt.subtype == MEDIASUBTYPE_NV12;
                if mt.formattype == FORMAT_VideoInfo && !mt.pbFormat.is_null() {
                    let v = &*(mt.pbFormat as *const VIDEOINFOHEADER);
                    c.w = v.bmiHeader.biWidth as usize;
                    c.h = v.bmiHeader.biHeight.unsigned_abs() as usize;
                }
            }
            if !mt.pbFormat.is_null() {
                CoTaskMemFree(Some(mt.pbFormat as *const c_void));
            }
            let mf: IMediaFilter = g.cast()?;
            mf.SetSyncSource(None)?; // render on arrival
            let mc: IMediaControl = g.cast()?;
            mc.Run()?;
            std::thread::sleep(std::time::Duration::from_secs(seconds as u64));
            mc.Stop()?;
            let frames = obj.frames.load(Relaxed);
            let span = camera_ipc::qpc::ticks_to_us(
                (obj.last.load(Relaxed) - obj.first.load(Relaxed)) as i64,
            ) / 1e6;
            let c = obj.c.lock().unwrap();
            Ok((frames, span, c.nv12, c.w, c.h, c.luma_sum, c.mapped))
        }
    })();
    match r {
        Ok((frames, span, nv12, w, h, luma, mapped)) => {
            println!(
                "{}: {frames} frames in {seconds} s from \"{label}\" ({} {w}x{h}), {:.2} fps, mean luma {:.1}, {mapped} zero-copy",
                if frames > 10 { "PASS" } else { "FAIL" },
                if nv12 { "NV12" } else { "YUY2" },
                if frames > 1 && span > 0.0 {
                    (frames - 1) as f64 / span
                } else {
                    0.0
                },
                if frames != 0 {
                    luma / frames as f64
                } else {
                    0.0
                }
            );
            if frames > 10 { 0 } else { 1 }
        }
        Err(e) => {
            println!("FAIL: {}", camera_windows::log::hr_text(e.code().0));
            1
        }
    }
}
