//! The data link's fake phone (datalink::testing) against the real PC side: multiplexed and
//! own-stream channels both ways, unknown services, and a pulled carrier ending channels `moved`.

use std::io::{Read, Write};
use std::time::Duration;

use datalink::testing::FakePhone;
use datalink::{ChannelStatus, Link, OpenError, Priority};

const T: Duration = Duration::from_secs(5);

fn echo_roundtrip(priority: Priority, own_stream: bool) {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    let mut svc = phone.serve("echo");
    let mut ch = Link::global().open("echo", priority).unwrap();
    let a = svc.accept(T).expect("the phone saw the open");
    assert_eq!(a.own_stream, own_stream);
    let mut tcp = a.into_tcp().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match tcp.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tcp.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
    });
    // more than the 256 KiB window, so credits have to flow both ways
    let data: Vec<u8> = (0..1_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let mut back = vec![0u8; data.len()];
    // one handle only: write a chunk, read its echo
    for (i, chunk) in data.chunks(64 * 1024).enumerate() {
        ch.write_all(chunk).unwrap();
        let off = i * 64 * 1024;
        ch.read_exact(&mut back[off..off + chunk.len()]).unwrap();
    }
    assert!(back == data);
    phone.unserve("echo");
}

#[test]
fn multiplexed_channel_roundtrip() {
    echo_roundtrip(Priority::Interactive, false);
}

#[test]
fn own_stream_channel_roundtrip() {
    echo_roundtrip(Priority::Realtime, true);
}

#[test]
fn unknown_service_is_refused() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    match Link::global().open("nothing-here", Priority::Interactive) {
        Err(OpenError::UnknownService(_)) => {}
        other => panic!("expected unknown service, got {:?}", other.map(|c| c.id)),
    }
}

#[test]
fn phone_close_ends_the_read() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    let mut svc = phone.serve("closer");
    let mut ch = Link::global().open("closer", Priority::Interactive).unwrap();
    let a = svc.accept(T).unwrap();
    let mut b = a.into_blocking();
    b.write_all(b"bye").unwrap();
    drop(b);
    let mut s = Vec::new();
    ch.read_to_end(&mut s).unwrap();
    assert_eq!(s, b"bye");
    assert_eq!(ch.status(), ChannelStatus::Closed);
    phone.unserve("closer");
}

#[test]
fn unplug_moves_channels_and_plug_restores() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    phone.plug().unwrap();
    let mut svc = phone.serve("mover");
    let mut ch = Link::global().open("mover", Priority::Interactive).unwrap();
    let phone_side = svc.accept(T).unwrap().into_tcp().unwrap();
    phone_side.set_read_timeout(Some(T)).unwrap();
    phone.unplug();
    // the phone's end sees the link go too
    assert_eq!((&phone_side).read(&mut [0u8; 16]).unwrap(), 0);
    let mut s = Vec::new();
    let _ = ch.read_to_end(&mut s);
    assert_eq!(ch.status(), ChannelStatus::Moved);
    assert!(matches!(Link::global().open("mover", Priority::Interactive), Err(OpenError::NoTransport)));
    phone.plug().unwrap();
    let _ch = Link::global().open("mover", Priority::Interactive).unwrap();
    assert!(svc.accept(T).is_some());
    phone.unserve("mover");
}
