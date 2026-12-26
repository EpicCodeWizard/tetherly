//! The camera command: open the camera's channels through the data link, create both cameras,
//! stream until stopped. Which transport carries them is the link's business, not the camera's.

use crate::demand::{self, Last};
use crate::env_check::{apple_usb_driver_hint, check_environment, check_gpu};
use crate::link::{self, LinkStream};
use crate::lockdown;
use crate::log::quit;
use crate::net_guard;
use crate::options::Options;
use crate::pipeline::Pipeline;
use crate::recover;
use crate::sideband::{DeviceHello, Sideband};
use crate::tuning::{Boosts, setup_process};
use crate::usbmux;
use crate::vcam::{DS_SUFFIX, DsCamera, MF_SUFFIX, MfCamera};
use camera_ipc::qpc;
use datalink::{ChannelStatus, Event, Link, OpenError, Priority};
use std::sync::Arc;
use std::sync::atomic::Ordering::*;
use std::time::Duration;
use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};
use tokio::sync::watch;

enum ConnectError {
    Open(OpenError),
    Other(String),
    Quit,
}

impl ConnectError {
    fn text(&self) -> String {
        match self {
            ConnectError::Open(e) => link::open_error_text(e),
            ConnectError::Other(e) => e.clone(),
            ConnectError::Quit => "stopped".into(),
        }
    }
}

type Connected = (LinkStream, DeviceHello, Vec<watch::Receiver<ChannelStatus>>);

/// Sideband first (its Hello names the format), then video. `hello_wait` bounds the wait for
/// Hello (a reconnect); None waits until the phone's camera is on.
fn connect_phone(sb: &Sideband, waiting_logged: &mut bool, hello_wait: Option<Duration>) -> Result<Connected, ConnectError> {
    let side = link::open(Priority::Interactive).map_err(ConnectError::Open)?;
    // the phone holds the channel until its camera is on, then sends Hello; the wait only
    // wakes to notice a stop
    let t0 = qpc::now();
    loop {
        match side.wait_readable(Duration::from_millis(250)) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => return Err(ConnectError::Other(e.to_string())),
        }
        if quit() {
            return Err(ConnectError::Quit);
        }
        if let Some(w) = hello_wait
            && qpc::ticks_to_us((qpc::now() - t0) as i64) >= w.as_micros() as f64
        {
            return Err(ConnectError::Other(format!("the phone did not answer on the camera channel within {} s", w.as_secs())));
        }
        if !*waiting_logged {
            info!(
                "waiting for the camera on the phone (turn on Camera in the Tetherly app; it can then go to the background in PiP). Ctrl+C to quit."
            );
            *waiting_logged = true;
        }
    }
    let side_status = side.status_watch();
    let hello = sb.handshake(Box::new(side), 5000).map_err(ConnectError::Other)?;
    let video = link::open(Priority::Realtime).map_err(ConnectError::Open)?;
    let status = vec![side_status, video.status_watch()];
    Ok((video, hello, status))
}

/// While it lives, the camera console's quit flag also wakes the pipeline's run loop.
struct StopWake;

impl StopWake {
    fn set(p: &Arc<Pipeline>) -> StopWake {
        let p = p.clone();
        logging::console::CAMERA.set_quit_waker(Some(Arc::new(move || p.wake.notify_one())));
        StopWake
    }
}

impl Drop for StopWake {
    fn drop(&mut self) {
        logging::console::CAMERA.set_quit_waker(None);
    }
}

fn relevant(e: &Event) -> bool {
    matches!(e, Event::Active { .. } | Event::Up { .. } | Event::Availability { .. })
}

/// Blocks until the link changes in a way that may let the camera open; false on stop.
fn wait_link(events: &mut broadcast::Receiver<Event>) -> bool {
    loop {
        if quit() {
            return false;
        }
        // the timeout only lets a stop through; the link's events wake this at once
        match Link::global().runtime().block_on(async { tokio::time::timeout(Duration::from_millis(250), events.recv()).await }) {
            Ok(Ok(e)) if relevant(&e) => return true,
            Ok(Ok(_)) | Err(_) => {}
            Ok(Err(RecvError::Lagged(_))) => return true,
            Ok(Err(RecvError::Closed)) => return false,
        }
    }
}

/// The run loop's 100 ms tick, cut short when the stream ends or, while `reconnecting`, when the
/// link changes; true for a link change.
fn wait_tick(p: &Pipeline, events: &mut broadcast::Receiver<Event>, reconnecting: bool) -> bool {
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    Link::global().runtime().block_on(async {
        let mut tick = std::pin::pin!(tokio::time::sleep(Duration::from_millis(100)));
        let mut woke = std::pin::pin!(p.wake.notified());
        loop {
            // kept across polls: a dropped recv would drop its wake-up
            let mut r = std::pin::pin!(events.recv());
            let ev = poll_fn(|cx| {
                if tick.as_mut().poll(cx).is_ready() || woke.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(None);
                }
                if !reconnecting {
                    return Poll::Pending;
                }
                r.as_mut().poll(cx).map(Some)
            })
            .await;
            match ev {
                None => return false,
                Some(Ok(e)) if relevant(&e) => return true,
                Some(Ok(_)) => {}
                Some(Err(RecvError::Lagged(_))) => return true,
                Some(Err(RecvError::Closed)) => {
                    tick.as_mut().await;
                    return false;
                }
            }
        }
    })
}

/// Without blocking: did the link change since the last look.
fn link_changed(events: &mut broadcast::Receiver<Event>) -> bool {
    let mut changed = false;
    loop {
        match events.try_recv() {
            Ok(e) => changed |= relevant(&e),
            Err(TryRecvError::Lagged(_)) => changed = true,
            Err(TryRecvError::Empty | TryRecvError::Closed) => return changed,
        }
    }
}

fn request_profile(o: &Options, h: &DeviceHello, sb: &Sideband) {
    let Some(v) = o.phone_profile.wire() else {
        return;
    };
    if h.caps & crate::sideband::CAP_SET_PROFILE == 0 {
        info!(
            "the phone app does not take profile requests; it streams its own setting ({})",
            h.profile_label()
        );
        return;
    }
    if v == 2 && h.caps & crate::sideband::CAP_HEVC == 0 {
        warn!("the phone reports no hardware HEVC encoder; it will stream low latency H.264");
    }
    if sb.request_profile(v) {
        info!(
            "asked the phone for the {} profile",
            match v {
                1 => "low latency",
                2 => "low latency HEVC",
                3 => "standard",
                _ => "phone's own",
            }
        );
    }
}

/// Kept for the next on-demand start, which creates the cameras before asking the phone.
fn remember(o: &Options, name: &str, h: &DeviceHello) {
    if o.on_demand && o.name_override.is_empty() && h.width != 0 && h.height != 0 {
        Last {
            name: name.to_string(),
            w: h.width,
            h: h.height,
            fps_num: if h.fps_num != 0 { h.fps_num } else { 60 },
            fps_den: if h.fps_den != 0 { h.fps_den } else { 1 },
        }
        .save();
    }
}

fn resolve_name(o: &Options, h: &DeviceHello) -> String {
    if !o.name_override.is_empty() {
        return o.name_override.clone();
    }
    if h.device_name.is_empty() {
        warn!("no device name from the sideband; the cameras are named \"iPhone\"");
        return "iPhone".into();
    }
    h.device_name.clone()
}

pub fn list_devices_cmd() -> i32 {
    let devs = match usbmux::CLIENT.list_devices() {
        Ok(d) => d,
        Err(e) => {
            error!("{e}");
            return 1;
        }
    };
    if devs.is_empty() {
        info!("no devices attached");
        let h = apple_usb_driver_hint();
        if !h.is_empty() {
            error!("{h}");
        }
    }
    for d in &devs {
        let name = if d.is_usb() {
            lockdown::query_device_name(&usbmux::CLIENT, d.device_id).unwrap_or_default()
        } else {
            String::new()
        };
        info!(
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

pub fn run_camera(o: &Options) -> i32 {
    let replay = !o.replay_path.is_empty();
    // the data link brings the phone up; the camera needs no Apple service of its own
    let env = check_environment(o, false);
    if !env.ok {
        error!("environment check failed; see above");
        return 1;
    }
    let (_process_guards, process_line) = setup_process(o);
    info!("Process: {process_line}");
    let mut boosts = Boosts::default();
    for l in boosts.refresh(!replay && o.amds_boost, o.frame_server_boost) {
        info!("{l}");
    }
    let mut next_boost_check = 0u64;

    let p = match Pipeline::new(o) {
        Ok(p) => p,
        Err(e) => {
            error!("pipeline init: {e}");
            return 1;
        }
    };
    // a stop ends the run loop's wait now, not at its next 100 ms tick
    let _stop_wake = StopWake::set(&p);
    if check_gpu(o).is_err() {
        error!("environment check failed; see above");
        p.stop();
        return 1;
    }
    info!("Arena: {}", p.arena_info);
    if !o.no_ds {
        info!("IPC: {}", p.publisher_info);
    }
    info!(
        "Readback: {} (--copy {})",
        p.decoder.copy_path_name(),
        if o.copy_mode == crate::options::CopyMode::Linear {
            "linear"
        } else {
            "2d"
        }
    );
    info!("H.264 parse: {}", p.decoder.h264_parser_name());
    info!(
        "Threads: {}; hand-offs {}; MMCSS {}",
        p.plan_report,
        if o.spin_stages { "spin" } else { "block" },
        if o.mmcss {
            "on (blocking threads)"
        } else {
            "off"
        }
    );

    let mut sb = Arc::new(Sideband::new());
    let name;
    let (mut w, mut h, mut fps_num, mut fps_den) = (0u32, 0u32, 60u32, 1u32);
    let mut video: Option<LinkStream> = None;
    let mut status: Vec<watch::Receiver<ChannelStatus>> = Vec::new();
    let mut events = Link::global().events();
    let mut waiting_logged = false;
    // on demand with a known phone: the cameras come up now, the phone only when an app reads
    let cached = if o.on_demand && !replay { Last::load() } else { None };
    if replay {
        name = o.name_override.clone();
    } else if let Some(l) = &cached {
        name = if o.name_override.is_empty() { l.name.clone() } else { o.name_override.clone() };
        (w, h, fps_num, fps_den) = (l.w, l.h, l.fps_num, l.fps_den);
        info!(
            "on demand: cameras ready as \"{name}\" {w}x{h}; the phone streams only while an app reads them (linger {:.0} s)",
            o.linger_s
        );
        if !o.no_ds {
            p.publisher.preregister(p.publisher.ds(), w, h);
        }
    } else {
        let mut last_err = String::new();
        let hello = loop {
            match connect_phone(&sb, &mut waiting_logged, None) {
                Ok((v, hello, st)) => {
                    video = Some(v);
                    status = st;
                    break hello;
                }
                Err(ConnectError::Quit) => {
                    p.stop();
                    return 1;
                }
                Err(e) => {
                    let m = e.text();
                    if m != last_err {
                        warn!("{m}; the camera starts when the phone is reachable");
                        last_err = m;
                    }
                    sb = Arc::new(Sideband::new());
                    if !wait_link(&mut events) {
                        p.stop();
                        return 1;
                    }
                }
            }
        };
        info!(
            "Hello: protocol {}, \"{}\", {} {} level {}.{}, {}x{} @ {}/{}, ~{} slices/frame, slices {}",
            hello.protocol_version,
            hello.device_name,
            hello.codec,
            hello.profile,
            hello.level / 10,
            hello.level % 10,
            hello.width,
            hello.height,
            hello.fps_num,
            hello.fps_den,
            hello.slices_per_frame,
            if hello.slices_progressive {
                "PROGRESSIVE (multiple encoder callbacks per frame)"
            } else {
                "not progressive (one callback per frame)"
            }
        );
        if hello.caps != 0 {
            info!("phone profile: {}", hello.profile_label());
        }
        request_profile(o, &hello, &sb);
        name = resolve_name(o, &hello);
        remember(o, &name, &hello);
        p.set_hevc(hello.codec == "hevc");
        w = hello.width;
        h = hello.height;
        fps_num = if hello.fps_num != 0 {
            hello.fps_num
        } else {
            60
        };
        fps_den = if hello.fps_den != 0 { hello.fps_den } else { 1 };
        if w != 0
            && h != 0
            && !p.is_hevc()
            && let Err(e) = p.decoder.precreate(w, h)
        {
            warn!("{e}");
        }
        if !o.no_ds {
            p.publisher.preregister(p.publisher.ds(), w, h);
        }
    }
    if replay {
        if let Err(e) = p.start_replay() {
            error!("{e}");
            p.stop();
            return 1;
        }
        let sps = p.replay_sps();
        w = sps.width;
        h = sps.height;
        fps_num = (p.replay_fps() * 1000.0 + 0.5) as u32;
        fps_den = 1000;
        if fps_num % 1000 == 0 {
            fps_num /= 1000;
            fps_den = 1;
        }
    } else if let Some(v) = video.take() {
        if let Err(e) = p.start_stream(v) {
            error!("{e}");
            p.stop();
            return 1;
        }
        sb.start(p.clone());
        link_changed(&mut events);
    }
    // the receive side exists once the phone was reached; before that a connect starts it
    let mut started = !replay && cached.is_none();
    let mut idle = !replay && !started;
    // while the phone is meant to stream, the link treats its path as carrying the camera, also
    // between one channel ending and the next opening: no speed test cuts into a reopen
    let mut hold = started.then(|| Link::global().hold_realtime(link::SERVICE));
    let mut last_read = qpc::now();
    p.publisher.set_format(w, h, fps_num, fps_den);

    let mut mf = MfCamera::default();
    let mut ds = DsCamera::default();
    // test hook: publish without creating or registering cameras
    let no_cameras = std::env::var_os("CAMERAFY_TEST_NO_CAMERAS").is_some();
    if !o.no_ds && !no_cameras {
        let n = format!("{name}{DS_SUFFIX}");
        match ds.create(&n, o.ds_per_user) {
            Ok(()) => info!("DirectShow camera: \"{n}\""),
            Err(e) => error!("DirectShow camera: {e}"),
        }
    }
    let mut mf_up = false;
    if !o.no_mf && !no_cameras {
        let n = format!("{name}{MF_SUFFIX}");
        match mf.create(&n) {
            Ok(()) => {
                mf_up = true;
                info!("Media Foundation camera: \"{n}\"  {}", mf.symbolic_link)
            }
            Err(e) => error!("Media Foundation camera: {e}"),
        }
    }
    if o.preview {
        info!("preview is not available in this build");
    }

    // below Windows 11 only the DirectShow camera exists
    let mf_name = if mf_up || no_cameras { format!(" \"{name}{MF_SUFFIX}\"") } else { String::new() };
    crate::log::ready(&format!("\"{name}{DS_SUFFIX}\"{mf_name} {w}x{h}"));

    let mut rec = net_guard::Recorder::default();
    let t0 = qpc::now();
    let (mut last_w, mut last_h) = (w, h);
    let mut reconnecting = false;
    let mut retry_now = false;
    let mut last_err = String::new();
    let mut lost_qpc = 0u64;
    let (mut last_au_count, mut last_au_change, mut paused_since) = (0u64, qpc::now(), 0u64);
    let mut phone_said_paused = false;
    let (mut seen_fc, mut fc_qpc, mut idrs_at_fc) = (0u64, 0u64, 0u64);
    let mut idr_requested = false;
    let mut last_try = 0u64;
    let secs = |a: u64| qpc::ticks_to_us((qpc::now() - a) as i64) / 1e6;
    let mut exit_code = 0;
    while !quit() {
        if wait_tick(&p, &mut events, reconnecting) {
            retry_now = true;
        }
        if p.worker_panicked() {
            error!("a worker thread panicked; stopping");
            exit_code = 1;
            break;
        }
        if o.verify_no_network {
            rec.sample(&usbmux::net_policy());
            if secs(t0) > 10.0 {
                break;
            }
        }
        if o.duration_s > 0.0 && secs(t0) > o.duration_s {
            break;
        }
        // the cameras keep their advertised size; NVDEC scales into it
        let ds_ = p.decoder.stats();
        let (nw, nh) = (
            ds_.native_width.load(Relaxed),
            ds_.native_height.load(Relaxed),
        );
        if nw != 0 && nh != 0 && (nw != last_w || nh != last_h) {
            let (ow, oh) = (ds_.width.load(Relaxed), ds_.height.load(Relaxed));
            if let Some(f) = sb.latest_format()
                && f.fps_num != 0
            {
                fps_num = f.fps_num;
                fps_den = f.fps_den;
                p.publisher.set_format(ow, oh, fps_num, fps_den);
            }
            if nw == ow && nh == oh {
                info!("phone format is {nw}x{nh} again: native, no scaling");
            } else {
                warn!(
                    "phone format changed to {nw}x{nh}; the cameras stay {ow}x{oh} (scaled on the GPU, centre crop if the aspect ratio differs). Restart camera to switch the cameras to {nw}x{nh}."
                );
            }
            last_w = nw;
            last_h = nh;
        }
        // the Frame Server starts only when an app opens a camera: re-check every 2 s
        if qpc::now() >= next_boost_check {
            next_boost_check = qpc::now() + qpc::us_to_ticks(2e6) as u64;
            for l in boosts.refresh(!replay && o.amds_boost, o.frame_server_boost) {
                info!("{l}");
            }
        }
        if replay {
            if p.source_ended() && !o.replay_loop {
                break;
            }
            continue;
        }
        if o.on_demand {
            let reading = demand::any_reader(&p.publisher);
            if reading {
                last_read = qpc::now();
            }
            let want = demand::wanted(reading, secs(last_read), o.linger_s);
            if !want && !idle {
                info!("no app is using the camera; the phone stops streaming until one opens it");
                sb.stop();
                p.drop_video();
                hold = None;
                idle = true;
                reconnecting = false;
                paused_since = 0;
                phone_said_paused = false;
                continue;
            }
            if idle {
                if !want {
                    continue;
                }
                info!("an app opened the camera; starting the phone's stream");
                idle = false;
                hold = Some(Link::global().hold_realtime(link::SERVICE));
                // into the reconnect path below, without its "lost the stream" warning
                reconnecting = true;
                retry_now = true;
                last_err.clear();
                lost_qpc = qpc::now();
            }
        }
        // a paused phone keeps the video socket open but silent; not an error
        let stalled;
        {
            let now = qpc::now();
            let st = p.assembler.stats();
            let aus = st.aus.load(Relaxed);
            let idrs = st.idrs.load(Relaxed);
            let fcs = sb.format_changes.load(Relaxed);
            if fcs < seen_fc {
                seen_fc = fcs;
            }
            if fcs > seen_fc {
                seen_fc = fcs;
                fc_qpc = now;
                idrs_at_fc = idrs;
                idr_requested = false;
                // the codec changes at an unknown byte: reconnect, the new Hello names it
                if let Some(f) = sb.latest_format()
                    && (f.codec == "hevc") != p.is_hevc()
                {
                    info!(
                        "phone switched the stream to {}; reconnecting",
                        if f.codec == "hevc" { "HEVC" } else { "H.264" }
                    );
                    sb.stop();
                    p.drop_video();
                }
            }
            if fc_qpc != 0 && !idr_requested && idrs == idrs_at_fc && secs(fc_qpc) > 3.0 {
                idr_requested = true;
                warn!("no IDR within 3 s of the phone's format change; requesting one");
                sb.request_idr(1);
            }
            // the phone app says so itself (iOS below 18 stops the camera in the background)
            let said = sb.phone_paused.load(Acquire);
            if said != phone_said_paused {
                phone_said_paused = said;
                if said {
                    let why = if sb.pause_reason.load(Relaxed) == crate::sideband::PAUSE_REASON_BACKGROUND {
                        "the app is in the background"
                    } else {
                        "reason not given"
                    };
                    warn!("camera paused on the phone ({why}); the cameras hold the last frame until it resumes");
                    if paused_since == 0 {
                        paused_since = now;
                    }
                } else {
                    info!("the phone app is back; the camera resumes with the next frame");
                    // its first frame gets the same time as after a connect
                    last_au_change = now;
                }
            }
            if aus != last_au_count {
                if paused_since != 0 {
                    info!("phone resumed after {:.1} s", secs(paused_since));
                }
                paused_since = 0;
                last_au_count = aus;
                last_au_change = now;
            } else if paused_since == 0
                && !said
                && aus != 0
                && !reconnecting
                && secs(last_au_change) > 1.5
                && (fc_qpc == 0 || secs(fc_qpc) > 3.0)
            {
                paused_since = last_au_change;
                warn!(
                    "camera paused on the phone (PiP closed, another app using the camera, or iOS throttling); the cameras hold the last frame until it resumes"
                );
            }
            // silent with no pause reported: the stream is gone whatever the channels say (the
            // cameras would repeat the last frame for good)
            let settling = fc_qpc != 0 && secs(fc_qpc) <= 3.0;
            stalled = started && !reconnecting && recover::stalled(secs(last_au_change), said, settling);
        }
        if reconnecting || stalled || p.source_ended() || !sb.connected() {
            if !reconnecting {
                let moved = status.iter().any(|s| *s.borrow() == ChannelStatus::Moved);
                if moved {
                    info!("the data link moved to another connection; reopening the camera channels");
                } else if stalled {
                    warn!(
                        "no frame from the phone for {:.0} s; reopening the camera channels",
                        secs(last_au_change)
                    );
                } else {
                    warn!("lost the phone's stream; cameras stay up, reconnecting when it returns");
                }
                reconnecting = true;
                // the loss is the event: reopen once now, then on every link change and every
                // few seconds until the phone streams again
                retry_now = true;
                last_err.clear();
                lost_qpc = qpc::now();
            }
            if !retry_now {
                retry_now = link_changed(&mut events) || recover::retry_due(secs(last_try));
            }
            if retry_now {
                retry_now = false;
                last_try = qpc::now();
                sb.stop();
                sb = Arc::new(Sideband::new());
                // after a stream ran, a phone that does not answer is tried again, not waited on
                let hello_wait = started.then_some(recover::HELLO_WAIT);
                match connect_phone(&sb, &mut waiting_logged, hello_wait).and_then(|(v, hello, st)| {
                    request_profile(o, &hello, &sb);
                    remember(o, if hello.device_name.is_empty() { &name } else { &hello.device_name }, &hello);
                    let hevc = hello.codec == "hevc";
                    if started {
                        p.reconnect(v, hevc)
                    } else {
                        p.set_hevc(hevc);
                        p.start_stream(v)
                    }
                    .map_err(ConnectError::Other)?;
                    Ok(st)
                }) {
                    Ok(st) => {
                        status = st;
                        started = true;
                        // the wait for the first frame is not a pause
                        last_au_change = qpc::now();
                        // what happened before this connect is no reason to reconnect later
                        link_changed(&mut events);
                        sb.start(p.clone());
                        reconnecting = false;
                        info!("phone reconnected after {:.1} s", secs(lost_qpc));
                    }
                    Err(ConnectError::Quit) => break,
                    Err(e) => {
                        let m = e.text();
                        if m != last_err {
                            warn!("{m} ({:.0} s since the stream was lost)", secs(lost_qpc));
                            last_err = m;
                        }
                    }
                }
            }
        }
    }

    info!("shutting down");
    drop(hold);
    ds.remove();
    // an app that has the camera open must not hold the stop
    if !mf.remove_within(Duration::from_millis(250)) {
        info!("an app still has the Media Foundation camera open; its removal goes on in the background");
    }
    sb.stop();
    p.stop();
    if o.verify_no_network {
        info!(
            "\n--verify-no-network: {} samples over ~10 s. Every socket this process held:",
            rec.samples
        );
        for s in &rec.seen {
            info!("  {s}");
        }
        if rec.violations.is_empty() {
            info!(
                "PASS: no socket other than 127.0.0.1 -> csmuxd's loopback port was ever held; no listeners, no UDP, no IPv6."
            );
        } else {
            error!("FAIL: violations:");
            for v in &rec.violations {
                error!("  {v}");
            }
        }
        let ad = net_guard::active_adapters();
        info!(
            "Network adapters up during the run: {}{}",
            ad.len(),
            if ad.is_empty() {
                " (all disabled: the network-disabled test condition)"
            } else {
                ""
            }
        );
        for a in &ad {
            info!("  {a}");
        }
    }
    if o.stats || o.verify_no_network {
        p.telemetry.print_full_table(&p);
    }
    if !replay {
        let mn = sb.ping.min_rtt_us.load(Relaxed);
        info!(
            "Sideband: {} FrameTiming, {} pings (min RTT {:.2} ms -> link one-way ~{:.2} ms), {} IDR requests",
            sb.frame_timings.load(Relaxed),
            sb.ping.count.load(Relaxed),
            mn as f64 / 1000.0,
            mn as f64 / 2000.0,
            sb.idr_requests.load(Relaxed)
        );
    }
    drop(boosts);
    if o.verify_no_network && !rec.violations.is_empty() {
        4
    } else {
        exit_code
    }
}
