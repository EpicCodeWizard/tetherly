//! The link against the fake phone: `services` frames after `hello_ack`, the events that wake a
//! feature refused with `unknown_service`, and the link figure on channels and on the wire.

use std::time::{Duration, Instant};

use datalink::testing::FakePhone;
use datalink::{Class, Event, Link, OpenError, Priority};
use tokio::sync::broadcast;

const T: Duration = Duration::from_secs(5);

/// The first event `f` accepts, within `T`.
fn wait_event<R>(rx: &mut broadcast::Receiver<Event>, mut f: impl FnMut(&Event) -> Option<R>) -> R {
    let until = Instant::now() + T;
    loop {
        match rx.try_recv() {
            Ok(e) => {
                if let Some(r) = f(&e) {
                    return r;
                }
            }
            Err(broadcast::error::TryRecvError::Empty) => {
                assert!(Instant::now() < until, "no such event within {T:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("events: {e}"),
        }
    }
}

#[test]
fn services_frame_updates_availability_and_wakes_reopen() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    let link = Link::global();
    phone.unserve("late");
    // a feature whose phone side is not registered yet
    assert!(matches!(link.open("late", Priority::Interactive), Err(OpenError::UnknownService(_))));
    assert!(!link.status().allowed.contains(&"late".to_string()));
    let mut ev = link.events();
    let mut svc = phone.serve("late");
    let listed = wait_event(&mut ev, |e| match e {
        Event::Services { transport, services } if *transport == FakePhone::transport_id() => Some(services.clone()),
        _ => None,
    });
    assert!(listed.contains(&"late".to_string()));
    let allowed = wait_event(&mut ev, |e| match e {
        Event::Availability { allowed, .. } => Some(allowed.clone()),
        _ => None,
    });
    assert!(allowed.contains(&"late".to_string()));
    assert!(link.status().allowed.contains(&"late".to_string()));
    // the reopen the event triggers now succeeds
    let _ch = link.open("late", Priority::Interactive).unwrap();
    assert!(svc.accept(T).is_some());
    phone.unserve("late");
    let allowed = wait_event(&mut ev, |e| match e {
        Event::Availability { allowed, .. } => Some(allowed.clone()),
        _ => None,
    });
    assert!(!allowed.contains(&"late".to_string()));
}

#[test]
fn channels_carry_the_link_figure() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    let mut svc = phone.serve("rated");
    let ch = Link::global().open("rated", Priority::Interactive).unwrap();
    let _a = svc.accept(T).unwrap();
    let l = ch.link();
    assert_eq!(l.class, Class::High);
    assert!(l.bytes_per_sec > 0);
    assert_eq!(ch.bytes_per_sec(), l.bytes_per_sec);
    // the loopback serves no `_speed`, so the figure stays the wifi class guess
    assert!(!l.measured);
    let st = Link::global().status();
    let info = st.transports.iter().find(|t| t.transport.as_ref() == Some(&FakePhone::transport_id())).unwrap();
    assert_eq!(info.bytes_per_sec, l.bytes_per_sec);
    // the phone was told the same figure at session start
    let until = Instant::now() + T;
    while phone.link_figure().is_none() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(phone.link_figure().map(|f| f.bytes_per_sec), Some(l.bytes_per_sec));
    phone.unserve("rated");
}

#[test]
fn multiplexed_close_follows_the_channels_data() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    let mut svc = phone.serve("tail");
    for round in 0..20 {
        let mut ch = Link::global().open("tail", Priority::Interactive).unwrap();
        let a = svc.accept(T).unwrap();
        assert!(!a.own_stream);
        let rd = std::thread::spawn(move || {
            let mut s = a.into_blocking();
            let mut got = Vec::new();
            std::io::Read::read_to_end(&mut s, &mut got).unwrap();
            got
        });
        let sent: Vec<u8> = (0..(300 * 1024 + round * 777) as u32).map(|i| (i % 251) as u8).collect();
        std::io::Write::write_all(&mut ch, &sent).unwrap();
        // the write side ends here: `close` must not overtake the queued `data`
        drop(ch);
        let got = rd.join().unwrap();
        assert_eq!(got.len(), sent.len(), "round {round}: the phone got every byte before the close");
        assert!(got == sent, "round {round}: bytes in order");
    }
    phone.unserve("tail");
}

#[test]
fn data_right_behind_open_ok_is_not_lost() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    let mut svc = phone.serve("eager");
    // the phone side writes the moment it has the channel, as a feature's greeting does
    let greeter = std::thread::spawn(move || {
        let mut held = Vec::new();
        for _ in 0..50 {
            let Some(a) = svc.accept(T) else { return };
            let mut s = a.into_blocking();
            std::io::Write::write_all(&mut s, b"hello").unwrap();
            held.push(s);
        }
    });
    for round in 0..50 {
        let mut ch = Link::global().open("eager", Priority::Interactive).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut b = [0u8; 5];
            let r = std::io::Read::read_exact(&mut ch, &mut b).map(|_| b);
            let _ = tx.send(r.ok());
            drop(ch);
        });
        let got = rx.recv_timeout(T).unwrap_or(None);
        assert_eq!(got.as_ref().map(|b| &b[..]), Some(&b"hello"[..]), "round {round}: the greeting arrived");
    }
    greeter.join().unwrap();
    phone.unserve("eager");
}
