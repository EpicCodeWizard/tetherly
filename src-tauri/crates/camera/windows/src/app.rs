//! The camera command: open the camera's channels through the data link, create both cameras,
//! stream until stopped. Which transport carries them is the link's business, not the camera's.

use crate::env_check::{apple_usb_driver_hint, check_environment};
use crate::link::{self, LinkStream};
use crate::lockdown;
use crate::log::quit;
use crate::net_guard;
use crate::options::Options;
use crate::pipeline::Pipeline;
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

/// Sideband first (its Hello names the format), then video, as over the old ports.
fn connect_phone(sb: &Sideband, waiting_logged: &mut bool) -> Result<Connected, ConnectError> {
    let side = link::open(Priority::Interactive).map_err(ConnectError::Open)?;
    // the phone holds the channel until its camera is on, then sends Hello; the wait only
    // wakes to notice a stop
    loop {
        match side.wait_readable(Duration::from_millis(250)) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => return Err(ConnectError::Other(e.to_string())),
        }
        if quit() {
            return Err(ConnectError::Quit);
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
    if replay {
        name = o.name_override.clone();
    } else {
        let mut last_err = String::new();
        let hello = loop {
            match connect_phone(&sb, &mut waiting_logged) {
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
    } else {
        if let Err(e) = p.start_stream(video.take().unwrap()) {
            error!("{e}");
            p.stop();
            return 1;
        }
        sb.start(p.clone());
        link_changed(&mut events);
    }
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
    let secs = |a: u64| qpc::ticks_to_us((qpc::now() - a) as i64) / 1e6;
    let mut exit_code = 0;
    while !quit() {
        std::thread::sleep(Duration::from_millis(100));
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
        // a paused phone keeps the video socket open but silent; not an error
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
        }
        if p.source_ended() || !sb.connected() {
            if !reconnecting {
                let moved = status.iter().any(|s| *s.borrow() == ChannelStatus::Moved);
                if moved {
                    info!("the data link moved to another connection; reopening the camera channels");
                } else {
                    warn!("lost the phone's stream; cameras stay up, reconnecting when it returns");
                }
                reconnecting = true;
                // the loss is the event: reopen once now, then once per link change
                retry_now = true;
                last_err.clear();
                lost_qpc = qpc::now();
            }
            if !retry_now {
                retry_now = link_changed(&mut events);
            }
            if retry_now {
                retry_now = false;
                sb.stop();
                sb = Arc::new(Sideband::new());
                match connect_phone(&sb, &mut waiting_logged).and_then(|(v, hello, st)| {
                    request_profile(o, &hello, &sb);
                    p.reconnect(v, hello.codec == "hevc").map_err(ConnectError::Other)?;
                    Ok(st)
                }) {
                    Ok(st) => {
                        status = st;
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
    ds.remove();
    mf.remove();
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
                "PASS: no socket other than 127.0.0.1 -> 127.0.0.1:27015 (AMDS loopback) was ever held; no listeners, no UDP, no IPv6."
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
