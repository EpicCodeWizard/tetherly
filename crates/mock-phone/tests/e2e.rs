//! Every service over the mock's cable, driven by the real desktop code: `datalink`'s `Wired`
//! transport over usbmux, device status over lockdown, contacts sync, the photos client, the
//! TetherFS backend, the clipboard service, and the camera and microphone streams. Then the
//! cable is pulled and plugged back, and the link and a feature come back on their own.
//!
//! `cargo test -p mock-phone --profile fast --test e2e -- --test-threads=1`

mod common;

use common::{up, wait, wired_up};
use datalink::Priority;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const T: Duration = Duration::from_secs(20);

#[test]
fn link_up_with_speed_test_and_services() {
    let (m, l, _g) = up();
    let st = l.status();
    assert_eq!(st.active.as_ref().map(|t| t.kind), Some(datalink::Kind::Wired), "{st:?}");
    assert!(m.stats.snapshot().carriers >= 1);
    // the link runs its speed test on the mock's `_speed` once the cable is up
    assert!(wait(T, || m.stats.opens_of("_speed") >= 1), "no speed test");
    for s in ["clipboard", "files", "contacts", "photos", "microphone", "status", "assistive", "_pair"] {
        assert!(m.phone.names().iter().any(|n| n == s), "{s} not served");
    }
}

#[test]
fn device_status_over_lockdown() {
    let (m, _l, _g) = up();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let mut got = None;
    let cfg = tetherly_ios::Config { lockdown_mux: usb::usbmux::endpoint().to_string() };
    let r = rt.block_on(async {
        tetherly_ios::watch(
            cfg,
            tetherly_ios::Logger::default(),
            |s| {
                if s.name.is_some() && s.percent.is_some() && s.storage_total.is_some() {
                    got = Some(s.clone());
                    return false;
                }
                true
            },
            tokio::time::sleep(T),
        )
        .await
    });
    assert!(r.is_ok(), "{r:?}");
    let s = got.expect("no snapshot with name, battery and storage");
    assert_eq!(s.name.as_deref(), Some(m.cfg.device_name.as_str()));
    assert_eq!(s.percent, Some(m.cfg.battery as i32));
    assert_eq!(s.model.as_deref(), Some(m.cfg.product_type.as_str()));
    assert!(m.stats.snapshot().lockdown_sessions >= 1);
}

#[test]
fn contacts_full_sync_photos_and_live_delta() {
    let (m, l, _g) = up();
    let dir = common::temp().join("contacts");
    let _ = std::fs::remove_dir_all(&dir);
    let store = Arc::new(contacts_windows::store::Store::open(&dir));
    let task = l.runtime().spawn(contacts_windows::sync::run(store.clone(), Arc::new(|_l: &str| {})));
    let n = m.contacts.len();
    assert!(wait(T, || store.len() == n), "synced {} of {n}", store.len());
    // thumbnails follow the list
    let with_photo = (0..m.cfg.contacts).step_by(m.cfg.contact_photo_every.max(1)).count();
    assert!(with_photo > 0);
    assert!(wait(T, || store.photo_token().g == m.contacts.generation()), "thumbnails not synced");
    assert!(store.photo("MOCK-C000000:ABPerson").is_some_and(|b| b.starts_with(&[0xFF, 0xD8])));
    // a change on the phone arrives on the open channel
    m.contacts.add(7);
    m.contacts.delete(2);
    let want = m.contacts.len();
    assert!(wait(T, || store.len() == want && store.token().g == m.contacts.generation()), "delta: {} of {want}", store.len());
    task.abort();
}

#[test]
fn photos_browse_thumbs_info_download() {
    let (m, _l, _g) = up();
    let rt = photos_ios::rt();
    let events: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::default();
    let ev = events.clone();
    let p = photos_windows::api::Photos::global();
    p.set_sink(Arc::new(move |name, v| ev.lock().unwrap().push((name.to_string(), v))));
    let albums = rt.block_on(p.albums()).unwrap();
    assert_eq!(albums[0]["title"], "Library");
    assert_eq!(albums[0]["count"], m.photos.len());
    let page = rt.block_on(p.list(None, 0, 120)).unwrap();
    assert_eq!(page["total"], m.photos.len());
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 120);
    let first = items[0]["id"].as_str().unwrap().to_string();
    let thumb = rt.block_on(p.thumb(first.clone(), items[0]["modified"].as_i64(), 256, vec![])).unwrap();
    assert!(thumb.starts_with(&[0xFF, 0xD8]), "a JPEG thumbnail");
    let info = rt.block_on(p.info(first.clone())).unwrap();
    assert_eq!(info["make"], "Apple");
    assert!(rt.block_on(p.favorite(first.clone(), true)).unwrap());
    // a photo (not a video) downloads as a real JPEG
    let photo = items.iter().find(|i| i["kind"] == "photo").unwrap()["id"].as_str().unwrap().to_string();
    let folder = common::temp().join("photos-out");
    let _ = std::fs::remove_dir_all(&folder);
    let job = photos_windows::jobs::download(vec![photo], photos_windows::jobs::DownloadOptions { folder: Some(folder.display().to_string()), ..Default::default() }).unwrap();
    let done = |s: &str| events.lock().unwrap().iter().any(|(n, v)| n == "photos://progress" && v["job"] == job && v["state"] == s);
    assert!(wait(T, || done("finished") || done("failed")), "download did not end");
    assert!(done("item_done"), "{:?}", events.lock().unwrap());
    let f = std::fs::read_dir(&folder).unwrap().flatten().next().expect("a downloaded file").path();
    let b = std::fs::read(&f).unwrap();
    assert!(b.starts_with(&[0xFF, 0xD8]) && b.len() > 10_000, "{} is {} bytes", f.display(), b.len());
    // new photos on the phone: the library grows
    let before = m.photos.len();
    m.photos.add(3);
    let page = rt.block_on(p.list(None, 0, 10)).unwrap();
    assert_eq!(page["total"], before + 3);
}

#[test]
fn files_drive_read_write_over_the_link() {
    use files_ios::backend::usbmux_fs::UsbmuxFsBackend;
    use files_ios::backend::FsBackend;
    use files_ios::transport::channel::LinkTransport;
    let (m, _l, _g) = up();
    let b = UsbmuxFsBackend::new(Box::new(LinkTransport::new(Priority::Interactive)), "iPhone");
    b.connect().unwrap();
    assert_eq!(b.stat("/hello.txt").unwrap().size, 27);
    assert_eq!(b.enumerate("/Many").unwrap().len(), m.cfg.files_many);
    let mut buf = vec![0u8; 1 << 20];
    let big = b.stat("/big.bin").unwrap().size;
    assert!(big >= 1 << 20);
    assert_eq!(b.read_range("/big.bin", big - 4096, &mut buf).unwrap(), 4096);
    // writes land in the mock's folder and read back
    let name = format!("/e2e-{}.txt", std::process::id());
    b.create_node(&name, false).unwrap();
    assert_eq!(b.write_range(&name, 0, b"written over the mock cable").unwrap(), 27);
    let mut r = vec![0u8; 64];
    assert_eq!(b.read_range(&name, 0, &mut r).unwrap(), 27);
    assert_eq!(&r[..27], b"written over the mock cable");
    let renamed = format!("{name}.moved");
    b.rename_node(&name, &renamed).unwrap();
    assert!(m.files.root.join(renamed.trim_start_matches('/')).exists());
    b.remove_node(&renamed).unwrap();
}

#[derive(Default)]
struct MemClipboard(Mutex<clipboard_ios::core::ClipContent>);

impl clipboard_ios::core::ClipboardAdapter for MemClipboard {
    fn read(&self) -> clipboard_ios::core::BoxFuture<'_, clipboard_ios::core::CbResult<clipboard_ios::core::ClipContent>> {
        Box::pin(async move { Ok(self.0.lock().unwrap().clone()) })
    }
    fn write(&self, c: clipboard_ios::core::ClipContent) -> clipboard_ios::core::BoxFuture<'_, clipboard_ios::core::CbResult<()>> {
        Box::pin(async move {
            *self.0.lock().unwrap() = c;
            Ok(())
        })
    }
}

struct Ctx;

impl clipboard_ios::core::BridgeContext for Ctx {
    fn mode(&self) -> clipboard_ios::core::BridgeMode {
        clipboard_ios::core::BridgeMode::Wired
    }
    fn pc_name(&self) -> String {
        "MOCK-TEST-PC".into()
    }
    fn token(&self) -> Option<String> {
        None
    }
    fn require_pairing_on_wired(&self) -> bool {
        false
    }
}

#[test]
fn clipboard_both_ways() {
    use clipboard_ios::core::*;
    use clipboard_ios::usbmux::wired::{WiredOptions, WiredService};
    let (m, l, _g) = up();
    let clip = Arc::new(MemClipboard::default());
    let spill = common::temp().join("clip-spill");
    let svc = WiredService::new(clip.clone(), Arc::new(Ctx), None, WiredOptions { spill_directory: Some(spill.clone()), ..Default::default() });
    let rt = l.runtime();
    rt.block_on(svc.start()).unwrap();
    let mrt = m.runtime();
    assert!(mrt.block_on(m.clipboard.wait_ready(T)), "the PC did not open the clipboard channel");
    assert!(m.clipboard.status.lock().unwrap().as_deref().is_some_and(|s| s.contains("MOCK-TEST-PC")));
    // phone to PC
    mrt.block_on(m.clipboard.copy_text("copied on the mock phone")).unwrap();
    let got = clip.0.lock().unwrap().clone();
    assert_eq!(mock_phone::services::clipboard::Clipboard::text_of(&got).as_deref(), Some("copied on the mock phone"));
    // PC to phone
    *clip.0.lock().unwrap() = ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_text("from the PC", uti::PLAIN_TEXT, false))]);
    let _ = std::fs::create_dir_all(&spill);
    let (c, _) = mrt.block_on(m.clipboard.paste(&spill)).unwrap();
    assert_eq!(mock_phone::services::clipboard::Clipboard::text_of(&c).as_deref(), Some("from the PC"));
    rt.block_on(svc.stop());
}

#[test]
fn camera_and_microphone_streams() {
    let (m, l, _g) = up();
    let rt = l.runtime();
    rt.block_on(async {
        if m.phone.names().iter().any(|n| n == "camera") {
            let mut side = l.open_async("camera", Priority::Interactive).await.unwrap();
            let mut h = [0u8; 44];
            side.read_exact(&mut h).await.unwrap();
            assert_eq!(h[4], 1, "camera Hello");
            assert_eq!(u32::from_le_bytes(h[16..20].try_into().unwrap()), 1920);
            let mut video = l.open_async("camera", Priority::Realtime).await.unwrap();
            let mut v = vec![0u8; 64 * 1024];
            let n = tokio::time::timeout(Duration::from_secs(5), video.read(&mut v)).await.unwrap().unwrap();
            assert!(n > 0 && v[..n.min(64)].windows(4).any(|w| w == [0, 0, 0, 1]), "Annex B video");
        }
        let mut side = l.open_async("microphone", Priority::Interactive).await.unwrap();
        let mut h = [0u8; 40];
        side.read_exact(&mut h).await.unwrap();
        assert_eq!(u16::from_le_bytes([h[4], h[5]]), 1, "microphone Hello");
        assert_eq!(u32::from_le_bytes(h[12..16].try_into().unwrap()), 48_000);
        let len = u32::from_le_bytes(h[0..4].try_into().unwrap()) as usize + 4;
        let mut rest = vec![0u8; len - 40];
        side.read_exact(&mut rest).await.unwrap();
        // a clock ping comes back as a pong
        let mut ping = [0u8; 24];
        ping[0..4].copy_from_slice(&20u32.to_le_bytes());
        ping[4..6].copy_from_slice(&3u16.to_le_bytes());
        ping[8..12].copy_from_slice(&9u32.to_le_bytes());
        ping[16..24].copy_from_slice(&12345u64.to_le_bytes());
        side.write_all(&ping).await.unwrap();
        let mut pong = [0u8; 40];
        tokio::time::timeout(Duration::from_secs(5), side.read_exact(&mut pong)).await.unwrap().unwrap();
        assert_eq!(u16::from_le_bytes([pong[4], pong[5]]), 4);
        assert_eq!(u64::from_le_bytes(pong[16..24].try_into().unwrap()), 12345);
        let mut audio = l.open_async("microphone", Priority::Realtime).await.unwrap();
        let mut p = vec![0u8; 64 + 480];
        tokio::time::timeout(Duration::from_secs(5), audio.read_exact(&mut p)).await.unwrap().unwrap();
        assert_eq!(u32::from_le_bytes(p[0..4].try_into().unwrap()), 0x3141_4D43, "CMA1 packet");
    });
}

#[test]
fn unplug_replug_and_app_closed() {
    let (m, l, _g) = up();
    m.unplug();
    assert!(wait(T, || !wired_up(l)), "the link stayed up with the cable out");
    m.plug();
    assert!(wait(T, || wired_up(l)), "the link did not come back after the replug");
    // the app closed on the phone: the carrier ends and the port refuses; open again: back
    m.set_app(false);
    assert!(wait(T, || !wired_up(l)), "the link stayed up with the app closed");
    m.set_app(true);
    l.hint(datalink::Hint::PhoneApp);
    assert!(wait(Duration::from_secs(40), || wired_up(l)), "the link did not come back with the app open");
    let ch = l.open("_probe", Priority::Interactive);
    assert!(ch.is_ok(), "{:?}", ch.err());
}

#[test]
fn shaped_cable_adds_latency() {
    use files_ios::backend::usbmux_fs::UsbmuxFsBackend;
    use files_ios::backend::FsBackend;
    use files_ios::transport::channel::LinkTransport;
    let (m, _l, _g) = up();
    let b = UsbmuxFsBackend::new(Box::new(LinkTransport::new(Priority::Interactive)), "iPhone");
    b.connect().unwrap();
    let rtt = |b: &UsbmuxFsBackend| {
        let mut v: Vec<u128> = (0..15)
            .map(|_| {
                let t = std::time::Instant::now();
                b.stat("/hello.txt").unwrap();
                t.elapsed().as_micros()
            })
            .collect();
        v.sort();
        v[v.len() / 2]
    };
    let fast = rtt(&b);
    let before = m.shaper.get();
    m.shaper.set(mock_phone::Shape { latency_us: 10_000, ..before });
    let slow = rtt(&b);
    m.shaper.set(before);
    assert!(slow >= 20_000 && slow > fast, "stat p50 {fast}us ideal, {slow}us with 10 ms each way");
}
