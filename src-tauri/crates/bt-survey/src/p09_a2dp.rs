//! Protocol 9: A2DP, phone as source and this PC as sink. AVDTP itself is out of reach (no
//! user-mode L2CAP): the tool attempts the closest calls, logs the errors and prints the
//! signalling catalogue as UNREACHABLE_ON_WINDOWS. Everything Windows mediates is dumped:
//! registry, the device node, the AudioPlaybackConnection open result, the hidden A2DP SNK
//! capture endpoint (format, state, peak meter, capture), audio sessions and link changes.
//! The opened connection is kept for protocol 10 and closed there.

use crate::coreaudio::{self, Val};
use crate::device::Phone;
use crate::log::{Ctx, Status};
use crate::util::Fail;
use crate::winrt::{hs, inspect_text, w, wait, wait_action};
use crate::{console, sdpdump, sock, sysinfo, Opts};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{AgileReference, HSTRING};
use windows::Devices::Bluetooth::BluetoothDevice;
use windows::Devices::Enumeration::DeviceInformation;
use windows::Media::Audio::{AudioPlaybackConnection, AudioPlaybackConnectionOpenResultStatus as OpenStatus, AudioPlaybackConnectionState};

static SHARED: Mutex<Option<(AgileReference<AudioPlaybackConnection>, String)>> = Mutex::new(None);

/// The connection protocol 9 opened, if still held: (connection, device id).
pub fn shared() -> Option<(AudioPlaybackConnection, String)> {
    let g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().and_then(|(a, id)| a.resolve().ok().map(|c| (c, id.clone())))
}

pub fn store_shared(c: &AudioPlaybackConnection, id: &str) {
    if let Ok(a) = AgileReference::new(c) {
        *SHARED.lock().unwrap_or_else(|e| e.into_inner()) = Some((a, id.to_string()));
    }
}

/// Closes and forgets the shared connection, logging the Close result.
pub fn close_shared(ctx: Ctx) {
    let taken = SHARED.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some((a, _)) = taken {
        if let Ok(c) = a.resolve() {
            match c.Close() {
                Ok(()) => ctx.ok("teardown", "AudioPlaybackConnection.Close", &[], "closed"),
                Err(e) => ctx.fail("teardown", "AudioPlaybackConnection.Close (E_ACCESSDENIED is a known desktop quirk)", &Fail::hr(&e)),
            }
        }
    }
}

pub fn open_status_name(s: OpenStatus) -> &'static str {
    match s {
        OpenStatus::Success => "Success (0)",
        OpenStatus::RequestTimedOut => "RequestTimedOut (1)",
        OpenStatus::DeniedBySystem => "DeniedBySystem (2)",
        OpenStatus::UnknownFailure => "UnknownFailure (3)",
        _ => "unknown",
    }
}

pub const AVDTP_SIGNALS: &[(u8, &str, &str)] = &[
    (0x01, "DISCOVER", "list stream endpoints (SEID, in use, media type, SEP type)"),
    (0x02, "GET_CAPABILITIES", "ACP SEID; expect MEDIA_TRANSPORT and MEDIA_CODEC (SBC 4 bytes / AAC 6 bytes)"),
    (0x0C, "GET_ALL_CAPABILITIES", "ACP SEID; adds DELAY_REPORTING 0x08 on AVDTP 1.3"),
    (0x03, "SET_CONFIGURATION", "ACP SEID, INT SEID, MEDIA_TRANSPORT, MEDIA_CODEC SBC 44.1 kHz stereo 16 blocks 8 subbands loudness bitpool 2..53"),
    (0x04, "GET_CONFIGURATION", "ACP SEID"),
    (0x05, "RECONFIGURE", "ACP SEID with a new codec element"),
    (0x06, "OPEN", "ACP SEID"),
    (0x07, "START", "ACP SEID"),
    (0x08, "CLOSE", "ACP SEID"),
    (0x09, "SUSPEND", "ACP SEID"),
    (0x0A, "ABORT", "ACP SEID"),
    (0x0B, "SECURITY_CONTROL", "ACP SEID, content protection data (SCMS-T 0x0002)"),
    (0x0D, "DELAYREPORT", "ACP SEID, delay u16 in 1/10 ms"),
];

fn registry(ctx: Ctx) {
    let base = r"SYSTEM\CurrentControlSet\Control\Bluetooth\Audio";
    for (k, v) in [
        (r"A2dp\Sink", "Enabled"),
        (r"A2dp\Source", "Enabled"),
        (r"AVRCP\CT", "DisableAbsoluteVolume"),
        (r"Hfp\AudioGateway", "Enabled"),
        (r"Hfp\AudioGateway", "RfcommServerChannel"),
        (r"Hfp\HandsFree", "Enabled"),
        (r"Hfp\HandsFree", "RfcommServerChannel"),
    ] {
        let path = format!("{base}\\{k}");
        match sysinfo::reg_dword(&path, v) {
            Ok(x) => {
                ctx.ok("registry", &format!("HKLM\\{path}\\{v} (read only)"), &[], &x.to_string());
                if k == r"A2dp\Sink" && x == 0 {
                    ctx.say("Warning: the A2DP sink is disabled in the registry.");
                }
            }
            Err(f) => ctx.fail("registry", &format!("HKLM\\{path}\\{v}"), &f),
        }
    }
}

fn avdtp_attempts(ctx: Ctx, phone: &Phone) {
    if phone.addr == 0 {
        return;
    }
    sdpdump::live(ctx, "sdp", phone, 0x110A);
    let r = sock::l2cap_connect(phone.addr, 0x0019, Duration::from_secs(10));
    match r {
        Ok(()) => ctx.ok("avdtp", "L2CAP connect to AVDTP PSM 0x0019", &[], "unexpectedly connected"),
        Err(f) => ctx.fail("avdtp", "socket(AF_BTH, SOCK_STREAM, BTHPROTO_L2CAP) then connect PSM 0x0019", &f),
    }
    match sock::try_socket(sock::sock_seqpacket(), sock::L2CAP) {
        Ok(()) => ctx.ok("avdtp", "socket(AF_BTH, SOCK_SEQPACKET, BTHPROTO_L2CAP)", &[], "created"),
        Err(f) => ctx.fail("avdtp", "socket(AF_BTH, SOCK_SEQPACKET, BTHPROTO_L2CAP)", &f),
    }
    match sock::BtSock::connect(phone.addr, Some(0x0000110A_0000_1000_8000_00805F9B34FB), 0, Duration::from_secs(15), false) {
        Ok(_) => ctx.ok("avdtp", "RFCOMM connect to Audio Source 0x110A", &[], "unexpectedly connected"),
        Err(f) => ctx.fail("avdtp", "RFCOMM connect to Audio Source 0x110A (A2DP is L2CAP only)", &f),
    }
    for (id, n, p) in AVDTP_SIGNALS {
        ctx.unreachable("avdtp", &format!("AVDTP 0x{id:02X} {n}: {p}"), "AVDTP runs on L2CAP PSM 0x0019; Windows user mode has no L2CAP sockets and BthA2dp.sys owns the channel");
    }
    ctx.unreachable("codec", "negotiated SBC parameters (bitpool, blocks, subbands, channel mode, allocation, bitrate), delay report", "visible only in an elevated ETW session (Microsoft.Windows.Bluetooth.Telemetry.BthA2dp AvdtpSetConfigInfo) or an HCI trace");
    ctx.skip("etw", "the optional --etw step of the note (elevated real-time TDH consumer) is not part of this tool");
    ctx.say("Codec: SBC (the Windows sink role is SBC-only per BthA2dp.sys strings); AAC and aptX are source-role only.");
}

fn snk_endpoint(ctx: Ctx, phone: &Phone, log: bool) -> Option<coreaudio::Endpoint> {
    let eps = match coreaudio::endpoints(true) {
        Ok(v) => v,
        Err(f) => {
            ctx.fail("endpoint", "EnumAudioEndpoints(eCapture, DEVICE_STATEMASK_ALL)", &f);
            return None;
        }
    };
    let addr = phone.addr_hex().to_lowercase();
    let mut found = None;
    for e in eps {
        let ifname = e.store.as_ref().map(|s| coreaudio::prop(s, coreaudio::IF_FRIENDLY).text()).unwrap_or_default();
        let ifpath = e.store.as_ref().map(|s| coreaudio::prop(s, coreaudio::IF_PATH).text()).unwrap_or_default().to_lowercase();
        let is_snk = ifname.contains("A2DP SNK") || (ifpath.contains("0000110a") && (addr.is_empty() || ifpath.contains(&addr)));
        if !is_snk {
            continue;
        }
        let mine = ifpath.contains(&addr) || ifname.contains(&phone.name);
        if log {
            let s = e.store.as_ref();
            let fmt = s.map(|s| coreaudio::prop(s, coreaudio::DEVICE_FORMAT));
            let oem = s.map(|s| coreaudio::prop(s, coreaudio::OEM_FORMAT));
            let fmt_t = match &fmt {
                Some(Val::Blob(b)) => coreaudio::waveformat_text(b),
                Some(v) => v.text(),
                None => "no property store".into(),
            };
            let oem_t = match &oem {
                Some(Val::Blob(b)) => coreaudio::waveformat_text(b),
                Some(v) => v.text(),
                None => String::new(),
            };
            ctx.ok(
                "endpoint",
                &format!("capture endpoint {ifname}{}", if mine { " (this phone)" } else { "" }),
                &[],
                &format!(
                    "id {} state {} ({}) DeviceFormat [{fmt_t}] OEM format [{oem_t}] period {} hidden flag {} KS path {}",
                    e.id,
                    e.state,
                    coreaudio::state_name(e.state),
                    s.map(|s| coreaudio::prop(s, coreaudio::OEM_PERIOD).text()).unwrap_or_default(),
                    s.map(|s| coreaudio::prop(s, coreaudio::HIDE_FLAG).text()).unwrap_or_default(),
                    s.map(|s| coreaudio::prop(s, coreaudio::KS_PATH).text()).unwrap_or_default()
                ),
            );
        }
        if mine || found.is_none() {
            found = Some(e);
        }
    }
    if found.is_none() && log {
        ctx.say("WARN no_snk_endpoint_yet: the A2DP SNK capture endpoint is created on the first connection.");
    }
    found
}

fn hf_audio_active(phone: &Phone) -> Option<bool> {
    let eps = coreaudio::endpoints(false).ok()?;
    let e = eps.into_iter().find(|e| e.name.contains("Hands-Free") && e.name.contains(&phone.name))?;
    Some(e.state == 1)
}

pub fn run(ctx: Ctx, phone: &Phone, opts: &Opts) {
    // phase 0
    ctx.say(&format!("Windows {}", sysinfo::windows_version()));
    let present = bluetooth::com::api_type_present("Windows.Media.Audio.AudioPlaybackConnection");
    ctx.ok("env", "ApiInformation.IsTypePresent(Windows.Media.Audio.AudioPlaybackConnection)", &[], &present.to_string());
    registry(ctx);
    avdtp_attempts(ctx, phone);

    // phase 1
    let sel = match w("AudioPlaybackConnection::GetDeviceSelector", AudioPlaybackConnection::GetDeviceSelector()) {
        Ok(s) => s,
        Err(f) => {
            ctx.fail("discover", "AudioPlaybackConnection::GetDeviceSelector", &f);
            ctx.set_status(Status::Unavailable, "AudioPlaybackConnection unavailable");
            return;
        }
    };
    ctx.ok("discover", "AudioPlaybackConnection::GetDeviceSelector", &[], &sel.to_string());
    let keys = ["System.Devices.Aep.DeviceAddress", "System.Devices.Aep.IsConnected", "System.Devices.Aep.ProtocolId", "System.ItemNameDisplay"];
    let props: windows_collections::IIterable<HSTRING> = keys.iter().map(|k| hs(k)).collect::<Vec<_>>().into();
    let devs: Vec<DeviceInformation> = match w("FindAllAsync", DeviceInformation::FindAllAsyncAqsFilterAndAdditionalProperties(&sel, &props)).and_then(|op| wait(op, Duration::from_secs(20), "FindAllAsync")) {
        Ok(c) => c.into_iter().collect(),
        Err(f) => {
            ctx.fail("discover", "DeviceInformation::FindAllAsync(A2DP source selector)", &f);
            vec![]
        }
    };
    let addr = phone.addr_hex().to_lowercase();
    let mut pick: Option<String> = None;
    for d in &devs {
        let id = d.Id().map(|h| h.to_string()).unwrap_or_default();
        let name = d.Name().map(|h| h.to_string()).unwrap_or_default();
        let p = d.Properties().ok();
        let vals: Vec<String> = keys.iter().map(|k| format!("{k}={}", p.as_ref().and_then(|m| m.Lookup(&hs(k)).ok()).map(|v| inspect_text(&v)).unwrap_or_else(|| "absent".into()))).collect();
        let dev_addr = vals[0].to_lowercase().replace(':', "");
        let mine = (!addr.is_empty() && dev_addr.contains(&addr)) || name == phone.name || id.to_lowercase().replace(':', "").contains(&addr);
        ctx.ok("discover", &format!("A2DP source device {name:?}{}", if mine { " (this phone)" } else { "" }), &[], &format!("id {id}; {}", vals.join("; ")));
        if mine && pick.is_none() {
            pick = Some(id);
        }
    }
    if phone.addr != 0 {
        for n in sysinfo::find_ids("BTHENUM", &["{0000110A-", &phone.addr_hex()]) {
            ctx.ok("devnode", &n, &[], &sysinfo::devnode_status(&n).map(|(s, p)| format!("status 0x{s:X} problem {p}")).unwrap_or_else(|f| f.to_string()));
            for (k, v) in sysinfo::node_props(&n) {
                crate::log::line(&format!("              {k} = {v}"));
            }
        }
    }
    let (ltx, lrx) = mpsc::channel::<String>();
    let mut conn_tok = None;
    if let Some(d) = &phone.classic {
        ctx.ok("link", "BluetoothDevice.ConnectionStatus", &[], crate::device::status_text(d.ConnectionStatus()));
        let tx = ltx.clone();
        conn_tok = d
            .ConnectionStatusChanged(&windows::Foundation::TypedEventHandler::<BluetoothDevice, windows_core::IInspectable>::new(move |d: windows::core::Ref<BluetoothDevice>, _| {
                if let Ok(d) = d.ok() {
                    let _ = tx.send(format!("link {}", crate::device::status_text(d.ConnectionStatus())));
                }
                Ok(())
            }))
            .ok();
    }
    let Some(id) = pick else {
        ctx.fail("discover", "the phone among A2DP source devices", &Fail::new("E_NO_DEVICE", "pair the iPhone first"));
        ctx.set_status(Status::Unavailable, "phone not offered as an A2DP source");
        return;
    };

    // phase 2
    let snk = snk_endpoint(ctx, phone, true);
    match coreaudio::default_render() {
        Ok(e) => {
            let f = e.store.as_ref().map(|s| match coreaudio::prop(s, coreaudio::DEVICE_FORMAT) {
                Val::Blob(b) => coreaudio::waveformat_text(&b),
                v => v.text(),
            });
            ctx.ok("endpoint", "default render endpoint", &[], &format!("{:?} state {} format [{}]", e.name, coreaudio::state_name(e.state), f.unwrap_or_default()));
        }
        Err(f) => ctx.fail("endpoint", "default render endpoint", &f),
    }

    // phase 3
    console::stall("On the iPhone: Settings > Bluetooth, make sure this PC shows Connected (tap it if not).");
    let conn = match w("AudioPlaybackConnection::TryCreateFromId", AudioPlaybackConnection::TryCreateFromId(&hs(&id))) {
        Ok(c) => c,
        Err(f) => {
            ctx.fail("open", "AudioPlaybackConnection::TryCreateFromId", &Fail::new("E_TRYCREATE_NULL", f.msg));
            ctx.set_status(Status::Unavailable, "TryCreateFromId returned null");
            return;
        }
    };
    ctx.ok("open", "AudioPlaybackConnection::TryCreateFromId", &[], &format!("DeviceId {:?} State {:?}", conn.DeviceId().map(|h| h.to_string()).unwrap_or_default(), conn.State().map(|s| s.0).ok()));
    let stx = ltx.clone();
    let state_tok = conn.StateChanged(&windows::Foundation::TypedEventHandler::<AudioPlaybackConnection, windows_core::IInspectable>::new(move |c: windows::core::Ref<AudioPlaybackConnection>, _| {
        if let Ok(c) = c.ok() {
            let _ = stx.send(format!("STATE {}", if c.State() == Ok(AudioPlaybackConnectionState::Opened) { "Opened" } else { "Closed" }));
        }
        Ok(())
    }));
    let t0 = Instant::now();
    match w("StartAsync", conn.StartAsync()).and_then(|a| wait_action(a, Duration::from_secs(15), "StartAsync")) {
        Ok(()) => ctx.ok("open", "AudioPlaybackConnection.StartAsync", &[], &format!("{} ms", t0.elapsed().as_millis())),
        Err(f) => ctx.fail("open", "AudioPlaybackConnection.StartAsync (E_START)", &f),
    }
    let t1 = Instant::now();
    let opened = match w("OpenAsync", conn.OpenAsync()).and_then(|op| wait(op, Duration::from_secs(30), "OpenAsync (LocalTimeout 30 s)")) {
        Ok(r) => {
            let st = r.Status().unwrap_or(OpenStatus::UnknownFailure);
            let ext = r.ExtendedError().map(|h| h.0 as u32).unwrap_or(0);
            let txt = format!("status {} ext 0x{ext:08X} ({}) dur_ms {}", open_status_name(st), crate::util::hresult_name(ext).unwrap_or(""), t1.elapsed().as_millis());
            if st == OpenStatus::Success {
                ctx.ok("open", "AudioPlaybackConnection.OpenAsync", &[], &txt);
                true
            } else {
                ctx.fail("open", "AudioPlaybackConnection.OpenAsync", &Fail::new(format!("AudioPlaybackConnectionOpenResultStatus::{}", open_status_name(st)), txt));
                false
            }
        }
        Err(f) => {
            ctx.fail("open", "AudioPlaybackConnection.OpenAsync", &f);
            false
        }
    };
    store_shared(&conn, &id);

    // phase 4
    std::thread::sleep(Duration::from_millis(500));
    let snk = snk_endpoint(ctx, phone, true).or(snk);
    if let Some(e) = &snk {
        let fmt = e.store.as_ref().map(|s| coreaudio::prop(s, coreaudio::DEVICE_FORMAT));
        if let Some(Val::Blob(b)) = fmt {
            ctx.say(&format!("codec_proxy: SBC @ {} (from the SNK endpoint DeviceFormat)", coreaudio::waveformat_text(&b)));
        }
    }
    let meter = snk.as_ref().and_then(|e| ctx.check("meter", "Activate IAudioMeterInformation on the SNK endpoint", coreaudio::meter(&e.dev)));
    let render = coreaudio::default_render().ok();
    let list_sessions = |log: bool| -> Vec<coreaudio::Session> {
        let Some(r) = &render else { return vec![] };
        match coreaudio::sessions(&r.dev) {
            Ok(v) => {
                if log {
                    for s in &v {
                        ctx.ok(
                            "sessions",
                            &format!("audio session pid {}", s.pid),
                            &[],
                            &format!(
                                "state {} system {} name {:?} icon {:?} identifier {:?} instance {:?}{}",
                                coreaudio::session_state_name(s.state),
                                s.system,
                                s.name,
                                s.icon,
                                s.ident,
                                s.instance,
                                if crate::sysinfo::processes_matching("svchost").iter().any(|p| p.contains(&format!("pid {}", s.pid))) { " (svchost: the A2DP render path)" } else { "" }
                            ),
                        );
                    }
                }
                v
            }
            Err(f) => {
                if log {
                    ctx.fail("sessions", "IAudioSessionManager2 sessions on the default render endpoint", &f);
                }
                vec![]
            }
        }
    };
    let mut prev_states: Vec<(u32, String, i32)> = list_sessions(true).iter().map(|s| (s.pid, s.instance.clone(), s.state)).collect();

    // capture on a worker thread for the window
    let (ctx_tx, ctx_rx) = mpsc::channel::<String>();
    let cap_thread = snk.as_ref().filter(|e| e.state == 1).map(|e| {
        let id = e.id.clone();
        let secs = opts.window;
        std::thread::spawn(move || {
            bluetooth::com::ensure_mta();
            let r = coreaudio::capture(&id, secs, |fmt, st| {
                let rms = if st.samples > 0 { (st.sum_sq / st.samples as f64).sqrt() as f32 } else { 0.0 };
                let _ = ctx_tx.send(format!(
                    "capture: {} frames/s, peak {:.1} dBFS, RMS {:.1} dBFS, discontinuities {}, silent packets {} [{fmt}]",
                    st.frames,
                    coreaudio::dbfs(st.peak),
                    coreaudio::dbfs(rms),
                    st.discontinuities,
                    st.silent
                ));
            });
            if let Err(f) = r {
                let _ = ctx_tx.send(format!("capture failed: {f} (0x8889000A means the endpoint is in use; meters still work)"));
            }
        })
    });
    if cap_thread.is_none() {
        ctx.skip("capture", "the SNK endpoint is not ACTIVE, so no WASAPI capture");
    }

    let prompts = vec![
        (0, "On the iPhone: Control Center, long-press the audio card, tap the AirPlay/route icon and pick this PC".to_string()),
        (5, "Play music (Apple Music, any song)".to_string()),
        (35, "Pause for 5 s, then resume".to_string()),
    ];
    let mut win = console::Window::new(opts.window, "A2DP levels and state", prompts);
    let mut last_s = 0u64;
    let mut silent_since: Option<Instant> = None;
    let mut max_peak = -120.0f32;
    let mut active_s = 0u64;
    let mut suspends = 0;
    let mut reopened = false;
    let mut hf_prev = hf_audio_active(phone);
    while win.tick() {
        while let Ok(m) = lrx.try_recv() {
            ctx.ev("link", &[], &m);
            if (m == "STATE Closed" || m == "link Disconnected") && !reopened && opened {
                reopened = true;
                ctx.say("LINK_DROP: trying one re-open");
                match w("OpenAsync", conn.OpenAsync()).and_then(|op| wait(op, Duration::from_secs(30), "OpenAsync")) {
                    Ok(r) => ctx.ok("relink", "AudioPlaybackConnection.OpenAsync (re-open)", &[], open_status_name(r.Status().unwrap_or(OpenStatus::UnknownFailure))),
                    Err(f) => ctx.fail("relink", "AudioPlaybackConnection.OpenAsync (re-open)", &f),
                }
            }
        }
        while let Ok(m) = ctx_rx.try_recv() {
            crate::log::line(&format!("              {m}"));
        }
        std::thread::sleep(Duration::from_millis(100));
        if !win.second_passed(&mut last_s) {
            continue;
        }
        let (peak, chans) = meter.as_ref().and_then(|m| coreaudio::peaks(m).ok()).unwrap_or((0.0, vec![]));
        let db = coreaudio::dbfs(peak);
        max_peak = max_peak.max(db);
        let sess = list_sessions(false);
        let active = sess.iter().find(|s| s.state == 1);
        let sess_peak = active.and_then(|s| s.meter.as_ref()).and_then(|m| coreaudio::peaks(m).ok()).map(|p| coreaudio::dbfs(p.0)).unwrap_or(-120.0);
        let now_states: Vec<(u32, String, i32)> = sess.iter().map(|s| (s.pid, s.instance.clone(), s.state)).collect();
        for (pid, inst, st) in &now_states {
            let before = prev_states.iter().find(|(p, i, _)| p == pid && i == inst).map(|x| x.2);
            if before != Some(*st) {
                let what = match (before, *st) {
                    (Some(1), 0) => {
                        suspends += 1;
                        "SUSPENDED"
                    }
                    (Some(0), 1) => "RESUMED",
                    (None, _) => "new session",
                    _ => "state change",
                };
                ctx.ev("session", &[], &format!("{what}: pid {pid} -> {}", coreaudio::session_state_name(*st)));
            }
        }
        prev_states = now_states;
        let link = phone.classic.as_ref().map(|d| crate::device::status_text(d.ConnectionStatus())).unwrap_or("unknown");
        let cstate = if conn.State() == Ok(AudioPlaybackConnectionState::Opened) { "Opened" } else { "Closed" };
        if db > -90.0 {
            active_s += 1;
            silent_since = None;
        } else if cstate == "Opened" {
            let s = silent_since.get_or_insert_with(Instant::now);
            if s.elapsed() >= Duration::from_secs(10) {
                ctx.ev("detector", &[], "NO_ROUTE: Opened but silent for 10 s. On the iPhone pick this PC as the audio output (Control Center > AirPlay icon).");
                silent_since = Some(Instant::now());
            }
        }
        let hf = hf_audio_active(phone);
        if hf != hf_prev {
            ctx.ev("detector", &[], &format!("HFP_TAKEOVER check: Hands-Free audio endpoint active {hf:?}"));
            hf_prev = hf;
        }
        crate::log::line(&format!(
            "              T+{:>5} LEVEL ep_peak={db:.1}dBFS channels=[{}] sess_peak={sess_peak:.1}dBFS sess_state={} conn={cstate} link={link}",
            win.elapsed().as_millis(),
            chans.iter().map(|c| format!("{:.1}", coreaudio::dbfs(*c))).collect::<Vec<_>>().join(","),
            active.map(|s| coreaudio::session_state_name(s.state)).unwrap_or("none")
        ));
    }
    if let Some(t) = cap_thread {
        // the capture ends on its own when its time is up; do not wait longer than that
        if win.ended_early {
            ctx.say("Window ended early; the capture thread finishes in the background within the window length.");
        } else {
            let _ = t.join();
        }
    }
    while let Ok(m) = ctx_rx.try_recv() {
        crate::log::line(&format!("              {m}"));
    }
    if let Ok(t) = state_tok {
        let _ = conn.RemoveStateChanged(t);
    }
    if let (Some(d), Some(t)) = (&phone.classic, conn_tok) {
        let _ = d.RemoveConnectionStatusChanged(t);
    }
    let result = if !opened {
        "FAIL(open)"
    } else if active_s == 0 {
        "NO_ROUTE"
    } else {
        "PASS"
    };
    ctx.say(&format!(
        "SUMMARY device={} addr={} open={opened} codec=SBC(sink SBC-only) active_s={active_s} suspends={suspends} max_peak={max_peak:.1}dBFS result={result}. The connection stays open for protocol 10.",
        phone.name,
        phone.addr_text()
    ));
    match result {
        "PASS" => ctx.set_status(Status::Available, "opened and audio measured"),
        "NO_ROUTE" => ctx.set_status(Status::Partial, "opened, but no audio was routed to the PC"),
        _ => ctx.set_status(Status::Partial, "AudioPlaybackConnection did not open; AVDTP unreachable"),
    }
}
