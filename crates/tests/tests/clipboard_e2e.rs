//! End to end without the phone: wired over the data link's fake phone, fake clipboard.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use clipboard_windows::core::*;
use clipboard_windows::usbmux::wired::{WiredOptions, WiredService};
use tetherly_tests::clipboard::fake::{self, Phone};

#[derive(Default)]
struct MemClipboard {
    content: Mutex<ClipContent>,
    writes: Mutex<usize>,
}

impl ClipboardAdapter for MemClipboard {
    fn read(&self) -> BoxFuture<'_, CbResult<ClipContent>> {
        Box::pin(async move { Ok(self.content.lock().unwrap().clone()) })
    }
    fn write(&self, c: ClipContent) -> BoxFuture<'_, CbResult<()>> {
        Box::pin(async move {
            // materialize spill-backed reps: the transport deletes the previous spill files on the next write
            let items = c
                .items
                .iter()
                .map(|i| {
                    ClipItem::new(
                        i.reps
                            .iter()
                            .map(|r| {
                                let b = r.read_all().unwrap();
                                let mut x = ClipRepresentation::from_bytes(r.uti.clone(), b, r.file_name.clone(), r.descriptor.clone(), r.derived);
                                x.length = r.length;
                                x
                            })
                            .collect(),
                    )
                })
                .collect();
            *self.content.lock().unwrap() = ClipContent::new(items);
            *self.writes.lock().unwrap() += 1;
            Ok(())
        })
    }
}

struct Ctx {
    mode: Mutex<BridgeMode>,
    token: Option<String>,
    require: bool,
}

impl BridgeContext for Ctx {
    fn mode(&self) -> BridgeMode {
        *self.mode.lock().unwrap()
    }
    fn pc_name(&self) -> String {
        "TEST-PC".into()
    }
    fn token(&self) -> Option<String> {
        self.token.clone()
    }
    fn require_pairing_on_wired(&self) -> bool {
        self.require
    }
}

/// One session on a fresh channel, then the phone closes it (the PC opens the next at once).
async fn phone_session(
    phone: &mut Phone,
    intent: u8,
    token: Option<&str>,
    send: Option<&ClipContent>,
) -> Result<(Option<ClipContent>, Option<BridgeStatus>), CbError> {
    let (mut r, mut w) = phone.accept().await;
    w.write_hello(&Hello { intent, role: Hello::ROLE_PHONE, features: 3, token_hash: Hello::hash_token(token) }).await?;
    match intent {
        Hello::INTENT_SEND => {
            // the PC may refuse right after HELLO and close the channel while the bundle is
            // still going out; its ERROR is then already queued for reading
            let sent = write_bundle(&mut w, send.unwrap()).await;
            let h = r.read_header().await?.ok_or_else(|| CbError::truncated("ack"))?;
            if h.ty == FrameType::Error {
                let e = r.read_error().await?;
                return Err(CbError::Peer { code: e.code, message: e.message });
            }
            sent?;
            assert_eq!(h.ty, FrameType::Ack);
            Ok((None, None))
        }
        Hello::INTENT_RECEIVE => {
            let h = r.read_header().await?.unwrap();
            if h.ty == FrameType::Error {
                let e = r.read_error().await?;
                return Err(CbError::Peer { code: e.code, message: e.message });
            }
            let hello = r.read_hello().await?;
            assert_eq!(hello.role, Hello::ROLE_PC);
            assert_eq!(hello.token_hash, [0; 32], "the PC never reveals its token hash");
            let dir = tempfile::tempdir().unwrap();
            let c = read_bundle(&mut r, dir.path()).await?;
            w.write_control(FrameType::Ack, 0).await?;
            w.flush().await?;
            Ok((Some(c), None))
        }
        _ => {
            w.write_control(FrameType::StatusRequest, 0).await?;
            let h = r.read_header().await?.unwrap();
            assert_eq!(h.ty, FrameType::StatusReply);
            let p = r.read_payload().await?;
            Ok((None, Some(status_json_parse(&p)?)))
        }
    }
}

fn bundle_bytes(c: &ClipContent) -> Vec<u8> {
    let c = c.clone();
    std::thread::spawn(move || bundle_bytes_inner(&c)).join().unwrap()
}

fn bundle_bytes_inner(c: &ClipContent) -> Vec<u8> {
    futures_block(async {
        let mut w = FrameWriter::new(Vec::new());
        write_bundle(&mut w, c).await.unwrap();
        w.into_inner()
    })
}

fn futures_block<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
}

fn win_bundle() -> ClipContent {
    let d = |kind, source, st, flags, id, tymed, lindex, name: &str| WinFormatDescriptor {
        kind,
        source,
        status: st,
        flags,
        format_id: id,
        tymed,
        aspect: 1,
        lindex,
        name: name.into(),
    };
    let unicode: Vec<u8> = "Win ✓\0".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    ClipContent::new(vec![
        ClipItem::new(vec![
            ClipRepresentation::from_text("<b>Win</b> ✓", uti::HTML, true),
            ClipRepresentation::from_text("Win ✓", uti::PLAIN_TEXT, true),
            ClipRepresentation::from_win_entry(
                d(WinFormatKind::Standard, WinFormatSource::Clipboard, WinEntryStatus::Ok, 0, 13, 1, -1, "CF_UNICODETEXT"),
                unicode,
            ),
            ClipRepresentation::from_win_entry(
                d(WinFormatKind::Registered, WinFormatSource::Ole, WinEntryStatus::Ok, 0, 0xC0B3, 4, 0, "FileContents"),
                vec![5u8; 2000],
            ),
            ClipRepresentation::from_win_entry(
                d(WinFormatKind::Registered, WinFormatSource::Clipboard, WinEntryStatus::Unavailable, 0, 0xC0C4, 1, -1, "Delayed Thing"),
                Vec::new(),
            ),
            ClipRepresentation::from_win_entry(
                d(WinFormatKind::Private, WinFormatSource::Clipboard, WinEntryStatus::Ok, 0, 0x210, 1, -1, ""),
                vec![1u8; 16],
            ),
        ]),
        ClipItem::single(ClipRepresentation::from_bytes(uti::DATA, vec![5u8; 2000], Some("virtual mail.msg".into()), None, true)),
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wired_send_receive_status_over_the_link() {
    let mut phone = fake::phone();
    let clip = Arc::new(MemClipboard::default());
    let ctx = Arc::new(Ctx { mode: Mutex::new(BridgeMode::Wired), token: Some("test-token-not-secret".into()), require: false });
    let events: Arc<Mutex<Vec<String>>> = Default::default();
    let ev2 = events.clone();
    let svc = WiredService::new(
        clip.clone(),
        ctx.clone(),
        None,
        WiredOptions {
            spill_directory: Some(tempfile::tempdir().unwrap().keep()),
            ..Default::default()
        },
    );
    svc.set_session_handler(Some(Arc::new(move |_, e: &ClipEvent| ev2.lock().unwrap().push(e.message.clone()))));
    svc.start().await.unwrap();

    let (_, st) = phone_session(&mut phone, Hello::INTENT_STATUS, None, None).await.unwrap();
    let st = st.unwrap();
    assert_eq!((st.mode.as_str(), st.pc_name.as_str(), st.protocol, st.paired), ("wired", "TEST-PC", 2, false));
    let (_, st) = phone_session(&mut phone, Hello::INTENT_STATUS, Some("test-token-not-secret"), None).await.unwrap();
    assert!(st.unwrap().paired);

    // phone to PC: rich text plus a 3 MiB file (spilled on the PC side)
    let big: Vec<u8> = (0..3 * 1024 * 1024u32).map(|i| (i * 7 % 253) as u8).collect();
    let send = ClipContent::new(vec![
        ClipItem::new(vec![
            ClipRepresentation::from_text("<p>Rich <b>bold</b> ✓</p>", uti::HTML, false),
            ClipRepresentation::from_bytes(uti::RTF, br"{\rtf1\ansi Rich}".to_vec(), None, None, false),
            ClipRepresentation::from_text("Rich bold ✓", uti::PLAIN_TEXT, false),
        ]),
        ClipItem::single(ClipRepresentation::from_bytes(uti::DATA, big, Some("big ✓.bin".into()), None, false)),
    ]);
    phone_session(&mut phone, Hello::INTENT_SEND, None, Some(&send)).await.unwrap();
    let got = clip.content.lock().unwrap().clone();
    assert_eq!(bundle_bytes(&got), bundle_bytes(&send), "PC clipboard got the bundle byte for byte");

    *clip.content.lock().unwrap() = win_bundle();
    let (rx, _) = phone_session(&mut phone, Hello::INTENT_RECEIVE, None, None).await.unwrap();
    assert_eq!(bundle_bytes(&rx.unwrap()), bundle_bytes(&win_bundle()));

    // wrong token: refused with AUTH, clipboard untouched
    let writes = *clip.writes.lock().unwrap();
    match phone_session(&mut phone, Hello::INTENT_SEND, Some("wrong"), Some(&send)).await {
        Err(CbError::Peer { code, .. }) => assert_eq!(code, ErrorCode::Auth),
        other => panic!("expected AUTH, got {:?}", other.map(|_| ())),
    }
    assert_eq!(*clip.writes.lock().unwrap(), writes);

    tokio::time::sleep(Duration::from_millis(200)).await;
    svc.stop().await;
    let ev = events.lock().unwrap().clone();
    assert!(ev.iter().any(|m| m == "wired send ok"), "{ev:?}");
    assert!(ev.iter().any(|m| m == "wired receive ok"));
    assert!(ev.iter().filter(|m| m.as_str() == "wired status ok").count() == 2);
    assert!(ev.iter().any(|m| m.starts_with("wired send failed: Auth")), "{ev:?}");
    assert!(svc.held_links() >= 5, "one channel per session here");
}
