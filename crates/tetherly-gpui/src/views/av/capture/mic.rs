//! The microphone preview's source: WASAPI shared-mode capture of Tetherly's own microphone
//! endpoint ("<phone> Microphone (Tether)", Windows' "(2- Tether)" variants, or the
//! ContinuityMicrophone driver's). Only that endpoint is opened, only to read; nothing plays.
//! The last 2048 samples of the first channel feed the waveform and the meter.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::Report;
use crate::views::av::model::Phase;

/// The analyser's window (`fftSize = 2048`).
pub const WINDOW: usize = 2048;

/// The newest samples, a ring the thread writes and the UI copies out.
pub struct Ring {
    buf: Vec<f32>,
    pos: usize,
    /// the last window drawn was all zeros (an idle stream), so another silent one changes nothing
    silent_sent: bool,
}

impl Default for Ring {
    fn default() -> Self {
        Ring { buf: vec![0.; WINDOW], pos: 0, silent_sent: false }
    }
}

impl Ring {
    fn push(&mut self, v: f32) {
        self.buf[self.pos] = v;
        self.pos = (self.pos + 1) % WINDOW;
    }

    fn silent(&self) -> bool {
        self.buf.iter().all(|v| *v == 0.)
    }

    /// The window, oldest first, into `out`.
    pub fn copy_to(&self, out: &mut Vec<f32>) {
        out.clear();
        out.extend_from_slice(&self.buf[self.pos..]);
        out.extend_from_slice(&self.buf[..self.pos]);
    }
}

#[derive(Default)]
pub struct SampleSlot {
    pub ring: Mutex<Ring>,
    pub pending: Arc<AtomicBool>,
}

impl SampleSlot {
    /// The UI's read.
    pub fn read(&self, out: &mut Vec<f32>) {
        self.pending.store(false, Ordering::Release);
        self.ring.lock().unwrap_or_else(|e| e.into_inner()).copy_to(out);
    }

    pub fn clear(&self) {
        *self.ring.lock().unwrap_or_else(|e| e.into_inner()) = Ring::default();
    }
}

/// A running microphone preview; dropping it stops the thread.
pub struct MicCapture {
    stop: Arc<AtomicBool>,
}

impl MicCapture {
    pub fn start(slot: Arc<SampleSlot>, report: Report) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(windows)]
        {
            let s = stop.clone();
            let _ = std::thread::Builder::new().name("av-mic-preview".into()).spawn(move || imp::run(&s, &slot, &report));
        }
        #[cfg(not(windows))]
        {
            let _ = slot;
            report.phase(Phase::Missing, "");
        }
        MicCapture { stop }
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        // the thread wakes at least every 100 ms and stops the stream itself
        self.stop.store(true, Ordering::Release);
    }
}

/// Matches Tetherly's endpoint names: "(Tether)" but not "(Tether fast)",
/// Windows' "(2- Tether)" included; else the ContinuityMicrophone driver's.
pub fn pick(names: &[String]) -> Option<usize> {
    names
        .iter()
        .position(|n| n.contains("Tether)") && !n.contains("Tether fast"))
        .or_else(|| names.iter().position(|n| n.contains("ContinuityMicrophone")))
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{CloseHandle, PROPERTYKEY, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE,
        IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eCapture,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::core::GUID;

    use super::super::{Com, RELOOK, Report, nap};
    use super::{Phase, SampleSlot, pick};
    use crate::i18n::tf;

    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14 };
    const SUBTYPE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
    /// at most one wake per 16 ms, so drawing stays at about 60 fps
    const FRAME: Duration = Duration::from_millis(16);

    pub fn run(stop: &AtomicBool, slot: &SampleSlot, report: &Report) {
        let Some(_com) = Com::init() else {
            report.phase(Phase::Error, "COM");
            return;
        };
        report.phase(Phase::Looking, "");
        let mut missing_sent = false;
        while !stop.load(Ordering::Acquire) {
            let Some((dev, name)) = find() else {
                if !missing_sent {
                    report.phase(Phase::Missing, "");
                    missing_sent = true;
                }
                if !nap(stop, RELOOK) {
                    break;
                }
                continue;
            };
            match capture(stop, &dev, &name, slot, report) {
                Ok(()) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    report.phase(Phase::Missing, "");
                    missing_sent = true;
                }
                Err(e) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    report.phase(Phase::Error, e.message());
                    return;
                }
            }
            if !nap(stop, RELOOK) {
                break;
            }
        }
        slot.clear();
    }

    fn find() -> Option<(IMMDevice, String)> {
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let col = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE).ok()?;
            let n = col.GetCount().ok()?;
            let mut devs = Vec::new();
            let mut names = Vec::new();
            for i in 0..n {
                let Ok(d) = col.Item(i) else { continue };
                let name = d.OpenPropertyStore(STGM_READ).ok().map(|ps| {
                    let Ok(mut v) = ps.GetValue(&FRIENDLY_NAME) else { return String::new() };
                    let raw = &v.Anonymous.Anonymous;
                    let s = if raw.vt == VT_LPWSTR && !raw.Anonymous.pwszVal.is_null() {
                        raw.Anonymous.pwszVal.to_string().unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let _ = PropVariantClear(&mut v);
                    s
                });
                devs.push(d);
                names.push(name.unwrap_or_default());
            }
            let i = pick(&names)?;
            Some((devs.swap_remove(i), names.swap_remove(i)))
        }
    }

    struct Stream {
        client: IAudioClient,
        event: windows::Win32::Foundation::HANDLE,
        format: *mut WAVEFORMATEX,
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            unsafe {
                let _ = self.client.Stop();
                let _ = CloseHandle(self.event);
                CoTaskMemFree(Some(self.format as *const _));
            }
        }
    }

    /// Reads until the endpoint goes away (Ok) or cannot open (Err).
    fn capture(stop: &AtomicBool, dev: &IMMDevice, name: &str, slot: &SampleSlot, report: &Report) -> windows::core::Result<()> {
        unsafe {
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            let format = client.GetMixFormat()?;
            let event = CreateEventW(None, false, false, windows::core::PCWSTR::null())?;
            let s = Stream { client, event, format };
            // 20 ms of buffer in shared mode, as the endpoint's own mix format: no conversion asked for
            s.client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, 200_000, 0, s.format, None)?;
            s.client.SetEventHandle(s.event)?;
            let cc: IAudioCaptureClient = s.client.GetService()?;
            s.client.Start()?;
            let w = std::ptr::read_unaligned(s.format);
            let tag = w.wFormatTag as u32;
            let float = tag == 3 || (tag == 0xFFFE && std::ptr::read_unaligned((s.format as *const u8).add(24) as *const GUID) == SUBTYPE_FLOAT);
            let bits = w.wBitsPerSample as u32;
            let ch = (w.nChannels as usize).max(1);
            let rate = w.nSamplesPerSec as f64;
            let khz = (rate / 100.).round() / 10.;
            let detail = tf("mic.previewDetail", &[("label", &name), ("rate", &crate::views::av::model::num(khz))]).to_string();
            report.phase(Phase::Waiting, detail.clone());
            let mut heard = false;
            let mut last = Instant::now() - FRAME;
            loop {
                if stop.load(Ordering::Acquire) {
                    return Ok(());
                }
                if WaitForSingleObject(s.event, 100) != WAIT_OBJECT_0 {
                    continue;
                }
                let mut got = false;
                loop {
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let (mut frames, mut flags) = (0u32, 0u32);
                    // the endpoint went away (AUDCLNT_E_DEVICE_INVALIDATED and the like)
                    if cc.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() {
                        return Ok(());
                    }
                    if frames == 0 {
                        break;
                    }
                    got = true;
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    let mut ring = slot.ring.lock().unwrap_or_else(|e| e.into_inner());
                    for i in 0..frames as usize {
                        let v = if silent || data.is_null() {
                            0.
                        } else if float {
                            *(data as *const f32).add(i * ch)
                        } else if bits == 16 {
                            *(data as *const i16).add(i * ch) as f32 / 32768.
                        } else if bits == 32 {
                            *(data as *const i32).add(i * ch) as f32 / 2_147_483_648.
                        } else {
                            0.
                        };
                        ring.push(v);
                    }
                    drop(ring);
                    let _ = cc.ReleaseBuffer(frames);
                }
                if !got || last.elapsed() < FRAME {
                    continue;
                }
                let mut ring = slot.ring.lock().unwrap_or_else(|e| e.into_inner());
                let silent = ring.silent();
                // an idle stream is exact zeros; any sample means the phone is sending
                if !silent && !heard {
                    heard = true;
                    drop(ring);
                    report.phase(Phase::Live, detail.clone());
                    ring = slot.ring.lock().unwrap_or_else(|e| e.into_inner());
                }
                // two silent windows in a row draw the same flat line
                if silent && ring.silent_sent {
                    continue;
                }
                ring.silent_sent = silent;
                drop(ring);
                last = Instant::now();
                report.data();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_tetherlys_endpoint_only() {
        let names: Vec<String> = ["Microphone Array (Intel)", "Microphone (Tether fast)", "iPhone Microphone (2- Tether)"].map(String::from).to_vec();
        assert_eq!(pick(&names), Some(2));
        assert_eq!(pick(&["Headset (AirPods)".to_string()]), None);
        assert_eq!(pick(&["iPhone Microphone (ContinuityMicrophone)".to_string()]), Some(0));
    }

    #[test]
    fn the_ring_reads_oldest_first() {
        let mut r = Ring::default();
        for i in 0..(WINDOW + 3) {
            r.push(i as f32);
        }
        let mut out = Vec::new();
        r.copy_to(&mut out);
        assert_eq!(out.len(), WINDOW);
        assert_eq!(out[0], 3.);
        assert_eq!(*out.last().unwrap(), (WINDOW + 2) as f32);
    }
}
