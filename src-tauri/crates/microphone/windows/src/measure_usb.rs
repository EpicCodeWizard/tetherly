//! The USB microphone's endpoints from the app side: --measure-usb (publish to app latency, from
//! clicks captured like Chrome does) and --setup-usb-endpoints (Windows' capture effects off).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, PROPERTYKEY, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMOPTIONS_RAW, AudioCategory_Other,
    AudioClientProperties, DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATEMASK_ALL,
    IAudioCaptureClient, IAudioClient, IAudioClient2, IAudioClient3, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, eCapture,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM, STGM_READ, STGM_READWRITE,
};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, SetWaitableTimer,
    TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_UI4;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{BOOL, GUID, Interface};

use crate::console::hr_of;
use crate::frame_types::HwRing;
use crate::hwout::{HwOutput, OutputEndpoint, PKEY_DEVICE_FRIENDLY_NAME, prop_string};
use crate::options::Options;
use crate::publisher::Publisher;
use crate::qpc::{qpc, qpc_freq, ticks_to_us};
use crate::usbip;

const DISABLE_SYSFX: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e),
    pid: 5,
};
/// The endpoint's device instance ("{1}.USB\VID_...").
const ENDPOINT_DEVICE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xb3f8fa53_0004_438e_9003_51a46e139bfc),
    pid: 2,
};

/// `f` returns true to keep the device.
fn each_capture(
    state: DEVICE_STATE,
    access: STGM,
    mut f: impl FnMut(&IPropertyStore) -> bool,
) -> Option<IMMDevice> {
    unsafe {
        let en: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let col = en.EnumAudioEndpoints(eCapture, state).ok()?;
        let n = col.GetCount().ok()?;
        for i in 0..n {
            let Ok(d) = col.Item(i) else { continue };
            if let Ok(ps) = d.OpenPropertyStore(access)
                && f(&ps)
            {
                return Some(d);
            }
        }
        None
    }
}

pub fn find_capture(name: &str) -> Option<IMMDevice> {
    each_capture(DEVICE_STATE_ACTIVE, STGM_READ, |ps| {
        same_endpoint_name(
            &unsafe { prop_string(ps, &PKEY_DEVICE_FRIENDLY_NAME) },
            name,
        )
    })
}

/// "<terminal> (2- <product>)", Windows' name while an older instance is known, is still ours.
pub fn same_endpoint_name(have: &str, want: &str) -> bool {
    if have == want {
        return true;
    }
    let (Some(h), Some(w)) = (have.find(" ("), want.find(" (")) else {
        return false;
    };
    if have[..h] != want[..w] {
        return false;
    }
    let rest = &have[h + 2..];
    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0
        && rest[digits..]
            .strip_prefix("- ")
            .is_some_and(|r| r == &want[w + 2..])
}

pub fn is_usb_mic_instance(id: &str) -> bool {
    id.contains("USB\\VID_1209&PID_0001")
}

fn pct(v: &[f64], p: f64) -> f64 {
    logging::percentile::rounded(&mut v.to_vec(), p)
}

/// (rate, default, fundamental, min, max) shared-mode periods in frames.
pub fn engine_periods(dev: &IMMDevice) -> Result<(u32, u32, u32, u32, u32), String> {
    unsafe {
        let ac: IAudioClient3 = dev.Activate(CLSCTX_ALL, None).map_err(|e| hr_of(&e))?;
        let fmt = ac.GetMixFormat().map_err(|e| hr_of(&e))?;
        let (mut d, mut f, mut mn, mut mx) = (0u32, 0u32, 0u32, 0u32);
        let r = ac.GetSharedModeEnginePeriod(fmt, &mut d, &mut f, &mut mn, &mut mx);
        let rate = std::ptr::read_unaligned(fmt).nSamplesPerSec;
        CoTaskMemFree(Some(fmt as *const _));
        r.map_err(|e| hr_of(&e))?;
        Ok((rate, d, f, mn, mx))
    }
}

/// 12 s of capture; click latencies in ms. `min_period`: the smallest IAudioClient3 period.
fn capture_clicks(
    dev: &IMMDevice,
    raw: bool,
    min_period: bool,
    published: &Mutex<Vec<u64>>,
    lat: &mut Vec<f64>,
    peak: &mut f32,
) -> bool {
    unsafe {
        let ev = CreateEventW(None, false, false, None).unwrap_or_default();
        let r: windows::core::Result<(
            IAudioClient,
            IAudioCaptureClient,
            *mut windows::Win32::Media::Audio::WAVEFORMATEX,
            i64,
        )> = (|| {
            let ac: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            if raw && let Ok(ac2) = ac.cast::<IAudioClient2>() {
                let props = AudioClientProperties {
                    cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                    bIsOffload: BOOL(0),
                    eCategory: AudioCategory_Other,
                    Options: AUDCLNT_STREAMOPTIONS_RAW,
                };
                ac2.SetClientProperties(&props)?;
            }
            let fmt = ac.GetMixFormat()?;
            let mut def = 0i64;
            if min_period {
                let ac3: IAudioClient3 = ac.cast()?;
                let (mut d, mut f, mut mn, mut mx) = (0u32, 0u32, 0u32, 0u32);
                ac3.GetSharedModeEnginePeriod(fmt, &mut d, &mut f, &mut mn, &mut mx)?;
                ac3.InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, mn, fmt, None)?;
                def = mn as i64 * 10_000_000
                    / std::ptr::read_unaligned(fmt).nSamplesPerSec.max(1) as i64;
            } else {
                ac.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    0,
                    0,
                    fmt,
                    None,
                )?;
                let mut mn = 0i64;
                let _ = ac.GetDevicePeriod(Some(&mut def), Some(&mut mn));
            }
            ac.SetEventHandle(ev)?;
            let cc: IAudioCaptureClient = ac.GetService()?;
            ac.Start()?;
            Ok((ac, cc, fmt, def))
        })();
        let (ac, cc, fmt, def) = match r {
            Ok(x) => x,
            Err(e) => {
                crate::log_error!("capturing from the endpoint failed: {}", hr_of(&e));
                let _ = CloseHandle(ev);
                return false;
            }
        };
        let w = std::ptr::read_unaligned(fmt);
        let flt = {
            let tag = w.wFormatTag as u32;
            tag == 3
                || (tag == 0xFFFE
                    && std::ptr::read_unaligned((fmt as *const u8).add(24) as *const GUID)
                        == windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)
        };
        let ch = w.nChannels as usize;
        crate::log_info!(
            "capturing {}: shared mode, {} Hz {} ch, engine period {:.2} ms",
            if min_period {
                "in raw mode at the smallest period"
            } else if raw {
                "in raw mode"
            } else {
                "with Windows' effects"
            },
            { w.nSamplesPerSec },
            { w.nChannels },
            def as f64 / 1e4
        );
        let mut used = 0usize;
        let mut quiet = true;
        *peak = 0.0;
        let end = qpc() + 12 * qpc_freq();
        while qpc() < end {
            if WaitForSingleObject(ev, 200) != WAIT_OBJECT_0 {
                continue;
            }
            loop {
                let mut data: *mut u8 = std::ptr::null_mut();
                let (mut frames, mut flags) = (0u32, 0u32);
                if cc
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .is_err()
                    || frames == 0
                {
                    break;
                }
                let got = qpc();
                for i in 0..frames as usize {
                    let mut v = 0f32;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                        v = if flt {
                            *(data as *const f32).add(i * ch)
                        } else {
                            *(data as *const i16).add(i * ch) as f32 / 32768.0
                        };
                    }
                    *peak = peak.max(v.abs());
                    let loud = !(-0.3..=0.3).contains(&v);
                    if loud && quiet {
                        let p = published.lock().unwrap();
                        while used + 1 < p.len() && p[used + 1] < got {
                            used += 1;
                        }
                        if used < p.len() && p[used] < got {
                            lat.push(ticks_to_us((got - p[used]) as i64) / 1000.0);
                        }
                        used += 1;
                    }
                    quiet = !loud;
                }
                let _ = cc.ReleaseBuffer(frames);
            }
        }
        let _ = ac.Stop();
        CoTaskMemFree(Some(fmt as *const _));
        let _ = CloseHandle(ev);
        true
    }
}

pub fn run_measure_usb(base: &Options) -> i32 {
    if !usbip::client_installed() || !usbip::attach_task_installed() {
        crate::log_error!("the USB microphone is not installed (run install)");
        return 1;
    }
    let publ = match Publisher::create() {
        Ok(p) => Arc::new(p),
        Err(e) => {
            crate::log_error!("{e}");
            return 1;
        }
    };
    publ.set_format(usbip::RATE, 1);
    publ.set_streaming(true);
    let product = if base.name_override.is_empty() {
        "ContinuityMicrophone test".to_string()
    } else {
        base.name_override.clone()
    };
    let class = usbip::UsbClass::from_option(base.usb_class);
    crate::log_info!(
        "USB microphone as {}",
        match class {
            usbip::UsbClass::Uac1 => "USB Audio Class 1 (full speed, 1 ms packets)",
            usbip::UsbClass::Uac2 => "USB Audio Class 2 (high speed, 125 us packets)",
        }
    );
    let ep = OutputEndpoint {
        usbip: true,
        serial: usbip::serial_for(&if class == usbip::UsbClass::Uac2 {
            format!("latency test uac2-{}", usbip::UAC2_DESCRIPTOR_VERSION)
        } else {
            "latency test".into()
        }),
        name: usbip::endpoint_name(&product, class),
        product,
        ..Default::default()
    };
    let hring = Arc::<HwRing>::from(HwRing::boxed());
    let mut hw = HwOutput::default();
    if let Err(e) = hw.start(base, &ep, publ.clone(), hring) {
        crate::log_error!("{e}");
        return 1;
    }

    // the "phone": 1 ms packets, a click every 300 ms
    let stop = Arc::new(AtomicBool::new(false));
    let published = Arc::new(Mutex::new(Vec::<u64>::new()));
    let writer = {
        let (stop, published, publ) = (stop.clone(), published.clone(), publ.clone());
        std::thread::spawn(move || {
            let timer = unsafe {
                CreateWaitableTimerExW(
                    None,
                    None,
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS.0,
                )
            }
            .ok();
            let mut pkt = vec![0f32; usbip::FRAMES_PER_PACKET as usize];
            let ms = qpc_freq() / 1000;
            let mut next = qpc();
            let mut seq = 0u32;
            while !stop.load(Ordering::SeqCst) {
                pkt.fill(0.0);
                let click = seq % 300 == 150;
                if click {
                    pkt[..8].fill(0.9);
                }
                let at = publ.write(&pkt, pkt.len() as u32, seq, qpc(), qpc() as i64);
                if click {
                    published.lock().unwrap().push(at);
                }
                next += ms;
                let wait = next as i64 - qpc() as i64;
                if wait > 0 {
                    let li = -(wait * 10_000_000 / qpc_freq() as i64);
                    if let Some(t) = timer
                        && unsafe { SetWaitableTimer(t, &li, 0, None, None, false) }.is_ok()
                    {
                        unsafe { WaitForSingleObject(t, 100) };
                    }
                }
                seq = seq.wrapping_add(1);
            }
            if let Some(t) = timer {
                unsafe {
                    let _ = CloseHandle(t);
                }
            }
        })
    };

    crate::log_info!("waiting for Windows to create \"{}\"", ep.name);
    let mut dev = None;
    for _ in 0..150 {
        dev = find_capture(&ep.name);
        if dev.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut rc = if dev.is_some() { 0 } else { 1 };
    if dev.is_none() {
        crate::log_error!("Windows did not create the endpoint within 15 s");
    }
    if let Some(d) = &dev {
        match engine_periods(d) {
            Ok((rate, def, fun, mn, mx)) => {
                let ms = |f: u32| f as f64 * 1000.0 / rate.max(1) as f64;
                crate::log_info!(
                    "IAudioClient3 shared periods at {rate} Hz: default {def} ({:.2} ms), fundamental {fun} ({:.2} ms), min {mn} ({:.2} ms), max {mx} ({:.2} ms)",
                    ms(def),
                    ms(fun),
                    ms(mn),
                    ms(mx)
                );
            }
            Err(e) => crate::log_info!("IAudioClient3 shared periods: not available ({e})"),
        }
        for (raw, min_period) in [(false, false), (true, false), (true, true)] {
            let mut lat = Vec::new();
            let mut peak = 0f32;
            if !capture_clicks(d, raw, min_period, &published, &mut lat, &mut peak) {
                if !min_period {
                    rc = 1;
                }
                continue;
            }
            if lat.len() < 10 {
                crate::log_info!(
                    "  {} of ~40 clicks came through (peak {peak:.3}): Windows' effects change the audio (install turns them off)",
                    lat.len()
                );
                if raw {
                    rc = 1;
                }
                continue;
            }
            crate::log_info!(
                "  publish -> app ({} clicks, peak {peak:.2}): p50 {:.1} ms, p95 {:.1} ms, min {:.1} ms, max {:.1} ms",
                lat.len(),
                pct(&lat, 0.5),
                pct(&lat, 0.95),
                pct(&lat, 0.0),
                pct(&lat, 1.0)
            );
        }
    }
    let st = hw.stats().clone();
    crate::log_info!(
        "USB side: {} transfers of {} frames, {} underruns",
        st.periods.load(Ordering::SeqCst),
        st.period_frames.load(Ordering::SeqCst),
        st.underruns.load(Ordering::SeqCst)
    );
    drop(dev);
    stop.store(true, Ordering::SeqCst);
    let _ = writer.join();
    hw.stop();
    rc
}

pub fn run_setup_usb_endpoints(_: &Options) -> i32 {
    // the endpoint appears a moment after the attach
    let (mut changed, mut found) = (0, 0);
    for attempt in 0..20 {
        if found != 0 {
            break;
        }
        if attempt != 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
        each_capture(
            DEVICE_STATE(DEVICE_STATEMASK_ALL),
            STGM_READWRITE,
            |ps| unsafe {
                if !is_usb_mic_instance(&prop_string(ps, &ENDPOINT_DEVICE)) {
                    return false;
                }
                found += 1;
                let mut off = false;
                if let Ok(mut v) = ps.GetValue(&DISABLE_SYSFX) {
                    let raw = &v.Anonymous.Anonymous;
                    off = raw.vt == VT_UI4 && raw.Anonymous.ulVal == 1;
                    let _ = PropVariantClear(&mut v);
                }
                if !off {
                    let mut v = PROPVARIANT::default();
                    (*v.Anonymous.Anonymous).vt = VT_UI4;
                    (*v.Anonymous.Anonymous).Anonymous.ulVal = 1; // ENDPOINT_SYSFX_DISABLED
                    if ps.SetValue(&DISABLE_SYSFX, &v).is_ok() && ps.Commit().is_ok() {
                        changed += 1;
                    }
                }
                false
            },
        );
    }
    crate::log_info!(
        "USB microphone endpoints: {found} found, Windows' effects turned off on {changed}"
    );
    if found != 0 { 0 } else { 1 }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Level {
    pub rate: u32,
    pub frames: u64,
    pub max_gap_ms: f64,
    pub discontinuities: u32,
    pub rms_dbfs: f64,
}

/// Shared raw mode, the way an app captures.
pub fn capture_level(dev: &IMMDevice, seconds: f64) -> Result<Level, String> {
    unsafe {
        let ev = CreateEventW(None, false, false, None).map_err(|e| hr_of(&e))?;
        let r: windows::core::Result<(
            IAudioClient,
            IAudioCaptureClient,
            *mut windows::Win32::Media::Audio::WAVEFORMATEX,
        )> = (|| {
            let ac: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            if let Ok(ac2) = ac.cast::<IAudioClient2>() {
                let props = AudioClientProperties {
                    cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
                    bIsOffload: BOOL(0),
                    eCategory: AudioCategory_Other,
                    Options: AUDCLNT_STREAMOPTIONS_RAW,
                };
                let _ = ac2.SetClientProperties(&props);
            }
            let fmt = ac.GetMixFormat()?;
            ac.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                0,
                0,
                fmt,
                None,
            )?;
            ac.SetEventHandle(ev)?;
            let cc: IAudioCaptureClient = ac.GetService()?;
            ac.Start()?;
            Ok((ac, cc, fmt))
        })();
        let (ac, cc, fmt) = match r {
            Ok(x) => x,
            Err(e) => {
                let _ = CloseHandle(ev);
                return Err(format!("capturing from the endpoint failed: {}", hr_of(&e)));
            }
        };
        let w = std::ptr::read_unaligned(fmt);
        let tag = w.wFormatTag as u32;
        let flt = tag == 3
            || (tag == 0xFFFE
                && std::ptr::read_unaligned((fmt as *const u8).add(24) as *const GUID)
                    == windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
        let ch = w.nChannels as usize;
        let mut lv = Level {
            rate: w.nSamplesPerSec,
            ..Default::default()
        };
        let (mut sum, mut n) = (0f64, 0u64);
        let mut last = 0u64;
        let end = qpc() + (seconds * qpc_freq() as f64) as u64;
        while qpc() < end {
            if WaitForSingleObject(ev, 200) != WAIT_OBJECT_0 {
                continue;
            }
            loop {
                let mut data: *mut u8 = std::ptr::null_mut();
                let (mut frames, mut flags) = (0u32, 0u32);
                if cc
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .is_err()
                    || frames == 0
                {
                    break;
                }
                let now = qpc();
                if last != 0 {
                    lv.max_gap_ms = lv.max_gap_ms.max(ticks_to_us((now - last) as i64) / 1000.0);
                }
                last = now;
                if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 && lv.frames != 0 {
                    lv.discontinuities += 1;
                }
                lv.frames += frames as u64;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                    for i in 0..frames as usize {
                        let v = if flt {
                            *(data as *const f32).add(i * ch) as f64
                        } else {
                            *(data as *const i16).add(i * ch) as f64 / 32768.0
                        };
                        sum += v * v;
                    }
                }
                n += frames as u64;
                let _ = cc.ReleaseBuffer(frames);
            }
        }
        let _ = ac.Stop();
        CoTaskMemFree(Some(fmt as *const _));
        let _ = CloseHandle(ev);
        let rms = if n != 0 { (sum / n as f64).sqrt() } else { 0.0 };
        lv.rms_dbfs = if rms > 0.0 {
            20.0 * rms.log10()
        } else {
            -120.0
        };
        Ok(lv)
    }
}

#[cfg(test)]
mod tests {
    use super::same_endpoint_name;

    #[test]
    fn numbered_duplicate_names_still_match() {
        let want = "Phone Microphone (Tether)";
        assert!(same_endpoint_name(want, want));
        assert!(same_endpoint_name("Phone Microphone (2- Tether)", want));
        assert!(same_endpoint_name("Phone Microphone (12- Tether)", want));
        assert!(!same_endpoint_name("Phone Microphone (Tether fast)", want));
        assert!(!same_endpoint_name("Other Microphone (2- Tether)", want));
        assert!(!same_endpoint_name("Phone Microphone (x- Tether)", want));
    }
}
