//! The PC side against the data link's fake phone: full list, thumbnails after the list, a live
//! delta, and a move to another transport that resumes from the saved token.

use std::sync::Arc;
use std::time::Duration;

use contacts_ios::wire::{self, ty, Begin, Hello, Photo, Token, HEADER_LEN, SERVICE};
use contacts_ios::{Labeled, Record};
use contacts_windows::store::{Phase, Store};
use datalink::testing::FakePhone;
use datalink::{Link, Priority};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

const T: Duration = Duration::from_secs(5);

async fn read(io: &mut DuplexStream) -> (u8, Vec<u8>) {
    let mut h = [0u8; HEADER_LEN];
    io.read_exact(&mut h).await.unwrap();
    let hd = wire::Header::parse(&h).unwrap();
    let mut b = vec![0; hd.len];
    io.read_exact(&mut b).await.unwrap();
    (hd.ty, wire::unpack(hd.flags, b).unwrap())
}

async fn send(io: &mut DuplexStream, t: u8, payload: &[u8]) {
    io.write_all(&wire::encode(t, payload, true)).await.unwrap();
}

async fn json<T: serde::Serialize>(io: &mut DuplexStream, t: u8, v: &T) {
    send(io, t, &serde_json::to_vec(v).unwrap()).await;
}

fn rec(id: &str, given: &str, phone: &str) -> Record {
    Record { i: id.into(), g: given.into(), f: "Test".into(), t: vec![Labeled("Mobile".into(), phone.into())], im: true, ..Default::default() }
}

fn wait_for(what: &str, f: impl Fn() -> bool) {
    let until = std::time::Instant::now() + T;
    while !f() {
        assert!(std::time::Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn list_then_photos_then_delta_then_move() {
    let phone = FakePhone::start().unwrap();
    let _g = phone.lock();
    let mut svc = phone.serve(SERVICE);
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()));
    let rt = Link::global().runtime();
    let task = rt.spawn(contacts_windows::sync::run(store.clone(), Arc::new(|l: &str| eprintln!("{l}"))));

    let list = svc.accept(T).expect("list channel");
    assert_eq!(list.priority, Priority::Interactive);
    let mut l = list.io;
    let e = Some("EPOCH".to_string());
    rt.block_on(async {
        let (t, b) = read(&mut l).await;
        assert_eq!(t, ty::HELLO);
        let h: Hello = serde_json::from_slice(&b).unwrap();
        assert_eq!(h.token, Token::default(), "a new PC has no token");
        json(&mut l, ty::BEGIN, &Begin { e: "EPOCH".into(), g: 2, full: true, n: Some(300) }).await;
        // two batches, large enough to be deflated
        let a: Vec<Record> = (0..150).map(|n| rec(&format!("a{n}"), "Anna", &format!("+44 20 7946 {n:04}"))).collect();
        let b: Vec<Record> = (0..150).map(|n| rec(&format!("b{n}"), "Bert", "555")).collect();
        json(&mut l, ty::RECORDS, &a).await;
        json(&mut l, ty::RECORDS, &b).await;
        json(&mut l, ty::SYNCED, &Token { e: e.clone(), g: 2 }).await;
    });
    wait_for("the list", || store.state().phase == Phase::Live);
    assert_eq!(store.len(), 300);
    assert_eq!(store.name_for_number("020 7946 0007").as_deref(), Some("Anna Test"));

    // thumbnails only after the list is in
    let ph = svc.accept(T).expect("thumbnail channel");
    assert_eq!(ph.priority, Priority::Bulk);
    let mut p = ph.io;
    rt.block_on(async {
        let (t, b) = read(&mut p).await;
        assert_eq!(t, ty::PHOTOS);
        assert_eq!(serde_json::from_slice::<Hello>(&b).unwrap().token, Token::default());
        json(&mut p, ty::BEGIN, &Begin { e: "EPOCH".into(), g: 2, full: true, n: Some(1) }).await;
        send(&mut p, ty::PHOTO, &Photo { id: "a1".into(), hash: 42, bytes: vec![0xFF, 0xD8, 0xFF] }.encode()).await;
        json(&mut p, ty::SYNCED, &Token { e: e.clone(), g: 2 }).await;
    });
    wait_for("the thumbnail", || store.photo_token().g == 2);
    assert_eq!(store.photo("a1").unwrap(), vec![0xFF, 0xD8, 0xFF]);

    // live delta on the open list channel
    rt.block_on(async {
        json(&mut l, ty::BEGIN, &Begin { e: "EPOCH".into(), g: 3, full: false, n: None }).await;
        json(&mut l, ty::DELETED, &vec!["b0".to_string()]).await;
        json(&mut l, ty::SYNCED, &Token { e: e.clone(), g: 3 }).await;
    });
    wait_for("the delta", || store.token().g == 3);
    assert_eq!(store.len(), 299);

    // the transport goes away and comes back: the PC reopens and resumes from its token
    phone.unplug();
    phone.plug().unwrap();
    let again = svc.accept(T).expect("reopened list channel");
    let mut l2 = again.io;
    rt.block_on(async {
        let (t, b) = read(&mut l2).await;
        assert_eq!(t, ty::HELLO);
        assert_eq!(serde_json::from_slice::<Hello>(&b).unwrap().token, Token { e: e.clone(), g: 3 });
    });

    // and the cache is there for the next start
    let cached = Store::open(dir.path());
    assert_eq!(cached.len(), 299);
    task.abort();
    phone.unserve(SERVICE);
}
