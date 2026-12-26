//! The receiver: open the phone's microphone service through the data link, create both
//! microphones, stream until stopped. Which transport carries it is the link's business.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Networking::WinSock::{WSACleanup, WSADATA, WSAStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, ResetEvent, SetEvent, WaitForMultipleObjects,
};
use windows::core::PCWSTR;

use datalink::{Channel, ChannelStatus, Event, Link, OpenError, Priority};
use tokio::sync::broadcast::error::TryRecvError;

use crate::console::{self, QUIT};
use crate::env_check::{apple_usb_driver_hint, check_environment};
use crate::frame_types::{ClockEstimate, HwRing, PacketRing};
use crate::hwout::{HwOutput, choose_hw_output, choose_output, list_outputs};
use crate::ingest::Ingest;
use crate::options::Options;
use crate::publisher::Publisher;
use crate::qpc::{qpc, ticks_to_us, us_to_ticks};
use crate::sideband::Sideband;
use crate::telemetry::{Sources, Telemetry};
use crate::tuning;
use crate::usbmux;
use crate::vmic::DsMicrophone;
use crate::wire::{self, Hello, StreamInfo};
use crate::{ids, lockdown, net_guard, usbip};

/// The phone's service on the data link: the sideband on an interactive channel, the audio on a
/// realtime one (the phone tells them apart by priority).
pub const SERVICE: &str = "microphone";

pub(crate) enum ConnectError {
    Open(OpenError),
    Hello(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectError::Open(e) => e.fmt(f),
            ConnectError::Hello(e) => f.write_str(e),
        }
    }
}

/// What to tell the user while the microphone cannot be opened.
fn open_status(e: &ConnectError) -> String {
    match e {
        ConnectError::Open(OpenError::NoTransport) => {
            "the phone is not connected (cable, Wi-Fi or Bluetooth); waiting for it".into()
        }
        ConnectError::Open(OpenError::Bandwidth) => {
            "the current connection is too slow for the microphone; waiting for a faster one".into()
        }
        ConnectError::Open(OpenError::UnknownService(_)) => {
            "the phone is connected but its microphone is off: open Tetherly on the phone and turn the microphone on".into()
        }
        e => format!("cannot open the phone's microphone: {e}"),
    }
}

/// Sideband first, with the codec request sent at once; the audio channel opens while the
/// phone's Hello (the app is ready) is on its way, which saves a round trip on every start and
/// reconnect. The request goes out before the audio open, so the phone knows the codec first.
pub(crate) fn connect_phone(sb: &mut Sideband) -> Result<(Channel, Hello), ConnectError> {
    let link = Link::global();
    let side = link.open(SERVICE, Priority::Interactive).map_err(ConnectError::Open)?;
    sb.request_codec(side).map_err(ConnectError::Hello)?;
    let (hello, audio) = std::thread::scope(|s| {
        let audio = s.spawn(|| link.open(SERVICE, Priority::Realtime));
        let hello = sb.read_hello(5000);
        (hello, audio.join().unwrap_or_else(|_| Err(OpenError::Io("audio open panicked".into()))))
    });
    let hello = hello.map_err(ConnectError::Hello)?;
    let audio = audio.map_err(ConnectError::Open)?;
    Ok((audio, hello))
}

/// Wakes the receiver's main loop at once: the receive thread or the sideband ended, or the link
/// changed. Without it a reconnect waits for the next 100 ms tick.
struct Wake(HANDLE);

// an event handle; SetEvent from any thread
unsafe impl Send for Wake {}
unsafe impl Sync for Wake {}

impl Wake {
    fn new() -> Option<Arc<Wake>> {
        unsafe { CreateEventW(None, false, false, None) }.ok().map(|h| Arc::new(Wake(h)))
    }
    fn set(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
    fn notifier(w: &Arc<Wake>) -> crate::ingest::OnEnd {
        let w = w.clone();
        Arc::new(move || w.set())
    }
}

impl Drop for Wake {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Forwards every link event to `wake` until `quit` fires (on the link's runtime).
fn forward_link_events(wake: &Arc<Wake>) -> tokio::sync::oneshot::Sender<()> {
    let (quit, mut quit_rx) = tokio::sync::oneshot::channel::<()>();
    let link = Link::global();
    let mut rx = link.events();
    let w = wake.clone();
    link.runtime().spawn(async move {
        loop {
            tokio::select! {
                _ = &mut quit_rx => break,
                e = rx.recv() => match e {
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    _ => w.set(),
                },
            }
        }
    });
    quit
}

/// Waits up to `ms` for the stop event or a wake; true when the stop event is set.
fn wait_stop_or_wake(stop_event: HANDLE, wake: Option<&Arc<Wake>>, ms: u32) -> bool {
    let mut hs = Vec::with_capacity(2);
    if !stop_event.is_invalid() {
        hs.push(stop_event);
    }
    if let Some(w) = wake {
        hs.push(w.0);
    }
    if hs.is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(ms as u64));
        return false;
    }
    let r = unsafe { WaitForMultipleObjects(&hs, false, ms) };
    !stop_event.is_invalid() && r == WAIT_OBJECT_0
}

/// A link change after which opening again can succeed.
fn may_help(e: &Event) -> bool {
    match e {
        Event::Active { transport } => transport.is_some(),
        Event::Up { .. } => true,
        Event::Availability { allowed, .. } => allowed.iter().any(|s| s == SERVICE),
        _ => false,
    }
}

/// Drains the link events; true if one of them may let a failed open succeed now.
fn link_changed(rx: &mut tokio::sync::broadcast::Receiver<Event>) -> bool {
    let mut any = false;
    loop {
        match rx.try_recv() {
            Ok(e) => any |= may_help(&e),
            Err(TryRecvError::Lagged(_)) => any = true,
            Err(TryRecvError::Empty | TryRecvError::Closed) => return any,
        }
    }
}

fn resolve_name(o: &Options, h: &Hello) -> String {
    if !o.name_override.is_empty() {
        return o.name_override.clone();
    }
    // iOS 16+ gives apps only the model name ("iPhone")
    if h.device_name.is_empty() {
        "iPhone".into()
    } else {
        h.device_name.clone()
    }
}

/// Stable per phone (the link's phone id); keys the USB microphone's serial.
fn phone_key() -> String {
    Link::global().status().phone_id.unwrap_or_default()
}

pub fn list_devices_cmd() -> i32 {
    let devs = match usbmux::CLIENT.list_devices() {
        Ok(d) => d,
        Err(e) => {
            crate::log_error!("{e}");
            return 1;
        }
    };
    if devs.is_empty() {
        crate::log_info!("no devices attached");
        let hint = apple_usb_driver_hint();
        if !hint.is_empty() {
            crate::log_error!("{hint}");
        }
    }
    for d in &devs {
        let name = if d.is_usb() {
            lockdown::query_device_name(&usbmux::CLIENT, d.device_id).unwrap_or_default()
        } else {
            String::new()
        };
        crate::log_info!(
            "{:<42} DeviceID {:<4} {:<8} {}{}",
            d.udid,
            d.device_id,
            d.connection_type,
            if name.is_empty() {
                String::new()
            } else {
                format!("\"{name}\"")
            },
            if d.is_usb() {
                ""
            } else {
                "  (refused: not USB)"
            }
        );
    }
    0
}

pub fn list_outputs_cmd() -> i32 {
    let all = match list_outputs() {
        Ok(a) => a,
        Err(e) => {
            crate::log_error!("{e}");
            return 1;
        }
    };
    crate::log_info!(
        "USB microphone (named after the phone): {}",
        if usbip::client_installed() && usbip::attach_task_installed() {
            "installed, used by default"
        } else {
            "not installed (install)"
        }
    );
    crate::log_info!(
        "Audio outputs (the hw microphone renders into the driver's feed or a virtual cable's playback side):"
    );
    for e in &all {
        crate::log_info!(
            "  {}{}",
            e.name,
            if e.own {
                "   <- ContinuityMicrophone driver"
            } else if e.cable {
                "   <- virtual cable"
            } else {
                ""
            }
        );
    }
    match choose_output("") {
        Ok(ep) => crate::log_info!("Default hw output: {}", ep.name),
        Err(why) => crate::log_info!("{why}"),
    }
    0
}

fn info_format(i: &StreamInfo) -> &'static str {
    wire::format_name(i.format as u8)
}

fn log_format(prefix: &str, f: &StreamInfo) {
    let codec = if f.codec == wire::CODEC_OPUS {
        format!(
            ", sent as Opus ({:.1} ms frames)",
            f.codec_frames as f64 * 1000.0 / f.sample_rate.max(1) as f64
        )
    } else {
        String::new()
    };
    crate::log_info!(
        "{prefix}: {} {} ch at {} Hz, IO buffer {} frames{}{}{codec}",
        info_format(f),
        f.channels,
        f.sample_rate,
        f.io_buffer_frames,
        if f.flags & 1 != 0 {
            ", voice processing"
        } else {
            ""
        },
        if f.flags & 2 != 0 { ", muted" } else { "" }
    );
}

pub fn run_microphone(o: &Options, stop_event: HANDLE) -> i32 {
    let synthetic = o.synthetic;
    crate::sideband::set_opus_prefs(o.opus_bitrate, o.opus_frame_48k);
    // on demand with a known phone: the microphones come up now, the phone only when an app records
    let cached = if o.on_demand && !synthetic { crate::demand::Last::load() } else { None };
    // the first open of the phone's channels runs while the local setup below does: its link round
    // trips overlap the environment check, the process tuning and the shared ring
    let mut early = if synthetic || cached.is_some() {
        None
    } else {
        std::thread::Builder::new()
            .name("microphone connect".into())
            .spawn(|| {
                let mut sb = Sideband::default();
                let r = connect_phone(&mut sb);
                (sb, r)
            })
            .ok()
    };
    // the data link brings the phone in; nothing here needs usbmuxd, so the check only logs and
    // runs beside the rest (its first audio endpoint query can take tens of ms)
    let env = {
        let o = o.clone();
        std::thread::spawn(move || {
            let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
            let ok = check_environment(&o, false);
            if com {
                unsafe { CoUninitialize() };
            }
            ok
        })
    };
    let process_tuning = tuning::acquire_process();
    crate::log_info!("Process: {}", process_tuning.summary);
    let mut boosts = tuning::Boosts::default();
    for line in boosts.refresh(!synthetic && o.amds_boost) {
        crate::log_info!("{line}");
    }
    let mut next_boost_check = 0u64;

    let publ = match Publisher::create() {
        Ok(p) => Arc::new(p),
        Err(e) => {
            crate::log_error!("shared memory: {e}");
            return 1;
        }
    };
    let packets = Arc::<PacketRing>::from(PacketRing::boxed());
    let hw_ring = Arc::<HwRing>::from(HwRing::boxed());
    let clock = Arc::new(ClockEstimate::default());
    let mut ingest = Ingest::new(o, publ.clone(), packets.clone(), clock.clone());
    if !env.join().unwrap_or(false) {
        crate::log_error!("environment check failed; see above");
        return 1;
    }

    let mut phone = String::new();
    let mut sb = Sideband::default();
    let mut audio_status: Option<tokio::sync::watch::Receiver<ChannelStatus>> = None;
    let mut events = (!synthetic).then(|| Link::global().events());
    let wake = if synthetic { None } else { Wake::new() };
    let _forward = wake.as_ref().map(forward_link_events);
    if let Some(w) = &wake {
        ingest.set_on_end(Some(Wake::notifier(w)));
    }
    let name;
    if synthetic {
        name = o.name_override.clone();
        // the synthetic phone's clock is this PC's clock
        clock.offset_us.store(0, Ordering::SeqCst);
        clock.rtt_us.store(0, Ordering::SeqCst);
        crate::log_info!(
            "Synthetic phone: {} {} ch at {} Hz, {} frames per packet ({:.2} ms), jitter 0..{:.1} ms, drift {:+.0} ppm",
            wire::format_name(o.syn_format),
            o.syn_channels,
            o.syn_rate,
            o.syn_frames,
            o.syn_frames as f64 * 1000.0 / o.syn_rate as f64,
            o.syn_jitter_ms,
            o.syn_drift_ppm
        );
    } else if let Some(l) = &cached {
        name = if o.name_override.is_empty() { l.name.clone() } else { o.name_override.clone() };
        phone = if l.phone.is_empty() { phone_key() } else { l.phone.clone() };
        crate::log_info!(
            "on demand: microphones ready as \"{name}\"; the phone streams only while an app records (linger {:.0} s)",
            o.linger_s
        );
    } else {
        // not connected yet, or the phone's microphone is off: open again on each link change
        let mut last_status = String::new();
        let (audio, hello) = loop {
            let r = match early.take() {
                Some(t) => match t.join() {
                    Ok((s, r)) => {
                        sb = s;
                        r
                    }
                    Err(_) => Err(ConnectError::Hello("the connect thread failed".into())),
                },
                None => connect_phone(&mut sb),
            };
            match r {
                Ok(c) => break c,
                Err(err) => {
                    sb = Sideband::default();
                    let msg = open_status(&err);
                    if msg != last_status {
                        crate::log_info!("{msg}. Ctrl+C to quit.");
                        last_status = msg;
                    }
                    let ev = events.as_mut().unwrap();
                    loop {
                        if wait_stop_or_wake(stop_event, wake.as_ref(), 100) {
                            QUIT.store(true, Ordering::SeqCst);
                        }
                        if console::quit() {
                            return 1;
                        }
                        if link_changed(ev) {
                            break;
                        }
                    }
                }
            }
        };
        crate::log_info!("Data link: {}", audio.transport);
        let hi = &hello.info;
        crate::log_info!(
            "Hello: protocol {}, \"{}\", input \"{}\", {} {} ch at {} Hz, IO buffer {} frames, input latency {:.2} ms{}{}",
            hi.protocol_version,
            hello.device_name,
            hello.input_name,
            info_format(hi),
            hi.channels,
            hi.sample_rate,
            hi.io_buffer_frames,
            hi.input_latency_us as f64 / 1000.0,
            if hi.flags & 1 != 0 {
                ", voice processing"
            } else {
                ""
            },
            if hi.flags & 2 != 0 { ", muted" } else { "" }
        );
        name = resolve_name(o, &hello);
        phone = phone_key();
        if o.on_demand && o.name_override.is_empty() {
            crate::demand::Last { name: name.clone(), phone: phone.clone() }.save();
        }
        audio_status = Some(audio.status_watch());
        if !ingest.start_channel(audio) {
            crate::log_error!("cannot start the receive thread");
            return 1;
        }
        sb.set_on_dead(wake.as_ref().map(Wake::notifier));
        sb.start(clock.clone());
    }
    if synthetic && !ingest.start_synthetic() {
        crate::log_error!("cannot start the synthetic phone");
        return 1;
    }
    publ.set_name(&name);

    let mut ds = DsMicrophone::default();
    let mut ready = Vec::new();
    if !o.no_sw {
        let ds_name = format!("{name}{}", ids::DS_SUFFIX);
        match ds.create(&ds_name, o.ds_per_user) {
            Ok(()) => {
                crate::log_info!("sw microphone (DirectShow): \"{ds_name}\"");
                ready.push(format!("sw=\"{ds_name}\""));
            }
            Err(e) => crate::log_error!("sw microphone (DirectShow): {e}"),
        }
    }
    let mut hw = HwOutput::default();
    crate::hwout::set_hw_state(crate::hwout::HwState::Off);
    if !o.no_hw {
        match choose_hw_output(o, &name, &phone) {
            Err(why) => {
                crate::log_warn!("hw microphone: {why}");
                crate::hwout::set_hw_state(crate::hwout::HwState::Failed(why));
            }
            Ok(ep) => match hw.start(o, &ep, publ.clone(), hw_ring.clone()) {
                Ok(()) => {
                    if ep.usbip {
                        crate::log_info!("hw microphone: {}", hw.info());
                    } else {
                        crate::log_info!(
                            "hw microphone: {}; apps record from {}",
                            hw.info(),
                            if ep.own {
                                "\"iPhone Microphone (ContinuityMicrophone)\""
                            } else {
                                "the cable's recording side"
                            }
                        );
                    }
                    ready.push(format!("hw=\"{}\"", ep.name));
                }
                Err(e) => {
                    crate::log_error!("hw microphone: {e}");
                    crate::hwout::set_hw_state(crate::hwout::HwState::Failed(e));
                }
            },
        }
    }
    console::ready(&ready.join(" "));

    let mut telemetry = Telemetry::new(
        o,
        Sources {
            packets: packets.clone(),
            hw: hw_ring.clone(),
            publ: publ.clone(),
            clock: clock.clone(),
            ingest: Some(ingest.stats_handle()),
            hw_stats: Some(hw.stats().clone()),
        },
    );
    telemetry.set_hw_info(hw.info());
    telemetry.start();

    let mut rec = net_guard::Recorder::default();
    let t0 = qpc();
    let mut reconnecting = false;
    let (mut lost_qpc, mut paused_since, mut last_packets, mut last_advance) =
        (0u64, 0u64, 0u64, qpc());
    let mut reconnect_status = String::new();
    let mut policy_rate = 0u32;
    let mut last_fmt = StreamInfo::default();
    let mut idle = cached.is_some();
    let mut last_read = qpc();
    while !console::quit() {
        if console::PANICKED.load(Ordering::SeqCst) {
            crate::log_error!("a microphone thread failed; stopping");
            break;
        }
        if wait_stop_or_wake(stop_event, wake.as_ref(), 100) {
            break;
        }
        publ.heartbeat();
        if o.verify_no_network {
            rec.sample(&usbmux::net_policy());
            if ticks_to_us((qpc() - t0) as i64) > 10e6 {
                break;
            }
        }
        if o.duration_s > 0.0 && ticks_to_us((qpc() - t0) as i64) > o.duration_s * 1e6 {
            break;
        }
        let st = ingest.stats();
        let rate = st.sample_rate.load(Ordering::SeqCst);
        if rate != 0 && rate != policy_rate {
            policy_rate = rate;
            publ.set_reader_policy(
                (o.ds_catchup_ms * rate as f64 / 1000.0) as u32,
                (o.ds_min_ms * rate as f64 / 1000.0) as u32,
            );
            let lf = st.last_frames.load(Ordering::SeqCst);
            crate::log_info!(
                "stream: {} {} ch at {rate} Hz, {lf} frames per packet ({:.2} ms)",
                wire::format_name(st.format.load(Ordering::SeqCst) as u8),
                st.channels.load(Ordering::SeqCst),
                lf as f64 * 1000.0 / rate as f64
            );
        }
        if let Some(f) = sb.latest_format()
            && f != last_fmt
        {
            last_fmt = f;
            log_format("phone format", &f);
        }
        if qpc() >= next_boost_check {
            next_boost_check = qpc() + us_to_ticks(2e6) as u64;
            for line in boosts.refresh(!synthetic && o.amds_boost) {
                crate::log_info!("{line}");
            }
        }
        // a call or another app on the phone's mic leaves the socket silent; not an error
        let now = qpc();
        let np = st.packets.load(Ordering::SeqCst);
        if np != last_packets {
            if paused_since != 0 {
                crate::log_info!(
                    "phone resumed after {:.1} s",
                    ticks_to_us((now - paused_since) as i64) / 1e6
                );
            }
            paused_since = 0;
            last_packets = np;
            last_advance = now;
            publ.set_streaming(true);
        } else if paused_since == 0
            && np != 0
            && !reconnecting
            && !idle
            && ticks_to_us((now - last_advance) as i64) > 1e6
        {
            paused_since = last_advance;
            publ.set_streaming(false);
            crate::log_warn!(
                "microphone paused on the phone (a call, another app using the microphone, or the app stopped capture)"
            );
        }
        if synthetic {
            if ingest.ended() {
                break;
            }
            continue;
        }
        // moved to another transport, disconnected or app closed: the microphones stay up; open
        // again at once, then once per link change until it works
        let mut kick = false;
        if o.on_demand {
            let reading = crate::demand::recording(
                publ.live_readers(),
                hw.running(),
                hw.is_usb(),
                hw.stats().usb_streaming.load(Ordering::SeqCst),
            );
            if reading {
                last_read = qpc();
            }
            let want = reading || ticks_to_us((qpc() - last_read) as i64) / 1e6 < o.linger_s;
            if !want && !idle {
                crate::log_info!("no app is recording; the phone stops streaming until one does");
                sb.stop();
                ingest.stop();
                sb = Sideband::default();
                publ.set_streaming(false);
                idle = true;
                reconnecting = false;
                paused_since = 0;
                continue;
            }
            if idle {
                if !want {
                    // link events matter only once an app records
                    if let Some(ev) = events.as_mut() {
                        link_changed(ev);
                    }
                    continue;
                }
                crate::log_info!("an app started recording; starting the phone's stream");
                idle = false;
                // into the reconnect path below, without its "lost the stream" warning
                reconnecting = true;
                reconnect_status.clear();
                lost_qpc = qpc();
                kick = true;
            }
        }
        let changed = events.as_mut().is_some_and(link_changed);
        if ingest.ended() || !sb.connected() {
            let mut attempt = changed || kick;
            if !reconnecting {
                let moved = audio_status.as_ref().is_some_and(|s| *s.borrow() == ChannelStatus::Moved);
                crate::log_warn!(
                    "{}; microphones stay up, reopening through the data link",
                    if moved { "the link moved to another transport" } else { "lost the phone's stream" }
                );
                reconnecting = true;
                reconnect_status.clear();
                lost_qpc = qpc();
                publ.set_streaming(false);
                attempt = true;
            }
            if attempt {
                let since = ticks_to_us((qpc() - lost_qpc) as i64) / 1e6;
                sb.stop();
                ingest.stop();
                sb = Sideband::default();
                match connect_phone(&mut sb) {
                    Ok((audio, hello)) => {
                        audio_status = Some(audio.status_watch());
                        if o.on_demand && o.name_override.is_empty() {
                            crate::demand::Last { name: resolve_name(o, &hello), phone: if phone.is_empty() { phone_key() } else { phone.clone() } }.save();
                        }
                        // the wait for the first packet is not a pause
                        last_advance = qpc();
                        if ingest.start_channel(audio) {
                            sb.set_on_dead(wake.as_ref().map(Wake::notifier));
                            sb.start(clock.clone());
                            reconnecting = false;
                            crate::log_info!("phone reconnected after {since:.1} s");
                        } else {
                            sb.stop();
                            crate::log_warn!("reconnect failed: cannot start the receive thread");
                        }
                    }
                    Err(err) => {
                        sb.stop();
                        let msg = open_status(&err);
                        if msg != reconnect_status {
                            crate::log_warn!("{msg} ({since:.0} s since the stream was lost)");
                            reconnect_status = msg;
                        }
                    }
                }
            }
        }
    }

    crate::log_info!("shutting down");
    ds.remove();
    hw.stop();
    sb.stop();
    ingest.stop();
    telemetry.stop();
    if o.verify_no_network {
        crate::log_info!(
            "\n--verify-no-network: {} samples over ~10 s. Every socket this process held:",
            rec.samples
        );
        for s in &rec.seen {
            crate::log_info!("  {s}");
        }
        if rec.violations.is_empty() {
            crate::log_info!(
                "PASS: no socket other than 127.0.0.1 -> csmuxd's loopback port was ever held; no listeners, no UDP, no IPv6."
            );
        } else {
            crate::log_error!("FAIL: violations:");
            for v in &rec.violations {
                crate::log_error!("  {v}");
            }
        }
    }
    if o.stats || o.verify_no_network {
        telemetry.print_full_table();
    }
    if !synthetic {
        if let Some(ps) = sb.latest_stats() {
            crate::log_info!(
                "Phone: {} buffers captured, {} sent, {} dropped, {} render errors, {} interruptions, {} route changes",
                ps.captured,
                ps.sent,
                ps.dropped,
                ps.render_errors,
                ps.interruptions,
                ps.route_changes
            );
        }
        let p = sb.ping();
        let mn = p.min_rtt_us.load(Ordering::SeqCst);
        crate::log_info!(
            "Sideband: {} pings (min RTT {:.2} ms -> link one-way ~{:.2} ms)",
            p.count.load(Ordering::SeqCst),
            mn as f64 / 1000.0,
            mn as f64 / 2000.0
        );
    }
    drop(telemetry);
    drop(ingest);
    drop(hw);
    drop(publ);
    drop(boosts);
    drop(process_tuning);
    if console::PANICKED.load(Ordering::SeqCst) {
        return 1;
    }
    *VERIFY.lock().unwrap_or_else(|e| e.into_inner()) = Some((
        rec.seen.iter().cloned().collect(),
        rec.violations.iter().cloned().collect(),
    ));
    if o.verify_no_network && !rec.violations.is_empty() {
        4
    } else {
        0
    }
}

/// What the last --verify-no-network run saw: (every socket, violations).
pub(crate) static VERIFY: std::sync::Mutex<Option<(Vec<String>, Vec<String>)>> =
    std::sync::Mutex::new(None);

#[derive(Clone, Copy, Debug)]
pub enum Mode {
    Receiver,
    /// The self test (`tetherly_tests::microphone::selftest::run_self_test`).
    SelfTest(fn(&Options) -> i32),
    ListDevices,
    ListOutputs,
    /// The bench (`tetherly_tests::microphone::bench::run_bench`).
    Bench(fn(&Options) -> i32),
    MeasureUsb,
    SetupUsbEndpoints,
}

static RUN_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// One run in this process: holds the single-instance mutex, runs on its own thread (a panic is
/// exit code 1), and stops on `ctx.stop` or the named stop event.
pub fn run_mode(o: &Options, mode: Mode, ctx: Option<tetherly_windows::Ctx>) -> i32 {
    // two writers would share one section; taken before any static is touched, so a refused
    // second run leaves the first alone
    let mut instance = None;
    if !matches!(mode, Mode::ListDevices | Mode::ListOutputs)
        && let Ok(m) =
            unsafe { CreateMutexW(None, true, PCWSTR(tetherly_windows::instance::wide("Local\\ContinuityMicrophone.Instance").as_ptr())) }
    {
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(m);
            }
            let msg = "\x1b[31merror:\x1b[0m another continuitymicrophone.exe is already running in this session";
            match &ctx {
                Some(c) => c.err(msg),
                None => eprintln!("{msg}"),
            }
            return 5;
        }
        instance = Some(m);
    }
    let rc = run_mode_locked(o, mode, ctx);
    if let Some(m) = instance {
        unsafe {
            let _ = windows::Win32::System::Threading::ReleaseMutex(m);
            let _ = CloseHandle(m);
        }
    }
    rc
}

fn run_mode_locked(o: &Options, mode: Mode, ctx: Option<tetherly_windows::Ctx>) -> i32 {
    let _sink = console::set_sink(ctx.clone());
    let generation = RUN_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    QUIT.store(false, Ordering::SeqCst);
    console::PANICKED.store(false, Ordering::SeqCst);
    console::VERBOSE.store(o.verbose, Ordering::SeqCst);
    crate::usbmux::set_port(o.usbmux_port);
    if let Some(c) = &ctx {
        // a stop for an older run must not stop this one
        c.stop.on_stop(move || {
            if RUN_GEN.load(Ordering::SeqCst) == generation {
                QUIT.store(true, Ordering::SeqCst);
            }
        });
    }
    let o2 = o.clone();
    let sink = ctx.clone();
    let worker = std::thread::Builder::new()
        .name("microphone".into())
        .spawn(move || {
            let _sink = console::set_sink(sink);
            run_mode_on_thread(&o2, mode)
        });
    let rc = match worker {
        Ok(t) => match t.join() {
            Ok(rc) => rc,
            Err(_) => {
                crate::log_error!("the microphone stopped after an internal error");
                1
            }
        },
        Err(e) => {
            crate::log_error!("cannot start the microphone thread: {e}");
            1
        }
    };
    RUN_GEN.fetch_add(1, Ordering::SeqCst);
    rc
}

fn run_mode_on_thread(o: &Options, mode: Mode) -> i32 {
    let com = unsafe {
        let mut wsa = WSADATA::default();
        WSAStartup(0x0202, &mut wsa);
        CoInitializeEx(None, COINIT_MULTITHREADED).is_ok()
    };
    // lets a launcher without a console stop us
    let stop_event =
        unsafe { CreateEventW(None, true, false, PCWSTR(tetherly_windows::instance::wide("Local\\ContinuityMicrophone.Stop").as_ptr())) }
            .unwrap_or_default();
    if !stop_event.is_invalid() {
        unsafe {
            let _ = ResetEvent(stop_event);
        }
    }
    let rc = match mode {
        Mode::SelfTest(run) => run(o),
        Mode::ListDevices => list_devices_cmd(),
        Mode::ListOutputs => list_outputs_cmd(),
        Mode::Bench(run) => run(o),
        Mode::MeasureUsb => crate::measure_usb::run_measure_usb(o),
        Mode::SetupUsbEndpoints => crate::measure_usb::run_setup_usb_endpoints(o),
        Mode::Receiver => run_microphone(o, stop_event),
    };
    unsafe {
        if !stop_event.is_invalid() {
            let _ = CloseHandle(stop_event);
        }
        if com {
            CoUninitialize();
        }
        WSACleanup();
    }
    rc
}
