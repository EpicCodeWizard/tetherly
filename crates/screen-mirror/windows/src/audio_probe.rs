//! Loopback capture of the default output, for latency benches: what the engine actually mixed,
//! with QPC times. Test and bench use only; nothing in the app opens it.

use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;

fn hr(what: &str, e: windows::core::Error) -> String {
    format!("{what} failed (0x{:08X})", e.code().0 as u32)
}

pub struct Loopback {
    ac: IAudioClient,
    cc: IAudioCaptureClient,
    ch: usize,
    float: bool,
    rate: u32,
}

// COM MTA objects; the bench keeps one on one thread at a time
unsafe impl Send for Loopback {}

impl Loopback {
    /// Joins the MTA on this thread if it is in no apartment yet.
    pub fn open() -> Result<Loopback, String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| hr("enum", e))?;
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).map_err(|e| hr("default", e))?;
            let ac: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(|e| hr("activate", e))?;
            let mix = ac.GetMixFormat().map_err(|e| hr("mix", e))?;
            let m = *mix;
            let float = m.wBitsPerSample == 32; // float32 or s16 mixes only
            let r = ac.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 2_000_000, 0, mix, None);
            CoTaskMemFree(Some(mix as *const _));
            r.map_err(|e| hr("loopback init", e))?;
            let cc: IAudioCaptureClient = ac.GetService().map_err(|e| hr("capture", e))?;
            ac.Start().map_err(|e| hr("start", e))?;
            Ok(Loopback { ac, cc, ch: m.nChannels as usize, float, rate: m.nSamplesPerSec })
        }
    }

    /// QPC time (us) of the first of 24 frames in a row louder than `thr`, at or after
    /// `after_us` (a short marker, not a click from something else). Drains the capture.
    pub fn find(&self, thr: f32, after_us: u64) -> Option<u64> {
        let (mut hit, mut run, mut run_t) = (None, 0, 0u64);
        unsafe {
            while self.cc.GetNextPacketSize().unwrap_or(0) > 0 {
                let (mut data, mut n, mut flags, mut qpc100) = (std::ptr::null_mut(), 0u32, 0u32, 0u64);
                if self.cc.GetBuffer(&mut data, &mut n, &mut flags, None, Some(&mut qpc100)).is_err() {
                    break;
                }
                let t0 = qpc100 / 10;
                let bad = (AUDCLNT_BUFFERFLAGS_SILENT.0 | AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0) as u32;
                if flags & bad != 0 {
                    run = 0;
                } else if hit.is_none() {
                    for k in 0..n as usize {
                        let t = t0 + k as u64 * 1_000_000 / self.rate as u64;
                        let v = if self.float { *(data as *const f32).add(k * self.ch) } else { *(data as *const i16).add(k * self.ch) as f32 / 32768.0 };
                        if t >= after_us && v.abs() > thr {
                            if run == 0 {
                                run_t = t;
                            }
                            run += 1;
                            if run >= 24 {
                                hit = Some(run_t);
                                break;
                            }
                        } else {
                            run = 0;
                        }
                    }
                }
                let _ = self.cc.ReleaseBuffer(n);
            }
        }
        hit
    }

    /// Loudest captured sample since the last call (drains the capture).
    pub fn peak(&self) -> f32 {
        let mut peak = 0f32;
        unsafe {
            while self.cc.GetNextPacketSize().unwrap_or(0) > 0 {
                let (mut data, mut n, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                if self.cc.GetBuffer(&mut data, &mut n, &mut flags, None, None).is_err() {
                    break;
                }
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) == 0 {
                    for k in 0..n as usize * self.ch {
                        let v = if self.float { *(data as *const f32).add(k) } else { *(data as *const i16).add(k) as f32 / 32768.0 };
                        peak = peak.max(v.abs());
                    }
                }
                let _ = self.cc.ReleaseBuffer(n);
            }
        }
        peak
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        let _ = unsafe { self.ac.Stop() };
    }
}
