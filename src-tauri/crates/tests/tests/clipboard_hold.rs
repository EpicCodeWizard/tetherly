//! The held clipboard channel over the data link's fake phone, with a fake phone app that holds
//! the channel or uses one channel per session.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use clipboard_windows::core::*;
use clipboard_windows::usbmux::wired::{WiredOptions, WiredService};
use tetherly_tests::clipboard::fake::{self, Phone, PhoneReader, PhoneWriter};
use tokio::io::AsyncReadExt;

const TOKEN: &str = "test-token-not-secret";

#[derive(Default)]
struct MemClipboard {
    content: Mutex<ClipContent>,
    writes: Mutex<usize>,
    /// Stands in for the image conversion: a JPEG write leaves work that reports a stage later.
    pending: Mutex<Option<Followup>>,
}

impl ClipboardAdapter for MemClipboard {
    fn read(&self) -> BoxFuture<'_, CbResult<ClipContent>> {
        Box::pin(async move { Ok(self.content.lock().unwrap().clone()) })
    }
    fn write(&self, c: ClipContent) -> BoxFuture<'_, CbResult<()>> {
        Box::pin(async move {
            let items = c
                .items
                .iter()
                .map(|i| {
                    ClipItem::new(
                        i.reps
                            .iter()
                            .map(|r| {
                                ClipRepresentation::from_bytes(
                                    r.uti.clone(),
                                    r.read_all().unwrap(),
                                    r.file_name.clone(),
                                    r.descriptor.clone(),
                                    r.derived,
                                )
                            })
                            .collect(),
                    )
                })
                .collect();
            *self.content.lock().unwrap() = ClipContent::new(items);
            *self.writes.lock().unwrap() += 1;
            if c.items.iter().any(|i| i.reps.iter().any(|r| r.uti == uti::JPEG)) {
                let (tx, rx) = tokio::sync::oneshot::channel();
                *self.pending.lock().unwrap() = Some(rx);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    let _ = tx.send(vec![("image decode", Duration::from_micros(4321))]);
                });
            }
            Ok(())
        })
    }
    fn take_followup(&self) -> Option<Followup> {
        self.pending.lock().unwrap().take()
    }
}

struct Ctx;

impl BridgeContext for Ctx {
    fn mode(&self) -> BridgeMode {
        BridgeMode::Wired
    }
    fn pc_name(&self) -> String {
        "TEST-PC".into()
    }
    fn token(&self) -> Option<String> {
        Some(TOKEN.into())
    }
    fn require_pairing_on_wired(&self) -> bool {
        false
    }
}

type PR = PhoneReader;
type PW = PhoneWriter;

fn hello(intent: u8, token: Option<&str>, features: u16) -> Hello {
    Hello { intent, role: Hello::ROLE_PHONE, features, token_hash: Hello::hash_token(token) }
}

async fn peer_err(r: &mut PR) -> CbError {
    let e = r.read_error().await.unwrap();
    CbError::Peer { code: e.code, message: e.message }
}

async fn session(
    r: &mut PR,
    w: &mut PW,
    intent: u8,
    token: Option<&str>,
    send: Option<&ClipContent>,
) -> CbResult<(Option<ClipContent>, Option<BridgeStatus>)> {
    w.write_hello(&hello(intent, token, 3)).await?;
    match intent {
        Hello::INTENT_SEND => {
            // the PC may refuse right after HELLO and close the channel while the bundle is
            // still going out; its ERROR is then already queued for reading
            let sent = write_bundle(w, send.unwrap()).await;
            let h = r.read_header().await?.ok_or_else(|| CbError::truncated("ack"))?;
            if h.ty == FrameType::Error {
                return Err(peer_err(r).await);
            }
            sent?;
            assert_eq!(h.ty, FrameType::Ack);
            Ok((None, None))
        }
        Hello::INTENT_RECEIVE => {
            let h = r.read_header().await?.ok_or_else(|| CbError::truncated("hello"))?;
            if h.ty == FrameType::Error {
                return Err(peer_err(r).await);
            }
            assert_eq!(r.read_hello().await?.role, Hello::ROLE_PC);
            let dir = tempfile::tempdir().unwrap();
            let c = read_bundle(r, dir.path()).await?;
            w.write_control(FrameType::Ack, 0).await?;
            w.flush().await?;
            Ok((Some(c), None))
        }
        _ => {
            w.write_control(FrameType::StatusRequest, 0).await?;
            let h = r.read_header().await?.ok_or_else(|| CbError::truncated("status"))?;
            assert_eq!(h.ty, FrameType::StatusReply);
            Ok((None, Some(status_json_parse(&r.read_payload().await?)?)))
        }
    }
}

async fn handshake(phone: &mut Phone) -> (Option<(PR, PW)>, BridgeStatus) {
    let (mut r, mut w) = phone.accept().await;
    w.write_hello(&hello(Hello::INTENT_STATUS, Some(TOKEN), 3 | Hello::FEATURE_HOLD)).await.unwrap();
    w.write_control(FrameType::StatusRequest, 0).await.unwrap();
    let h = r.read_header().await.unwrap().unwrap();
    assert_eq!(h.ty, FrameType::StatusReply);
    let st = status_json_parse(&r.read_payload().await.unwrap()).unwrap();
    if st.capabilities.iter().any(|c| c == CAPABILITY_HOLD) { (Some((r, w)), st) } else { (None, st) }
}

/// A phone that closes the channel after each session.
async fn old_session(
    phone: &mut Phone,
    intent: u8,
    token: Option<&str>,
    send: Option<&ClipContent>,
) -> CbResult<(Option<ClipContent>, Option<BridgeStatus>)> {
    let (mut r, mut w) = phone.accept().await;
    session(&mut r, &mut w, intent, token, send).await
}

async fn closed_within(r: &mut PR, t: Duration) -> bool {
    let mut b = [0u8; 64];
    matches!(tokio::time::timeout(t, r.get_mut().read(&mut b)).await, Ok(Ok(0)) | Ok(Err(_)))
}

fn text(s: &str) -> ClipContent {
    ClipContent::new(vec![ClipItem::new(vec![
        ClipRepresentation::from_text(&format!("<b>{s}</b>"), uti::HTML, false),
        ClipRepresentation::from_text(s, uti::PLAIN_TEXT, false),
    ])])
}

fn plain(c: &ClipContent) -> String {
    let r = c.items[0].reps.iter().find(|r| r.uti == uti::PLAIN_TEXT).unwrap();
    String::from_utf8(r.read_all().unwrap().to_vec()).unwrap()
}

struct Pc {
    svc: WiredService,
    clip: Arc<MemClipboard>,
    events: Arc<Mutex<Vec<String>>>,
    latency: Arc<Mutex<Vec<serde_json::Value>>>,
}

fn pc(hold: bool) -> Pc {
    let clip = Arc::new(MemClipboard::default());
    let latency: Arc<Mutex<Vec<serde_json::Value>>> = Default::default();
    let l2 = latency.clone();
    let svc = WiredService::new(
        clip.clone(),
        Arc::new(Ctx),
        None,
        WiredOptions {
            spill_directory: Some(tempfile::tempdir().unwrap().keep()),
            hold,
            latency: Some(Arc::new(move |j: String| l2.lock().unwrap().push(serde_json::from_str(&j).unwrap()))),
            ..Default::default()
        },
    );
    let events: Arc<Mutex<Vec<String>>> = Default::default();
    let ev2 = events.clone();
    svc.set_session_handler(Some(Arc::new(move |_, e: &ClipEvent| ev2.lock().unwrap().push(e.message.clone()))));
    Pc { svc, clip, events, latency }
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_link_new_pc_new_phone() {
    let mut phone = fake::phone();
    let p = pc(true);
    p.svc.start().await.unwrap();

    let (link, st) = handshake(&mut phone).await;
    assert!(st.paired);
    let (mut r, mut w) = link.expect("the PC grants the hold");
    wait_until("held", || p.svc.is_held()).await;

    // every kind of session on the one connection, in any order, more than once
    let (_, s) = session(&mut r, &mut w, Hello::INTENT_STATUS, Some(TOKEN), None).await.unwrap();
    assert!(s.unwrap().paired);
    session(&mut r, &mut w, Hello::INTENT_SEND, Some(TOKEN), Some(&text("one"))).await.unwrap();
    assert_eq!(plain(&p.clip.content.lock().unwrap()), "one");
    *p.clip.content.lock().unwrap() = text("from pc");
    let (got, _) = session(&mut r, &mut w, Hello::INTENT_RECEIVE, Some(TOKEN), None).await.unwrap();
    assert_eq!(plain(&got.unwrap()), "from pc");
    session(&mut r, &mut w, Hello::INTENT_SEND, None, Some(&text("two, unpaired hash"))).await.unwrap();
    assert_eq!(plain(&p.clip.content.lock().unwrap()), "two, unpaired hash");
    let big: Vec<u8> = (0..3 * 1024 * 1024u32).map(|i| (i * 7 % 253) as u8).collect();
    let file = ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes(uti::DATA, big.clone(), Some("big.bin".into()), None, false))]);
    session(&mut r, &mut w, Hello::INTENT_SEND, Some(TOKEN), Some(&file)).await.unwrap();
    assert_eq!(&p.clip.content.lock().unwrap().items[0].reps[0].read_all().unwrap()[..], &big[..]);
    assert_eq!(p.svc.held_links(), 1, "no new channel while the link is held");
    assert!(p.svc.is_held());

    let lat = p.latency.lock().unwrap().clone();
    let held: Vec<&serde_json::Value> = lat.iter().filter(|v| v["link"] == "held").collect();
    // the opening status handshake is a held session too now (one channel, no probe connection)
    assert_eq!(held.len(), 6, "{lat:?}");
    assert!(held.iter().any(|v| v["direction"] == "phone to pc" && v["stages"].as_array().unwrap().iter().any(|s| s["name"] == "clipboard write")));
    assert!(held.iter().any(|v| v["direction"] == "pc to phone" && v["stages"].as_array().unwrap().iter().any(|s| s["name"] == "clipboard read")));
    assert!(held.iter().all(|v| v["feature"] == "clipboard" && v["stages"][0]["name"] == "total" && v["stages"][0]["n"] == 1));

    // wrong token on the held link: AUTH, clipboard untouched, the PC closes the link
    let writes = *p.clip.writes.lock().unwrap();
    let links = p.svc.held_links();
    match session(&mut r, &mut w, Hello::INTENT_SEND, Some("wrong"), Some(&text("nope"))).await {
        Err(CbError::Peer { code, .. }) => assert_eq!(code, ErrorCode::Auth),
        other => panic!("expected AUTH, got {:?}", other.map(|_| ())),
    }
    assert_eq!(*p.clip.writes.lock().unwrap(), writes);
    assert!(closed_within(&mut r, Duration::from_secs(2)).await);
    drop((r, w));
    // the PC reopens at once, so "not held" may never be seen: wait for the new channel
    wait_until("a new channel", || p.svc.held_links() > links).await;

    // the PC reopened the channel at once (the closed one carried sessions); the hold is granted again
    let (link, _) = handshake(&mut phone).await;
    let (r, w) = link.expect("hold again");
    wait_until("held again", || p.svc.is_held()).await;
    assert_eq!(p.svc.held_links(), 2);

    // the phone drops the channel (app killed, suspended and reclaimed): the PC opens another
    drop((r, w));
    // the PC reopens at once (the dropped channel carried a session): wait for that new channel
    wait_until("link dropped and reopened", || p.svc.held_links() > 2).await;

    // old phone: one channel per session, no hold offered
    let (_, s) = old_session(&mut phone, Hello::INTENT_STATUS, None, None).await.unwrap();
    assert!(!s.unwrap().capabilities.iter().any(|c| c == CAPABILITY_HOLD), "only a phone that asks sees the capability");
    old_session(&mut phone, Hello::INTENT_SEND, None, Some(&text("old phone"))).await.unwrap();
    assert_eq!(plain(&p.clip.content.lock().unwrap()), "old phone");
    let (got, _) = old_session(&mut phone, Hello::INTENT_RECEIVE, None, None).await.unwrap();
    assert_eq!(plain(&got.unwrap()), "old phone");

    // PC restart: the phone sees the link close, listens again, gets a new hold
    let (link, _) = handshake(&mut phone).await;
    let (mut r, w) = link.unwrap();
    wait_until("held before restart", || p.svc.is_held()).await;
    p.svc.stop().await;
    assert!(closed_within(&mut r, Duration::from_secs(2)).await, "stop closes the held link");
    drop((r, w));
    p.svc.start().await.unwrap();
    let (link, _) = handshake(&mut phone).await;
    let (mut r, mut w) = link.expect("hold after restart");
    session(&mut r, &mut w, Hello::INTENT_SEND, Some(TOKEN), Some(&text("after restart"))).await.unwrap();
    assert_eq!(plain(&p.clip.content.lock().unwrap()), "after restart");
    p.svc.stop().await;

    let ev = p.events.lock().unwrap().clone();
    assert!(ev.iter().filter(|m| m.as_str() == "wired send ok").count() >= 5, "{ev:?}");
    assert!(ev.iter().any(|m| m.starts_with("wired send failed: Auth")), "{ev:?}");
    assert!(!ev.iter().any(|m| m.contains("hold")), "the hold grant is not a session event: {ev:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pc_without_hold_and_new_phone_fall_back() {
    // an old PC never adds the capability; `hold: false` answers the same way
    let mut phone = fake::phone();
    let p = pc(false);
    p.svc.start().await.unwrap();
    let (link, st) = handshake(&mut phone).await;
    assert!(link.is_none(), "no hold without the capability");
    assert_eq!(st.capabilities, DEFAULT_CAPABILITIES.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    old_session(&mut phone, Hello::INTENT_SEND, Some(TOKEN), Some(&text("fallback"))).await.unwrap();
    assert_eq!(plain(&p.clip.content.lock().unwrap()), "fallback");
    let (got, _) = old_session(&mut phone, Hello::INTENT_RECEIVE, Some(TOKEN), None).await.unwrap();
    assert_eq!(plain(&got.unwrap()), "fallback");
    // the channels open either way; `hold` only decides whether the phone is told to keep one
    assert!(p.svc.held_links() >= 3);
    p.svc.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cable_pulled_drops_the_link() {
    let mut phone = fake::phone();
    let p = pc(true);
    p.svc.start().await.unwrap();
    let (link, _) = handshake(&mut phone).await;
    let (mut r, w) = link.unwrap();
    wait_until("held", || p.svc.is_held()).await;
    phone.phone.unplug();
    wait_until("link dropped on detach", || !p.svc.is_held()).await;
    let end = tokio::time::timeout(Duration::from_secs(5), r.read_header()).await.expect("the phone saw the link go");
    assert!(!matches!(end, Ok(Some(_))), "a frame after the unplug");
    drop((r, w));
    phone.phone.plug().unwrap();
    let (link, _) = handshake(&mut phone).await;
    let (mut r, mut w) = link.expect("hold after replug");
    session(&mut r, &mut w, Hello::INTENT_SEND, Some(TOKEN), Some(&text("replugged"))).await.unwrap();
    assert_eq!(plain(&p.clip.content.lock().unwrap()), "replugged");
    p.svc.stop().await;
}

/// The phone test's step 10 file and named photos keep name and type across the held link.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_names_cross_the_held_link_unchanged() {
    let mut phone = fake::phone();
    let p = pc(true);
    p.svc.start().await.unwrap();
    let (link, _) = handshake(&mut phone).await;
    let (mut r, mut w) = link.expect("the PC grants the hold");
    wait_until("held", || p.svc.is_held()).await;

    let pdf: Vec<u8> = (0..200 * 1024u32).map(|i| (i * 31 % 253) as u8).collect();
    let cases = [
        ("com.adobe.pdf", "phone test.pdf", pdf),
        (uti::JPEG, "IMG_0001.JPG", vec![0xFF, 0xD8, 0xFF, 0xD9]),
        ("public.heic", "IMG_0002.HEIC", b"\0\0\0\x18ftypheic\0\0\0\0mif1heic".to_vec()),
    ];
    for (u, name, data) in cases {
        // twice in a row: the second send must not come out renamed
        for _ in 0..2 {
            let c = ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes(u, data.clone(), Some(name.into()), None, false))]);
            session(&mut r, &mut w, Hello::INTENT_SEND, Some(TOKEN), Some(&c)).await.unwrap();
            let got = p.clip.content.lock().unwrap().clone();
            let files: Vec<&ClipRepresentation> = got.items.iter().flat_map(|i| &i.reps).filter(|r| r.file_name.is_some()).collect();
            assert_eq!(files.len(), 1, "{name}");
            assert_eq!(files[0].file_name.as_deref(), Some(name));
            assert_eq!(files[0].uti, u);
            assert_eq!(&files[0].read_all().unwrap()[..], &data[..]);
        }
    }
    drop((r, w));
    p.svc.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn image_conversion_stages_join_the_transfer_event() {
    let mut phone = fake::phone();
    let p = pc(true);
    p.svc.start().await.unwrap();
    let (link, _) = handshake(&mut phone).await;
    let (mut r, mut w) = link.expect("the PC grants the hold");
    wait_until("held", || p.svc.is_held()).await;

    let photo = ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes(uti::JPEG, vec![0xFF, 0xD8, 0xFF, 0xD9], None, None, false))]);
    let sent = std::time::Instant::now();
    session(&mut r, &mut w, Hello::INTENT_SEND, Some(TOKEN), Some(&photo)).await.unwrap();
    assert!(sent.elapsed() < Duration::from_millis(150), "the ACK does not wait for the conversion");
    session(&mut r, &mut w, Hello::INTENT_SEND, Some(TOKEN), Some(&text("next"))).await.unwrap();

    let has_decode = |v: &serde_json::Value| v["stages"].as_array().unwrap().iter().any(|s| s["name"] == "image decode");
    wait_until("event with the decode stage", || p.latency.lock().unwrap().iter().any(has_decode)).await;
    let lat = p.latency.lock().unwrap().clone();
    let ev = lat.iter().find(|v| has_decode(v)).unwrap();
    assert_eq!(ev["direction"], "phone to pc");
    let names: Vec<&str> = ev["stages"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["total", "receive", "clipboard write", "ack", "image decode"]);
    assert_eq!(ev["stages"][4]["p50_us"], 4321);
    assert_eq!(lat.iter().filter(|v| v["direction"] == "phone to pc").count(), 2, "one event per transfer: {lat:?}");
    assert!(!has_decode(lat.iter().find(|v| v["direction"] == "phone to pc").unwrap()));
    drop((r, w));
    p.svc.stop().await;
}
