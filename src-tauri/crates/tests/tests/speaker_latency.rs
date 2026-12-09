//! Windows-side latency of the Bluetooth speaker, measured without touching the phone: the A2DP
//! sink's capture endpoint ("... A2DP SNK") against the default output's loopback, both on the
//! QPC clock, cross-correlated on a 1 ms envelope. Play music on the phone to this PC first.
//! `cargo test --release -p tetherly-tests --features speaker --test speaker_latency -- --ignored --nocapture`
#![cfg(windows)]

use std::time::{Duration, Instant};
use windows_mic::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows_mic::Win32::Media::Audio::*;
use windows_mic::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows_mic::Win32::System::Com::*;

struct Stream {
    name: String,
    rate: u32,
    // (QPC time of the packet's first frame in 100 ns, mono samples)
    packets: Vec<(u64, Vec<f32>)>,
    client: IAudioClient,
    cap: IAudioCaptureClient,
    ch: usize,
}

fn name_of(d: &IMMDevice) -> String {
    unsafe {
        d.OpenPropertyStore(STGM_READ)
            .and_then(|ps| ps.GetValue(&PKEY_Device_FriendlyName))
            .and_then(|v| PropVariantToStringAlloc(&v))
            .map(|p| p.to_string().unwrap_or_default())
            .unwrap_or_default()
    }
}

fn periods(d: &IMMDevice) -> String {
    unsafe {
        let Ok(ac) = d.Activate::<IAudioClient3>(CLSCTX_ALL, None) else { return "no IAudioClient3".into() };
        let Ok(fmt) = ac.GetMixFormat() else { return "no mix format".into() };
        let rate = (*fmt).nSamplesPerSec as f64;
        let (mut def, mut min) = (0i64, 0i64);
        let _ = ac.GetDevicePeriod(Some(&mut def), Some(&mut min));
        let (mut dp, mut fp, mut mn, mut mx) = (0u32, 0u32, 0u32, 0u32);
        let _ = ac.GetSharedModeEnginePeriod(fmt, &mut dp, &mut fp, &mut mn, &mut mx);
        let mut cf = std::ptr::null_mut();
        let mut cur = 0u32;
        let _ = ac.GetCurrentSharedModeEnginePeriod(&mut cf, &mut cur);
        let ms = |f: u32| f as f64 * 1000.0 / rate;
        format!(
            "{rate} Hz, device period {:.2} ms (min {:.2}), engine period now {:.2} ms (allowed {:.2}..{:.2})",
            def as f64 / 1e4,
            min as f64 / 1e4,
            ms(cur),
            ms(mn),
            ms(mx)
        )
    }
}

fn open(d: &IMMDevice, loopback: bool) -> Stream {
    unsafe {
        let client: IAudioClient = d.Activate(CLSCTX_ALL, None).expect("activate");
        let fmt = client.GetMixFormat().expect("mix format");
        let bits = (*fmt).wBitsPerSample;
        assert_eq!(bits, 32, "shared mix format is float32");
        let flags = if loopback { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 };
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, fmt, None).expect("initialize");
        let cap: IAudioCaptureClient = client.GetService().expect("capture client");
        Stream { name: name_of(d), rate: (*fmt).nSamplesPerSec, packets: Vec::new(), client, cap, ch: (*fmt).nChannels as usize }
    }
}

fn drain(s: &mut Stream) {
    unsafe {
        while s.cap.GetNextPacketSize().unwrap_or(0) > 0 {
            let (mut p, mut n, mut flags, mut qpc) = (std::ptr::null_mut(), 0u32, 0u32, 0u64);
            if s.cap.GetBuffer(&mut p, &mut n, &mut flags, None, Some(&mut qpc)).is_err() {
                return;
            }
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            let src = std::slice::from_raw_parts(p as *const f32, n as usize * s.ch);
            let mono = src.chunks_exact(s.ch).map(|f| if silent { 0.0 } else { f.iter().sum::<f32>() / s.ch as f32 }).collect();
            s.packets.push((qpc, mono));
            let _ = s.cap.ReleaseBuffer(n);
        }
    }
}

// mean |x| per ms since t0 (100 ns units)
fn envelope(s: &Stream, t0: u64, len_ms: usize) -> Vec<f32> {
    let (mut sum, mut cnt) = (vec![0f32; len_ms], vec![0u32; len_ms]);
    for (qpc, mono) in &s.packets {
        for (i, v) in mono.iter().enumerate() {
            let t = *qpc as f64 + i as f64 * 1e7 / s.rate as f64;
            if t < t0 as f64 {
                continue;
            }
            let ms = ((t - t0 as f64) / 1e4) as usize;
            if ms < len_ms {
                sum[ms] += v.abs();
                cnt[ms] += 1;
            }
        }
    }
    sum.iter().zip(&cnt).map(|(s, &c)| if c > 0 { s / c as f32 } else { 0.0 }).collect()
}

// lag of `b` behind `a` with the highest normalised correlation
fn best_lag(a: &[f32], b: &[f32], max: usize) -> (usize, f32) {
    let centred = |v: &[f32]| {
        let m = v.iter().sum::<f32>() / v.len() as f32;
        v.iter().map(|x| x - m).collect::<Vec<f32>>()
    };
    let (a, b) = (centred(a), centred(b));
    let mut best = (0, f32::MIN);
    for lag in 0..max {
        let n = a.len().min(b.len() - lag);
        let (mut xy, mut xx, mut yy) = (0f32, 0f32, 0f32);
        for i in 0..n {
            xy += a[i] * b[i + lag];
            xx += a[i] * a[i];
            yy += b[i + lag] * b[i + lag];
        }
        let r = xy / (xx.sqrt() * yy.sqrt()).max(1e-12);
        if r > best.1 {
            best = (lag, r);
        }
    }
    best
}

#[test]
#[ignore = "needs the phone streaming to this PC as a Bluetooth speaker"]
fn windows_path_latency() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
        let caps = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE).unwrap();
        let sink = (0..caps.GetCount().unwrap()).filter_map(|i| caps.Item(i).ok()).find(|d| name_of(d).contains("A2DP SNK"));
        let out = en.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
        println!("output {}: {}", name_of(&out), periods(&out));
        let Some(sink) = sink else {
            println!("no active A2DP SNK endpoint: connect the phone as a speaker and play audio first");
            return;
        };
        println!("sink   {}: {}", name_of(&sink), periods(&sink));
        let (mut a, mut b) = (open(&sink, false), open(&out, true));
        a.client.Start().unwrap();
        b.client.Start().unwrap();
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(8) {
            drain(&mut a);
            drain(&mut b);
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = (a.client.Stop(), b.client.Stop());
        let (Some(fa), Some(fb)) = (a.packets.first(), b.packets.first()) else {
            println!("no packets");
            return;
        };
        let t0 = fa.0.max(fb.0) + 5_000_000;
        let (ea, eb) = (envelope(&a, t0, 6500), envelope(&b, t0, 7000));
        if ea.iter().all(|&v| v == 0.0) {
            println!("{}: silent; play audio on the phone", a.name);
            return;
        }
        let (lag, r) = best_lag(&ea, &eb, 500);
        println!("A2DP sink capture -> output engine mix: {lag} ms (correlation {r:.2})");
        println!(
            "not included: the phone's encoder buffer and the radio, the sink driver's buffer before its \
             capture timestamps, the output device's buffer after the mix"
        );
    }
}

#[test]
fn best_lag_finds_a_known_delay() {
    let a: Vec<f32> = (0..3000u32).map(|i| ((i.wrapping_mul(2654435761) >> 13) % 100) as f32).collect();
    let b: Vec<f32> = std::iter::repeat_n(0.0, 137).chain(a.iter().copied()).collect();
    assert_eq!(best_lag(&a[..2500], &b, 500).0, 137);
}
