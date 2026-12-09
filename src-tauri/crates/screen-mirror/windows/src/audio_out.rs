//! Plays the phone's audio on the default output: [`LowLatencyOutput`] (IAudioClient3 at the
//! engine's smallest period behind the `audio_cushion` controller), or the `--audio-legacy`
//! renderer. `LowLatencyOutput` takes any interleaved stereo PCM, so AirPlay can use it too.

use crate::audio_cushion::{Cushion, CushionConfig, PcmRing, SRC_RATE};
use crate::options::Options;
use crate::spsc::SpscRing;
use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use tetherly_windows::thread::HotThread;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::core::Interface;

const RING_FRAMES: u32 = 1 << 15; // ~680 ms
const RATE: u32 = 48000;

struct Inner {
    ring: UnsafeCell<Box<[u32]>>, // one stereo s16 frame per slot
    head: AtomicU64,
    tail: AtomicU64,
    stop: AtomicBool,
    margin_frames: u32,
    pushed: AtomicU64,
    dropped: AtomicU64,
    underruns: AtomicU64,
    trimmed: AtomicU64,
    last_ring_us: AtomicU32,
    last_device_us: AtomicU32,
    peak_rms: AtomicU32,
    report_level: bool,
}

// Single producer (T0) and single consumer (render thread), ordered by head/tail.
unsafe impl Sync for Inner {}
unsafe impl Send for Inner {}

impl Inner {
    fn fill(&self) -> u32 {
        (self.head.load(Ordering::Acquire) - self.tail.load(Ordering::Acquire)) as u32
    }
}


enum Path {
    Legacy(Arc<Inner>),
    Cushion(LowLatencyOutput),
}

pub struct AudioOut {
    path: Path,
    thread: Option<std::thread::JoinHandle<()>>,
    desc: String,
}

pub use crate::telemetry::AudioCounters;

impl crate::telemetry::AudioStats for AudioOut {
    fn counters(&self) -> AudioCounters {
        AudioOut::counters(self)
    }
    fn drain_buffered(&self, f: &mut dyn FnMut(u32)) {
        AudioOut::drain_buffered(self, f)
    }
}

fn rms_of(pcm: &[u8]) -> u32 {
    let mut ss = 0u64;
    for s in pcm.chunks_exact(2) {
        let v = i16::from_le_bytes([s[0], s[1]]) as i64;
        ss += (v * v) as u64;
    }
    ((ss / (pcm.len() / 2).max(1) as u64) as f64).sqrt() as u32
}

fn dbfs(rms: u32) -> f64 {
    20.0 * (rms.max(1) as f64 / 32768.0).log10()
}

impl AudioOut {
    pub fn start(o: &Options) -> Result<AudioOut, String> {
        if o.audio_legacy {
            return Self::start_legacy(
                o.audio_buffer_ms,
                o.audio_level,
                crate::tuning::hot_audio(o),
            );
        }
        let out = LowLatencyOutput::start(LowLatencyConfig {
            src_rate: SRC_RATE,
            cushion_ms: o.audio_buffer_ms as f64,
            thread: crate::tuning::hot_audio(o),
            level: o.audio_level,
            device: None,
        })?;
        let r = out.thread_report();
        if r.contains("failed") || r.contains("refused") {
            crate::warn!("audio thread: {r}");
        } else {
            crate::verbose!("audio thread: {r}");
        }
        Ok(AudioOut {
            desc: out.describe().to_string(),
            path: Path::Cushion(out),
            thread: None,
        })
    }

    fn start_legacy(margin_ms: u32, report_level: bool, hot: HotThread) -> Result<AudioOut, String> {
        let inner = Arc::new(Inner {
            ring: UnsafeCell::new(vec![0u32; RING_FRAMES as usize].into_boxed_slice()),
            head: AtomicU64::new(0),
            tail: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            margin_frames: (margin_ms * RATE / 1000).max(1),
            pushed: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            trimmed: AtomicU64::new(0),
            last_ring_us: AtomicU32::new(0),
            last_device_us: AtomicU32::new(0),
            peak_rms: AtomicU32::new(0),
            report_level,
        });
        let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
        let i2 = inner.clone();
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || render_loop(&i2, tx, &hot))
            .map_err(|_| "audio thread did not start".to_string())?;
        let mut a = AudioOut {
            path: Path::Legacy(inner),
            thread: Some(thread),
            desc: String::new(),
        };
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(desc)) => {
                a.desc = desc;
                Ok(a)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err("audio thread did not start".into()),
        }
    }

    pub fn describe(&self) -> &str {
        &self.desc
    }

    pub fn push(&self, pcm: &[u8]) {
        let i = match &self.path {
            Path::Legacy(i) => &**i,
            Path::Cushion(l) => {
                l.push_s16le(pcm);
                return;
            }
        };
        if i.report_level && pcm.len() >= 4 {
            i.peak_rms.fetch_max(rms_of(pcm), Ordering::Relaxed);
        }
        let mut n = (pcm.len() / 4) as u32;
        let h = i.head.load(Ordering::Relaxed);
        let free = RING_FRAMES - (h - i.tail.load(Ordering::Acquire)) as u32;
        if n > free {
            i.dropped.fetch_add((n - free) as u64, Ordering::Relaxed);
            n = free;
        }
        let at = (h & (RING_FRAMES as u64 - 1)) as u32;
        let first = n.min(RING_FRAMES - at);
        unsafe {
            let ring = (*i.ring.get()).as_mut_ptr() as *mut u8;
            std::ptr::copy_nonoverlapping(
                pcm.as_ptr(),
                ring.add(at as usize * 4),
                first as usize * 4,
            );
            std::ptr::copy_nonoverlapping(
                pcm.as_ptr().add(first as usize * 4),
                ring,
                (n - first) as usize * 4,
            );
        }
        i.head.store(h + n as u64, Ordering::Release);
        i.pushed.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// One per-second fragment; phone-test parses its "audio R+D ms buffered, underruns N" start.
    pub fn status(&self) -> String {
        let i = match &self.path {
            Path::Legacy(i) => &**i,
            Path::Cushion(l) => {
                let st = l.stats();
                let mut s = format!(
                    " | audio {:.1}+{:.1} ms buffered, underruns {}, dropped {} ms, cushion {:.1} ms, drift {:+.0} ppm",
                    st.ring_ms,
                    st.device_ms,
                    st.underruns,
                    st.dropped_ms as u64,
                    st.cushion_ms,
                    st.drift_ppm
                );
                if let Some(db) = l.take_peak_dbfs() {
                    s += &format!(", level {db:.1} dBFS");
                }
                return s;
            }
        };
        let mut s = format!(
            " | audio {:.1}+{:.1} ms buffered, underruns {}, trimmed {} ms",
            i.last_ring_us.load(Ordering::Relaxed) as f64 / 1000.0,
            i.last_device_us.load(Ordering::Relaxed) as f64 / 1000.0,
            i.underruns.load(Ordering::Relaxed),
            i.trimmed.load(Ordering::Relaxed) * 1000 / RATE as u64
        );
        if i.report_level {
            let rms = i.peak_rms.swap(0, Ordering::Relaxed);
            s += &format!(", level {:.1} dBFS", dbfs(rms));
        }
        s
    }

    pub fn counters(&self) -> AudioCounters {
        match &self.path {
            Path::Legacy(i) => AudioCounters {
                underruns: i.underruns.load(Ordering::Relaxed),
                dropped_ms: (i.trimmed.load(Ordering::Relaxed) + i.dropped.load(Ordering::Relaxed))
                    as f64
                    * 1000.0
                    / RATE as f64,
            },
            Path::Cushion(l) => {
                let st = l.stats();
                AudioCounters {
                    underruns: st.underruns,
                    dropped_ms: st.dropped_ms,
                }
            }
        }
    }

    pub fn drain_buffered(&self, mut f: impl FnMut(u32)) {
        match &self.path {
            Path::Legacy(i) => {
                let v = i.last_ring_us.load(Ordering::Relaxed)
                    + i.last_device_us.load(Ordering::Relaxed);
                if v != 0 {
                    f(v);
                }
            }
            Path::Cushion(l) => l.drain_buffered(f),
        }
    }

    pub fn stop(&mut self) {
        match &mut self.path {
            Path::Legacy(i) => i.stop.store(true, Ordering::SeqCst),
            Path::Cushion(l) => l.stop(),
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        self.stop();
    }
}

fn render_loop(
    i: &Inner,
    ready: std::sync::mpsc::Sender<Result<String, String>>,
    hot: &tetherly_windows::thread::HotThread,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let g = tetherly_windows::thread::hot(hot);
        crate::tuning::log_hot("audio", &g);
        let ev = CreateEventW(None, false, false, None).unwrap_or_default();
        let r = render_inner(i, &ready, ev, g.has_mmcss());
        if let Err(e) = r {
            let _ = ready.send(Err(e));
        }
        let _ = CloseHandle(ev);
        drop(g);
        CoUninitialize();
    }
}

unsafe fn render_inner(
    i: &Inner,
    ready: &std::sync::mpsc::Sender<Result<String, String>>,
    ev: HANDLE,
    mmcss: bool,
) -> Result<(), String> {
    use windows::Win32::Media::KernelStreaming::{
        KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE,
    };
    use windows::Win32::Media::Multimedia::{
        KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
    };
    let fail = |what: &str, e: windows::core::Error| {
        format!("audio: {what} failed (0x{:08X})", e.code().0 as u32)
    };
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| fail("opening the default output device", e))?;
        let dev = en
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| fail("opening the default output device", e))?;
        let mut ac: IAudioClient3 = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| fail("opening the default output device", e))?;
        let mix = ac
            .GetMixFormat()
            .map_err(|e| fail("opening the default output device", e))?;
        struct MixGuard(*mut WAVEFORMATEX);
        impl Drop for MixGuard {
            fn drop(&mut self) {
                unsafe { CoTaskMemFree(Some(self.0 as *const _)) };
            }
        }
        let _mg = MixGuard(mix);
        let m = &*mix;
        let (mut is_float, mut is_pcm) = (
            m.wFormatTag as u32 == WAVE_FORMAT_IEEE_FLOAT,
            m.wFormatTag as u32 == WAVE_FORMAT_PCM,
        );
        if m.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE {
            let x = &*(mix as *const WAVEFORMATEXTENSIBLE);
            let sub = x.SubFormat;
            is_float = sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
            is_pcm = sub == KSDATAFORMAT_SUBTYPE_PCM;
        }
        let direct = m.nSamplesPerSec == RATE
            && m.nChannels >= 2
            && ((is_float && m.wBitsPerSample == 32) || (is_pcm && m.wBitsPerSample == 16));
        let (out_float, out_ch, period_frames, mut desc);
        let (mut def_p, mut fund_p, mut min_p, mut max_p) = (0u32, 0u32, 0u32, 0u32);
        if direct
            && ac
                .GetSharedModeEnginePeriod(mix, &mut def_p, &mut fund_p, &mut min_p, &mut max_p)
                .is_ok()
            && ac
                .InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, min_p, mix, None)
                .is_ok()
        {
            out_float = is_float;
            out_ch = m.nChannels as u32;
            period_frames = min_p;
            desc = format!(
                "audio: WASAPI shared, low-latency engine period {} frames ({:.2} ms; default {:.2} ms), {} ch {}",
                min_p,
                min_p as f64 * 1000.0 / RATE as f64,
                def_p as f64 * 1000.0 / RATE as f64,
                out_ch,
                if is_float { "float" } else { "s16" }
            );
        } else {
            // mix format not 48 kHz (or exotic): the classic client converts
            let wf = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: RATE,
                wBitsPerSample: 16,
                nBlockAlign: 4,
                nAvgBytesPerSec: RATE * 4,
                cbSize: 0,
            };
            ac = dev
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| fail("IAudioClient::Initialize", e))?;
            ac.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                0,
                0,
                &wf,
                None,
            )
            .map_err(|e| fail("IAudioClient::Initialize", e))?;
            out_float = false;
            out_ch = 2;
            let (mut def, mut mn) = (0i64, 0i64);
            let _ = ac.GetDevicePeriod(Some(&mut def), Some(&mut mn));
            period_frames = (def * RATE as i64 / 10_000_000) as u32;
            desc = format!(
                "audio: WASAPI shared with conversion (device mix {} Hz), period {:.2} ms",
                { m.nSamplesPerSec },
                def as f64 / 10000.0
            );
        }
        let start = || -> windows::core::Result<(u32, IAudioRenderClient)> {
            let buf = ac.GetBufferSize()?;
            ac.SetEventHandle(ev)?;
            let rc: IAudioRenderClient = ac.GetService()?;
            ac.Start()?;
            Ok((buf, rc))
        };
        let (buf_frames, rc) = start().map_err(|e| fail("starting the audio stream", e))?;
        desc += &format!(
            ", device buffer {} frames, jitter margin {:.1} ms{}",
            buf_frames,
            i.margin_frames as f64 * 1000.0 / RATE as f64,
            if mmcss { ", MMCSS Pro Audio" } else { "" }
        );
        let _ = ready.send(Ok(desc));

        let f = crate::qpc::freq();
        let mut playing = false;
        let mut start_at = 0u64; // QPC: when buffered audio starts playing (first data + margin)
        let mut min_queued = u32::MAX;
        let mut window_end = 0u64;
        let ring = (*i.ring.get()).as_ptr();
        while !i.stop.load(Ordering::Relaxed) {
            WaitForSingleObject(ev, 100);
            let Ok(mut padding) = ac.GetCurrentPadding() else {
                break;
            };
            let avail = buf_frames - padding;
            let mut have = i.fill();
            let now = crate::qpc::qpc();
            if !playing && have != 0 {
                if start_at == 0 {
                    start_at = now + i.margin_frames as u64 * f / RATE as u64;
                }
                if now >= start_at {
                    playing = true;
                    start_at = 0;
                    min_queued = u32::MAX;
                    window_end = now + f;
                }
            }
            let (mut n, mut silence) = (0u32, 0u32);
            if playing {
                n = avail.min(have);
                if have == 0 && padding < period_frames {
                    i.underruns.fetch_add(1, Ordering::Relaxed);
                    playing = false;
                }
            }
            if !playing && padding < period_frames {
                silence = avail.min(period_frames - padding);
            }
            if n + silence != 0 {
                let Ok(buf) = rc.GetBuffer(n + silence) else {
                    continue;
                };
                let mut t = i.tail.load(Ordering::Relaxed);
                for k in 0..n as usize {
                    let v = *ring.add((t & (RING_FRAMES as u64 - 1)) as usize);
                    let (l, r) = (v as u16 as i16, (v >> 16) as u16 as i16);
                    if out_float {
                        let o = (buf as *mut f32).add(k * out_ch as usize);
                        *o = l as f32 * (1.0 / 32768.0);
                        *o.add(1) = r as f32 * (1.0 / 32768.0);
                        for c in 2..out_ch as usize {
                            *o.add(c) = 0.0;
                        }
                    } else {
                        let o = (buf as *mut i16).add(k * out_ch as usize);
                        *o = l;
                        *o.add(1) = r;
                        for c in 2..out_ch as usize {
                            *o.add(c) = 0;
                        }
                    }
                    t += 1;
                }
                if silence != 0 {
                    let bpf = out_ch as usize * if out_float { 4 } else { 2 };
                    std::ptr::write_bytes(buf.add(n as usize * bpf), 0, silence as usize * bpf);
                }
                i.tail.store(t, Ordering::Release);
                let _ = rc.ReleaseBuffer(n + silence, 0);
                padding += n + silence;
                have -= n;
            }
            i.last_ring_us.store(
                (have as u64 * 1_000_000 / RATE as u64) as u32,
                Ordering::Relaxed,
            );
            i.last_device_us.store(
                (padding as u64 * 1_000_000 / RATE as u64) as u32,
                Ordering::Relaxed,
            );
            if playing {
                // keep the lowest total queue per second near margin + one period; trim the rest
                min_queued = min_queued.min(have + padding);
                if now >= window_end {
                    let target = i.margin_frames + period_frames;
                    if min_queued != u32::MAX && min_queued > target + RATE / 500 {
                        let cut = (min_queued - target).min(i.fill());
                        i.tail.fetch_add(cut as u64, Ordering::AcqRel);
                        i.trimmed.fetch_add(cut as u64, Ordering::Relaxed);
                    }
                    min_queued = u32::MAX;
                    window_end = now + f;
                }
            }
        }
        let _ = ac.Stop();
    }
    Ok(())
}

/// Device periods kept queued (1, the minimum); `VS_AUDIO_DEVICE_PERIODS` raises it to 4.
fn device_periods() -> u32 {
    std::env::var("VS_AUDIO_DEVICE_PERIODS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1u32)
        .clamp(1, 4)
}

/// Settings for [`LowLatencyOutput`].
#[derive(Clone, Debug)]
pub struct LowLatencyConfig {
    /// Rate of the interleaved stereo PCM pushed in (48000 from the phone over USB).
    pub src_rate: u32,
    /// Jitter cushion target (ms): the least audio left in the ring between device periods.
    /// Each underrun raises it by 0.5 ms, up to 20 ms.
    pub cushion_ms: f64,
    /// Render thread scheduling. Never REALTIME.
    pub thread: HotThread,
    /// Track the loudest pushed chunk for [`LowLatencyOutput::take_peak_dbfs`].
    pub level: bool,
    /// Endpoint id (`IMMDevice::GetId`) to play on; None or a missing device: the default output.
    pub device: Option<String>,
}

impl Default for LowLatencyConfig {
    fn default() -> Self {
        LowLatencyConfig {
            src_rate: SRC_RATE,
            cushion_ms: CushionConfig::default().target_ms,
            // MMCSS Pro Audio at HIGH, HIGHEST if MMCSS is unavailable, EcoQoS off
            thread: HotThread {
                critical: false,
                ..HotThread::pro_audio()
            },
            level: false,
            device: None,
        }
    }
}

/// What [`LowLatencyOutput::stats`] reports.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LowLatencyStats {
    pub device_rate: u32,
    pub device_period_frames: u32,
    pub device_period_ms: f64,
    /// IAudioClient3 at the engine's smallest period; false: the classic shared client.
    pub low_latency: bool,
    /// Audio waiting in the ring after the latest device period (ms).
    pub ring_ms: f64,
    /// Audio queued on the device after the latest period (ms).
    pub device_ms: f64,
    /// The engine's own stream latency as WASAPI reports it (ms).
    pub stream_latency_ms: f64,
    pub cushion_ms: f64,
    /// Resampler correction for the clock offset between source and device.
    pub drift_ppm: f64,
    pub underruns: u64,
    /// Audio dropped to stay current: late, beyond the ring, or excess at priming (ms).
    pub dropped_ms: f64,
    /// Times the output moved to a new default device (unplugged, changed in Windows).
    pub reopens: u64,
}

struct Shared {
    ring: PcmRing,
    src_rate: u32,
    device: Option<String>,
    stop: AtomicBool,
    level: bool,
    peak_rms: AtomicU32,
    underruns: AtomicU64,
    dropped: AtomicU64,
    reopens: AtomicU64,
    ring_us: AtomicU32,
    device_us: AtomicU32,
    target_us: AtomicU32,
    ppm: AtomicU32,
    dev_rate: AtomicU32,
    dev_period: AtomicU32,
    dev_latency_us: AtomicU32,
    dev_low_latency: AtomicBool,
    samples: Box<SpscRing<u32, 4096>>,
}

/// Lowest-latency playback of interleaved stereo PCM on the default output.
///
/// IAudioClient3 shared stream at the engine's smallest period (the classic shared client if
/// not available), event driven, one period queued, render thread on MMCSS Pro Audio. Between
/// the pushes and the device sits a cushion of `cushion_ms` held by a PI controlled resampler,
/// which also absorbs clock drift and converts to the device rate. Late audio is dropped, not
/// slewed; an underrun re-primes from the newest audio; a lost device is reopened.
///
/// `push_*` never block and may be called from one producer thread.
pub struct LowLatencyOutput {
    sh: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    desc: String,
    thread_report: String,
}

impl LowLatencyOutput {
    /// Opens the default output and starts the render thread; Err if no device would open.
    pub fn start(cfg: LowLatencyConfig) -> Result<LowLatencyOutput, String> {
        if !(8000..=192_000).contains(&cfg.src_rate) {
            return Err(format!("audio: unsupported source rate {} Hz", cfg.src_rate));
        }
        let sh = Arc::new(Shared {
            // ~680 ms at 48 kHz; holds any stall the cushion would drop anyway
            ring: PcmRing::new(1 << 15),
            src_rate: cfg.src_rate,
            device: cfg.device.clone(),
            stop: AtomicBool::new(false),
            level: cfg.level,
            peak_rms: AtomicU32::new(0),
            underruns: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            reopens: AtomicU64::new(0),
            ring_us: AtomicU32::new(0),
            device_us: AtomicU32::new(0),
            target_us: AtomicU32::new(0),
            ppm: AtomicU32::new(0),
            dev_rate: AtomicU32::new(0),
            dev_period: AtomicU32::new(0),
            dev_latency_us: AtomicU32::new(0),
            dev_low_latency: AtomicBool::new(false),
            samples: SpscRing::boxed(),
        });
        let ccfg = CushionConfig {
            target_ms: cfg.cushion_ms.clamp(0.5, 200.0),
            ..Default::default()
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<(String, String), String>>();
        let s2 = sh.clone();
        let hot = cfg.thread;
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || render_thread(&s2, ccfg, &hot, tx))
            .map_err(|_| "audio thread did not start".to_string())?;
        let mut out = LowLatencyOutput {
            sh,
            thread: Some(thread),
            desc: String::new(),
            thread_report: String::new(),
        };
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok((desc, report))) => {
                out.desc = desc;
                out.thread_report = report;
                Ok(out)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err("audio thread did not start".into()),
        }
    }

    /// One line on the device, period, buffer and scheduling.
    pub fn describe(&self) -> &str {
        &self.desc
    }

    /// What the render thread's scheduling setup did (MMCSS, priority, CPU set).
    pub fn thread_report(&self) -> &str {
        &self.thread_report
    }

    /// One packet of interleaved stereo s16 little-endian PCM.
    pub fn push_s16le(&self, pcm: &[u8]) {
        if self.sh.level && pcm.len() >= 4 {
            self.sh.peak_rms.fetch_max(rms_of(pcm), Ordering::Relaxed);
        }
        self.sh.ring.push(&pcm[..pcm.len() & !3]);
    }

    /// One packet of interleaved stereo s16 samples.
    pub fn push_i16(&self, pcm: &[i16]) {
        let n = pcm.len() & !1;
        // Windows is little-endian
        let bytes = unsafe { std::slice::from_raw_parts(pcm.as_ptr() as *const u8, n * 2) };
        self.push_s16le(bytes);
    }

    /// One packet of interleaved stereo float samples in -1..1 (clipped).
    pub fn push_f32(&self, pcm: &[f32]) {
        let q = |x: f32| (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16 as u16 as u32;
        let frames = pcm.chunks_exact(2).map(|f| q(f[0]) | (q(f[1]) << 16));
        if self.sh.level && pcm.len() >= 2 {
            let ss: f64 = pcm.iter().map(|&x| (x as f64 * 32768.0).powi(2)).sum();
            let rms = (ss / pcm.len() as f64).sqrt() as u32;
            self.sh.peak_rms.fetch_max(rms, Ordering::Relaxed);
        }
        self.sh
            .ring
            .push_frames_at(frames, crate::audio_cushion::now_us());
    }

    pub fn stats(&self) -> LowLatencyStats {
        let s = &*self.sh;
        let rate = s.dev_rate.load(Ordering::Relaxed);
        let period = s.dev_period.load(Ordering::Relaxed);
        let ms = |us: &AtomicU32| us.load(Ordering::Relaxed) as f64 / 1000.0;
        LowLatencyStats {
            device_rate: rate,
            device_period_frames: period,
            device_period_ms: if rate != 0 { period as f64 * 1000.0 / rate as f64 } else { 0.0 },
            low_latency: s.dev_low_latency.load(Ordering::Relaxed),
            ring_ms: ms(&s.ring_us),
            device_ms: ms(&s.device_us),
            stream_latency_ms: ms(&s.dev_latency_us),
            cushion_ms: ms(&s.target_us),
            drift_ppm: s.ppm.load(Ordering::Relaxed) as i32 as f64,
            underruns: s.underruns.load(Ordering::Relaxed),
            dropped_ms: (s.dropped.load(Ordering::Relaxed) + s.ring.overflow.load(Ordering::Relaxed))
                as f64
                * 1000.0
                / s.src_rate as f64,
            reopens: s.reopens.load(Ordering::Relaxed),
        }
    }

    /// The loudest pushed chunk since the last call (needs `level`).
    pub fn take_peak_dbfs(&self) -> Option<f64> {
        self.sh
            .level
            .then(|| dbfs(self.sh.peak_rms.swap(0, Ordering::Relaxed)))
    }

    /// Ring plus device audio in us, one sample per device period since the last call.
    pub fn drain_buffered(&self, mut f: impl FnMut(u32)) {
        while let Some(v) = self.sh.samples.pop() {
            f(v);
        }
    }

    pub fn stop(&mut self) {
        self.sh.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for LowLatencyOutput {
    fn drop(&mut self) {
        self.stop();
    }
}

struct DeviceStream {
    ac: IAudioClient,
    rate: u32,
    channels: u32,
    float: bool,
    period: u32,
    low_latency: bool,
    desc: String,
}

fn hr(what: &str, e: windows::core::Error) -> String {
    format!("{what} failed (0x{:08X})", e.code().0 as u32)
}

unsafe fn open_low_latency(dev: &IMMDevice) -> Result<DeviceStream, String> {
    use windows::Win32::Media::KernelStreaming::{
        KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE,
    };
    use windows::Win32::Media::Multimedia::{
        KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
    };
    unsafe {
        let ac: IAudioClient3 = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| hr("IAudioClient3", e))?;
        let mix = ac.GetMixFormat().map_err(|e| hr("GetMixFormat", e))?;
        struct MixGuard(*mut WAVEFORMATEX);
        impl Drop for MixGuard {
            fn drop(&mut self) {
                unsafe { CoTaskMemFree(Some(self.0 as *const _)) };
            }
        }
        let _mg = MixGuard(mix);
        let m = &*mix;
        let (mut is_float, mut is_pcm) = (
            m.wFormatTag as u32 == WAVE_FORMAT_IEEE_FLOAT,
            m.wFormatTag as u32 == WAVE_FORMAT_PCM,
        );
        if m.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE {
            let x = &*(mix as *const WAVEFORMATEXTENSIBLE);
            let sub = x.SubFormat;
            is_float = sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
            is_pcm = sub == KSDATAFORMAT_SUBTYPE_PCM;
        }
        let bits = m.wBitsPerSample;
        if !((is_float && bits == 32) || (is_pcm && bits == 16)) {
            return Err(format!(
                "mix format {bits} bit {} not handled",
                if is_float { "float" } else { "integer" }
            ));
        }
        let (mut def_p, mut fund_p, mut min_p, mut max_p) = (0u32, 0u32, 0u32, 0u32);
        ac.GetSharedModeEnginePeriod(mix, &mut def_p, &mut fund_p, &mut min_p, &mut max_p)
            .map_err(|e| hr("GetSharedModeEnginePeriod", e))?;
        ac.InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, min_p, mix, None)
            .map_err(|e| hr("InitializeSharedAudioStream", e))?;
        let rate = m.nSamplesPerSec;
        let channels = m.nChannels as u32;
        let desc = format!(
            "audio: WASAPI shared low-latency stream (IAudioClient3), engine period {} frames ({:.2} ms; default {:.2} ms), {} Hz {} ch {}",
            min_p,
            min_p as f64 * 1000.0 / rate as f64,
            def_p as f64 * 1000.0 / rate as f64,
            rate,
            channels,
            if is_float { "float" } else { "s16" }
        );
        let ac: IAudioClient = ac.cast().map_err(|e| hr("IAudioClient", e))?;
        Ok(DeviceStream {
            ac,
            rate,
            channels,
            float: is_float,
            period: min_p.max(1),
            low_latency: true,
            desc,
        })
    }
}

/// The classic shared client at the source rate (s16 stereo); Windows converts to the mix.
unsafe fn open_classic(dev: &IMMDevice, src_rate: u32) -> Result<DeviceStream, String> {
    unsafe {
        let ac: IAudioClient = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("audio: {}", hr("IAudioClient::Initialize", e)))?;
        let wf = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: src_rate,
            wBitsPerSample: 16,
            nBlockAlign: 4,
            nAvgBytesPerSec: src_rate * 4,
            cbSize: 0,
        };
        ac.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            0,
            0,
            &wf,
            None,
        )
        .map_err(|e| format!("audio: {}", hr("IAudioClient::Initialize", e)))?;
        let (mut def, mut mn) = (0i64, 0i64);
        let _ = ac.GetDevicePeriod(Some(&mut def), Some(&mut mn));
        let period = ((def * src_rate as i64 / 10_000_000) as u32).max(1);
        let desc = format!(
            "audio: WASAPI shared with conversion, period {:.2} ms",
            def as f64 / 10000.0
        );
        Ok(DeviceStream {
            ac,
            rate: src_rate,
            channels: 2,
            float: false,
            period,
            low_latency: false,
            desc,
        })
    }
}

unsafe fn open_default(src_rate: u32, device: Option<&str>) -> Result<DeviceStream, String> {
    let fail = |what: &str, e: windows::core::Error| format!("audio: {}", hr(what, e));
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| fail("opening the default output device", e))?;
        // a chosen device that is gone (unplugged) falls back to the default
        let chosen = device.filter(|d| !d.is_empty()).and_then(|d| {
            let w: Vec<u16> = d.encode_utf16().chain(Some(0)).collect();
            en.GetDevice(windows::core::PCWSTR(w.as_ptr())).ok()
        });
        let dev = match chosen {
            Some(d) => d,
            None => en
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| fail("opening the default output device", e))?,
        };
        match open_low_latency(&dev) {
            Ok(s) => Ok(s),
            Err(why) => {
                let mut s = open_classic(&dev, src_rate)?;
                s.desc += &format!(" (low-latency stream unavailable: {why})");
                Ok(s)
            }
        }
    }
}

fn render_thread(
    sh: &Shared,
    cfg: CushionConfig,
    hot: &HotThread,
    ready: std::sync::mpsc::Sender<Result<(String, String), String>>,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let g = tetherly_windows::thread::hot(hot);
        let ev = CreateEventW(None, false, false, None).unwrap_or_default();
        let mut ready = Some(ready);
        let mut target = cfg.target_ms;
        let mut opened = 0u64;
        while !sh.stop.load(Ordering::Relaxed) {
            match open_default(sh.src_rate, sh.device.as_deref()) {
                Ok(st) => {
                    opened += 1;
                    if opened > 1 {
                        sh.reopens.fetch_add(1, Ordering::Relaxed);
                    }
                    let c = CushionConfig {
                        target_ms: target,
                        ..cfg
                    };
                    match play(sh, &st, ev, c, (g.has_mmcss(), g.report()), &mut ready) {
                        Ok(t) => target = t,
                        Err(e) => {
                            if let Some(tx) = ready.take() {
                                let _ = tx.send(Err(e));
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    if let Some(tx) = ready.take() {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
            // the device went away (or would not open): try the default again shortly
            for _ in 0..10 {
                if sh.stop.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        // a ready sender still here means stop came before the first open
        if let Some(tx) = ready.take() {
            let _ = tx.send(Err("audio: stopped before the device opened".into()));
        }
        let _ = CloseHandle(ev);
        drop(g);
        CoUninitialize();
    }
}

/// Feeds one opened stream until stop or a device error; returns the cushion target reached.
unsafe fn play(
    sh: &Shared,
    st: &DeviceStream,
    ev: HANDLE,
    cfg: CushionConfig,
    (mmcss, report): (bool, &str),
    ready: &mut Option<std::sync::mpsc::Sender<Result<(String, String), String>>>,
) -> Result<f64, String> {
    let fail = |what: &str, e: windows::core::Error| format!("audio: {}", hr(what, e));
    unsafe {
        let start = || -> windows::core::Result<(u32, IAudioRenderClient)> {
            let buf = st.ac.GetBufferSize()?;
            st.ac.SetEventHandle(ev)?;
            let rc: IAudioRenderClient = st.ac.GetService()?;
            st.ac.Start()?;
            Ok((buf, rc))
        };
        let (buf_frames, rc) = start().map_err(|e| fail("starting the audio stream", e))?;
        let latency = st.ac.GetStreamLatency().unwrap_or(0).max(0) as u64 / 10; // 100 ns to us
        let queue = (st.period * device_periods()).min(buf_frames);
        sh.dev_rate.store(st.rate, Ordering::Relaxed);
        sh.dev_period.store(st.period, Ordering::Relaxed);
        sh.dev_latency_us.store(latency as u32, Ordering::Relaxed);
        sh.dev_low_latency.store(st.low_latency, Ordering::Relaxed);
        let mut cushion = Cushion::with_rates(cfg, sh.src_rate, st.rate, st.period);
        if let Some(tx) = ready.take() {
            let _ = tx.send(Ok((
                format!(
                    "{}, device buffer {} frames, {} frames queued, stream latency {:.2} ms, cushion {:.1} ms (PI, drops late audio){}",
                    st.desc,
                    buf_frames,
                    queue,
                    latency as f64 / 1000.0,
                    cfg.target_ms,
                    if mmcss { ", MMCSS Pro Audio" } else { "" }
                ),
                report.to_string(),
            )));
        }
        let (base_underruns, base_dropped) = (
            sh.underruns.load(Ordering::Relaxed),
            sh.dropped.load(Ordering::Relaxed),
        );
        let mut scratch = vec![0f32; buf_frames as usize * 2];
        let ch = st.channels as usize;
        while !sh.stop.load(Ordering::Relaxed) {
            WaitForSingleObject(ev, 100);
            // device invalidated (unplugged, format or default changed): reopen
            let Ok(padding) = st.ac.GetCurrentPadding() else {
                break;
            };
            let n = queue
                .saturating_sub(padding)
                .min(buf_frames.saturating_sub(padding));
            if n == 0 {
                continue;
            }
            let Ok(buf) = rc.GetBuffer(n) else { break };
            cushion.render(&sh.ring, &mut scratch, n, crate::audio_cushion::now_us());
            write_out(buf, &scratch, n as usize, ch, st.float);
            let _ = rc.ReleaseBuffer(n, 0);
            let ring_us = (sh.ring.fill() * 1_000_000 / sh.src_rate as u64) as u32;
            let dev_us = ((padding + n) as u64 * 1_000_000 / st.rate as u64) as u32;
            sh.ring_us.store(ring_us, Ordering::Relaxed);
            sh.device_us.store(dev_us, Ordering::Relaxed);
            sh.underruns
                .store(base_underruns + cushion.underruns, Ordering::Relaxed);
            sh.dropped
                .store(base_dropped + cushion.dropped, Ordering::Relaxed);
            sh.target_us
                .store((cushion.target_ms() * 1000.0) as u32, Ordering::Relaxed);
            sh.ppm.store(cushion.ppm() as i32 as u32, Ordering::Relaxed);
            if cushion.primed() {
                let _ = sh.samples.push(ring_us + dev_us);
            }
        }
        let _ = st.ac.Stop();
        Ok(cushion.target_ms())
    }
}

/// Interleaved stereo f32 into the device's layout: L/R in the first two channels, mono gets
/// the average, the rest silence.
unsafe fn write_out(buf: *mut u8, src: &[f32], n: usize, ch: usize, float: bool) {
    unsafe {
        if float {
            let o = std::slice::from_raw_parts_mut(buf as *mut f32, n * ch);
            if ch == 2 {
                o.copy_from_slice(&src[..n * 2]);
                return;
            }
            for (k, f) in o.chunks_exact_mut(ch).enumerate() {
                let (l, r) = (src[k * 2], src[k * 2 + 1]);
                if ch == 1 {
                    f[0] = 0.5 * (l + r);
                } else {
                    f[0] = l;
                    f[1] = r;
                    f[2..].fill(0.0);
                }
            }
        } else {
            let o = std::slice::from_raw_parts_mut(buf as *mut i16, n * ch);
            let q = |x: f32| (x * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            for (k, f) in o.chunks_exact_mut(ch).enumerate() {
                let (l, r) = (src[k * 2], src[k * 2 + 1]);
                if ch == 1 {
                    f[0] = q(0.5 * (l + r));
                } else {
                    f[0] = q(l);
                    f[1] = q(r);
                    f[2..].fill(0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_cushion::now_us;

    use crate::audio_probe::Loopback;

    /// Synthetic phone audio (10 ms packets of silence at 48 kHz, paced in real time, one quiet
    /// 1 ms marker) through the real WASAPI path, timed back through loopback capture.
    #[test]
    fn synthetic_packets_through_wasapi() {
        let mut out = match LowLatencyOutput::start(LowLatencyConfig::default()) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("no audio output, skipped: {e}");
                return;
            }
        };
        eprintln!("{}", out.describe());
        let _com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let lb = Loopback::open();
        if let Err(e) = &lb {
            eprintln!("loopback unavailable: {e}");
        }
        const PACKET: usize = 480;
        let silence = vec![0i16; PACKET * 2];
        let mut marker = silence.clone();
        for s in &mut marker[..96] {
            *s = 320; // -40 dBFS for 1 ms
        }
        let t0 = now_us();
        let (settle, end) = (1_500_000u64, 3_000_000u64);
        let mut k = 0u64;
        // (pushed, mixed) per marker, one every 200 ms after settling
        let mut marks: Vec<(u64, Option<u64>)> = Vec::new();
        let mut settled = None;
        let mut buffered = Vec::new();
        let mut at_end = None;
        let mut background = 0f32; // loopback peak while we play silence
        loop {
            let now = now_us();
            if now - t0 >= end + 300_000 {
                break;
            }
            if now - t0 < end && now >= t0 + k * 10_000 {
                let due = now - t0 >= settle + 100_000 + marks.len() as u64 * 200_000;
                if due && now - t0 < end - 100_000 {
                    marks.push((now_us(), None));
                    out.push_i16(&marker);
                } else {
                    out.push_i16(&silence);
                }
                k += 1;
            }
            if at_end.is_none() && now - t0 >= end {
                at_end = Some(out.stats()); // before the stream runs dry
            }
            if settled.is_none() && now - t0 >= settle {
                settled = Some(out.stats());
                out.drain_buffered(|_| {});
            }
            if settled.is_some() && at_end.is_none() {
                out.drain_buffered(|v| buffered.push(v));
            }
            if let (Ok(lb), None) = (&lb, settled) {
                background = background.max(lb.peak());
            } else if let (Ok(lb), Some((m, f @ None)), true) = (&lb, marks.last_mut(), background < 0.002) {
                *f = lb.find(0.005, m.saturating_sub(1000));
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let st = at_end.unwrap();
        let base = settled.unwrap();
        out.stop();
        buffered.sort_unstable();
        let pct = |p: f64| buffered.get(((buffered.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0) as f64 / 1000.0;
        let mean = buffered.iter().map(|&v| v as f64).sum::<f64>() / buffered.len().max(1) as f64 / 1000.0;
        eprintln!(
            "device {} Hz, period {} frames ({:.2} ms), {}; stream latency {:.2} ms; cushion {:.1} ms",
            st.device_rate,
            st.device_period_frames,
            st.device_period_ms,
            if st.low_latency { "IAudioClient3" } else { "classic shared" },
            st.stream_latency_ms,
            st.cushion_ms
        );
        eprintln!(
            "buffered (ring + device) after settling: mean {mean:.2} ms, p50 {:.2}, p99 {:.2}, max {:.2} ms; underruns {} ({} after settling), dropped {:.1} ms",
            pct(0.5),
            pct(0.99),
            pct(1.0),
            st.underruns,
            st.underruns - base.underruns,
            st.dropped_ms
        );
        let mut lat: Vec<f64> = marks.iter().filter_map(|&(m, f)| Some((f? as f64 - m as f64) / 1000.0)).collect();
        lat.sort_by(f64::total_cmp);
        if background >= 0.002 {
            eprintln!("loopback: skipped, other audio is playing (peak {:.1} dBFS)", 20.0 * background.log10());
        } else if lat.is_empty() {
            eprintln!("loopback: no marker seen");
        } else {
            eprintln!(
                "loopback: pushed to mixed by the engine, {} of {} markers: min {:.2}, median {:.2}, max {:.2} ms",
                lat.len(),
                marks.len(),
                lat[0],
                lat[lat.len() / 2],
                lat[lat.len() - 1]
            );
        }
        assert!(st.device_period_frames > 0 && st.device_rate > 0);
        assert!(!buffered.is_empty(), "the render thread never primed");
        // real time pacing in a debug test build: allow a few glitches while the cushion grows
        assert!(st.underruns - base.underruns <= 2, "{st:?}");
        // cushion, one packet, a period in the ring for phase, a period on the device, and the
        // pacing jitter of a debug test sharing the CPU with the other tests
        let bound = st.cushion_ms + 10.0 + 2.0 * st.device_period_ms + 10.0;
        assert!(pct(0.5) < bound, "{st:?} bound {bound:.1} ms");
    }
}
