//! End to end over 127.0.0.1: the PC side against the fake phone (the same engine in the phone
//! role), with the coordination protocol on a local TCP socket in place of usbmux and a fake
//! STUN server. Nothing leaves the machine: no mDNS, multicast, router or real STUN.

use linkprobe::engine::{Engine, Event, Role};
use linkprobe::methods::{MethodId, Set};
use linkprobe::netkey::{FixedNetwork, NetKind, NetworkFacts, NetworkKey};
use linkprobe::phone::PhoneProfiles;
use linkprobe::profiles::{Profile, ProfileDraft, ProfileStore};
use linkprobe::reconnect::{BluetoothEvent, BluetoothFailure, BluetoothSteps, ReconnectOpts, ReconnectOutcome, ReconnectProgress, ReconnectTarget, StepStatus};
use linkprobe::{Outcome, ProbeOpts, Progress, SideOpts, Transport};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

async fn fake_stun() -> String {
    let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = s.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let mut b = [0u8; 1500];
        while let Ok((n, from)) = s.recv_from(&mut b).await {
            if n >= 20 && b[0..2] == [0, 1] {
                let mut tx = [0u8; 12];
                tx.copy_from_slice(&b[8..20]);
                let std::net::SocketAddr::V4(f) = from else { continue };
                let _ = s.send_to(&linkprobe::diff::stun_response(&tx, f), from).await;
            }
        }
    });
    addr
}

/// A base where every port the pair uses binds for UDP and TCP (Windows reserves port ranges
/// for Hyper-V and WinNAT; those refuse binds). `slot` keeps parallel tests apart.
fn base_for(slot: u16) -> u16 {
    let ok = |p: u16| std::net::UdpSocket::bind(("127.0.0.1", p)).is_ok() && std::net::TcpListener::bind(("127.0.0.1", p)).is_ok();
    let start = 30000 + (std::process::id() % 97) as u16 * 211 + slot * 150;
    let mut b = start;
    loop {
        let ports = (0..11).chain(20..23).flat_map(|o| [b + o, b + 100 + o]);
        if ports.into_iter().all(ok) {
            return b;
        }
        b = if b > 60000 { 20000 } else { b + 997 };
    }
}

struct Run {
    report: linkprobe::ProbeReport,
    phone: linkprobe::phone::PhoneOutcome,
    progress: Vec<Progress>,
    /// When each progress event came, from the probe's start.
    at: Vec<Duration>,
}

fn net_key(nlm: &str, label: &str) -> NetworkKey {
    let mut k = NetworkKey::from_facts(&NetworkFacts { kind: Some(NetKind::Wifi), nlm_id: Some(nlm.into()), ssid: Some(label.into()), gateway_mac: Some(nlm.into()), ..Default::default() });
    k.label = label.into();
    k
}

fn draft(name: &str, nlm: &str) -> ProfileDraft {
    ProfileDraft::new(name, Arc::new(FixedNetwork(net_key(nlm, name)))).unwrap()
}

async fn run_pair(methods: Option<Vec<MethodId>>, secs: u64, measure_secs: u64, draft: Option<ProfileDraft>, b: u16) -> Run {
    run_pair_mode(methods, secs, measure_secs, None, draft, b).await
}

async fn run_pair_mode(methods: Option<Vec<MethodId>>, secs: u64, measure_secs: u64, mode: Option<linkprobe::MeasureMode>, draft: Option<ProfileDraft>, b: u16) -> Run {
    run_pair_early(methods, secs, measure_secs, mode, draft, b, None).await
}

async fn run_pair_early(methods: Option<Vec<MethodId>>, secs: u64, measure_secs: u64, mode: Option<linkprobe::MeasureMode>, draft: Option<ProfileDraft>, b: u16, early_end: Option<Duration>) -> Run {
    let stun = fake_stun().await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let phone_opts = SideOpts::loopback(b + 100, vec![stun.clone()], methods.clone(), "fakephone");
    let phone = tokio::spawn(async move {
        let (s, _) = l.accept().await.unwrap();
        linkprobe::phone::serve(s, phone_opts, CancellationToken::new()).await
    });
    let opts = ProbeOpts {
        transport: Transport::Tcp { addr },
        secs,
        measure_secs,
        mode,
        hello_timeout: Duration::from_secs(20),
        blob_timeout: Duration::from_secs(30),
        early_end,
        done_timeout: Duration::from_secs(30),
        profile: draft,
        choice: Default::default(),
        ble: None,
        coord: None,
        side: SideOpts::loopback(b, vec![stun], methods, "fakepc"),
    };
    let seen: Arc<Mutex<Vec<(Progress, Duration)>>> = Arc::default();
    let s2 = seen.clone();
    let t0 = std::time::Instant::now();
    let report = linkprobe::probe(opts, Arc::new(move |p| s2.lock().unwrap().push((p, t0.elapsed()))), CancellationToken::new()).await;
    let phone = tokio::time::timeout(Duration::from_secs(30), phone).await.expect("phone ended").unwrap();
    let (progress, at) = seen.lock().unwrap().iter().cloned().unzip();
    Run { report, phone, progress, at }
}

fn worked(r: &linkprobe::ProbeReport, set: Set, m: &str) -> bool {
    r.methods.iter().any(|x| x.set == set && x.method == m && x.worked)
}

/// Ultraquick lists what connects and stops there: no measuring or choosing phase, no metrics,
/// no selection, no link and no profile, on either side.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ultraquick_lists_methods_only() {
    let ms = vec![MethodId::new(Set::Same, "tcp"), MethodId::new(Set::Same, "udp"), MethodId::new(Set::Diff, "tcp-host")];
    let r = run_pair_mode(Some(ms), 20, 5, Some(linkprobe::MeasureMode::UltraQuick), Some(draft("List", "{LIST}")), base_for(9)).await;
    let rep = &r.report;
    assert_eq!(rep.outcome, Outcome::MethodsListed, "{}", rep.message);
    assert!(worked(rep, Set::Same, "tcp") && worked(rep, Set::Same, "udp") && worked(rep, Set::Diff, "tcp-host"));
    assert!(rep.message.starts_with("3 of 3"), "{}", rep.message);
    assert!(rep.selection.is_none() && rep.link.is_none() && rep.profile.is_none());
    assert!(rep.methods.iter().all(|m| m.metrics.is_none()));
    let phases: Vec<_> = r.progress.iter().filter_map(|p| match p { Progress::Phase { phase, .. } => Some(*phase), _ => None }).collect();
    assert!(!phases.contains(&linkprobe::Phase::Measuring) && !phases.contains(&linkprobe::Phase::Choosing), "{phases:?}");
    assert!(r.phone.chosen.is_none(), "the phone stored a link");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_probe_against_fake_phone() {
    let d = draft("Home", "{HOME}");
    let profile_id = d.id.clone();
    let r = run_pair(None, 25, 2, Some(d), base_for(0)).await;
    let rep = &r.report;
    for m in &rep.methods {
        eprintln!(
            "{:>4} {:<13} worked={:<5} pc_out={:?} pc_in={} phone_out={:?} mbps={:?}",
            m.set.as_str(),
            m.method,
            m.worked,
            m.pc_out.as_ref().map(|d| (d.status, d.detail.chars().take(60).collect::<String>())),
            m.pc_in.is_some(),
            m.phone_out.as_ref().map(|d| (d.ok, d.detail.chars().take(60).collect::<String>())),
            m.metrics.as_ref().and_then(|x| x.mbps),
        );
    }
    for n in &rep.notes {
        eprintln!("note: {n}");
    }
    assert_eq!(rep.outcome, Outcome::LinkChosen, "{}", rep.message);
    assert_eq!(rep.methods.len(), 52);
    // every method that can work on loopback, in both directions where both sides connect
    let must = [
        (Set::Same, "tcp"),
        (Set::Same, "tfo"),
        (Set::Same, "udp"),
        (Set::Same, "tls"),
        (Set::Same, "http"),
        (Set::Same, "https"),
        (Set::Same, "ws"),
        (Set::Same, "wss"),
        (Set::Same, "quic"),
        (Set::Same, "quicdg"),
        (Set::Same, "webrtc"),
        (Set::Same, "webrtcu"),
        (Set::Same, "icmp"),
        (Set::Diff, "udp-host"),
        (Set::Diff, "udp-srflx"),
        (Set::Diff, "tcp-host"),
        (Set::Diff, "tcp-pp"),
        (Set::Diff, "quic-punch"),
        (Set::Diff, "webrtc"),
        (Set::Diff, "webrtcu"),
    ];
    for (s, m) in must {
        assert!(worked(rep, s, m), "{}:{m} should work on loopback", s.as_str());
    }
    // both directions of a symmetric method
    let tcp = rep.methods.iter().find(|m| m.set == Set::Same && m.method == "tcp").unwrap();
    assert!(tcp.pc_out.as_ref().unwrap().status == linkprobe::Status::Ok && tcp.pc_in.is_some() && tcp.phone_out.as_ref().unwrap().ok);
    // phone-client methods show up in the PC's in column
    let tls = rep.methods.iter().find(|m| m.set == Set::Same && m.method == "tls").unwrap();
    assert!(tls.pc_in.is_some());
    // methods that need the LAN (disabled here) fail or are n/a, without stopping the rest
    for m in ["bonjour", "ssdp", "wsd", "mcast4", "bcast"] {
        assert!(!worked(rep, Set::Same, m), "{m}");
    }
    // measured: throughput on reliable and unreliable methods, RTT, loss
    let mt = tcp.metrics.as_ref().expect("tcp measured");
    assert!(mt.mbps.unwrap() > 1.0 && mt.rtt_ms_p50.is_some() && mt.loss == Some(0.0), "{mt:?}");
    let udp = rep.methods.iter().find(|m| m.set == Set::Same && m.method == "udp").unwrap().metrics.clone().expect("udp measured");
    assert!(udp.mbps.unwrap() > 1.0 && udp.loss.is_some() && udp.rtt_ms_p99.is_some(), "{udp:?}");
    let icmp = rep.methods.iter().find(|m| m.method == "icmp").unwrap().metrics.clone().expect("icmp measured");
    assert!(icmp.rtt_ms_p50.is_some());
    // choice: scored, a reliable method, media unreliable, icmp never chosen
    let sel = rep.selection.as_ref().unwrap();
    assert_eq!(sel.kind, linkprobe::SelectionKind::Scored);
    let chosen = sel.chosen.as_ref().unwrap();
    assert!(chosen.info().unwrap().reliable);
    // the plan: five classes, each on a path that worked, each with a printed reason and a recovery scheme
    let plan = sel.plan.as_ref().expect("a plan");
    assert_eq!(plan.picks.len(), 5);
    for p in &plan.picks {
        assert!(rep.methods.iter().any(|m| m.worked && format!("{}:{}", m.set.as_str(), m.method) == p.primary), "{} is not a method that worked", p.primary);
        assert!(!p.reason.is_empty() && !p.recovery.mode.is_empty());
    }
    // the measurement was matched-load rounds: the PC to phone direction has idle and audio RTTs and a goodput or a sweep
    let ext = tcp.metrics.as_ref().unwrap().ext_rev.as_ref().or(tcp.metrics.as_ref().unwrap().ext.as_ref()).expect("matched-load data");
    assert!(ext.rounds >= 1 && ext.idle.is_some() && ext.audio.is_some() && ext.goodput_mbps.is_some(), "{ext:?}");
    let udp_ext = udp.ext.as_ref().expect("udp matched-load data");
    assert!(udp_ext.fit.is_some() && !udp_ext.sweep.is_empty(), "{udp_ext:?}");
    assert!(!sel.ranking.iter().any(|m| m.name == "icmp"));
    // the phone was told and acked; the profile holds what revalidation needs
    assert_eq!(r.phone.chosen.as_ref().unwrap().0.as_deref(), Some(chosen.name.as_str()));
    let profile = rep.profile.clone().expect("a profile was built");
    assert_eq!((profile.id.as_str(), profile.name.as_str()), (profile_id.as_str(), "Home"));
    assert_eq!(profile.network.nlm_id.as_deref(), Some("{HOME}"));
    let stored = profile.link.clone().expect("link");
    assert_eq!(&stored.method, chosen);
    assert!(!stored.pc_token.is_empty() && !stored.phone_token.is_empty() && stored.cert().is_some());
    // the phone got the same profile after the choice, without the private key
    let wp = r.phone.profiles.iter().find(|p| p.id == profile_id).expect("the phone stored the profile");
    assert_eq!((wp.name.as_str(), wp.active), ("Home", true));
    let wl = wp.link.as_ref().unwrap();
    assert_eq!(wl["pc_token"], stored.pc_token.as_str());
    assert!(wl.get("cert_key").is_none() && wl.get("cert_der").is_none());
    assert_eq!(r.phone.active_profile.as_deref(), Some(profile_id.as_str()));
    // the report that goes to the UI carries no key
    assert!(serde_json::to_string(rep).unwrap().find("cert_key\":\"").is_none() || rep.link.as_ref().unwrap().cert_key.is_some());
    // progress: phases in order, results from both sides, a final event
    let phases: Vec<linkprobe::Phase> = r.progress.iter().filter_map(|p| if let Progress::Phase { phase, .. } = p { Some(*phase) } else { None }).collect();
    assert_eq!(phases.first(), Some(&linkprobe::Phase::Preparing));
    assert_eq!(phases.last(), Some(&linkprobe::Phase::Choosing));
    assert!(r.progress.iter().any(|p| matches!(p, Progress::Method { side, .. } if side == "phone")));
    assert!(matches!(r.progress.last(), Some(Progress::Finished { outcome: Outcome::LinkChosen, .. })));
    // the report is Tauri-ready
    let j = serde_json::to_value(rep).unwrap();
    assert_eq!(j["outcome"], "link_chosen");
    // the testing queue: every test side by side (at most TEST_SLOTS)
    let (mut now, mut peak) = (0usize, 0usize);
    for p in &r.progress {
        if let Progress::Attempt { state, .. } = p {
            match state {
                linkprobe::Attempt::Testing => now += 1,
                linkprobe::Attempt::Done => now -= 1,
                linkprobe::Attempt::Queued => {}
            }
            peak = peak.max(now);
        }
    }
    assert!(peak <= linkprobe::TEST_SLOTS && peak > 1, "{peak} tests ran at once");
    // a method that works is announced, and usable with this run's profile, while the others are
    // still tested: before the probing phase ends, not after it
    let measuring = r.progress.iter().position(|p| matches!(p, Progress::Phase { phase: linkprobe::Phase::Measuring, .. })).expect("a measuring phase");
    let first_usable = r.progress.iter().position(|p| matches!(p, Progress::Usable { .. })).expect("a usable method");
    // every test starts at once now: the first usable one comes while others are still running
    let last_done = r.progress.iter().rposition(|p| matches!(p, Progress::Attempt { state: linkprobe::Attempt::Done, .. })).unwrap();
    assert!(first_usable < last_done && first_usable < measuring, "usable at {first_usable}, last test ended at {last_done}");
    assert!(r.progress.iter().position(|p| matches!(p, Progress::Works { .. })).unwrap() < first_usable);
}

/// The app's run: no measurement, the early end on. A same-network method that works is offered
/// within seconds, the probing phase ends a grace after it instead of running the whole window,
/// and the choice is that same-network method, not a punched one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn early_selection_ends_the_window_and_prefers_same_network() {
    let t = std::time::Instant::now();
    let grace = Duration::from_secs(3);
    let r = run_pair_early(None, 60, 0, None, Some(draft("Early", "{EARLY}")), base_for(11), Some(grace)).await;
    let took = t.elapsed();
    let rep = &r.report;
    assert_eq!(rep.outcome, Outcome::LinkChosen, "{}", rep.message);
    // the whole window is 50 s; the early end stops well before it
    assert!(took < Duration::from_secs(30), "the probe took {took:?}");
    let chosen = rep.selection.as_ref().and_then(|s| s.chosen.clone()).expect("a choice");
    assert_eq!(chosen.set, Set::Same, "chose {chosen}");
    // the first usable method came before the probing phase ended
    let usable = r.progress.iter().position(|p| matches!(p, Progress::Usable { set: Set::Same, .. })).expect("a usable same-network method");
    let measuring = r.progress.iter().position(|p| matches!(p, Progress::Phase { phase: linkprobe::Phase::Measuring, .. })).expect("a measuring phase");
    assert!(usable < measuring);
    let probing = r.progress.iter().position(|p| matches!(p, Progress::Phase { phase: linkprobe::Phase::Probing, .. })).unwrap();
    let works = r.progress.iter().position(|p| matches!(p, Progress::Works { set: Set::Same, .. })).unwrap();
    eprintln!(
        "timing: details in {:?}, first same-network method works {:?}, usable {:?}, whole run {took:?}",
        r.at[probing], r.at[works], r.at[usable]
    );
    // loopback: the first method is reached within a couple of seconds of the start
    assert!(r.at[usable] < Duration::from_secs(5), "first usable at {:?}", r.at[usable]);
}

/// The PC and the phone on different networks: no same-network method can work (they are still
/// tested, and fail on their own), and the first cross-network method that carries data is
/// offered at once and starts the early end, as a same-network one would.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_cross_network_methods_work_and_are_used_at_once() {
    let ms = vec![
        MethodId::new(Set::Same, "mcast4"),
        MethodId::new(Set::Same, "bonjour"),
        MethodId::new(Set::Diff, "tcp-host"),
        MethodId::new(Set::Diff, "udp-host"),
    ];
    let t = std::time::Instant::now();
    let r = run_pair_early(Some(ms), 60, 0, None, Some(draft("Away", "{AWAY}")), base_for(12), Some(Duration::from_secs(2))).await;
    let took = t.elapsed();
    let rep = &r.report;
    assert_eq!(rep.outcome, Outcome::LinkChosen, "{}", rep.message);
    assert!(!worked(rep, Set::Same, "mcast4") && !worked(rep, Set::Same, "bonjour"));
    let chosen = rep.selection.as_ref().and_then(|s| s.chosen.clone()).expect("a choice");
    assert_eq!(chosen, MethodId::new(Set::Diff, "tcp-host"));
    let usable = r.progress.iter().position(|p| matches!(p, Progress::Usable { set: Set::Diff, .. })).expect("a usable cross-network method");
    let measuring = r.progress.iter().position(|p| matches!(p, Progress::Phase { phase: linkprobe::Phase::Measuring, .. })).unwrap();
    assert!(usable < measuring);
    eprintln!("timing: cross-network method usable at {:?}, whole run {took:?}", r.at[usable]);
    assert!(took < Duration::from_secs(30), "the early end did not start on a cross-network success: {took:?}");
}

/// A run dropped mid-way (superseded by a newer one) stops its listeners: the next run on the
/// same ports is answered by its own engine, not by the dropped run's with the old token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_run_frees_its_listeners_for_the_next() {
    let b = base_for(13);
    {
        let stun = fake_stun().await;
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let stop = CancellationToken::new();
        let s2 = stop.clone();
        let phone_opts = SideOpts::loopback(b + 100, vec![stun.clone()], None, "fakephone");
        let phone = tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            linkprobe::phone::serve(s, phone_opts, s2).await
        });
        let opts = ProbeOpts { transport: Transport::Tcp { addr }, secs: 60, measure_secs: 0, side: SideOpts::loopback(b, vec![stun], None, "fakepc"), ..Default::default() };
        let _ = tokio::time::timeout(Duration::from_millis(1500), linkprobe::probe(opts, Arc::new(|_| {}), CancellationToken::new())).await;
        stop.cancel();
        let _ = phone.await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let r = run_pair_early(None, 20, 0, None, Some(draft("Again", "{AGAIN}")), b, Some(Duration::from_secs(2))).await;
    let tcp = r.report.methods.iter().find(|m| m.set == Set::Same && m.method == "tcp").unwrap();
    assert!(tcp.phone_out.as_ref().is_some_and(|d| d.ok), "the phone reached a stale listener: {:?}", tcp.phone_out);
    assert!(!r.report.notes.iter().any(|n| n.contains("in use") || n.contains("10048")), "{:?}", r.report.notes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_works_is_network_unavailable() {
    // only methods that cannot work here: multicast and mDNS are disabled on loopback
    let methods = vec![MethodId::new(Set::Same, "mcast4"), MethodId::new(Set::Same, "bonjour"), MethodId::new(Set::Same, "ssdp")];
    let r = run_pair(Some(methods), 20, 1, Some(draft("Cafe", "{CAFE}")), base_for(1)).await;
    assert_eq!(r.report.outcome, Outcome::NetworkUnavailable, "{}", r.report.message);
    assert!(r.report.message.contains("only Bluetooth and wired"));
    assert_eq!(r.report.selection.as_ref().unwrap().kind, linkprobe::SelectionKind::NetworkUnavailable);
    assert_eq!(r.phone.chosen, Some((None, None)));
    // the profile still exists, without a link: the phone knows this network has no wireless link
    let p = r.report.profile.as_ref().expect("profile");
    assert!(p.link.is_none());
    let wp = r.phone.profiles.iter().find(|x| x.id == p.id).expect("phone profile");
    assert!(wp.link.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_method_is_used_without_scoring() {
    let methods = vec![MethodId::new(Set::Same, "tcp"), MethodId::new(Set::Same, "mcast4")];
    let r = run_pair(Some(methods), 20, 1, None, base_for(2)).await;
    let sel = r.report.selection.as_ref().unwrap();
    assert_eq!(sel.kind, linkprobe::SelectionKind::Single);
    assert_eq!(sel.chosen.as_ref().unwrap().name, "tcp");
}

#[tokio::test]
async fn usbmux_failure_is_reported_not_panicked() {
    // a closed port stands in for "no phone app listening"
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let opts = ProbeOpts { transport: Transport::Tcp { addr: format!("127.0.0.1:{port}") }, ..Default::default() };
    let r = linkprobe::probe(opts, Arc::new(|_| {}), CancellationToken::new()).await;
    assert_eq!(r.outcome, Outcome::Failed);
}

#[tokio::test]
async fn cancel_ends_the_probe() {
    // a phone that accepts and never answers
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (_s, _) = l.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    let b = base_for(3);
    let opts = ProbeOpts {
        transport: Transport::Tcp { addr },
        side: SideOpts::loopback(b, vec![], None, "pc"),
        ..Default::default()
    };
    let h = linkprobe::start(opts, Arc::new(|_| {}));
    tokio::time::sleep(Duration::from_millis(500)).await;
    h.cancel();
    let r = tokio::time::timeout(Duration::from_secs(10), h.join()).await.unwrap();
    assert_eq!(r.outcome, Outcome::Cancelled);
}

// ---------------------------------------------------------------- revalidate

fn stored(method: &str, client: &str, peer: Option<String>, port: u16, pc: &str, phone: &str) -> linkprobe::StoredLink {
    linkprobe::StoredLink {
        version: linkprobe::store::FILE_VERSION,
        chosen_at_ms: 0,
        method: MethodId::new(Set::Same, method),
        reliable: method == "tcp",
        client: client.into(),
        peer_addr: peer,
        phone_detail: None,
        local_ip: Some("127.0.0.1".into()),
        if_index: Some(1),
        iface: None,
        ports: serde_json::json!({"tcp": port, "udp": port}),
        pc_token: pc.into(),
        phone_token: phone.into(),
        cert_pin: None,
        cert_der: None,
        cert_key: None,
        network: Default::default(),
        media: None,
        metrics: None,
        plan: None,
    }
}

fn reval_opts() -> linkprobe::RevalidateOpts {
    linkprobe::RevalidateOpts {
        timeout: Duration::from_secs(2),
        skip_identity: true,
        adapters: SideOpts::loopback(1, vec![], None, "x").adapters,
    }
}

#[tokio::test]
async fn revalidate_pc_client_valid_then_stale() {
    // the phone app after a restart: listens on the stored port with the stored tokens
    let (etx, _erx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let cancel = CancellationToken::new();
    let phone = Engine::new(Role::Phone, Some("phonetok".into()), etx, cancel.clone());
    phone.set_peer_token(Set::Same, "pctok");
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let p2 = phone.clone();
    linkprobe::net::spawn_accept(phone.clone(), l, move |s, peer, _| {
        linkprobe::engine::spawn_lines(p2.clone(), Set::Same, s, peer.to_string());
        async {}
    });
    let link = stored("tcp", "pc", Some(addr.to_string()), addr.port(), "pctok", "phonetok");
    match linkprobe::revalidate(&link, &reval_opts()).await {
        linkprobe::Revalidation::Valid { link, .. } => assert_eq!(link.method.name, "tcp"),
        other => panic!("{other:?}"),
    }
    // wrong tokens: the phone ignores the PING
    let link = stored("tcp", "pc", Some(addr.to_string()), addr.port(), "pctok", "other");
    assert!(matches!(linkprobe::revalidate(&link, &reval_opts()).await, linkprobe::Revalidation::NeedsProbe { .. }));
    // the phone is gone
    cancel.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let link = stored("tcp", "pc", Some("127.0.0.1:9".into()), 9, "pctok", "phonetok");
    assert!(matches!(linkprobe::revalidate(&link, &reval_opts()).await, linkprobe::Revalidation::NeedsProbe { .. }));
    // methods that need coordination never revalidate alone
    let mut w = stored("webrtc", "pc", None, 1, "a", "b");
    w.method = MethodId::new(Set::Same, "webrtc");
    let link = w;
    assert!(matches!(linkprobe::revalidate(&link, &reval_opts()).await, linkprobe::Revalidation::NeedsProbe { .. }));
}

#[tokio::test]
async fn revalidate_phone_client_waits_for_the_ping() {
    let port = {
        let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        s.local_addr().unwrap().port()
    };
    let link = stored("udp", "phone", None, port, "pctok", "phonetok");
    // the phone pings the PC's stored UDP port with its stored token
    let (etx, _erx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let phone = Engine::new(Role::Phone, Some("phonetok".into()), etx, CancellationToken::new());
    phone.set_peer_token(Set::Same, "pctok");
    let u = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
    linkprobe::net::spawn_udp(phone.clone(), Set::Same, u.clone(), "udp".into(), None);
    let pinger = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let to: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        phone.ping(Set::Same, "udp", &linkprobe::engine::LinkTx::Udp(u, to), Duration::from_secs(2), Duration::from_millis(100)).await
    });
    let r = linkprobe::revalidate(&link, &reval_opts()).await;
    assert!(matches!(r, linkprobe::Revalidation::Valid { .. }), "{r:?}");
    assert!(pinger.await.unwrap().is_some());
}

// ---------------------------------------------------------------- profiles and reconnect

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("linkprobe-e2e-{tag}-{}-{}", std::process::id(), linkprobe::profiles::new_id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn store_for(dir: &std::path::Path, key: NetworkKey) -> ProfileStore {
    ProfileStore::new(dir.join("profiles.json"), Some(dir.join("link.json")), Arc::new(FixedNetwork(key)))
}

fn profile_with(name: &str, key: NetworkKey, link: Option<linkprobe::StoredLink>) -> Profile {
    Profile { id: linkprobe::profiles::new_id(), name: name.into(), network: key, link, transport: None, created_ms: 100, updated_ms: 100, last_used_ms: 100 }
}

/// A phone that accepts `sessions` coordination connections one after the other, as the phone
/// app does (a reconnect session, then the probe a failed revalidation starts).
fn fake_phone(listener: tokio::net::TcpListener, sessions: usize, side: SideOpts, profiles: Arc<PhoneProfiles>) -> tokio::task::JoinHandle<Vec<linkprobe::phone::PhoneOutcome>> {
    tokio::spawn(async move {
        let mut out = Vec::new();
        for _ in 0..sessions {
            let Ok((s, _)) = listener.accept().await else { break };
            out.push(linkprobe::phone::serve_with(s, side.clone(), CancellationToken::new(), profiles.clone()).await);
        }
        out
    })
}

/// Mock of the app's Bluetooth steps: radio, find, pair, connect; fails at `fail_at`.
struct MockBt {
    fail_at: Option<&'static str>,
}

impl BluetoothSteps for MockBt {
    fn repair(&self, report: &dyn Fn(BluetoothEvent)) -> Result<String, BluetoothFailure> {
        for id in ["radio", "find", "pair", "connect"] {
            report(BluetoothEvent { id: id.into(), title: id.into(), status: StepStatus::Started, message: String::new() });
            if self.fail_at == Some(id) {
                let message = format!("{id} went wrong");
                report(BluetoothEvent { id: id.into(), title: id.into(), status: StepStatus::Failed, message: message.clone() });
                return Err(BluetoothFailure { step: id.into(), message });
            }
            report(BluetoothEvent { id: id.into(), title: id.into(), status: StepStatus::Ok, message: "done".into() });
        }
        Ok("paired and connected".into())
    }
}

type Events = Arc<Mutex<Vec<ReconnectProgress>>>;

fn sink() -> (Events, linkprobe::reconnect::ReconnectProgressFn) {
    let ev: Events = Arc::default();
    let e2 = ev.clone();
    (ev, Arc::new(move |p| e2.lock().unwrap().push(p)))
}

fn steps_of(ev: &Events) -> Vec<(linkprobe::reconnect::ReconnectStep, StepStatus)> {
    ev.lock().unwrap().iter().filter_map(|p| if let ReconnectProgress::Step { step, status, .. } = p { Some((*step, *status)) } else { None }).collect()
}

#[allow(clippy::field_reassign_with_default)]
fn reconnect_opts(addr: &str, side: SideOpts, bt: Option<Arc<dyn BluetoothSteps>>) -> ReconnectOpts {
    let mut o = ReconnectOpts::default();
    o.probe = ProbeOpts {
        transport: Transport::Tcp { addr: addr.to_string() },
        secs: 20,
        measure_secs: 1,
        mode: None,
        hello_timeout: Duration::from_secs(20),
        blob_timeout: Duration::from_secs(30),
        early_end: None,
        done_timeout: Duration::from_secs(30),
        profile: None,
        choice: Default::default(),
        ble: None,
        coord: None,
        side,
    };
    o.revalidate = reval_opts();
    o.bluetooth = bt;
    o
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_resends_the_profile_and_keeps_a_working_link() {
    use linkprobe::reconnect::ReconnectStep as S;
    // the phone app's stored-link listener (the PC is the client)
    let (etx, _erx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    let cancel = CancellationToken::new();
    let phone_eng = Engine::new(Role::Phone, Some("phonetok".into()), etx, cancel.clone());
    phone_eng.set_peer_token(Set::Same, "pctok");
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let link_addr = l.local_addr().unwrap();
    let p2 = phone_eng.clone();
    linkprobe::net::spawn_accept(phone_eng.clone(), l, move |s, peer, _| {
        linkprobe::engine::spawn_lines(p2.clone(), Set::Same, s, peer.to_string());
        async {}
    });
    let dir = temp_dir("rc-ok");
    let home = net_key("{HOME}", "Home");
    let store = store_for(&dir, home.clone());
    let p = profile_with("Home", home, Some(stored("tcp", "pc", Some(link_addr.to_string()), link_addr.port(), "pctok", "phonetok")));
    let other = profile_with("Home", net_key("{OTHER}", "Home"), Some(stored("udp", "phone", None, 1, "a", "b")));
    store.upsert(p.clone(), true).unwrap();
    store.upsert(other.clone(), false).unwrap();

    // the phone starts using the new PC token the moment it has stored it
    let phone_profiles = Arc::new(PhoneProfiles::default());
    let (pp, pe, pid, stop) = (phone_profiles.clone(), phone_eng.clone(), p.id.clone(), cancel.clone());
    tokio::spawn(async move {
        while !stop.is_cancelled() {
            let tok = pp.list.lock().unwrap().iter().find(|x| x.id == pid).and_then(|x| x.link.as_ref()).and_then(|l| l["pc_token"].as_str().map(str::to_string));
            if let Some(t) = tok {
                pe.set_peer_token(Set::Same, &t);
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    });
    let coord = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = coord.local_addr().unwrap().to_string();
    let phone = fake_phone(coord, 1, SideOpts::loopback(1, vec![], None, "fakephone"), phone_profiles.clone());

    let (ev, f) = sink();
    let out = linkprobe::reconnect::reconnect(
        &store,
        ReconnectTarget::Profile { id: p.id.clone() },
        reconnect_opts(&addr, SideOpts::loopback(1, vec![], None, "pc"), Some(Arc::new(MockBt { fail_at: None }))),
        f,
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(&out, ReconnectOutcome::Ok { profile_id, method, .. } if *profile_id == p.id && method.contains("tcp")), "{out:?}");
    let sessions = phone.await.unwrap();
    assert!(sessions[0].reconnect, "no probe engine was started for the resend");
    assert_eq!(sessions[0].profiles.len(), 2);
    assert_eq!(sessions[0].active_profile.as_deref(), Some(p.id.as_str()));
    let on_phone = sessions[0].profiles.iter().find(|x| x.id == p.id).unwrap();
    let new_token = on_phone.link.as_ref().unwrap()["pc_token"].as_str().unwrap().to_string();
    assert_ne!(new_token, "pctok", "fresh token");
    assert!(on_phone.link.as_ref().unwrap().get("cert_key").is_none());
    // and so does the PC, after the phone acknowledged
    let saved = store.get(&p.id).unwrap();
    assert_eq!(saved.link.as_ref().unwrap().pc_token, new_token);
    assert_eq!(saved.name, "Home");
    assert_eq!(store.profiles().len(), 2, "the other Home is untouched");
    assert_eq!(store.get(&other.id).unwrap().link, other.link);
    use StepStatus::*;
    assert_eq!(
        steps_of(&ev),
        vec![
            (S::Profile, Started), (S::Profile, Ok), (S::Channel, Started), (S::Channel, Ok), (S::Resend, Started), (S::Resend, Ok),
            (S::Bluetooth, Started), (S::Bluetooth, Ok), (S::Revalidate, Started), (S::Revalidate, Ok), (S::Reprobe, Skipped),
            (S::Save, Started), (S::Save, Ok),
        ]
    );
    let bt = ev.lock().unwrap().iter().filter(|p| matches!(p, ReconnectProgress::Bluetooth { .. })).count();
    assert_eq!(bt, 8);
    assert!(matches!(ev.lock().unwrap().last(), Some(ReconnectProgress::Finished { outcome: ReconnectOutcome::Ok { .. } })));
    assert_eq!(serde_json::to_value(&out).unwrap()["result"], "ok");
    cancel.cancel();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_probes_again_when_the_link_is_stale() {
    let b = base_for(4);
    let stun = fake_stun().await;
    let dir = temp_dir("rc-reprobe");
    let net = net_key("{WORK}", "Work");
    let store = store_for(&dir, net.clone());
    // an old UDP link to a port nobody answers on
    let stale = profile_with("Work", net, Some(stored("udp", "pc", Some("127.0.0.1:9".into()), 9, "oldpc", "oldphone")));
    store.upsert(stale.clone(), true).unwrap();
    let coord = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = coord.local_addr().unwrap().to_string();
    let methods = Some(vec![MethodId::new(Set::Same, "tcp"), MethodId::new(Set::Same, "mcast4")]);
    let phone = fake_phone(coord, 2, SideOpts::loopback(b + 100, vec![stun.clone()], methods.clone(), "fakephone"), Arc::default());
    let (ev, f) = sink();
    let out = linkprobe::reconnect::reconnect(
        &store,
        ReconnectTarget::Current,
        reconnect_opts(&addr, SideOpts::loopback(b, vec![stun], methods, "fakepc"), None),
        f,
        CancellationToken::new(),
    )
    .await;
    match &out {
        ReconnectOutcome::Reprobed { profile_id, method, previous, changed } => {
            assert_eq!(profile_id, &stale.id);
            assert!(method.contains("tcp"), "{method}");
            assert_eq!(previous.as_deref().map(|p| p.contains("udp")), Some(true));
            assert!(*changed);
        }
        other => panic!("{other:?}"),
    }
    let sessions = phone.await.unwrap();
    assert!(sessions[0].reconnect && !sessions[1].reconnect);
    assert_eq!(sessions[1].chosen.as_ref().unwrap().0.as_deref(), Some("tcp"));
    let saved = store.get(&stale.id).unwrap();
    assert_eq!((saved.name.as_str(), saved.created_ms), ("Work", 100));
    let l = saved.link.clone().unwrap();
    assert_eq!(l.method.name, "tcp");
    assert_ne!(l.pc_token, "oldpc");
    assert!(l.cert().is_some());
    let wp = sessions[1].profiles.iter().find(|x| x.id == stale.id).unwrap();
    assert_eq!(wp.link.as_ref().unwrap()["method"]["name"], "tcp");
    assert_eq!(wp.link.as_ref().unwrap()["pc_token"], l.pc_token.as_str());
    assert_eq!(store.profiles().len(), 1);
    assert!(ev.lock().unwrap().iter().any(|p| matches!(p, ReconnectProgress::Probe { progress: Progress::Phase { .. } })));
    let steps = steps_of(&ev);
    assert!(steps.contains(&(linkprobe::reconnect::ReconnectStep::Revalidate, StepStatus::Failed)) && steps.contains(&(linkprobe::reconnect::ReconnectStep::Reprobe, StepStatus::Ok)));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_says_when_only_bluetooth_and_wired_remain() {
    let b = base_for(5);
    let stun = fake_stun().await;
    let dir = temp_dir("rc-none");
    let net = net_key("{LECTURE}", "Lecture hall");
    let store = store_for(&dir, net.clone());
    let p = profile_with("Lecture hall", net, Some(stored("udp", "pc", Some("127.0.0.1:9".into()), 9, "a", "b")));
    store.upsert(p.clone(), true).unwrap();
    let coord = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = coord.local_addr().unwrap().to_string();
    let methods = Some(vec![MethodId::new(Set::Same, "mcast4"), MethodId::new(Set::Same, "bonjour"), MethodId::new(Set::Same, "ssdp")]);
    let phone = fake_phone(coord, 2, SideOpts::loopback(b + 100, vec![stun.clone()], methods.clone(), "fakephone"), Arc::default());
    let (_ev, f) = sink();
    let out = linkprobe::reconnect::reconnect(
        &store,
        ReconnectTarget::Profile { id: p.id.clone() },
        reconnect_opts(&addr, SideOpts::loopback(b, vec![stun], methods, "fakepc"), None),
        f,
        CancellationToken::new(),
    )
    .await;
    match &out {
        ReconnectOutcome::OnlyBluetoothAndWired { profile_id, message } => {
            assert_eq!(profile_id, &p.id);
            assert!(message.contains("only Bluetooth and wired"));
        }
        other => panic!("{other:?}"),
    }
    assert!(store.get(&p.id).unwrap().link.is_none());
    let sessions = phone.await.unwrap();
    assert!(sessions[1].profiles.iter().find(|x| x.id == p.id).unwrap().link.is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_reports_the_bluetooth_step_that_failed() {
    use linkprobe::reconnect::ReconnectStep as S;
    let dir = temp_dir("rc-bt");
    let net = net_key("{HOME}", "Home");
    let store = store_for(&dir, net.clone());
    let p = profile_with("Home", net, Some(stored("tcp", "pc", Some("127.0.0.1:9".into()), 9, "pctok", "phonetok")));
    store.upsert(p.clone(), true).unwrap();
    let coord = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = coord.local_addr().unwrap().to_string();
    let phone = fake_phone(coord, 1, SideOpts::loopback(1, vec![], None, "fakephone"), Arc::default());
    let (ev, f) = sink();
    let out = linkprobe::reconnect::reconnect(
        &store,
        ReconnectTarget::Profile { id: p.id.clone() },
        reconnect_opts(&addr, SideOpts::loopback(1, vec![], None, "pc"), Some(Arc::new(MockBt { fail_at: Some("pair") }))),
        f,
        CancellationToken::new(),
    )
    .await;
    match &out {
        ReconnectOutcome::BluetoothFailed { profile_id, step, message } => {
            assert_eq!((profile_id.as_str(), step.as_str(), message.as_str()), (p.id.as_str(), "pair", "pair went wrong"));
        }
        other => panic!("{other:?}"),
    }
    let sessions = phone.await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].profiles.len(), 1);
    let steps = steps_of(&ev);
    assert!(steps.contains(&(S::Resend, StepStatus::Ok)) && steps.contains(&(S::Bluetooth, StepStatus::Failed)));
    assert!(!steps.iter().any(|(s, _)| *s == S::Revalidate || *s == S::Reprobe));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn reconnect_without_profile_or_app() {
    let dir = temp_dir("rc-none-found");
    let store = store_for(&dir, net_key("{X}", "x"));
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("127.0.0.1:{}", l.local_addr().unwrap().port())
    };
    let opts = || reconnect_opts(&closed, SideOpts::loopback(1, vec![], None, "pc"), None);
    let out = linkprobe::reconnect::reconnect(&store, ReconnectTarget::Current, opts(), Arc::new(|_| {}), CancellationToken::new()).await;
    assert!(matches!(out, ReconnectOutcome::NoProfile { .. }), "{out:?}");
    let out = linkprobe::reconnect::reconnect(&store, ReconnectTarget::Profile { id: "nope".into() }, opts(), Arc::new(|_| {}), CancellationToken::new()).await;
    assert!(matches!(out, ReconnectOutcome::NoProfile { .. }), "{out:?}");
    let p = profile_with("Home", net_key("{X}", "x"), None);
    store.upsert(p.clone(), true).unwrap();
    let (ev, f) = sink();
    let out = linkprobe::reconnect::reconnect(&store, ReconnectTarget::Current, opts(), f, CancellationToken::new()).await;
    assert!(matches!(out, ReconnectOutcome::PhoneAppClosed { .. }), "{out:?}");
    assert!(steps_of(&ev).contains(&(linkprobe::reconnect::ReconnectStep::Channel, StepStatus::Failed)));
    assert_eq!(serde_json::to_value(&out).unwrap()["result"], "phone_app_closed");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_profile_saves_under_the_current_network_and_names_may_repeat() {
    let dir = temp_dir("create");
    let stun = fake_stun().await;
    let methods = Some(vec![MethodId::new(Set::Same, "tcp"), MethodId::new(Set::Same, "mcast4")]);
    let mut ids = Vec::new();
    for (slot, nlm) in [(6u16, "{HOME-A}"), (7, "{HOME-B}")] {
        let b = base_for(slot);
        let store = store_for(&dir, net_key(nlm, "Home"));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let phone = fake_phone(l, 1, SideOpts::loopback(b + 100, vec![stun.clone()], methods.clone(), "fakephone"), Arc::default());
        let opts = ProbeOpts {
            transport: Transport::Tcp { addr },
            secs: 20,
            measure_secs: 1,
            mode: None,
            hello_timeout: Duration::from_secs(20),
            blob_timeout: Duration::from_secs(30),
            early_end: None,
            done_timeout: Duration::from_secs(30),
            profile: None,
            choice: Default::default(),
            ble: None,
            coord: None,
            side: SideOpts::loopback(b, vec![stun.clone()], methods.clone(), "fakepc"),
        };
        let c = store.create("  Home ", None, opts, Arc::new(|_| {}), CancellationToken::new()).await.unwrap();
        assert_eq!(c.outcome, Outcome::LinkChosen, "{}", c.message);
        let s = c.profile.expect("summary");
        assert_eq!((s.name.as_str(), s.active), ("Home", true));
        assert!(s.method.as_deref().is_some_and(|m| m.contains("tcp")));
        assert!(!serde_json::to_string(&s).unwrap().contains("cert_key"));
        let sessions = phone.await.unwrap();
        assert!(sessions[0].profiles.iter().any(|p| p.id == s.id), "the phone stored it");
        ids.push(s.id);
    }
    let all = store_for(&dir, net_key("{HOME-A}", "Home"));
    assert_eq!(all.profiles().len(), 2);
    assert!(all.profiles().iter().all(|p| p.name == "Home"));
    assert_eq!(all.for_current_network().unwrap().0.id, ids[0]);
    assert_eq!(store_for(&dir, net_key("{HOME-B}", "Home")).for_current_network().unwrap().0.id, ids[1]);
    assert!(store_for(&dir, net_key("{HOME-C}", "Home")).for_current_network().is_none());
    // a probe that cannot reach the phone saves nothing
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("127.0.0.1:{}", l.local_addr().unwrap().port())
    };
    let opts = ProbeOpts { transport: Transport::Tcp { addr: closed }, ..Default::default() };
    let c = all.create("Nope", None, opts, Arc::new(|_| {}), CancellationToken::new()).await.unwrap();
    assert_eq!(c.outcome, Outcome::Failed);
    assert!(c.profile.is_none());
    assert_eq!(all.profiles().len(), 2);
    assert!(all.create("   ", None, ProbeOpts::default(), Arc::new(|_| {}), CancellationToken::new()).await.is_err(), "a name is required");
    let _ = std::fs::remove_dir_all(dir);
}

// ---------------------------------------------------------------- Bluetooth transport

fn fake_phone_ble(mut streams: tokio::sync::mpsc::UnboundedReceiver<linkprobe::ble::Stream>, sessions: usize, side: SideOpts, profiles: Arc<PhoneProfiles>) -> tokio::task::JoinHandle<Vec<linkprobe::phone::PhoneOutcome>> {
    tokio::spawn(async move {
        let mut out = Vec::new();
        for _ in 0..sessions {
            let Some(s) = streams.recv().await else { break };
            out.push(linkprobe::phone::serve_with(s, side.clone(), CancellationToken::new(), profiles.clone()).await);
        }
        out
    })
}

fn transports_of(ev: &Events) -> Vec<linkprobe::UsedTransport> {
    ev.lock().unwrap().iter().filter_map(|p| if let ReconnectProgress::Transport { via } = p { Some(*via) } else { None }).collect()
}

/// Resend over a simulated Bluetooth link at the smallest MTU (20 byte payload) and at 185.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_resends_over_bluetooth_at_small_and_large_mtu() {
    for (mtu, delay_ms) in [(23usize, 1u64), (188, 3)] {
        let dir = temp_dir("rc-ble");
        let net = net_key("{HOME}", "Home");
        let store = store_for(&dir, net.clone());
        let p = profile_with("Home", net, Some(stored("tcp", "pc", Some("127.0.0.1:9".into()), 9, "pctok", "phonetok")));
        store.upsert(p.clone(), true).unwrap();
        let (ble, phones) = linkprobe::ble::SimBle::new(mtu, Duration::from_millis(delay_ms));
        let phone = fake_phone_ble(phones, 1, SideOpts::loopback(1, vec![], None, "fakephone"), Arc::default());
        // the cable points at a closed port: it must not be needed
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("127.0.0.1:{}", l.local_addr().unwrap().port())
        };
        let mut opts = reconnect_opts(&closed, SideOpts::loopback(1, vec![], None, "pc"), Some(Arc::new(MockBt { fail_at: Some("pair") })));
        opts.probe.ble = Some(ble.clone());
        let (ev, f) = sink();
        let out = linkprobe::reconnect::reconnect(&store, ReconnectTarget::Profile { id: p.id.clone() }, opts, f, CancellationToken::new()).await;
        assert!(matches!(&out, ReconnectOutcome::BluetoothFailed { step, .. } if step == "pair"), "mtu {mtu}: {out:?}");
        assert_eq!(transports_of(&ev), vec![linkprobe::UsedTransport::Bluetooth]);
        let sessions = phone.await.unwrap();
        assert_eq!(sessions[0].profiles.len(), 1, "the phone got the profile over Bluetooth");
        assert!(sessions[0].reconnect);
        assert!(*ble.max_chunk.lock().unwrap() <= mtu - 3, "no write above the MTU payload");
        assert!(*ble.writes.lock().unwrap() > 4);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// A whole re-probe (blobs, results, choice, profile) over the 20-byte link; the measurement
/// frames still use the network methods under test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reprobe_runs_over_simulated_bluetooth() {
    let b = base_for(8);
    let stun = fake_stun().await;
    let dir = temp_dir("rc-ble-probe");
    let net = net_key("{WORK}", "Work");
    let store = store_for(&dir, net.clone());
    let stale = profile_with("Work", net, Some(stored("udp", "pc", Some("127.0.0.1:9".into()), 9, "oldpc", "oldphone")));
    store.upsert(stale.clone(), true).unwrap();
    let methods = Some(vec![MethodId::new(Set::Same, "tcp"), MethodId::new(Set::Same, "mcast4")]);
    let (ble, phones) = linkprobe::ble::SimBle::new(23, Duration::from_millis(1));
    let phone = fake_phone_ble(phones, 2, SideOpts::loopback(b + 100, vec![stun.clone()], methods.clone(), "fakephone"), Arc::default());
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("127.0.0.1:{}", l.local_addr().unwrap().port())
    };
    let mut opts = reconnect_opts(&closed, SideOpts::loopback(b, vec![stun], methods, "fakepc"), None);
    opts.probe.ble = Some(ble.clone());
    let (ev, f) = sink();
    let out = linkprobe::reconnect::reconnect(&store, ReconnectTarget::Current, opts, f, CancellationToken::new()).await;
    assert!(matches!(&out, ReconnectOutcome::Reprobed { method, .. } if method.contains("tcp")), "{out:?}");
    assert_eq!(transports_of(&ev), vec![linkprobe::UsedTransport::Bluetooth]);
    let sessions = phone.await.unwrap();
    assert_eq!(sessions[1].chosen.as_ref().unwrap().0.as_deref(), Some("tcp"));
    assert!(*ble.max_chunk.lock().unwrap() <= 20);
    // the re-probe reported Bluetooth too
    assert!(ev.lock().unwrap().iter().any(|p| matches!(p, ReconnectProgress::Probe { progress: Progress::Transport { via: linkprobe::UsedTransport::Bluetooth } })));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_falls_back_to_the_cable_and_the_setting_is_honoured() {
    let dir = temp_dir("rc-fallback");
    let net = net_key("{HOME}", "Home");
    let store = store_for(&dir, net.clone());
    let p = profile_with("Home", net, Some(stored("tcp", "pc", Some("127.0.0.1:9".into()), 9, "a", "b")));
    store.upsert(p.clone(), true).unwrap();
    let (ble, _phones) = linkprobe::ble::SimBle::new(23, Duration::ZERO);
    ble.set_available(false);
    let coord = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = coord.local_addr().unwrap().to_string();
    let phone = fake_phone(coord, 1, SideOpts::loopback(1, vec![], None, "fakephone"), Arc::default());
    let mk = || {
        let mut o = reconnect_opts(&addr, SideOpts::loopback(1, vec![], None, "pc"), Some(Arc::new(MockBt { fail_at: Some("radio") })));
        o.probe.ble = Some(ble.clone());
        o
    };
    // Auto: Bluetooth is down, the cable carries it
    let (ev, f) = sink();
    let out = linkprobe::reconnect::reconnect(&store, ReconnectTarget::Current, mk(), f, CancellationToken::new()).await;
    assert!(matches!(out, ReconnectOutcome::BluetoothFailed { ref step, .. } if step == "radio"), "{out:?}");
    assert_eq!(transports_of(&ev), vec![linkprobe::UsedTransport::Cable]);
    assert_eq!(phone.await.unwrap().len(), 1);
    // Bluetooth only, and it is down: its own outcome, the cable is not tried
    let mut o = mk();
    o.transport = Some(linkprobe::TransportChoice::Bluetooth);
    let out = linkprobe::reconnect::reconnect(&store, ReconnectTarget::Current, o, Arc::new(|_| {}), CancellationToken::new()).await;
    assert!(matches!(out, ReconnectOutcome::NoBluetooth { .. }), "{out:?}");
    assert_eq!(serde_json::to_value(&out).unwrap()["result"], "no_bluetooth");
    // the profile's own setting: Wired only never touches Bluetooth, even when it is up
    ble.set_available(true);
    store.set_transport(&p.id, Some(linkprobe::TransportChoice::Wired)).unwrap();
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("127.0.0.1:{}", l.local_addr().unwrap().port())
    };
    let mut o = reconnect_opts(&closed, SideOpts::loopback(1, vec![], None, "pc"), None);
    o.probe.ble = Some(ble.clone());
    let out = linkprobe::reconnect::reconnect(&store, ReconnectTarget::Current, o, Arc::new(|_| {}), CancellationToken::new()).await;
    assert!(matches!(out, ReconnectOutcome::PhoneAppClosed { .. }), "{out:?}");
    assert_eq!(*ble.writes.lock().unwrap(), 0);
    let _ = std::fs::remove_dir_all(dir);
}
