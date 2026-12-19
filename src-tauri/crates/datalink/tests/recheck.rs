//! The per-event workflows against the fake phone. Each event runs only its own workflow: the
//! cable (usbmux, the phone's `wired`), Bluetooth (the radio, the phone's BLE link, its
//! `bluetooth`) and Wi-Fi (the PC's network, the phone's `wifi`, `cellular`, `wifi_net`). The list
//! is ordered the cable and Wi-Fi together by speed (a cable not tested yet first), then
//! Bluetooth; the watcher switches to the top at once, every time. A dropped
//! link is repaired while the next one carries the traffic; nothing up at all is the search and
//! then `unreachable`. Own test binary, so its link starts with nothing up.

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use datalink::detect::BluetoothSeen;
use datalink::testing::FakePhone;
use datalink::{Event, Hint, Kind, Link, PhoneNet, ProbeProgress, Reach, Status, Step, TransportId, Workflow};
use tokio::sync::broadcast;

fn wifi(n: &str) -> TransportId {
    TransportId { kind: Kind::Wifi, name: n.into() }
}

fn bt() -> TransportId {
    TransportId::of(Kind::Bluetooth)
}

fn wired() -> TransportId {
    TransportId::of(Kind::Wired)
}

fn wait_until(what: &str, secs: u64, f: impl Fn(&Status) -> bool) -> Status {
    let until = Instant::now() + Duration::from_secs(secs);
    loop {
        let s = Link::global().status();
        if f(&s) {
            return s;
        }
        assert!(
            Instant::now() < until,
            "{what}: not within {secs} s; up {:?} links {:?} active {:?} reach {:?} workflows {:?}",
            s.transports.iter().map(|t| t.transport.clone()).collect::<Vec<_>>(),
            s.links,
            s.active,
            s.reach,
            s.workflows
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// No workflow running, for a few looks in a row.
fn settle() -> Status {
    let until = Instant::now() + Duration::from_secs(30);
    let mut quiet = 0;
    loop {
        let s = Link::global().status();
        quiet = if s.rechecking || !s.connecting.is_empty() { 0 } else { quiet + 1 };
        if quiet >= 5 {
            return s;
        }
        assert!(Instant::now() < until, "a workflow never ended: {:?}", s.workflows);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn up(s: &Status, id: &TransportId) -> bool {
    s.transports.iter().any(|t| t.transport.as_ref() == Some(id))
}

fn info<'a>(s: &'a Status, id: &TransportId) -> &'a datalink::TransportInfo {
    s.transports.iter().find(|t| t.transport.as_ref() == Some(id)).unwrap_or_else(|| panic!("{id} is not up"))
}

fn runs(s: &Status, w: Workflow) -> u64 {
    s.workflows.iter().find(|x| x.workflow == w).map_or(0, |x| x.runs)
}

fn last(s: &Status, w: Workflow) -> String {
    s.workflows.iter().find(|x| x.workflow == w).and_then(|x| x.last.clone()).unwrap_or_default()
}

const IDS: [&str; 10] = ["a", "b", "c", "m1", "m2", "m3", "other", "d", "e", "f"];

/// Everything down and unreachable, speeds and probe results forgotten, nothing running.
fn reset(phone: &'static FakePhone) {
    phone.set_detect_delay(Duration::ZERO);
    phone.set_methods(None);
    phone.set_network(Some(datalink::testing::NETWORK));
    phone.set_probe(Duration::ZERO, false);
    phone.set_probe_hangs(false);
    phone.set_probe_unready(0);
    phone.set_probe_each(None);
    phone.set_probe_queue(None);
    phone.set_bluetooth_seen(BluetoothSeen { radio_on: true, paired: true, heard: false });
    // no usbmux unless a test turns it on
    phone.usbmux_on(false);
    // the background retry off and no echo window, unless a test turns them on
    Link::global().set_retry(None);
    Link::global().set_echo(Duration::ZERO);
    // the 2 s break between speed tests and the probe's bound, shortened
    Link::global().set_timing(Duration::from_millis(50), Duration::from_secs(5));
    let mut all: Vec<TransportId> = IDS.iter().map(|n| wifi(n)).collect();
    all.extend([wired(), bt(), FakePhone::transport_id()]);
    // unreachable first, so no repair or search of the last test brings anything back
    for id in &all {
        phone.mute(id.clone(), false);
        phone.reachable(id.clone(), false);
        phone.set_speed(id.clone(), None);
        phone.set_speed_delay(id.clone(), Duration::ZERO);
        phone.set_rate(id.clone(), None);
    }
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let s = Link::global().status();
        for t in &s.transports {
            if let Some(id) = &t.transport {
                phone.unplug_id(id);
            }
        }
        if s.transports.is_empty() && s.connecting.is_empty() {
            break;
        }
        assert!(Instant::now() < until, "links stay up: {:?}", s.transports);
        std::thread::sleep(Duration::from_millis(20));
    }
    phone.unserve("_probe");
    settle();
    Link::global().forget_cache();
    phone.clear_calls();
}

fn drain(rx: &mut broadcast::Receiver<Event>) -> Vec<Event> {
    let mut v = Vec::new();
    while let Ok(e) = rx.try_recv() {
        v.push(e);
    }
    v
}

fn actives(seen: &[Event]) -> Vec<Option<TransportId>> {
    seen.iter().filter_map(|e| if let Event::Active { transport } = e { Some(transport.clone()) } else { None }).collect()
}

/// The steps workflow `w` went through, in order.
fn steps(seen: &[Event], w: Workflow) -> Vec<Step> {
    let mut v: Vec<Step> = Vec::new();
    for e in seen {
        if let Event::Workflow { info } = e {
            if info.workflow == w {
                if let Some(s) = &info.step {
                    if v.last() != Some(s) {
                        v.push(s.clone());
                    }
                }
            }
        }
    }
    v
}

/// Brings `id` up with a measured speed (it joins the list).
fn plug_measured(phone: &'static FakePhone, id: TransportId, mbps: f64) {
    phone.set_speed(id.clone(), Some(mbps));
    phone.plug_as(id.clone()).unwrap();
    wait_until("measured", 10, |s| s.transports.iter().any(|t| t.transport.as_ref() == Some(&id) && t.measured));
}

/// A baseline phone report: a change after it is news, the report itself may be too.
fn baseline(phone: &'static FakePhone, n: PhoneNet) {
    phone.send_net(n.clone());
    wait_until("the report", 5, |s| s.phone_net.as_ref() == Some(&n));
    settle();
}

/// Serves `_probe` like the phone: every channel gets each line back.
fn serve_probe(phone: &'static FakePhone) {
    let mut svc = phone.serve("_probe");
    std::thread::spawn(move || {
        while let Some(a) = svc.accept(Duration::from_secs(60)) {
            std::thread::spawn(move || {
                let mut s = a.into_blocking();
                let mut line = Vec::new();
                {
                    let mut r = std::io::BufReader::new(&mut s);
                    if r.read_until(b'\n', &mut line).is_err() {
                        return;
                    }
                }
                let _ = s.write_all(&line);
                let _ = s.flush();
                std::thread::sleep(Duration::from_millis(200));
            });
        }
    });
}

#[test]
fn the_list_is_the_cable_and_wifi_by_speed_then_bluetooth() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    phone.plug_as(bt()).unwrap();
    plug_measured(phone, wifi("a"), 50.0);
    plug_measured(phone, wifi("b"), 80.0);
    plug_measured(phone, wired(), 65.0);
    // the cable ranks by its figure beside Wi-Fi: b is faster
    let s = wait_until("b is active", 5, |s| s.active == Some(wifi("b")));
    assert_eq!(s.links, vec![wifi("b"), wired(), wifi("a"), bt()], "by speed, Bluetooth last");
    plug_measured(phone, wifi("c"), 90.0);
    let s = wait_until("c active", 5, |s| s.active == Some(wifi("c")));
    assert_eq!(s.links, vec![wifi("c"), wifi("b"), wired(), wifi("a"), bt()]);
    phone.unplug_id(&wifi("c"));
    let s = wait_until("b active without c", 5, |s| s.active == Some(wifi("b")));
    assert!(s.refused.is_empty(), "nothing is refused on Wi-Fi");
    // clearly faster: switched
    plug_measured(phone, wifi("d"), 120.0);
    wait_until("d active", 5, |s| s.active == Some(wifi("d")));
    // the cable alone with Bluetooth: the cable, whatever Bluetooth's figure
    for n in ["a", "b", "d"] {
        phone.unplug_id(&wifi(n));
    }
    let s = wait_until("the cable active", 5, |s| s.active == Some(wired()) && s.transports.len() == 2);
    assert_eq!(s.links, vec![wired(), bt()]);
    // Bluetooth only: camera and screen are refused
    phone.unplug_id(&wired());
    let s = wait_until("Bluetooth alone", 5, |s| s.active == Some(bt()) && s.transports.len() == 1);
    assert!(s.refused.iter().any(|x| x == "camera"), "camera is gated on Bluetooth only");
    assert_eq!(s.links, vec![bt()]);
}

/// The cable comes up untested: it leads at once until its speed test ends, then ranks by its
/// figure. Back after a drop it ranks by its cached figure at once, with no test.
#[test]
fn the_cable_leads_until_its_test_then_ranks_by_its_figure() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    plug_measured(phone, wifi("a"), 300.0);
    phone.set_speed(wired(), Some(140.0));
    phone.set_speed_delay(wired(), Duration::from_millis(800));
    phone.plug_as(wired()).unwrap();
    let s = wait_until("the cable on top untested", 2, |s| s.active == Some(wired()));
    assert!(!info(&s, &wired()).measured, "taken before its speed test ends");
    assert_eq!(s.links, vec![wired(), wifi("a")]);
    // its figure is below Wi-Fi's: Wi-Fi takes over
    let s = wait_until("a back on top", 5, |s| s.active == Some(wifi("a")) && info(s, &wired()).measured);
    assert_eq!(s.links, vec![wifi("a"), wired()]);
    phone.unplug_id(&wired());
    let s = wait_until("the cable gone", 5, |s| !up(s, &wired()));
    assert_eq!(s.links, vec![wifi("a")]);
    // back: its cached figure ranks it at once, no test and no switch
    phone.clear_calls();
    let mut ev = Link::global().events();
    phone.plug_as(wired()).unwrap();
    let s = settle();
    assert_eq!((s.active.clone(), s.links.clone()), (Some(wifi("a")), vec![wifi("a"), wired()]));
    assert!(info(&s, &wired()).cached);
    assert!(phone.speed_calls().is_empty(), "{:?}", phone.speed_calls());
    assert!(actives(&drain(&mut ev)).is_empty(), "no switch to the slower cable");
}

#[test]
fn the_last_link_used_is_kept_and_saved() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    assert_eq!(Link::global().status().last_link, None);
    plug_measured(phone, wired(), 65.0);
    wait_until("the cable is the last link", 5, |s| s.last_link == Some(Kind::Wired));
    phone.plug_as(bt()).unwrap();
    phone.unplug_id(&wired());
    wait_until("Bluetooth is the last link", 5, |s| s.active == Some(bt()) && s.last_link == Some(Kind::Bluetooth));
    // nothing up: the last link stays what it was
    phone.unplug_id(&bt());
    let s = wait_until("nothing up", 5, |s| s.transports.is_empty());
    assert_eq!(s.last_link, Some(Kind::Bluetooth));
    let until = Instant::now() + Duration::from_secs(5);
    while datalink::store::load().last_link != Some(Kind::Bluetooth) {
        assert!(Instant::now() < until, "last link not saved");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_cable_event_runs_only_the_cable_workflow() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["a"]));
    phone.plug_as(bt()).unwrap();
    plug_measured(phone, wifi("a"), 50.0);
    let before = settle();
    phone.clear_calls();
    let mut ev = link.events();
    // PC side: the phone on USB
    phone.set_speed(wired(), Some(300.0));
    phone.reachable(wired(), true);
    link.hint(Hint::Usb);
    let s = wait_until("the cable checked and active", 5, |s| s.active == Some(wired()));
    let s2 = settle();
    assert_eq!(runs(&s2, Workflow::Wifi), runs(&before, Workflow::Wifi), "no Wi-Fi workflow");
    assert_eq!(runs(&s2, Workflow::Bluetooth), runs(&before, Workflow::Bluetooth), "no Bluetooth workflow");
    assert!(runs(&s2, Workflow::Wired) > runs(&before, Workflow::Wired));
    assert!(phone.probe_calls().is_empty(), "no probe");
    assert!(phone.speed_calls().iter().all(|t| *t == wired()), "only the cable is tested: {:?}", phone.speed_calls());
    assert_eq!(s.links.first(), Some(&wired()));
    assert_eq!(steps(&drain(&mut ev), Workflow::Wired), vec![Step::Switch, Step::Check { kind: Kind::Wired }, Step::Switch]);
    // the cable checked again while up: it answers, nothing moves
    link.hint(Hint::PhoneApp);
    let s = settle();
    assert_eq!(s.active, Some(wired()));
    assert!(last(&s, Workflow::Wired).contains("answers"));

    // the phone side: its `wired` report runs the cable workflow, nothing else
    let n = PhoneNet { wifi: true, cellular: false, wired: false, bluetooth: true, wifi_net: Some("192.168.1.0/24".into()), ..Default::default() };
    baseline(phone, n.clone());
    let before = settle();
    phone.send_net(PhoneNet { wired: true, ..n });
    wait_until("the cable workflow ran", 5, |s| runs(s, Workflow::Wired) > runs(&before, Workflow::Wired));
    let s = settle();
    assert_eq!(runs(&s, Workflow::Wifi), runs(&before, Workflow::Wifi));
    assert_eq!(runs(&s, Workflow::Bluetooth), runs(&before, Workflow::Bluetooth));

    // cable out: the fastest link up takes over at once; the cable workflow finds no phone and stops
    let before = settle();
    phone.unplug_id(&wired());
    wait_until("Wi-Fi took over", 2, |s| s.active == Some(wifi("a")));
    link.hint(Hint::Usb);
    wait_until("the cable workflow ran", 5, |s| runs(s, Workflow::Wired) > runs(&before, Workflow::Wired));
    let s = settle();
    assert!(last(&s, Workflow::Wired).contains("does not answer"), "{}", last(&s, Workflow::Wired));
    assert_eq!(s.links, vec![wifi("a"), bt()]);
    assert_eq!(runs(&s, Workflow::Wifi), runs(&before, Workflow::Wifi));
}

#[test]
fn bluetooth_events_run_only_the_bluetooth_workflow() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wifi("a"), 50.0);
    let before = settle();
    phone.clear_calls();
    // the phone's BLE link came up: Bluetooth joins the list, last
    phone.reachable(bt(), true);
    link.hint(Hint::Bluetooth);
    let s = wait_until("Bluetooth up", 5, |s| up(s, &bt()));
    let s2 = settle();
    assert_eq!(s2.links, vec![wifi("a"), bt()]);
    assert_eq!(s2.active, Some(wifi("a")), "Wi-Fi stays above Bluetooth: {:?}", s.active);
    assert_eq!(runs(&s2, Workflow::Wifi), runs(&before, Workflow::Wifi));
    assert_eq!(runs(&s2, Workflow::Wired), runs(&before, Workflow::Wired));
    assert!(phone.probe_calls().is_empty());
    assert!(phone.speed_calls().is_empty(), "Bluetooth is never speed tested: {:?}", phone.speed_calls());

    // the PC's radio off: the BLE link drops, the workflow finds no phone over Bluetooth and stops
    let before = settle();
    phone.unplug_id(&bt());
    link.hint(Hint::Bluetooth);
    wait_until("the Bluetooth workflow ran", 5, |s| runs(s, Workflow::Bluetooth) > runs(&before, Workflow::Bluetooth));
    let s = settle();
    assert!(!up(&s, &bt()));
    assert!(last(&s, Workflow::Bluetooth).contains("does not answer"), "{}", last(&s, Workflow::Bluetooth));
    assert_eq!(s.active, Some(wifi("a")));
    assert_eq!(runs(&s, Workflow::Wifi), runs(&before, Workflow::Wifi));

    // the phone's radio: its `bluetooth` report runs the Bluetooth workflow only
    let n = PhoneNet { wifi: true, cellular: true, wired: false, bluetooth: false, wifi_net: None, ..Default::default() };
    baseline(phone, n.clone());
    let before = settle();
    phone.reachable(bt(), true);
    phone.send_net(PhoneNet { bluetooth: true, ..n });
    wait_until("Bluetooth back", 5, |s| up(s, &bt()));
    let s = settle();
    assert_eq!(runs(&s, Workflow::Bluetooth), runs(&before, Workflow::Bluetooth) + 1);
    assert_eq!(runs(&s, Workflow::Wifi), runs(&before, Workflow::Wifi));
    assert_eq!(runs(&s, Workflow::Wired), runs(&before, Workflow::Wired));
}

#[test]
fn wifi_change_with_only_cached_methods_switches_at_once_without_tests() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    // the first time on this network: both methods probed over Bluetooth and speed tested
    phone.set_methods(Some(&["m1", "m2"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.set_speed(wifi("m2"), Some(90.0));
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    wait_until("m2 active", 10, |s| s.active == Some(wifi("m2")));
    let s = settle();
    assert_eq!(phone.probe_calls(), vec![vec!["m1".to_string(), "m2".to_string()]]);
    assert_eq!(phone.probe_vias(), vec![Kind::Bluetooth]);
    assert_eq!(s.links, vec![wifi("m2"), wifi("m1"), bt()]);
    wait_cached("m2", 90.0);
    let net = datalink::store::net(datalink::testing::NETWORK);
    assert_eq!(net.probed.keys().cloned().collect::<Vec<_>>(), vec!["m1", "m2"]);

    // both drop (still reachable at their saved targets); the phone would now test slower on m2,
    // but the cache decides
    phone.unplug_id(&wifi("m1"));
    phone.unplug_id(&wifi("m2"));
    settle();
    phone.clear_calls();
    phone.reachable(wifi("m1"), true);
    phone.reachable(wifi("m2"), true);
    phone.set_speed(wifi("m2"), Some(10.0));
    let mut ev = link.events();
    link.hint(Hint::Network);
    let s = wait_until("m2 back", 10, |s| s.active == Some(wifi("m2")));
    let s2 = settle();
    assert!(phone.probe_calls().is_empty(), "a known network is not probed again: {:?}", phone.probe_calls());
    assert!(phone.speed_calls().is_empty(), "cached methods are not tested: {:?}", phone.speed_calls());
    let m2 = info(&s2, &wifi("m2"));
    assert!(m2.cached && !m2.measured && m2.listed);
    assert_eq!(m2.mbps, Some(90.0), "{:?}", s.active);
    // the cache note is an event; the status keeps the first run's result
    assert!(matches!(s2.last_probe, Some(ProbeProgress::Finished { .. })), "{:?}", s2.last_probe);
    let seen = drain(&mut ev);
    assert!(probe_steps(&seen).contains(&ProbeProgress::Cached { methods: 2, worked: 2 }), "{:?}", probe_steps(&seen));
    assert_eq!(
        steps(&seen, Workflow::Wifi),
        vec![Step::Switch, Step::Methods { saved: 2, testing: 0, tested: 0 }, Step::Switch]
    );
    // off Bluetooth to Wi-Fi, ending on m2 and never back: the two cached links come up side by
    // side, so m1 may lead for a moment if it is up first
    let a = actives(&seen);
    assert!(a == vec![Some(wifi("m2"))] || a == vec![Some(wifi("m1")), Some(wifi("m2"))], "{a:?}");
}

#[test]
fn wifi_change_uses_cached_first_and_adds_new_methods_as_each_test_ends() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.plug_as(bt()).unwrap();
    let n = PhoneNet { wifi: true, cellular: true, bluetooth: true, wifi_net: Some("10.0.0.0/24".into()), ..Default::default() };
    baseline(phone, n.clone());
    link.hint(Hint::Network);
    wait_until("m1 active", 10, |s| s.active == Some(wifi("m1")));
    settle();
    phone.unplug_id(&wifi("m1"));
    settle();
    phone.reachable(wifi("m1"), true);
    phone.clear_calls();
    // the phone moved to another Wi-Fi network: a new pair of networks, probed; m1 was measured
    // with the phone there before (a probe there never finished), so it is cached; m2 and m3 are
    // new (m3 the fastest and the slowest to test)
    datalink::store::update(|f| {
        let pair = datalink::store::pair_key(datalink::testing::NETWORK, Some("wifi:10.0.1.0/24"));
        f.nets.entry(pair).or_default().speeds.insert("wifi:m1".into(), 40.0);
    });
    phone.set_methods(Some(&["m1", "m2", "m3"]));
    phone.set_speed(wifi("m2"), Some(90.0));
    phone.set_speed(wifi("m3"), Some(200.0));
    phone.set_speed_delay(wifi("m2"), Duration::from_millis(300));
    phone.set_speed_delay(wifi("m3"), Duration::from_millis(1500));
    // a break long enough to see between the two tests
    link.set_timing(Duration::from_millis(400), Duration::from_secs(5));
    let mut ev = link.events();
    phone.send_net(PhoneNet { wifi_net: Some("10.0.1.0/24".into()), ..n });
    // the cached link is used at once, while the new ones are tested one after another
    wait_until("m1 at once", 5, |s| s.active == Some(wifi("m1")));
    let s = wait_until("m2 tested", 5, |s| s.transports.iter().any(|t| t.transport == Some(wifi("m2")) && t.measured));
    // both new ones joined the list as they came up; m3 trails until its test
    assert_eq!(s.links, vec![wifi("m2"), wifi("m1"), wifi("m3"), bt()], "m2 moved up as its test ended");
    assert!(!info(&s, &wifi("m3")).measured, "m3 not tested yet");
    // the list changed and its top with it: the rule switched to m2 at once
    wait_until("m2 active", 2, |s| s.active == Some(wifi("m2")));
    let s = wait_until("m3 active after its test", 10, |s| s.active == Some(wifi("m3")));
    assert_eq!(s.links, vec![wifi("m3"), wifi("m2"), wifi("m1"), bt()]);
    settle();
    // every method is tested, the cached one too (its cached figure only went first)
    let tested: Vec<TransportId> = phone.speed_calls();
    assert!([wifi("m1"), wifi("m2"), wifi("m3")].iter().all(|t| tested.contains(t)), "{tested:?}");
    let seen = drain(&mut ev);
    // Bluetooth is left for the cached m1 at once, then each clearly faster result takes over
    let a = actives(&seen);
    assert!(a.ends_with(&[Some(wifi("m1")), Some(wifi("m2")), Some(wifi("m3"))]) && a.len() <= 5, "{a:?}");
}

#[test]
fn wifi_change_with_nothing_up_stops() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    let before = settle();
    link.hint(Hint::Network);
    wait_until("the Wi-Fi workflow ran", 10, |s| runs(s, Workflow::Wifi) > runs(&before, Workflow::Wifi));
    let s = settle();
    assert_eq!(last(&s, Workflow::Wifi), "nothing is up to probe over");
    assert!(phone.probe_calls().is_empty());
    assert_eq!(s.reach, Reach::Unreachable, "the search ran and found nothing");
}

#[test]
fn the_cache_is_keyed_by_network_identity_not_name() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    // two networks that would both be called "Home": different routers, different identities
    phone.set_network(Some("home-router-1"));
    phone.set_methods(Some(&["m1"]));
    phone.set_speed(wifi("m1"), Some(50.0));
    // the second network's probe runs over m1, the link in use: the phone serves `_probe`
    serve_probe(phone);
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    wait_until("m1 on the first", 10, |s| s.transports.iter().any(|t| t.transport == Some(wifi("m1")) && t.measured));
    settle();
    phone.clear_calls();
    // the other "Home": nothing cached there, so m1 is tested again and saved there
    phone.set_network(Some("home-router-2"));
    phone.set_speed(wifi("m1"), Some(20.0));
    link.hint(Hint::Network);
    wait_until("tested on the second", 10, |_| phone.speed_calls().contains(&wifi("m1")));
    let s = settle();
    assert_eq!(info(&s, &wifi("m1")).mbps, Some(20.0));
    // back on the first: its own figure first (a hit), then tested again and updated there only
    phone.clear_calls();
    phone.set_network(Some("home-router-1"));
    phone.set_speed(wifi("m1"), Some(45.0));
    phone.set_speed_delay(wifi("m1"), Duration::from_millis(600));
    link.hint(Hint::Network);
    wait_until("ranked by the first's figure", 10, |s| s.transports.iter().any(|t| t.transport == Some(wifi("m1")) && t.mbps == Some(50.0)));
    wait_until("tested again", 10, |s| s.transports.iter().any(|t| t.transport == Some(wifi("m1")) && t.measured && t.mbps == Some(45.0)));
    settle();
    let f = datalink::store::load();
    assert_eq!(f.nets.get("home-router-1").and_then(|n| n.speeds.get("wifi:m1")), Some(&45.0));
    assert_eq!(f.nets.get("home-router-2").and_then(|n| n.speeds.get("wifi:m1")), Some(&20.0), "the other network's figure is its own");
}

#[test]
fn the_probe_runs_over_a_wifi_only_link_through_the_data_link() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["a", "b"]));
    plug_measured(phone, wifi("a"), 50.0);
    settle();
    phone.clear_calls();
    // the phone serves no `_probe`: the probe cannot run, the cache is used, nothing is dropped
    link.hint(Hint::Network);
    wait_until("probe tried", 5, |_| !phone.probe_vias().is_empty());
    let s = settle();
    assert_eq!(phone.probe_vias(), vec![Kind::Wifi]);
    assert!(matches!(&s.last_probe, Some(ProbeProgress::Skipped { reason }) if reason.contains("probe channel")), "{:?}", s.last_probe);
    assert!(up(&s, &wifi("a")));
    assert!(last(&s, Workflow::Wifi).contains("cache used"), "{}", last(&s, Workflow::Wifi));
    // it does: the coordination runs on a `_probe` channel of the Wi-Fi session, and b is found
    // (the owner's run: the one that ended stands for this network otherwise)
    serve_probe(phone);
    phone.clear_calls();
    phone.set_speed(wifi("b"), Some(120.0));
    datalink::setup::start_background_probe().unwrap();
    wait_until("b found over Wi-Fi only", 10, |s| s.active == Some(wifi("b")));
    let s = settle();
    assert_eq!(phone.probe_vias(), vec![Kind::Wifi]);
    assert!(matches!(&s.last_probe, Some(ProbeProgress::Cached { methods: 1, worked: 1 }) | Some(ProbeProgress::Finished { .. })), "{:?}", s.last_probe);
    assert_eq!(s.links, vec![wifi("b"), wifi("a")]);
}

#[test]
fn a_dropped_link_is_repaired_and_used_again() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.plug_as(bt()).unwrap();
    plug_measured(phone, wifi("a"), 50.0);
    let before = settle();
    phone.clear_calls();
    let mut ev = link.events();
    // the connection drops while the phone is still reachable on it
    phone.drop_link(&wifi("a"));
    wait_until("back on a", 5, |s| s.active == Some(wifi("a")) && s.transports.len() == 2);
    let s = settle();
    let seen = drain(&mut ev);
    assert_eq!(actives(&seen), vec![Some(bt()), Some(wifi("a"))], "Bluetooth carried it while a was repaired");
    assert!(info(&s, &wifi("a")).cached, "it rejoined by its cached speed");
    assert!(phone.speed_calls().is_empty() && phone.probe_calls().is_empty());
    for w in Workflow::ALL {
        assert_eq!(runs(&s, w), runs(&before, w), "no workflow ran for the repair: {w:?}");
    }
    // a drop that cannot be repaired stays down: the next link keeps the traffic
    phone.unplug_id(&wifi("a"));
    let s = wait_until("Bluetooth", 5, |s| s.active == Some(bt()));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!up(&Link::global().status(), &wifi("a")), "{:?}", s.links);
}

#[test]
fn events_during_a_run_make_one_more_run_of_that_workflow() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1"]));
    phone.set_probe(Duration::from_millis(400), true);
    phone.plug_as(bt()).unwrap();
    let before = settle();
    link.hint(Hint::Network);
    wait_until("probing", 5, |_| !phone.probe_calls().is_empty());
    for h in [Hint::Network, Hint::Phone, Hint::Network, Hint::Saved, Hint::Network] {
        link.hint(h);
    }
    let s = settle();
    assert_eq!(runs(&s, Workflow::Wifi), runs(&before, Workflow::Wifi) + 2, "the first run and one more for everything during it");
    assert_eq!(phone.probe_calls().len(), 1, "the run that ended is not probed again");
    assert_eq!(runs(&s, Workflow::Wired), runs(&before, Workflow::Wired), "Wi-Fi events never run the cable workflow");
    assert_eq!(runs(&s, Workflow::Bluetooth), runs(&before, Workflow::Bluetooth));
    assert!(matches!(s.last_probe, Some(ProbeProgress::Skipped { .. })), "{:?}", s.last_probe);
    // one more event, one more run, still no probe
    link.hint(Hint::Network);
    wait_until("ran again", 5, |s| runs(s, Workflow::Wifi) == runs(&before, Workflow::Wifi) + 3);
    settle();
    assert_eq!(phone.probe_calls().len(), 1);
}

#[test]
fn the_phone_losing_wifi_drops_wifi_at_once_and_runs_the_wifi_workflow() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    phone.set_methods(Some(&["d"]));
    phone.plug_as(bt()).unwrap();
    let n = PhoneNet { wifi: true, cellular: true, wired: false, bluetooth: true, wifi_net: Some("10.0.0.0/24".into()), ..Default::default() };
    baseline(phone, n.clone());
    plug_measured(phone, wifi("d"), 30.0);
    let before = settle();
    // the same report again is no news
    phone.send_net(n.clone());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(settle().rechecks, before.rechecks);
    // another Wi-Fi network on the phone (same interfaces): the Wi-Fi workflow
    phone.send_net(PhoneNet { wifi_net: Some("10.0.1.0/24".into()), ..n.clone() });
    wait_until("Wi-Fi workflow", 5, |s| runs(s, Workflow::Wifi) > runs(&before, Workflow::Wifi));
    let before = settle();
    // Wi-Fi off on the phone: wifi goes at once, Bluetooth takes over
    phone.reachable(wifi("d"), false);
    phone.set_speed(wifi("d"), None);
    phone.send_net(PhoneNet { wifi: false, wifi_net: None, ..n });
    let s = wait_until("wifi dropped on the report", 3, |s| !up(s, &wifi("d")));
    assert_eq!(s.active, Some(bt()));
    wait_until("Wi-Fi workflow", 5, |s| runs(s, Workflow::Wifi) > runs(&before, Workflow::Wifi));
    let s = settle();
    assert_eq!(runs(&s, Workflow::Wired), runs(&before, Workflow::Wired));
    assert_eq!(runs(&s, Workflow::Bluetooth), runs(&before, Workflow::Bluetooth));
}

#[test]
fn nothing_up_searches_saved_links_then_asks_for_bluetooth_or_the_cable() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    // total loss with a saved target still reachable: the search brings it up
    phone.plug_as(wifi("a")).unwrap();
    phone.set_speed(wifi("other"), Some(40.0));
    phone.reachable(wifi("other"), true);
    let mut ev = link.events();
    phone.unplug_id(&wifi("a"));
    let s = wait_until("the saved target came up", 10, |s| s.active == Some(wifi("other")));
    assert_eq!(s.reach, Reach::Up);
    wait_until("its speed test", 5, |s| s.transports.iter().any(|t| t.transport == Some(wifi("other")) && t.measured && t.listed));
    let seen = drain(&mut ev);
    assert!(seen.iter().any(|e| matches!(e, Event::Reach { reach: Reach::Searching })), "searching while nothing was up");
    assert!(!seen.iter().any(|e| matches!(e, Event::Reach { reach: Reach::Unreachable })), "no prompt when something came up");
    settle();

    // nothing reachable at all: the search's bounded retries, then the prompt's state
    let mut ev = link.events();
    phone.unplug_id(&wifi("other"));
    let s = wait_until("unreachable", 15, |s| s.reach == Reach::Unreachable && !s.rechecking);
    assert!(s.transports.is_empty());
    assert_eq!(s.active, None);
    let reach: Vec<Reach> = drain(&mut ev).iter().filter_map(|e| if let Event::Reach { reach } = e { Some(*reach) } else { None }).collect();
    assert_eq!(reach, vec![Reach::Searching, Reach::Unreachable]);
    // it stays so: no timer keeps looking
    let n = s.rechecks;
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(Link::global().status().rechecks, n);
    // an event looks again: the cable is in now
    phone.set_speed(wired(), Some(300.0));
    phone.reachable(wired(), true);
    link.hint(Hint::Usb);
    let s = wait_until("wired after the usb event", 5, |s| s.active == Some(wired()));
    assert_eq!(s.reach, Reach::Up);
}

#[test]
fn bluetooth_is_tried_when_paired_or_reported_even_if_never_up_before() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wifi("a"), 50.0);
    let n = PhoneNet { wifi: true, cellular: true, bluetooth: false, ..Default::default() };
    baseline(phone, n.clone());
    // the phone answers over Bluetooth, but nothing here points at it: not tried
    phone.set_bluetooth_seen(BluetoothSeen { radio_on: true, paired: false, heard: false });
    phone.reachable(bt(), true);
    let before = settle();
    link.hint(Hint::Bluetooth);
    wait_until("the Bluetooth workflow ran", 5, |s| runs(s, Workflow::Bluetooth) > runs(&before, Workflow::Bluetooth));
    let s = settle();
    assert!(!up(&s, &bt()));
    // paired over classic Bluetooth only, never up before, not "connected": tried, and it comes up
    phone.set_bluetooth_seen(BluetoothSeen { radio_on: true, paired: true, heard: false });
    link.hint(Hint::Bluetooth);
    wait_until("Bluetooth up when paired", 5, |s| up(s, &bt()));
    settle();
    // not paired, but the phone reports its Bluetooth on: tried too
    phone.unplug_id(&bt());
    phone.set_bluetooth_seen(BluetoothSeen { radio_on: true, paired: false, heard: false });
    link.forget_cache();
    settle();
    // past the repair's reconnects
    std::thread::sleep(Duration::from_millis(4500));
    phone.reachable(bt(), true);
    phone.send_net(PhoneNet { bluetooth: true, ble: Some("on".into()), ..n.clone() });
    wait_until("Bluetooth up on the phone's report", 5, |s| up(s, &bt()));
    // every Bluetooth change on the phone runs the workflow, even with the same on/off
    let before = settle();
    phone.send_net(PhoneNet { bluetooth: true, ble: Some("on".into()), ble_central: Some(true), ble_seq: Some(7), ..n });
    wait_until("the Bluetooth workflow ran", 5, |s| runs(s, Workflow::Bluetooth) > runs(&before, Workflow::Bluetooth));
    let s = settle();
    assert_eq!(runs(&s, Workflow::Wifi), runs(&before, Workflow::Wifi));
    // the radio off here: not tried whatever else says so
    phone.unplug_id(&bt());
    std::thread::sleep(Duration::from_millis(4500));
    phone.reachable(bt(), true);
    phone.set_bluetooth_seen(BluetoothSeen { radio_on: false, paired: true, heard: true });
    let before = settle();
    link.hint(Hint::Bluetooth);
    wait_until("the Bluetooth workflow ran", 5, |s| runs(s, Workflow::Bluetooth) > runs(&before, Workflow::Bluetooth));
    assert!(!up(&settle(), &bt()));
}

#[test]
fn a_probe_that_hangs_is_bounded_releases_the_lock_and_reports() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    link.set_timing(Duration::from_millis(50), Duration::from_millis(300));
    phone.set_methods(Some(&["m1"]));
    phone.plug_as(bt()).unwrap();
    let before = settle();
    phone.set_probe_hangs(true);
    link.hint(Hint::Network);
    wait_until("the probe holds the profile job lock", 5, |s| s.probe_running && !phone.job_free());
    let s = wait_until("the Wi-Fi workflow ended", 5, |s| runs(s, Workflow::Wifi) > runs(&before, Workflow::Wifi) && !s.probe_pending);
    assert!(!s.probe_running);
    assert!(phone.job_free(), "the lock is released");
    assert!(matches!(&s.last_probe, Some(ProbeProgress::Skipped { reason }) if reason.contains("longer")), "{:?}", s.last_probe);
    assert_eq!(s.active, Some(bt()), "the link keeps working");
}

#[test]
fn a_long_wifi_run_does_not_delay_a_bluetooth_run() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1"]));
    phone.set_probe(Duration::from_secs(3), false);
    phone.set_speed(wired(), Some(300.0));
    phone.plug_as(wired()).unwrap();
    settle();
    link.hint(Hint::Network);
    wait_until("probing", 5, |s| s.probe_running);
    let t0 = Instant::now();
    phone.reachable(bt(), true);
    link.hint(Hint::Bluetooth);
    let s = wait_until("Bluetooth up while the probe runs", 2, |s| up(s, &bt()));
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    assert!(s.probe_pending, "the Wi-Fi run is still going");
    let mut both = false;
    for w in &s.workflows {
        both |= w.workflow == Workflow::Wifi && w.running;
    }
    assert!(both);
    settle();
}

#[test]
fn a_cable_or_bluetooth_that_stops_answering_leaves_the_list() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wifi("a"), 50.0);
    phone.set_speed(wired(), Some(300.0));
    phone.plug_as(wired()).unwrap();
    phone.plug_as(bt()).unwrap();
    let s = wait_until("cable active", 5, |s| s.active == Some(wired()));
    assert_eq!(s.links, vec![wired(), wifi("a"), bt()]);
    settle();
    // the cable is still there but the phone no longer answers on it
    phone.mute(wired(), true);
    link.hint(Hint::Usb);
    let s = wait_until("the cable left the list", 8, |s| !s.links.contains(&wired()));
    assert_eq!(s.active, Some(wifi("a")), "the next link carries the traffic");
    // the same for Bluetooth
    phone.mute(bt(), true);
    link.hint(Hint::Bluetooth);
    // Bluetooth's check waits longer (its pong can queue behind data)
    let s = wait_until("Bluetooth left the list", 15, |s| !s.links.contains(&bt()));
    assert_eq!(s.links, vec![wifi("a")]);
    phone.mute(wired(), false);
    phone.mute(bt(), false);
}

#[test]
fn the_list_rule_keeps_the_active_link_unless_the_top_changes() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    plug_measured(phone, wifi("a"), 50.0);
    phone.plug_as(bt()).unwrap();
    settle();
    let mut ev = Link::global().events();
    // below the top: the list changes, the active link does not
    plug_measured(phone, wifi("b"), 30.0);
    phone.unplug_id(&bt());
    let s = settle();
    assert_eq!(s.links, vec![wifi("a"), wifi("b")]);
    assert!(actives(&drain(&mut ev)).is_empty(), "no switch while the top stays");
    // a new top: switched at once
    plug_measured(phone, wifi("c"), 100.0);
    wait_until("c active", 5, |s| s.active == Some(wifi("c")));
    assert_eq!(actives(&drain(&mut ev)), vec![Some(wifi("c"))]);
}

#[test]
fn bluetooth_is_the_last_resort_whatever_its_speed() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    // Bluetooth alone: used, camera refused
    phone.set_speed(bt(), Some(2.0));
    phone.plug_as(bt()).unwrap();
    let s = wait_until("Bluetooth active", 5, |s| s.active == Some(bt()));
    assert_eq!(s.links, vec![bt()]);
    // never speed tested: no test, no figure, whatever the phone would measure
    let s = settle();
    assert!(!phone.speed_calls().contains(&bt()), "Bluetooth was speed tested: {:?}", phone.speed_calls());
    assert!(!info(&s, &bt()).measured && info(&s, &bt()).mbps.is_none());
    assert!(settle().refused.iter().any(|x| x == "camera"), "camera is refused while Bluetooth is active");
    // a Wi-Fi link slower than Bluetooth's figure still leads
    plug_measured(phone, wifi("a"), 1.0);
    let s = wait_until("a active", 5, |s| s.active == Some(wifi("a")));
    assert_eq!(s.links, vec![wifi("a"), bt()]);
    assert!(settle().refused.is_empty());
}

fn retry(s: &Status, w: Workflow) -> datalink::RetryInfo {
    s.retries.iter().find(|r| r.workflow == w).cloned().expect("retry info")
}

#[test]
fn bluetooth_is_retried_in_the_background_until_it_comes_up() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wifi("a"), 50.0);
    // the phone is paired but does not answer over Bluetooth yet
    link.hint(Hint::Bluetooth);
    settle();
    link.set_retry(Some(Duration::from_millis(200)));
    let s = wait_until("tried twice", 5, |s| retry(s, Workflow::Bluetooth).tries >= 2);
    let r = retry(&s, Workflow::Bluetooth);
    assert!(r.last.is_some() && r.last_at_ms.is_some(), "{r:?}");
    assert!(!up(&s, &bt()));
    // the phone answers now; no event says so: the retry finds it
    phone.reachable(bt(), true);
    wait_until("Bluetooth up by the retry", 5, |s| up(s, &bt()));
    let s = wait_until("paused while up", 5, |s| retry(s, Workflow::Bluetooth).paused.is_some());
    assert_eq!(retry(&s, Workflow::Bluetooth).next_at_ms, None);
    let n = retry(&s, Workflow::Bluetooth).tries;
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(retry(&link.status(), Workflow::Bluetooth).tries, n, "no tries while it is up");
    link.set_retry(None);
    settle();
}

#[test]
fn the_retry_pauses_while_the_radio_is_off_and_resumes_on_its_event() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_bluetooth_seen(BluetoothSeen { radio_on: false, paired: true, heard: false });
    link.set_retry(Some(Duration::from_millis(100)));
    let s = wait_until("paused", 5, |s| retry(s, Workflow::Bluetooth).paused.as_deref() == Some("Bluetooth is off on this PC"));
    let n = retry(&s, Workflow::Bluetooth).tries;
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(retry(&link.status(), Workflow::Bluetooth).tries, n, "no tries while the radio is off");
    // radio on: its event resumes the retry
    phone.set_bluetooth_seen(BluetoothSeen { radio_on: true, paired: true, heard: false });
    link.hint(Hint::Bluetooth);
    wait_until("trying again", 5, |s| retry(s, Workflow::Bluetooth).tries > n);
    link.set_retry(None);
    settle();
}

#[test]
fn the_retry_waits_for_a_pairing_in_flight_and_resumes_at_its_end() {
    use bluetooth::bond::PairNote;
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    // the user is tapping Pair on the iPhone: the 5 s retry must not start a bring-up beside it
    phone.pairing_note(PairNote::Confirm { pin: Some("268576".into()) });
    assert!(link.status().bluetooth_pairing.is_some());
    link.set_retry(Some(Duration::from_millis(100)));
    let s = wait_until("paused while pairing", 5, |s| retry(s, Workflow::Bluetooth).paused.as_deref() == Some(datalink::link::PAIRING_PAUSE));
    let n = retry(&s, Workflow::Bluetooth).tries;
    let runs_before = runs(&s, Workflow::Bluetooth);
    std::thread::sleep(Duration::from_millis(600));
    let s = link.status();
    assert_eq!(retry(&s, Workflow::Bluetooth).tries, n, "a retry ran during the pairing");
    assert_eq!(runs(&s, Workflow::Bluetooth), runs_before, "a Bluetooth run started during the pairing");
    // the pairing ends: its end wakes the retry, no other event needed
    phone.reachable(bt(), true);
    phone.pairing_note(PairNote::Done { paired: true, status: "Paired".into() });
    wait_until("up after the pairing", 5, |s| up(s, &bt()));
    assert!(link.status().bluetooth_bonded);
    link.set_retry(None);
    settle();
}

#[test]
fn the_retry_never_overlaps_an_event_run_and_an_event_restarts_its_countdown() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wifi("a"), 50.0);
    settle();
    // a slow event run of the Bluetooth workflow
    phone.set_detect_delay(Duration::from_millis(800));
    link.set_retry(Some(Duration::from_millis(100)));
    wait_until("the retry runs", 5, |s| retry(s, Workflow::Bluetooth).tries >= 1);
    wait_until("between tries", 5, |s| !s.workflows.iter().any(|w| w.workflow == Workflow::Bluetooth && w.running));
    let before = link.status();
    link.hint(Hint::Bluetooth);
    let t0 = Instant::now();
    let tries = retry(&before, Workflow::Bluetooth).tries;
    // while the event's run goes, the retry's ticks are skipped
    let mut seen_running = false;
    while t0.elapsed() < Duration::from_millis(600) {
        let s = link.status();
        if let Some(w) = s.workflows.iter().find(|w| w.workflow == Workflow::Bluetooth) {
            if w.running {
                seen_running = true;
                assert!(!w.retry, "the event's run, not a retry");
            }
        }
        assert!(retry(&s, Workflow::Bluetooth).tries <= tries + 1, "a retry ran beside the event run");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(seen_running);
    let s = wait_until("event run done", 5, |s| runs(s, Workflow::Bluetooth) > runs(&before, Workflow::Bluetooth));
    assert!(runs(&s, Workflow::Bluetooth) <= runs(&before, Workflow::Bluetooth) + 2, "{:?}", s.workflows);
    // events every 50 ms keep restarting the countdown: no retry tries meanwhile
    phone.set_detect_delay(Duration::ZERO);
    link.set_retry(Some(Duration::from_millis(400)));
    std::thread::sleep(Duration::from_millis(100));
    let tries = retry(&link.status(), Workflow::Bluetooth).tries;
    for _ in 0..16 {
        phone.send_net(PhoneNet { wifi: true, cellular: true, bluetooth: true, ble_seq: Some(1), ..Default::default() });
        link.hint(Hint::Bluetooth);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(retry(&link.status(), Workflow::Bluetooth).tries, tries, "each event restarted the countdown");
    link.set_retry(None);
    settle();
}

#[test]
fn wifi_is_retried_from_cached_targets_without_a_probe() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1", "m2"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    wait_until("m1 measured", 10, |s| s.transports.iter().any(|t| t.transport == Some(wifi("m1")) && t.measured));
    settle();
    // m1 drops and stays away for a while
    phone.unplug_id(&wifi("m1"));
    settle();
    phone.clear_calls();
    link.set_retry(Some(Duration::from_millis(150)));
    wait_until("tried", 5, |s| retry(s, Workflow::Wifi).tries >= 2);
    assert!(!up(&link.status(), &wifi("m1")));
    // it answers again: the retry brings it up by its cached speed, no probe, no test
    phone.reachable(wifi("m1"), true);
    let s = wait_until("m1 back", 5, |s| up(s, &wifi("m1")));
    assert!(phone.probe_calls().is_empty(), "the retry never probes a known network");
    assert!(phone.speed_calls().is_empty(), "{:?}", phone.speed_calls());
    assert!(info(&s, &wifi("m1")).cached);
    wait_until("paused while Wi-Fi is up", 5, |s| retry(s, Workflow::Wifi).paused.as_deref() == Some("Wi-Fi is up"));
    // the PC loses its network: no retry until the network event
    phone.unplug_id(&wifi("m1"));
    phone.set_network(None);
    link.hint(Hint::Network);
    wait_until("paused without a network", 5, |s| retry(s, Workflow::Wifi).paused.as_deref() == Some("this PC has no network"));
    link.set_retry(None);
    settle();
}

#[test]
fn failed_methods_are_cached_and_a_known_network_is_not_probed_again() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    // m2 does not work on this network
    phone.set_methods(Some(&["m1", "m2"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    wait_until("m1 measured", 10, |s| s.transports.iter().any(|t| t.transport == Some(wifi("m1")) && t.measured));
    settle();
    let net = datalink::store::net(datalink::testing::NETWORK);
    assert_eq!(net.probed.get("m2").map(|p| p.worked), Some(false), "a method that failed is cached as such");
    assert_eq!(net.probed.get("m1").map(|p| p.worked), Some(true));
    // more changes on the same network (a profile job ended): no probe, m2 not tried
    phone.clear_calls();
    phone.reachable(wifi("m2"), true);
    link.hint(Hint::Saved);
    let before = settle();
    link.hint(Hint::Saved);
    wait_until("ran again", 5, |s| runs(s, Workflow::Wifi) > runs(&before, Workflow::Wifi));
    let s = settle();
    assert!(phone.probe_calls().is_empty(), "{:?}", phone.probe_calls());
    assert!(!up(&s, &wifi("m2")), "a method that failed here stays skipped");
    assert!(last(&s, Workflow::Wifi).contains("known network"), "{}", last(&s, Workflow::Wifi));
    // another network: probed
    phone.set_network(Some("another-net"));
    link.hint(Hint::Network);
    wait_until("probed on the new network", 10, |_| phone.probe_calls().len() == 1);
    settle();
}

#[test]
fn a_wifi_runs_own_echo_does_not_run_it_again_and_an_aborted_probe_does_not_loop() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    link.set_echo(Duration::from_secs(3));
    phone.set_methods(Some(&["m1"]));
    // the probe is cut off (the phone's coordination port taken over): nothing is cached
    phone.set_probe(Duration::from_millis(300), true);
    phone.plug_as(bt()).unwrap();
    let before = settle();
    // what the app's glue does: every end of a run (and every probe step) comes back as a hint,
    // as the watcher's held cable connection reporting the phone's network did
    let mut ev = link.events();
    let echo = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            match ev.try_recv() {
                Ok(Event::Workflow { .. } | Event::Probe { .. }) => Link::global().hint(Hint::Network),
                Ok(_) => {}
                Err(broadcast::error::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => {}
            }
        }
    });
    link.hint(Hint::Network);
    echo.join().unwrap();
    let s = settle();
    assert_eq!(runs(&s, Workflow::Wifi), runs(&before, Workflow::Wifi) + 1, "one run, no echo runs: {}", last(&s, Workflow::Wifi));
    assert_eq!(phone.probe_calls().len(), 1, "the aborted probe did not loop");
    // a real change runs it (and probes, nothing being cached yet)
    phone.set_network(Some("moved-net"));
    link.hint(Hint::Network);
    wait_until("probed after a real change", 5, |_| phone.probe_calls().len() == 2);
    settle();
    link.set_echo(Duration::ZERO);
}

#[test]
fn a_slow_bluetooth_link_stays_up_and_answers_under_a_flood() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    // about Bluetooth's real rate
    phone.set_rate(bt(), Some(20_000));
    phone.plug_as(bt()).unwrap();
    wait_until("Bluetooth active", 5, |s| s.active == Some(bt()));
    let mut svc = phone.serve("sink");
    let drain = std::thread::spawn(move || {
        if let Some(a) = svc.accept(Duration::from_secs(5)) {
            let mut r = a.into_blocking();
            let mut b = vec![0u8; 64 * 1024];
            while matches!(std::io::Read::read(&mut r, &mut b), Ok(n) if n > 0) {}
        }
    });
    let mut ch = link.open("sink", datalink::Priority::Bulk).expect("bulk channel over Bluetooth");
    let stop = Instant::now() + Duration::from_secs(8);
    let flood = std::thread::spawn(move || {
        let block = vec![7u8; 4096];
        while Instant::now() < stop {
            if std::io::Write::write_all(&mut ch, &block).is_err() {
                break;
            }
        }
    });
    // the workflow's check ping must get through the flood within its 3 s
    std::thread::sleep(Duration::from_secs(2));
    let before = link.status();
    link.hint(Hint::Bluetooth);
    let s = wait_until("checked", 6, |s| runs(s, Workflow::Bluetooth) > runs(&before, Workflow::Bluetooth));
    assert!(last(&s, Workflow::Bluetooth).contains("answers"), "{}", last(&s, Workflow::Bluetooth));
    // and the keepalive does not take it down while the flood goes on
    while Instant::now() < stop {
        assert!(up(&link.status(), &bt()), "Bluetooth went down under the flood");
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = flood.join();
    phone.unserve("sink");
    phone.unplug_id(&bt());
    let _ = drain.join();
}

#[test]
fn a_usbmux_restart_reopens_listen_and_the_cable_comes_up_without_a_hint() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wifi("a"), 50.0);
    phone.set_speed(wired(), Some(300.0));
    phone.usbmux_on(true);
    wait_until("listening", 5, |s| s.usb_listening);
    let before = settle();
    // Apple's service restarts (the phone handed back from WSL): the session ends, and the
    // iPhone arrives while nobody listens, so its attach is never seen
    let listens = phone.usbmux_listens();
    phone.usbmux_stop();
    wait_until("listen down", 5, |s| !s.usb_listening);
    phone.usb_attach(true);
    std::thread::sleep(Duration::from_millis(1200));
    assert!(phone.usbmux_listens() >= listens + 2, "the reopen is retried while usbmux refuses it");
    let s = link.status();
    assert!(!up(&s, &wired()));
    assert_eq!(runs(&s, Workflow::Wired), runs(&before, Workflow::Wired), "nothing tells the link yet");
    // usbmux takes Listen again: the listener reopens by itself, and the iPhone the new session
    // reports runs the cable workflow; no hint at all
    phone.usbmux_start();
    let s = wait_until("the cable up after the reopen", 8, |s| s.active == Some(wired()));
    assert!(s.usb_listening);
    assert_eq!(s.links.first(), Some(&wired()));
    // reopening while the cable is up runs nothing more
    let before = settle();
    phone.usbmux_stop();
    phone.usbmux_start();
    wait_until("listening again", 8, |s| s.usb_listening);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(runs(&settle(), Workflow::Wired), runs(&before, Workflow::Wired));
    phone.usbmux_on(false);
    settle();
}

#[test]
fn the_cable_is_retried_in_the_background_while_usbmux_lists_the_phone() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wifi("a"), 50.0);
    phone.set_speed(wired(), Some(300.0));
    // the iPhone is on USB but Tetherly does not answer on the cable yet
    phone.mute(wired(), true);
    phone.usbmux_on(true);
    phone.usb_attach(true);
    wait_until("listening", 5, |s| s.usb_listening);
    settle();
    link.set_retry(Some(Duration::from_millis(150)));
    let s = wait_until("tried twice", 5, |s| retry(s, Workflow::Wired).tries >= 2);
    assert!(!up(&s, &wired()));
    assert!(retry(&s, Workflow::Wired).last.is_some());
    // Tetherly answers now; no event says so: the retry finds it
    phone.mute(wired(), false);
    wait_until("the cable up by the retry", 5, |s| s.active == Some(wired()));
    let s = wait_until("paused while up", 5, |s| retry(s, Workflow::Wired).paused.as_deref() == Some("the cable is up"));
    assert_eq!(retry(&s, Workflow::Wired).next_at_ms, None);
    // unplugged: paused until the next attach, no tries meanwhile
    phone.usb_attach(false);
    phone.unplug_id(&wired());
    let s = wait_until("paused without the iPhone on USB", 5, |s| retry(s, Workflow::Wired).paused.as_deref() == Some("no iPhone on USB"));
    let n = retry(&s, Workflow::Wired).tries;
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(retry(&link.status(), Workflow::Wired).tries, n, "no tries without the iPhone on USB");
    link.set_retry(None);
    phone.usbmux_on(false);
    settle();
}

#[test]
fn the_cable_retry_never_overlaps_an_event_run() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wifi("a"), 50.0);
    phone.mute(wired(), true);
    phone.usbmux_on(true);
    phone.usb_attach(true);
    wait_until("listening", 5, |s| s.usb_listening);
    settle();
    // slow cable runs
    phone.set_detect_delay(Duration::from_millis(800));
    link.set_retry(Some(Duration::from_millis(100)));
    wait_until("the retry runs", 8, |s| retry(s, Workflow::Wired).tries >= 1);
    wait_until("between tries", 5, |s| !s.workflows.iter().any(|w| w.workflow == Workflow::Wired && w.running));
    let before = link.status();
    let tries = retry(&before, Workflow::Wired).tries;
    link.hint(Hint::Usb);
    let t0 = Instant::now();
    let mut seen_running = false;
    while t0.elapsed() < Duration::from_millis(600) {
        let s = link.status();
        if let Some(w) = s.workflows.iter().find(|w| w.workflow == Workflow::Wired) {
            if w.running {
                seen_running = true;
                assert!(!w.retry, "the event's run, not a retry");
            }
        }
        assert!(retry(&s, Workflow::Wired).tries <= tries + 1, "a retry ran beside the event run");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(seen_running);
    link.set_retry(None);
    phone.set_detect_delay(Duration::ZERO);
    phone.usbmux_on(false);
    settle();
}

fn pair(phone: &str) -> datalink::store::NetCache {
    datalink::store::net(&datalink::store::pair_key(datalink::testing::NETWORK, Some(phone)))
}

fn worked(c: &datalink::store::NetCache) -> Vec<String> {
    c.probed.iter().filter(|(_, p)| p.worked).map(|(m, _)| m.clone()).collect()
}

#[test]
fn the_phone_moving_to_cellular_is_a_new_network_pair_probed_over_the_link_in_use() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    let on_wifi = PhoneNet { wifi: true, cellular: true, bluetooth: true, wifi_net: Some("172.16.50.0/24".into()), ..Default::default() };
    // m1 and m2 reach the phone on the same Wi-Fi only; m3 (a hole punch) from anywhere
    phone.set_methods(Some(&["m1", "m2", "m3"]));
    for (m, mbps) in [("m1", 200.0), ("m2", 80.0), ("m3", 30.0)] {
        phone.set_speed(wifi(m), Some(mbps));
    }
    // the probe goes over the link in use: the phone serves `_probe`
    serve_probe(phone);
    phone.plug_as(bt()).unwrap();
    baseline(phone, on_wifi.clone());
    link.hint(Hint::Network);
    wait_until("3 Wi-Fi links", 10, |s| ["m1", "m2", "m3"].iter().all(|m| s.transports.iter().any(|t| t.transport == Some(wifi(m)) && t.measured)));
    settle();
    assert_eq!(phone.probe_calls().len(), 1);
    assert_eq!(worked(&pair("wifi:172.16.50.0/24")), vec!["m1", "m2", "m3"]);
    // Wi-Fi off on the phone, cellular on: the PC's network is the same, the pair is not. The
    // probe runs for it over the link in use (m3, the hole punch, back up before Bluetooth, the
    // last resort), and finds m3 only.
    phone.clear_calls();
    for m in ["m1", "m2"] {
        phone.reachable(wifi(m), false);
        phone.set_speed(wifi(m), None);
    }
    phone.send_net(PhoneNet { wifi: false, wifi_net: None, ..on_wifi.clone() });
    wait_until("probed for the new pair", 10, |_| phone.probe_calls().len() == 1);
    let s = wait_until("m3 back", 10, |s| up(s, &wifi("m3")));
    assert_eq!(phone.probe_vias(), vec![Kind::Wifi]);
    assert!(!up(&s, &wifi("m1")) && !up(&s, &wifi("m2")));
    let s = settle();
    assert!(last(&s, Workflow::Wifi).starts_with("probed"), "{}", last(&s, Workflow::Wifi));
    assert_eq!(worked(&pair("cellular")), vec!["m3"]);
    // the Wi-Fi pair's results stay as they were
    assert_eq!(worked(&pair("wifi:172.16.50.0/24")), vec!["m1", "m2", "m3"]);
    // back on the same Wi-Fi: its cache hits (its links come up at once) and every method is
    // probed again all the same
    phone.clear_calls();
    for (m, mbps) in [("m1", 200.0), ("m2", 80.0)] {
        phone.reachable(wifi(m), true);
        phone.set_speed(wifi(m), Some(mbps));
    }
    phone.send_net(on_wifi.clone());
    wait_until("all 3 back", 10, |s| ["m1", "m2", "m3"].iter().all(|m| up(s, &wifi(m))));
    let s = settle();
    assert_eq!(phone.probe_calls().len(), 1, "a network change probes every method: {:?}", phone.probe_calls());
    assert_eq!(s.active, Some(wifi("m1")));
    // another Wi-Fi on the phone: another pair, probed
    phone.send_net(PhoneNet { wifi_net: Some("10.9.0.0/24".into()), ..on_wifi });
    wait_until("probed for the other Wi-Fi", 10, |_| phone.probe_calls().len() == 1);
    settle();
}

#[test]
fn connects_that_fail_never_erase_cached_results() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    let on_wifi = PhoneNet { wifi: true, cellular: true, bluetooth: true, wifi_net: Some("192.168.5.0/24".into()), ..Default::default() };
    phone.set_methods(Some(&["m1", "m2"]));
    phone.set_speed(wifi("m1"), Some(60.0));
    phone.set_speed(wifi("m2"), Some(20.0));
    phone.plug_as(bt()).unwrap();
    baseline(phone, on_wifi);
    link.hint(Hint::Network);
    wait_until("both measured", 10, |s| ["m1", "m2"].iter().all(|m| s.transports.iter().any(|t| t.transport == Some(wifi(m)) && t.measured)));
    settle();
    let cached = pair("wifi:192.168.5.0/24");
    assert_eq!(worked(&cached), vec!["m1", "m2"]);
    // both stop answering at their saved targets (the phone's app suspended): event runs and
    // retries fail to connect, again and again
    phone.unplug_id(&wifi("m1"));
    phone.unplug_id(&wifi("m2"));
    phone.mute(wifi("m1"), true);
    phone.mute(wifi("m2"), true);
    phone.reachable(wifi("m1"), true);
    phone.reachable(wifi("m2"), true);
    settle();
    phone.clear_calls();
    for _ in 0..2 {
        let before = settle();
        link.hint(Hint::Saved);
        wait_until("ran", 5, |s| runs(s, Workflow::Wifi) > runs(&before, Workflow::Wifi));
    }
    link.set_retry(Some(Duration::from_millis(100)));
    wait_until("retried", 5, |s| retry(s, Workflow::Wifi).tries >= 2);
    link.set_retry(None);
    let s = settle();
    assert!(!up(&s, &wifi("m1")));
    assert!(s.errors.contains_key("wifi:m1"), "the failure shows as the last error: {:?}", s.errors);
    assert!(phone.probe_calls().is_empty());
    let after = pair("wifi:192.168.5.0/24");
    assert_eq!(after.probed, cached.probed, "the probe results stay");
    assert_eq!(after.speeds, cached.speeds, "the speeds stay");
    // they answer again: up by the cache, no probe and no test
    phone.mute(wifi("m1"), false);
    phone.mute(wifi("m2"), false);
    link.hint(Hint::Saved);
    let s = wait_until("both back", 10, |s| up(s, &wifi("m1")) && up(s, &wifi("m2")));
    assert!(info(&s, &wifi("m1")).cached);
    settle();
    assert!(phone.probe_calls().is_empty() && phone.speed_calls().is_empty());
}

#[test]
fn a_cache_from_before_pair_keys_is_taken_over_on_wifi_only() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let net = datalink::testing::NETWORK;
    datalink::store::update(|f| {
        let e = f.nets.entry(net.to_string()).or_default();
        e.probed.insert("m1".into(), datalink::store::Probed { worked: true, at_ms: 1 });
        e.speeds.insert("wifi:m1".into(), 100.0);
    });
    assert!(datalink::store::net_pair(net, Some("cellular")).probed.is_empty(), "never for cellular");
    assert_eq!(worked(&datalink::store::net_pair(net, Some("wifi:10.1.0.0/24"))), vec!["m1"]);
    assert_eq!(worked(&pair("wifi:10.1.0.0/24")), vec!["m1"], "saved under the pair");
    // an entry made with the phone on another Wi-Fi is not this one's
    datalink::store::update(|f| f.nets.get_mut(net).unwrap().phone_net = Some("10.2.0.0/24".into()));
    assert!(datalink::store::net_pair(net, Some("wifi:10.3.0.0/24")).probed.is_empty());
    assert_eq!(datalink::store::phone_key(&PhoneNet { wifi: false, cellular: true, ..Default::default() }), "cellular");
    Link::global().forget_cache();
}

/// The watcher's decisions, in order: (links, active, decision).
fn watches(seen: &[Event]) -> Vec<(Vec<datalink::LinkRank>, Option<TransportId>, datalink::Decision)> {
    seen.iter()
        .filter_map(|e| if let Event::Links { links, active, decision, .. } = e { Some((links.clone(), active.clone(), *decision)) } else { None })
        .collect()
}

fn ids(links: &[datalink::LinkRank]) -> Vec<TransportId> {
    links.iter().map(|l| l.transport.clone()).collect()
}

#[test]
fn each_result_moves_the_list_at_once() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1", "m2"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.set_speed(wifi("m2"), Some(90.0));
    // slow tests (side by side; m1's ends first): the provisional list is there to see
    phone.set_speed_delay(wifi("m1"), Duration::from_millis(800));
    phone.set_speed_delay(wifi("m2"), Duration::from_millis(1600));
    phone.plug_as(bt()).unwrap();
    settle();
    let mut ev = link.events();
    link.hint(Hint::Network);
    // both working methods are in the list before any test ends, Bluetooth last
    let s = wait_until("both listed untested", 5, |s| s.links.contains(&wifi("m1")) && s.links.contains(&wifi("m2")));
    assert!(s.transports.iter().filter(|t| t.transport.as_ref().is_some_and(|x| x.kind == Kind::Wifi)).all(|t| !t.measured), "{:?}", s.transports);
    assert_eq!(s.links.last(), Some(&bt()), "Bluetooth is the last resort");
    assert_eq!(s.active.as_ref().map(|a| a.kind), Some(Kind::Wifi), "a working Wi-Fi method replaces Bluetooth at once");
    // m1's result: in the list by its figure while m2 still waits for its test
    let s = wait_until("m1 measured", 5, |s| info(s, &wifi("m1")).measured);
    if !info(&s, &wifi("m2")).measured {
        assert_eq!(s.links, vec![wifi("m1"), wifi("m2"), bt()]);
    }
    // m2's result: a new top, switched to
    let s = wait_until("m2 measured and active", 10, |s| s.active == Some(wifi("m2")) && info(s, &wifi("m2")).measured);
    assert_eq!(s.links, vec![wifi("m2"), wifi("m1"), bt()]);
    settle();
    let w = watches(&drain(&mut ev));
    let measured = |l: &[datalink::LinkRank], n: &str| l.iter().any(|x| x.transport == wifi(n) && x.measured);
    let one = w.iter().position(|(l, _, _)| measured(l, "m1") && !measured(l, "m2")).expect("a report with m1's result alone");
    let both = w.iter().position(|(l, _, _)| measured(l, "m1") && measured(l, "m2")).expect("a report with both results");
    assert!(one < both, "{w:?}");
    let (l, active, d) = &w[both];
    assert_eq!(ids(l), vec![wifi("m2"), wifi("m1"), bt()]);
    assert_eq!(l[0].mbps, Some(90.0));
    // m2 is in use now: switched to on its figure, or kept if it was the first Wi-Fi link up
    assert_eq!(active.clone(), Some(wifi("m2")));
    assert!(matches!(d, datalink::Decision::Switch | datalink::Decision::Keep));
}

#[test]
fn a_wifi_link_takes_over_from_another_only_when_clearly_faster() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    plug_measured(phone, wifi("a"), 100.0);
    wait_until("a active", 5, |s| s.active == Some(wifi("a")));
    let mut ev = Link::global().events();
    // 1 % faster: listed above, but the link in use stays (each switch moves every channel)
    plug_measured(phone, wifi("b"), 101.0);
    let s = settle();
    assert_eq!(s.links, vec![wifi("b"), wifi("a")]);
    assert_eq!(s.active, Some(wifi("a")));
    // clearly faster (past datalink::link::WIFI_SWITCH_MARGIN): switched at once
    plug_measured(phone, wifi("c"), 120.0);
    wait_until("c active", 5, |s| s.active == Some(wifi("c")));
    // the cable comes in on top untested, and once its slower figure lands c is back
    plug_measured(phone, wired(), 60.0);
    let s = settle();
    assert_eq!(s.active, Some(wifi("c")));
    assert_eq!(s.links, vec![wifi("c"), wifi("b"), wifi("a"), wired()]);
    let seen = drain(&mut ev);
    assert_eq!(actives(&seen), vec![Some(wifi("c")), Some(wired()), Some(wifi("c"))]);
    let w = watches(&seen);
    assert!(w.iter().all(|x| x.2 == datalink::Decision::Keep || x.2 == datalink::Decision::Switch), "{w:?}");
}

#[test]
fn a_switch_does_not_wait_for_a_realtime_stream() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wifi("a"), 50.0);
    wait_until("a active", 5, |s| s.active == Some(wifi("a")));
    let mut svc = phone.serve("rt");
    let ch = link.open("rt", datalink::Priority::Realtime).unwrap();
    let a = svc.accept(Duration::from_secs(5)).unwrap();
    // the cable comes up mid-stream: the top of the list, switched to at once
    plug_measured(phone, wired(), 200.0);
    let s = wait_until("the cable mid-stream", 5, |s| s.active == Some(wired()));
    assert_eq!(s.links, vec![wired(), wifi("a")]);
    drop(ch);
    drop(a);
    phone.unserve("rt");
}

#[test]
fn links_are_pushed_when_they_work_and_removed_when_they_stop_and_each_change_is_reported() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    let mut ev = link.events();
    // slow tests: each link is in the list before its speed test ends
    phone.set_speed_delay(wifi("a"), Duration::from_millis(600));
    phone.set_speed(wifi("a"), Some(30.0));
    phone.plug_as(bt()).unwrap();
    phone.plug_as(wifi("a")).unwrap();
    let s = wait_until("a pushed untested", 2, |s| s.links.contains(&wifi("a")));
    assert!(!info(&s, &wifi("a")).measured, "pushed before its speed test");
    assert_eq!(s.active, Some(wifi("a")), "a working Wi-Fi link replaces Bluetooth at once");
    phone.set_speed(wired(), Some(10.0));
    phone.set_speed_delay(wired(), Duration::from_millis(600));
    phone.plug_as(wired()).unwrap();
    let s = wait_until("the cable pushed untested, leading", 2, |s| s.links.first() == Some(&wired()));
    assert!(!info(&s, &wired()).measured);
    assert_eq!(s.active, Some(wired()));
    // its figure is below a's: a takes over again
    wait_until("the cable measured", 5, |s| info(s, &wired()).measured);
    let s = wait_until("a back on top", 2, |s| s.active == Some(wifi("a")));
    assert_eq!(s.links, vec![wifi("a"), wired(), bt()]);
    // a stops working: removed at once, the next one takes over
    phone.unplug_id(&wifi("a"));
    let s = wait_until("a removed", 5, |s| !s.links.contains(&wifi("a")));
    assert_eq!(s.active, Some(wired()));
    let seen = drain(&mut ev);
    let changes: Vec<String> = seen.iter().filter_map(|e| if let Event::Links { change, .. } = e { Some(change.clone()) } else { None }).collect();
    for want in ["pushed bluetooth", "pushed wifi:a", "pushed wired", "removed wifi:a"] {
        assert!(changes.iter().any(|c| c.contains(want)), "{want}: {changes:?}");
    }
    assert!(changes.iter().any(|c| c == "re-measured"), "{changes:?}");
    assert!(changes.iter().any(|c| c == "re-ranked"), "{changes:?}");
}

#[test]
fn a_dead_active_link_is_left_at_once_even_mid_stream() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wifi("a"), 100.0);
    plug_measured(phone, wifi("b"), 40.0);
    wait_until("a active", 5, |s| s.active == Some(wifi("a")));
    let mut svc = phone.serve("rt");
    let _ch = link.open("rt", datalink::Priority::Realtime).unwrap();
    let _a = svc.accept(Duration::from_secs(5)).unwrap();
    let mut ev = link.events();
    phone.unplug_id(&wifi("a"));
    wait_until("b at once", 5, |s| s.active == Some(wifi("b")));
    let w = watches(&drain(&mut ev));
    assert!(w.iter().any(|(l, a, d)| ids(l) == vec![wifi("b")] && *a == Some(wifi("b")) && *d == datalink::Decision::Switch), "{w:?}");
    phone.unserve("rt");
}

fn probe_steps(seen: &[Event]) -> Vec<ProbeProgress> {
    seen.iter().filter_map(|e| if let Event::Probe { progress } = e { Some(progress.clone()) } else { None }).filter(|p| !matches!(p, ProbeProgress::Linkprobe { .. })).collect()
}

#[test]
fn the_probe_runs_once_and_nothing_restarts_it_but_a_new_network_or_the_owner() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1", "m2"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.set_probe(Duration::from_millis(800), false);
    phone.plug_as(bt()).unwrap();
    baseline(phone, PhoneNet { wifi: true, cellular: true, bluetooth: true, wifi_net: Some("10.0.0.0/24".into()), ..Default::default() });
    settle();
    let mut ev = link.events();
    // setup's end
    datalink::setup::hold_probe(true);
    datalink::setup::hold_probe(false);
    wait_until("probing", 5, |s| s.probe_running);
    // everything that used to restart it, while it runs: link changes, the phone's reports, the
    // Bluetooth carrier ending and reopening, setup's end again, the owner asking again
    link.hint(Hint::Saved);
    link.hint(Hint::Network);
    link.hint(Hint::Phone);
    link.hint(Hint::Bluetooth);
    phone.send_net(PhoneNet { wifi: true, cellular: true, bluetooth: true, wifi_net: Some("10.0.0.0/24".into()), ble_seq: Some(9), ..Default::default() });
    phone.drop_link(&bt());
    datalink::setup::hold_probe(true);
    datalink::setup::hold_probe(false);
    datalink::setup::start_background_probe().unwrap();
    wait_until("Bluetooth back", 5, |s| up(s, &bt()));
    let s = settle();
    assert_eq!(phone.probe_calls().len(), 1, "{:?}", phone.probe_calls());
    assert!(s.probe_done, "the run's result stands for this network");
    assert!(matches!(s.last_probe, Some(ProbeProgress::Finished { .. })), "{:?}", s.last_probe);
    // after it: more blips, the background retry, setup's end again: still one run
    link.set_retry(Some(Duration::from_millis(100)));
    phone.drop_link(&bt());
    wait_until("Bluetooth back again", 5, |s| up(s, &bt()));
    link.hint(Hint::Saved);
    datalink::setup::hold_probe(true);
    datalink::setup::hold_probe(false);
    wait_until("retried", 5, |s| retry(s, Workflow::Wifi).tries >= 2 || retry(s, Workflow::Wifi).paused.is_some());
    link.set_retry(None);
    settle();
    assert_eq!(phone.probe_calls().len(), 1, "{:?}", phone.probe_calls());
    let started = probe_steps(&drain(&mut ev)).iter().filter(|p| matches!(p, ProbeProgress::Started { .. })).count();
    assert_eq!(started, 1, "one start shown");
    // a real need: the owner asks
    datalink::setup::start_background_probe().unwrap();
    wait_until("the owner's run", 5, |_| phone.probe_calls().len() == 2);
    settle();
    // and the PC on another network
    phone.set_network(Some("next-net"));
    link.hint(Hint::Network);
    wait_until("the new network's run", 5, |_| phone.probe_calls().len() == 3);
    settle();
    assert_eq!(phone.probe_calls().len(), 3);
}

/// A probe that did not finish (any error, not only a phone that did not answer) runs again
/// shortly and keeps doing so until one completes: the owner's rule, never given up.
#[test]
fn a_probe_that_did_not_finish_runs_again_until_one_completes() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1"]));
    // m1 works once the probe completes: a completed run with nothing working runs again too
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.set_probe(Duration::ZERO, true);
    link.set_retry(Some(Duration::from_millis(100)));
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    wait_until("probed again and again", 10, |_| phone.probe_calls().len() >= 3);
    // the phone's app back: the next try completes, and nothing runs after it
    phone.set_probe(Duration::ZERO, false);
    let s = wait_until("completed", 10, |s| matches!(&s.last_probe, Some(ProbeProgress::Finished { .. })));
    assert!(!s.probe_waiting);
    let n = phone.probe_calls().len();
    link.hint(Hint::Network);
    settle();
    link.set_retry(None);
    assert_eq!(phone.probe_calls().len(), n, "a completed run is not retried: {:?}", phone.probe_calls());
}

#[test]
fn a_probe_that_finds_nothing_working_caches_it_and_is_not_run_again() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    // m1 has no speed: the probe completes and finds it not working
    phone.set_methods(Some(&["m1"]));
    link.set_retry(Some(Duration::from_millis(100)));
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    wait_until("probed", 10, |s| !phone.probe_calls().is_empty() && matches!(&s.last_probe, Some(ProbeProgress::Finished { .. })));
    std::thread::sleep(Duration::from_secs(1));
    let s = settle();
    link.set_retry(None);
    assert_eq!(phone.probe_calls().len(), 1, "a completed run has a result for every method: {:?}", phone.probe_calls());
    assert!(!s.probe_waiting);
    let net = datalink::store::net(datalink::testing::NETWORK);
    assert_eq!(net.probed.get("m1").map(|p| p.worked), Some(false), "the result is cached per method: {:?}", net.probed);
}

#[test]
fn a_probe_whose_carrier_drops_resumes_instead_of_starting_over() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1", "m2"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.set_speed(wifi("m2"), Some(60.0));
    // the run goes on over the link in use after the drop (m1 once it is up): `_probe` served
    serve_probe(phone);
    phone.plug_as(bt()).unwrap();
    settle();
    let mut ev = link.events();
    // the first try sees m1 working, then the Bluetooth carrier drops
    phone.set_probe_drops(1);
    link.hint(Hint::Network);
    let s = wait_until("both up", 10, |s| up(s, &wifi("m1")) && up(s, &wifi("m2")));
    assert!(s.links.contains(&wifi("m1")));
    let s = settle();
    assert_eq!(phone.probe_calls(), vec![vec!["m1".to_string(), "m2".to_string()], vec!["m2".to_string()]], "resumed with what was left");
    let steps = probe_steps(&drain(&mut ev));
    assert_eq!(steps.iter().filter(|p| matches!(p, ProbeProgress::Started { .. })).count(), 1, "{steps:?}");
    assert!(steps.iter().any(|p| matches!(p, ProbeProgress::Resumed { attempt: 1, left: 1, .. })), "{steps:?}");
    assert!(matches!(&s.last_probe, Some(ProbeProgress::Finished { .. })), "{:?}", s.last_probe);
    let net = datalink::store::net(datalink::testing::NETWORK);
    assert_eq!(net.probed.get("m1").map(|p| p.worked), Some(true), "kept from the first try");
    assert_eq!(net.probed.get("m2").map(|p| p.worked), Some(true));
    assert_eq!(s.active, Some(wifi("m2")), "the fastest");
}

#[test]
fn a_usb_hint_reopens_listen_at_once_and_the_cable_is_pushed_when_it_answers() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.plug_as(bt()).unwrap();
    phone.set_speed(wired(), Some(300.0));
    phone.usbmux_on(true);
    wait_until("listening", 5, |s| s.usb_listening);
    // Apple's service stops for good (the phone moved to libusb0): the reopen backs off to 5 s
    phone.usbmux_stop();
    wait_until("listen down", 5, |s| !s.usb_listening);
    std::thread::sleep(Duration::from_millis(3700));
    // csmuxd serves usbmux now, with the phone attached but Tetherly not answering yet
    phone.mute(wired(), true);
    phone.usb_attach(true);
    phone.usbmux_start();
    let t0 = Instant::now();
    link.hint(Hint::Usb);
    wait_until("listening again", 2, |s| s.usb_listening);
    assert!(t0.elapsed() < Duration::from_secs(2), "reopened on the hint, not after the backoff: {:?}", t0.elapsed());
    // attached but not answering: the 5 s retry keeps trying (shortened here)
    link.set_retry(Some(Duration::from_millis(150)));
    let s = wait_until("retried", 5, |s| retry(s, Workflow::Wired).tries >= 2);
    assert!(!up(&s, &wired()));
    let mut ev = link.events();
    phone.mute(wired(), false);
    let s = wait_until("the cable up and on top", 5, |s| s.links.first() == Some(&wired()) && s.active == Some(wired()));
    assert!(s.links.contains(&bt()));
    let pushed = drain(&mut ev).iter().any(|e| matches!(e, Event::Links { change, .. } if change.contains("pushed wired")));
    assert!(pushed, "the push is reported");
    link.set_retry(None);
    phone.usbmux_on(false);
    settle();
}

/// An app restart as the Wi-Fi cache sees it: every link down, what was in memory forgotten
/// (the pair, its cache, the phone's report, the runs tried), the file kept.
fn restart(phone: &'static FakePhone, ids: &[TransportId]) {
    for id in ids {
        phone.reachable(id.clone(), false);
    }
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let s = Link::global().status();
        for t in &s.transports {
            if let Some(id) = &t.transport {
                phone.unplug_id(id);
            }
        }
        if s.transports.is_empty() && s.connecting.is_empty() {
            break;
        }
        assert!(Instant::now() < until, "links stay up: {:?}", s.transports);
        std::thread::sleep(Duration::from_millis(20));
    }
    settle();
    Link::global().forget_memory();
    phone.clear_calls();
}

#[test]
fn a_probed_pair_is_never_probed_again_after_a_restart_or_phone_report_blips() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    let on_wifi = PhoneNet { wifi: true, cellular: true, bluetooth: true, wifi_net: Some("172.16.50.0/24".into()), ..Default::default() };
    phone.set_methods(Some(&["m1", "m2", "m3"]));
    phone.set_speed(wifi("m1"), Some(200.0));
    phone.set_speed(wifi("m2"), Some(80.0));
    // the full probe: m1 and m2 work, m3 does not
    phone.plug_as(bt()).unwrap();
    baseline(phone, on_wifi.clone());
    link.hint(Hint::Network);
    wait_until("both measured", 10, |s| ["m1", "m2"].iter().all(|m| s.transports.iter().any(|t| t.transport == Some(wifi(m)) && t.measured)));
    settle();
    assert_eq!(phone.probe_calls().len(), 1);
    let cached = pair("wifi:172.16.50.0/24");
    assert_eq!(cached.probed.keys().cloned().collect::<Vec<_>>(), vec!["m1", "m2", "m3"]);
    assert_eq!(worked(&cached), vec!["m1", "m2"]);

    // a restart; the links come up again before the phone's first report (as in the log: the
    // search brought them up and the Wi-Fi workflow ran 12 ms before the report)
    restart(phone, &[wifi("m1"), wifi("m2"), bt()]);
    phone.reachable(wifi("m1"), true);
    phone.reachable(wifi("m2"), true);
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    wait_until("both back", 10, |s| up(s, &wifi("m1")) && up(s, &wifi("m2")));
    let s = settle();
    assert!(s.phone_net.is_none(), "no report yet");
    // startup: the cache brings both up and every method is probed all the same
    assert_eq!(phone.probe_calls().len(), 1, "{:?}", phone.probe_calls());
    assert_eq!(info(&s, &wifi("m1")).mbps, Some(200.0));

    // the first report names the same pair: nothing to do
    baseline(phone, on_wifi.clone());
    phone.clear_calls();
    // the report blips: no subnet, offline (Wi-Fi drops), then back
    phone.send_net(PhoneNet { wifi_net: None, ..on_wifi.clone() });
    settle();
    phone.send_net(PhoneNet { wifi: false, cellular: false, wifi_net: None, ..on_wifi.clone() });
    settle();
    phone.send_net(on_wifi.clone());
    settle();
    link.hint(Hint::Saved);
    link.hint(Hint::Network);
    wait_until("both up", 10, |s| up(s, &wifi("m1")) && up(s, &wifi("m2")));
    let s = settle();
    assert!(phone.probe_calls().is_empty(), "blips never probe: {:?}", phone.probe_calls());
    assert_eq!(s.active, Some(wifi("m1")));
    // nothing went under the PC's network alone, and the pair's results are as they were
    assert!(datalink::store::net(datalink::testing::NETWORK).speeds.is_empty(), "no speeds under the PC alone");
    assert_eq!(pair("wifi:172.16.50.0/24").probed.keys().collect::<Vec<_>>(), cached.probed.keys().collect::<Vec<_>>());

    // a second restart with the report arriving first: one startup run
    restart(phone, &[wifi("m1"), wifi("m2"), bt()]);
    phone.reachable(wifi("m1"), true);
    phone.reachable(wifi("m2"), true);
    phone.plug_as(bt()).unwrap();
    baseline(phone, on_wifi.clone());
    link.hint(Hint::Network);
    wait_until("both back after the second restart", 10, |s| up(s, &wifi("m1")) && up(s, &wifi("m2")));
    settle();
    assert_eq!(phone.probe_calls().len(), 1, "{:?}", phone.probe_calls());
    phone.clear_calls();

    // a genuinely new pair (the phone on another Wi-Fi) is probed
    phone.send_net(PhoneNet { wifi_net: Some("10.9.0.0/24".into()), ..on_wifi });
    wait_until("probed for the other Wi-Fi", 10, |_| phone.probe_calls().len() == 1);
    settle();
}

#[test]
fn a_cut_short_pair_resumes_once_ever_and_a_failed_run_keeps_the_cache() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    let key = datalink::store::pair_key(datalink::testing::NETWORK, Some("wifi:10.4.0.0/24"));
    // a run cut short found m1 working (with its speed) and never reached m2
    phone.set_methods(Some(&["m1", "m2"]));
    phone.set_speed(wifi("m1"), Some(70.0));
    phone.plug_as(wifi("m1")).unwrap();
    settle();
    restart(phone, &[wifi("m1")]);
    datalink::store::update(|f| {
        let e = f.nets.entry(key.clone()).or_default();
        e.probed.insert("m1".into(), datalink::store::Probed { worked: true, at_ms: 1 });
        e.speeds.insert("wifi:m1".into(), 70.0);
        f.last_phone.insert(datalink::testing::NETWORK.into(), "wifi:10.4.0.0/24".into());
    });
    let before = datalink::store::net(&key);
    // the resume fails (the phone sends nothing back)
    phone.set_probe(Duration::ZERO, true);
    phone.reachable(wifi("m1"), true);
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    wait_until("resumed", 10, |_| !phone.probe_calls().is_empty());
    let s = wait_until("m1 back", 10, |s| up(s, &wifi("m1")));
    settle();
    // only the method no run reached (once more if m1 came up after the failed try: a carrier
    // back reruns a run cut short)
    let calls = phone.probe_calls();
    assert!(!calls.is_empty() && calls.iter().all(|c| c.len() == 2), "every method is probed: {calls:?}");
    assert_eq!(info(&s, &wifi("m1")).mbps, Some(70.0));
    let after = datalink::store::net(&key);
    assert_eq!(after.probed, before.probed, "a failed run wipes nothing");
    assert_eq!(after.speeds, before.speeds);
    // a restart: m1's cached result is used, m2 still has none and is tested again
    restart(phone, &[wifi("m1"), bt()]);
    phone.reachable(wifi("m1"), true);
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    wait_until("m1 back after the restart", 10, |s| up(s, &wifi("m1")));
    settle();
    let calls = phone.probe_calls();
    assert!(!calls.is_empty() && calls.iter().all(|c| c.len() == 2), "a restart probes every method again: {calls:?}");
}

#[test]
fn the_probe_goes_over_the_wifi_link_in_use_and_waits_for_the_phone() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    serve_probe(phone);
    phone.set_methods(Some(&["a", "b"]));
    plug_measured(phone, wifi("a"), 50.0);
    phone.plug_as(bt()).unwrap();
    let s = settle();
    assert_eq!(s.active, Some(wifi("a")));
    // Wi-Fi is in use and Bluetooth up beside it: the probe goes over Wi-Fi, not Bluetooth
    phone.clear_calls();
    phone.set_speed(wifi("b"), Some(120.0));
    datalink::setup::start_background_probe().unwrap();
    wait_until("probe tried", 10, |_| !phone.probe_vias().is_empty());
    settle();
    assert_eq!(phone.probe_vias(), vec![Kind::Wifi]);

    // the phone app just came back and its probe host does not answer yet: no "tried" for this
    // pair, the probe runs again when the phone reports back
    link.set_retry(Some(Duration::from_millis(300)));
    phone.clear_calls();
    phone.set_probe_unready(1);
    let mut ev = link.events();
    datalink::setup::start_background_probe().unwrap();
    wait_until("tried again", 15, |_| phone.probe_vias().len() >= 2);
    let s = settle();
    assert_eq!(phone.probe_vias(), vec![Kind::Wifi, Kind::Wifi]);
    assert!(!s.probe_waiting);
    assert!(matches!(&s.last_probe, Some(ProbeProgress::Finished { .. })), "{:?}", s.last_probe);
    let mut waited = false;
    while let Ok(e) = ev.try_recv() {
        if let Event::Probe { progress: ProbeProgress::Waiting { via, .. } } = e {
            assert_eq!(via, Kind::Wifi);
            waited = true;
        }
    }
    assert!(waited, "the panel heard that the probe waits for the phone");
    link.set_retry(None);
}

/// The owner's rule: a probe that did not complete runs again every few seconds, no backoff,
/// never given up (here ten times in a row, past the old limit of six).
#[test]
fn a_probe_that_does_not_complete_is_retried_until_it_does() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    serve_probe(phone);
    phone.set_methods(Some(&["a", "b"]));
    plug_measured(phone, wifi("a"), 50.0);
    settle();
    link.set_retry(Some(Duration::from_millis(100)));
    phone.clear_calls();
    phone.set_probe_unready(5);
    datalink::setup::start_background_probe().unwrap();
    // the waits double (0.1, 0.2, 0.4 s ... with the harness's 100 ms interval): no tight loop
    let t = Instant::now();
    wait_until("the sixth try completes", 30, |s| phone.probe_vias().len() >= 6 && !s.probe_waiting && matches!(&s.last_probe, Some(ProbeProgress::Finished { .. })));
    settle();
    assert_eq!(phone.probe_vias().len(), 6, "{:?}", phone.probe_vias());
    assert!(t.elapsed() >= Duration::from_millis(3000), "the retries backed off: {:?}", t.elapsed());
    link.set_retry(None);
}

/// A probe that completes with nothing working while a Wi-Fi link is up is not run again: the
/// link already carries data, so there is no retry loop (the log's run every 2 s).
#[test]
fn no_probe_retry_loop_while_wifi_is_up() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    serve_probe(phone);
    plug_measured(phone, wifi("a"), 50.0);
    settle();
    // methods with no speed: the probe completes and none of them works
    phone.set_methods(Some(&["x", "y"]));
    link.set_retry(Some(Duration::from_millis(100)));
    phone.clear_calls();
    datalink::setup::start_background_probe().unwrap();
    wait_until("the run ended", 10, |s| matches!(&s.last_probe, Some(ProbeProgress::Finished { .. })));
    std::thread::sleep(Duration::from_secs(2));
    let s = settle();
    assert_eq!(phone.probe_calls().len(), 1, "run again: {:?}", phone.probe_calls());
    assert!(!s.probe_waiting, "a retry is armed");
    assert_eq!(s.active, Some(wifi("a")));
    link.set_retry(None);
}

/// The owner's order: the list starts with what is up (Bluetooth here); the cable joins the
/// moment it comes up and is switched to; then each Wi-Fi result joins the list the moment the
/// probe reports it, mid-probe, and is switched to only when it is faster than every link listed.
#[test]
fn bluetooth_then_the_cable_then_each_wifi_result_only_when_it_is_faster() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_speed(bt(), Some(2.0));
    phone.plug_as(bt()).unwrap();
    wait_until("Bluetooth active", 5, |s| s.active == Some(bt()));
    let mut ev = link.events();
    // the cable while Bluetooth is in use: in the list and switched to before its test ends
    phone.set_speed(wired(), Some(60.0));
    phone.set_speed_delay(wired(), Duration::from_millis(300));
    phone.plug_as(wired()).unwrap();
    let s = wait_until("the cable active", 2, |s| s.active == Some(wired()));
    assert!(!info(&s, &wired()).measured);
    assert_eq!(s.links, vec![wired(), bt()]);
    wait_until("the cable measured", 5, |s| info(s, &wired()).measured);
    // Wi-Fi: m1 slower than the cable, then m2 faster, then m3 slower
    phone.set_methods(Some(&["m1", "m2", "m3"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.set_speed(wifi("m2"), Some(90.0));
    phone.set_speed(wifi("m3"), Some(20.0));
    phone.set_probe_each(Some(Duration::from_millis(400)));
    link.hint(Hint::Network);
    let s = wait_until("m1 listed", 5, |s| s.links.contains(&wifi("m1")));
    assert!(s.probe_running, "m1 joins while the probe runs");
    assert_eq!(s.active, Some(wired()), "m1 is slower than the cable: no switch");
    assert_eq!(s.links, vec![wired(), wifi("m1"), bt()]);
    let s = wait_until("m2 active", 5, |s| s.active == Some(wifi("m2")));
    assert!(s.probe_running, "m2 is switched to while the probe runs");
    assert_eq!(s.links, vec![wifi("m2"), wired(), wifi("m1"), bt()]);
    let s = wait_until("m3 listed", 5, |s| s.links.contains(&wifi("m3")));
    assert_eq!(s.active, Some(wifi("m2")), "m3 is slower: no switch");
    let s = settle();
    assert_eq!(s.links, vec![wifi("m2"), wired(), wifi("m1"), wifi("m3"), bt()]);
    assert_eq!(s.active, Some(wifi("m2")));
    assert_eq!(phone.probe_vias(), vec![Kind::Wired], "the probe runs over the cable in use");
    // each one's solo figure is cached once the probe is done
    wait_cached("m2", 90.0);
    wait_cached("m3", 20.0);
    assert_eq!(actives(&drain(&mut ev)), vec![Some(wired()), Some(wifi("m2"))]);
}

/// On the cable alone: a first Wi-Fi result faster than the cable is switched to the moment the
/// probe reports it, before the probe ends; a later faster one takes over again.
#[test]
fn on_the_cable_a_faster_first_wifi_result_is_switched_to_at_once() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wired(), 60.0);
    wait_until("the cable active", 5, |s| s.active == Some(wired()));
    let mut ev = link.events();
    phone.set_methods(Some(&["m1", "m2"]));
    phone.set_speed(wifi("m1"), Some(90.0));
    phone.set_speed(wifi("m2"), Some(200.0));
    phone.set_probe_each(Some(Duration::from_millis(400)));
    link.hint(Hint::Network);
    let s = wait_until("m1 active", 5, |s| s.active == Some(wifi("m1")));
    assert!(s.probe_running, "switched while the probe runs");
    assert_eq!(s.links, vec![wifi("m1"), wired()]);
    let s = wait_until("m2 active", 5, |s| s.active == Some(wifi("m2")));
    assert_eq!(s.links, vec![wifi("m2"), wifi("m1"), wired()]);
    settle();
    assert_eq!(actives(&drain(&mut ev)), vec![Some(wifi("m1")), Some(wifi("m2"))]);
}

/// A resume probes only the methods no run reached; the ones with a speed cached for the pair
/// join the list by it at once, while that probe still runs.
#[test]
fn cached_results_join_the_list_before_the_resume_probe_ends() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    let key = datalink::store::pair_key(datalink::testing::NETWORK, Some("wifi:10.6.0.0/24"));
    phone.set_methods(Some(&["m1", "m2"]));
    phone.set_speed(wifi("m1"), Some(70.0));
    phone.plug_as(wifi("m1")).unwrap();
    settle();
    restart(phone, &[wifi("m1")]);
    datalink::store::update(|f| {
        let e = f.nets.entry(key.clone()).or_default();
        e.probed.insert("m1".into(), datalink::store::Probed { worked: true, at_ms: 1 });
        e.speeds.insert("wifi:m1".into(), 70.0);
        f.last_phone.insert(datalink::testing::NETWORK.into(), "wifi:10.6.0.0/24".into());
    });
    phone.set_probe(Duration::from_millis(1500), false);
    phone.reachable(wifi("m1"), true);
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    let s = wait_until("m1 active by its cached figure", 5, |s| s.active == Some(wifi("m1")));
    assert!(s.probe_running, "m1 came up before the probe ended");
    assert_eq!(info(&s, &wifi("m1")).mbps, Some(70.0));
    assert_eq!(s.links, vec![wifi("m1"), bt()]);
    settle();
    assert_eq!(phone.probe_calls(), vec![vec!["m1".to_string(), "m2".to_string()]], "every method is probed, cached or not");
}

#[test]
fn a_held_kind_never_comes_up_and_comes_up_once_let_go() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    // setup is not complete: every kind held, the iPhone on the cable with Tetherly open
    link.allow(&[]);
    phone.set_speed(wired(), Some(300.0));
    phone.usbmux_on(true);
    phone.usb_attach(true);
    wait_until("listening", 5, |s| s.usb_listening);
    link.hint(Hint::Usb);
    link.kick(Workflow::Search, false);
    std::thread::sleep(Duration::from_millis(300));
    let s = settle();
    assert!(s.transports.is_empty() && s.active.is_none(), "nothing comes up while held: {:?}", s.transports);
    assert!(!s.errors.contains_key(&wired().to_string()), "a held kind is no failure");
    // wired mode: the cable alone, at once, with no event of its own
    link.allow(&[Kind::Wired]);
    wait_until("the cable up once let go", 5, |s| s.active == Some(wired()));
    // Bluetooth and Wi-Fi stay held in wired mode
    assert!(!link.allowed(Kind::Wifi) && !link.allowed(Kind::Bluetooth));
    // wired mode off (or a new iPhone): the cable ends and is not repaired
    link.allow(&[]);
    wait_until("the cable down", 5, |s| s.transports.is_empty());
    std::thread::sleep(Duration::from_millis(300));
    assert!(settle().transports.is_empty(), "a held cable is not repaired");
    // setup complete: everything again
    link.allow(&[Kind::Wired, Kind::Wifi, Kind::Bluetooth]);
    wait_until("the cable back after setup", 5, |s| s.active == Some(wired()));
    phone.usb_attach(false);
    phone.usbmux_on(false);
    settle();
}

/// Setup incomplete and the phone's Bluetooth busy: every device event kicks the Bluetooth
/// workflow and the search. A held kind's workflow must not run at all (a run that only says
/// "held" is news to the app's watcher, whose check makes the next Bluetooth event: a busy loop).
#[test]
fn kicks_to_held_kinds_run_nothing_and_send_no_events() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    link.allow(&[]);
    let before = settle();
    let mut ev = link.events();
    for _ in 0..50 {
        link.hint(Hint::Bluetooth);
        link.kick(Workflow::Bluetooth, false);
        link.kick(Workflow::Search, false);
    }
    std::thread::sleep(Duration::from_millis(300));
    let s = settle();
    assert_eq!(runs(&s, Workflow::Bluetooth), runs(&before, Workflow::Bluetooth), "no Bluetooth run while held");
    assert_eq!(runs(&s, Workflow::Search), runs(&before, Workflow::Search), "no search while every kind is held");
    let seen = drain(&mut ev);
    assert!(
        !seen.iter().any(|e| matches!(e, Event::Workflow { .. } | Event::Reach { reach: Reach::Searching })),
        "nothing to report while held: {seen:?}"
    );
    assert_eq!(s.reach, Reach::Unreachable);
    // let go: the Bluetooth workflow runs again on its next event
    link.allow(&[Kind::Wired, Kind::Wifi, Kind::Bluetooth]);
    let before = settle();
    link.hint(Hint::Bluetooth);
    wait_until("the Bluetooth workflow runs once let go", 5, |s| runs(s, Workflow::Bluetooth) > runs(&before, Workflow::Bluetooth));
    settle();
}

/// The paired iPhone's connection status changes because the Bluetooth workflow's own GATT
/// connection opens and drops: every run made the next Bluetooth event, and the event kicked the
/// next run (twice a second, setup complete, `connectivity.log` runs 93 to 132). A steady state
/// makes no runs beyond the first; kicks during a run make at most one more; the retry and a real
/// change still run it.
#[test]
fn a_bluetooth_runs_own_echo_does_not_run_it_again() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    link.set_echo(Duration::from_secs(3));
    // Wi-Fi up, Bluetooth paired but not answering: the log's steady state
    plug_measured(phone, wifi("a"), 50.0);
    let before = settle();
    // what the OS does: every end of a Bluetooth run and every failed bring-up comes back as a
    // Bluetooth event (the connection status on, then off)
    let mut ev = link.events();
    let echo = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            match ev.try_recv() {
                Ok(Event::Workflow { info }) if info.workflow == Workflow::Bluetooth => Link::global().hint(Hint::Bluetooth),
                Ok(Event::Failed { transport, .. }) if transport.kind == Kind::Bluetooth => Link::global().hint(Hint::Bluetooth),
                Ok(_) => {}
                Err(broadcast::error::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => {}
            }
        }
    });
    link.hint(Hint::Bluetooth);
    echo.join().unwrap();
    let s = settle();
    assert_eq!(runs(&s, Workflow::Bluetooth), runs(&before, Workflow::Bluetooth) + 1, "one run, no echo runs: {:?}", s.workflows);
    assert_eq!(runs(&s, Workflow::Search), runs(&before, Workflow::Search), "no search while Wi-Fi is up");

    // hard kicks during a run (the pair flow's) make one more run, never one beside it
    phone.set_detect_delay(Duration::from_millis(300));
    let before = settle();
    link.kick(Workflow::Bluetooth, false);
    wait_until("running", 5, |s| s.workflows.iter().any(|w| w.workflow == Workflow::Bluetooth && w.running));
    for _ in 0..20 {
        link.kick(Workflow::Bluetooth, false);
        link.hint(Hint::Bluetooth);
    }
    let s = settle();
    assert_eq!(runs(&s, Workflow::Bluetooth), runs(&before, Workflow::Bluetooth) + 2, "the run and one more: {:?}", s.workflows);
    phone.set_detect_delay(Duration::ZERO);

    // a real change (the phone's app opened its carrier) is news inside the echo window
    let before = settle();
    phone.set_bluetooth_seen(BluetoothSeen { radio_on: true, paired: true, heard: true });
    link.hint(Hint::Bluetooth);
    wait_until("ran on a real change", 5, |s| runs(s, Workflow::Bluetooth) > runs(&before, Workflow::Bluetooth));
    settle();

    // the background retry still tries, forever, at its interval
    let tries = retry(&link.status(), Workflow::Bluetooth).tries;
    link.set_retry(Some(Duration::from_millis(200)));
    wait_until("retried", 5, |s| retry(s, Workflow::Bluetooth).tries >= tries + 2);
    link.set_retry(None);
    link.set_echo(Duration::ZERO);
    settle();
}

fn wifi_tests(phone: &FakePhone) -> Vec<TransportId> {
    phone.speed_calls().into_iter().filter(|t| t.kind == Kind::Wifi).collect()
}

/// The owner's pipelining: the moment the probe finds a method working it comes up and its speed
/// test is queued, while the probe goes on finding the others. The queue runs one test at a time
/// in the order the methods were found; a faster result switches at once, mid-probe; and no
/// method is tested twice for the pair (not again after the probe either).
#[test]
fn each_found_method_is_speed_tested_at_once_one_at_a_time_while_the_probe_runs() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wired(), 60.0);
    wait_until("the cable active", 5, |s| s.active == Some(wired()));
    phone.clear_calls();
    phone.set_methods(Some(&["m1", "m2", "m3"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.set_speed(wifi("m2"), Some(90.0));
    phone.set_speed(wifi("m3"), Some(20.0));
    for m in ["m1", "m2", "m3"] {
        phone.set_speed_delay(wifi(m), Duration::from_millis(200));
    }
    // m1 at 0.5 s, m2 at 1 s, m3 at 1.5 s, then the probe ends
    phone.set_probe_each(Some(Duration::from_millis(500)));
    let mut ev = link.events();
    link.hint(Hint::Network);
    // m1's test starts before the probe ends (it has two more methods to find)
    let s = wait_until("m1's test started", 5, |_| wifi_tests(phone).contains(&wifi("m1")));
    assert!(s.probe_running, "m1's test runs while the probe still runs");
    let s = wait_until("m1 measured", 5, |s| s.transports.iter().any(|t| t.transport == Some(wifi("m1")) && t.measured));
    assert!(s.probe_running, "m1's result lands mid-probe");
    assert_eq!(s.active, Some(wired()), "m1 is slower than the cable: no switch");
    // m2's result: faster than everything listed, switched to mid-probe
    let s = wait_until("m2 measured and active", 5, |s| s.active == Some(wifi("m2")) && info(s, &wifi("m2")).measured);
    assert!(s.probe_running, "the switch to m2 comes before the probe ends");
    let s = settle();
    assert_eq!(s.active, Some(wifi("m2")));
    assert_eq!(s.links, vec![wifi("m2"), wired(), wifi("m1"), wifi("m3")]);
    assert!(s.transports.iter().filter(|t| t.transport.as_ref().is_some_and(|x| x.kind == Kind::Wifi)).all(|t| t.measured), "{:?}", s.transports);
    // in the order found (then the ones taken beside the probe once more, alone)
    assert!(wifi_tests(phone).starts_with(&[wifi("m1"), wifi("m2"), wifi("m3")]), "{:?}", wifi_tests(phone));
    assert_eq!(phone.speed_peak(), 1, "two speed tests overlapped");
    assert_eq!(actives(&drain(&mut ev)), vec![Some(wifi("m2"))]);
    // each one's solo figure is cached for the pair once the probe is done
    wait_cached("m1", 40.0);
    wait_cached("m2", 90.0);
    wait_cached("m3", 20.0);
}

/// Links that come up together are speed tested side by side, at most
/// [`datalink::link::SPEED_SLOTS`] (3) at once; the fourth starts when a slot frees up.
#[test]
fn speed_tests_run_three_at_a_time() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    for (id, m) in [(wifi("a"), 30.0), (wifi("b"), 50.0), (wifi("c"), 20.0), (wifi("d"), 60.0)] {
        phone.set_speed(id.clone(), Some(m));
        phone.set_speed_delay(id, Duration::from_millis(400));
    }
    for m in ["a", "b", "c", "d"] {
        phone.plug_as(wifi(m)).unwrap();
    }
    wait_until("all measured", 10, |s| ["a", "b", "c", "d"].iter().all(|m| info(s, &wifi(m)).measured));
    settle();
    assert_eq!(phone.speed_peak(), datalink::link::SPEED_SLOTS, "{:?}", phone.speed_calls());
    // each once side by side, then the fastest two and the active one once more alone
    let calls = phone.speed_calls();
    assert!(["a", "b", "c", "d"].iter().all(|m| calls.contains(&wifi(m))) && calls.len() <= 7, "{calls:?}");
}

/// The owner's pipeline, step 1: every method's availability test starts at once, in the order
/// of the master list, none waiting for another.
#[test]
fn availability_tests_all_run_at_once_in_order() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wired(), 60.0);
    wait_until("the cable active", 5, |s| s.active == Some(wired()));
    phone.clear_calls();
    let all = ["a", "b", "c", "d", "e", "f", "m1", "m2", "m3", "other"];
    phone.set_methods(Some(&all));
    phone.set_speed(wifi("b"), Some(30.0));
    phone.set_speed(wifi("m2"), Some(20.0));
    let tests: Vec<(&str, Duration)> = all.iter().map(|m| (*m, Duration::from_millis(250))).collect();
    phone.set_probe_queue(Some(&tests));
    link.hint(Hint::Network);
    wait_until("the probe ran", 10, |_| phone.timeline().iter().any(|e| e == "probe end"));
    settle();
    assert_eq!(phone.probe_peak(), all.len(), "every availability test runs at once");
    let started: Vec<String> = phone.timeline().iter().filter_map(|e| e.strip_prefix("test ").map(String::from)).collect();
    assert_eq!(started, all.to_vec(), "started in the master list's order");
    // none waited for a slot: every test started before the first one ended
    let tl = phone.timeline();
    let last_start = tl.iter().rposition(|e| e.starts_with("test ")).unwrap();
    let first_end = tl.iter().position(|e| e.starts_with("works ") || e.starts_with("fails ")).unwrap();
    assert!(last_start < first_end, "{tl:?}");
}

/// Step 2: speed tests side by side, while availability tests are still running.
#[test]
fn speed_tests_run_side_by_side_with_the_availability_tests() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wired(), 60.0);
    wait_until("the cable active", 5, |s| s.active == Some(wired()));
    phone.clear_calls();
    let all = ["a", "b", "c", "d", "e", "f", "m1"];
    phone.set_methods(Some(&all));
    for (i, m) in all.iter().enumerate() {
        phone.set_speed(wifi(m), Some(10.0 + i as f64));
        phone.set_speed_delay(wifi(m), Duration::from_millis(150));
    }
    // all but the last two work fast; those two take long: speed tests overlap them
    let tests = [("a", Duration::from_millis(50)), ("b", Duration::from_millis(50)), ("c", Duration::from_millis(50)), ("d", Duration::from_millis(50)), ("e", Duration::from_millis(50)), ("f", Duration::from_millis(1500)), ("m1", Duration::from_millis(1500))];
    phone.set_probe_queue(Some(&tests));
    link.hint(Hint::Network);
    wait_until("every method measured", 15, |s| all.iter().all(|m| s.transports.iter().any(|t| t.transport == Some(wifi(m)) && t.measured)));
    settle();
    assert!(phone.speed_peak() >= 2, "the speed tests ran one at a time");
    let tl = phone.timeline();
    let end = tl.iter().position(|e| e == "probe end").unwrap();
    let speeds: Vec<usize> = tl.iter().enumerate().filter(|(_, e)| e.starts_with("speed wifi:")).map(|(i, _)| i).collect();
    assert!(speeds.len() >= all.len() && all.iter().all(|m| tl.iter().any(|e| *e == format!("speed wifi:{m}"))), "each method tested: {tl:?}");
    assert!(phone.speed_peak() <= datalink::link::SPEED_SLOTS);
    assert!(speeds.iter().filter(|i| **i < end).count() >= 2, "speed tests ran while availability tests did: {tl:?}");
}

/// A working method's speed test starts the moment its availability test passes, long before
/// the availability tests all end, and its result lands in the list and the cache then.
#[test]
fn a_working_methods_speed_test_starts_before_the_availability_tests_end() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wired(), 60.0);
    wait_until("the cable active", 5, |s| s.active == Some(wired()));
    phone.clear_calls();
    phone.set_methods(Some(&["m1", "a", "b", "c", "d", "e", "f"]));
    phone.set_speed(wifi("m1"), Some(90.0));
    let mut tests = vec![("m1", Duration::from_millis(50))];
    for m in ["a", "b", "c", "d", "e", "f"] {
        tests.push((m, Duration::from_millis(1500)));
    }
    phone.set_probe_queue(Some(&tests));
    link.hint(Hint::Network);
    let s = wait_until("m1 measured", 5, |s| s.transports.iter().any(|t| t.transport == Some(wifi("m1")) && t.measured));
    assert!(s.probe_running, "m1's speed is in while the others are still tested");
    assert!(!phone.timeline().iter().any(|e| e == "probe end"));
    // taken beside the probe: it ranks m1 now, the cache gets the solo figure after the probe
    assert_eq!(datalink::store::net(datalink::testing::NETWORK).speeds.get("wifi:m1"), None, "a figure taken beside the probe is not cached");
    settle();
    let tl = phone.timeline();
    let speed = tl.iter().position(|e| e == "speed wifi:m1").unwrap();
    let last_end = tl.iter().rposition(|e| e.starts_with("fails ")).unwrap();
    assert!(speed < last_end, "{tl:?}");
}

/// Step 3: the watcher switches on each change to the list, only when the fastest is not the
/// link in use: a slower result is listed without a switch, a faster one is switched to at once.
#[test]
fn the_watcher_switches_only_when_a_faster_link_appears() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    plug_measured(phone, wired(), 60.0);
    wait_until("the cable active", 5, |s| s.active == Some(wired()));
    let mut ev = link.events();
    phone.set_methods(Some(&["m1", "m2", "m3"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.set_speed(wifi("m2"), Some(90.0));
    phone.set_speed(wifi("m3"), Some(70.0));
    // found in this order, each well after the last
    phone.set_probe_queue(Some(&[("m1", Duration::from_millis(50)), ("m2", Duration::from_millis(600)), ("m3", Duration::from_millis(1200))]));
    link.hint(Hint::Network);
    let s = wait_until("m1 measured", 5, |s| s.transports.iter().any(|t| t.transport == Some(wifi("m1")) && t.measured));
    assert_eq!(s.active, Some(wired()), "m1 is slower than the cable: no switch");
    let s = wait_until("m2 active", 5, |s| s.active == Some(wifi("m2")));
    assert!(info(&s, &wifi("m2")).measured);
    let s = wait_until("m3 measured", 5, |s| s.transports.iter().any(|t| t.transport == Some(wifi("m3")) && t.measured));
    assert_eq!(s.active, Some(wifi("m2")), "m3 is slower than m2: no switch");
    let s = settle();
    assert_eq!(s.links, vec![wifi("m2"), wifi("m3"), wired(), wifi("m1")]);
    assert_eq!(actives(&drain(&mut ev)), vec![Some(wifi("m2"))], "one switch, to the fastest");
}

/// The phone app in the background past its keep-alive (`listening` false): the run in flight
/// is void (cancelled, nothing cached, not counted), no run starts while it is away, and the
/// moment it listens again every method with no result runs at once.
#[test]
fn a_probe_while_the_phone_app_is_away_is_void_and_reruns_when_it_is_back() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.set_probe(Duration::from_secs(3), false);
    phone.plug_as(bt()).unwrap();
    let on = PhoneNet { wifi: true, cellular: true, bluetooth: true, wifi_net: Some("10.7.0.0/24".into()), foreground: Some(true), listening: Some(true), ..Default::default() };
    baseline(phone, on.clone());
    link.hint(Hint::Network);
    wait_until("probing", 5, |s| s.probe_running);
    phone.send_net(PhoneNet { foreground: Some(false), listening: Some(false), ..on.clone() });
    wait_until("the run is cancelled", 5, |s| !s.probe_running);
    std::thread::sleep(Duration::from_millis(800));
    let s = settle();
    assert_eq!(phone.probe_calls().len(), 1, "no run while the app is away: {:?}", phone.probe_calls());
    assert!(!up(&s, &wifi("m1")));
    assert!(pair("wifi:10.7.0.0/24").probed.is_empty(), "nothing of the void run is cached");
    // back: at once, no timer
    phone.set_probe(Duration::ZERO, false);
    let t = Instant::now();
    phone.send_net(PhoneNet { foreground: Some(true), listening: Some(true), ..on });
    wait_until("m1 in use after the return", 5, |s| s.active == Some(wifi("m1")));
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert_eq!(phone.probe_calls().len(), 2);
}

/// A run cut short (the phone sent nothing back) runs again the moment a carrier comes up, with
/// no timer (the background retry is off here).
#[test]
fn a_cut_short_probe_reruns_the_moment_a_carrier_is_back() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.plug_as(bt()).unwrap();
    settle();
    phone.set_probe_unready(1);
    link.hint(Hint::Network);
    wait_until("the first try ended", 5, |s| phone.probe_calls().len() == 1 && !s.probe_running);
    let s = settle();
    assert!(!up(&s, &wifi("m1")));
    // the cable comes up: the run goes again at once
    phone.set_speed(wired(), Some(60.0));
    phone.plug_as(wired()).unwrap();
    wait_until("run again", 5, |_| phone.probe_calls().len() == 2);
    wait_until("m1 up", 5, |s| up(s, &wifi("m1")));
}

/// A run that finds nothing working where the pair's cache has the method working is suspect
/// (credentials out of sync): the cache keeps the success, and the run is redone once at once.
#[test]
fn a_run_that_finds_nothing_where_methods_worked_keeps_the_cache_and_is_redone_once() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    // the later runs go over m1's Wi-Fi link: the phone serves `_probe` there
    serve_probe(phone);
    phone.set_methods(Some(&["m1"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.plug_as(bt()).unwrap();
    link.hint(Hint::Network);
    wait_until("m1 up", 10, |s| up(s, &wifi("m1")));
    settle();
    assert_eq!(worked(&datalink::store::net(datalink::testing::NETWORK)), vec!["m1"]);
    phone.clear_calls();
    // m1 reaches nothing this time
    phone.set_speed(wifi("m1"), None);
    datalink::setup::start_background_probe().unwrap();
    wait_until("probed and redone", 10, |_| phone.probe_calls().len() >= 2);
    settle();
    std::thread::sleep(Duration::from_millis(500));
    settle();
    assert_eq!(phone.probe_calls().len(), 2, "redone once, not more: {:?}", phone.probe_calls());
    assert_eq!(worked(&datalink::store::net(datalink::testing::NETWORK)), vec!["m1"], "the cached success stays");
}

/// The owner's cache rule: a hit on the same network (the same router's other band: same subnet
/// and public address) brings the cached link up at once while the probe still tests every
/// method; a different router numbering its LAN alike, or another subnet, is a miss (nothing
/// cached comes up before the probe finds it). Every network change probes at once.
#[test]
fn the_cache_hits_on_the_same_network_and_misses_on_another() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let link = Link::global();
    phone.set_methods(Some(&["m1"]));
    phone.set_speed(wifi("m1"), Some(40.0));
    phone.plug_as(bt()).unwrap();
    let a = PhoneNet { wifi: true, cellular: true, bluetooth: true, wifi_net: Some("10.8.0.0/24".into()), wifi_id: Some("198.51.100.1".into()), ..Default::default() };
    baseline(phone, a.clone());
    link.hint(Hint::Network);
    wait_until("m1 up", 10, |s| up(s, &wifi("m1")));
    settle();
    // a probe that takes 1.5 s: a link up before then came from the cache
    phone.set_probe(Duration::from_millis(1500), false);
    let visit = |n: PhoneNet| -> (bool, usize) {
        // cellular in between: a new pair, probed at once; m1 is out of reach there (and its
        // repair gives up)
        phone.reachable(wifi("m1"), false);
        phone.set_speed(wifi("m1"), None);
        phone.unplug_id(&wifi("m1"));
        phone.clear_calls();
        phone.send_net(PhoneNet { wifi: false, wifi_net: None, wifi_id: None, ..a.clone() });
        wait_until("probed for cellular", 5, |_| phone.probe_calls().len() == 1);
        std::thread::sleep(Duration::from_millis(4500));
        settle();
        assert!(!up(&link.status(), &wifi("m1")), "{:?}", link.status().transports);
        phone.reachable(wifi("m1"), true);
        phone.set_speed(wifi("m1"), Some(40.0));
        phone.clear_calls();
        phone.send_net(n);
        std::thread::sleep(Duration::from_millis(700));
        let early = up(&link.status(), &wifi("m1"));
        wait_until("probed", 5, |s| phone.probe_calls().len() == 1 && !s.probe_running);
        settle();
        (early, phone.probe_calls().len())
    };
    // the same router's other band: a hit, and still probed
    assert_eq!(visit(a.clone()), (true, 1), "same network: the cache hits and the probe runs");
    // the same subnet behind another router: a miss
    assert_eq!(visit(PhoneNet { wifi_id: Some("203.0.113.9".into()), ..a.clone() }), (false, 1), "another router: a miss");
    // another subnet: a miss
    assert_eq!(visit(PhoneNet { wifi_net: Some("10.9.0.0/24".into()), ..a.clone() }), (false, 1), "another subnet: a miss");
}

#[test]
fn the_phone_network_key_is_its_subnet_and_its_public_address() {
    let n = PhoneNet { wifi: true, wifi_net: Some("10.8.0.0/24".into()), wifi_id: Some("198.51.100.1".into()), ..Default::default() };
    assert_eq!(datalink::store::phone_key(&n), "wifi:10.8.0.0/24@198.51.100.1");
    let other = PhoneNet { wifi_id: Some("203.0.113.9".into()), ..n.clone() };
    assert_ne!(datalink::store::phone_key(&n), datalink::store::phone_key(&other));
    assert_eq!(datalink::store::phone_key(&PhoneNet { wifi_id: None, ..n }), "wifi:10.8.0.0/24");
}

/// Figures taken side by side are not cached: once the queue is drained (and no probe runs),
/// each contended link is tested again alone and that figure is the one cached.
#[test]
fn only_solo_speed_figures_are_cached() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    for (m, mbps) in [("a", 30.0), ("b", 50.0)] {
        phone.set_speed(wifi(m), Some(mbps));
        phone.set_speed_delay(wifi(m), Duration::from_millis(400));
    }
    phone.plug_as(wifi("a")).unwrap();
    phone.plug_as(wifi("b")).unwrap();
    let count = |m: &str| phone.speed_calls().iter().filter(|t| **t == wifi(m)).count();
    wait_until("each tested alone after the side-by-side tests", 10, |_| count("a") == 2 && count("b") == 2);
    wait_until("both solo figures in", 5, |s| ["a", "b"].iter().all(|m| s.transports.iter().any(|t| t.transport == Some(wifi(m)) && t.measured && !t.testing)));
    std::thread::sleep(Duration::from_millis(300));
    settle();
    assert!(phone.speed_peak() >= 2, "the first tests ran side by side");
    // no network known yet here: Wi-Fi figures go file-wide
    let speeds = datalink::store::load().speeds;
    assert_eq!((speeds.get("wifi:a"), speeds.get("wifi:b")), (Some(&30.0), Some(&50.0)), "the solo figures are cached: {speeds:?}");
}

/// Keys from before the network's public address was part of them are taken over once by the
/// first pair keyed with it (the old key goes).
#[test]
fn old_pair_keys_are_migrated_once() {
    let phone = FakePhone::global();
    let _g = phone.lock();
    reset(phone);
    let old = datalink::store::pair_key(datalink::testing::NETWORK, Some("wifi:10.5.0.0/24"));
    datalink::store::update(|f| {
        f.nets.entry(old.clone()).or_default().probed.insert("m1".into(), datalink::store::Probed { worked: true, at_ms: 1 });
    });
    let c = datalink::store::net_pair(datalink::testing::NETWORK, Some("wifi:10.5.0.0/24@192.0.2.7"));
    assert!(c.probed.get("m1").is_some_and(|p| p.worked));
    let f = datalink::store::load();
    assert!(!f.nets.contains_key(&old), "the old key is gone");
    assert!(f.nets.contains_key(&datalink::store::pair_key(datalink::testing::NETWORK, Some("wifi:10.5.0.0/24@192.0.2.7"))));
}

/// Waits until the network's cache holds `mbps` for `m` (figures are cached from solo tests,
/// after the probe).
fn wait_cached(m: &str, mbps: f64) {
    let until = Instant::now() + Duration::from_secs(15);
    let key = format!("wifi:{m}");
    loop {
        let got = datalink::store::net(datalink::testing::NETWORK).speeds.get(&key).copied();
        if got == Some(mbps) {
            return;
        }
        assert!(Instant::now() < until, "{key} not cached as {mbps}: {got:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}
