//! The photos client against the datalink fake phone: listing, thumbnails through the cache,
//! a download that resumes after the channel moved, and an upload.

use datalink::testing::{Accepted, FakePhone};
use photos_ios::wire::{self, Frame};
use photos_windows::api::Photos;
use photos_windows::jobs::{self, DownloadOptions};
use serde_json::{json, Value};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

const ORIGINAL: usize = 600_000;
/// Set when an `original` op asked for H.264 video (only the viewer does).
static H264_ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn body() -> Vec<u8> {
    (0..ORIGINAL).map(|i| (i * 7 % 251) as u8).collect()
}

/// The phone's side of one channel. `hold` is signalled once, half way through the first
/// original, and the stream then stalls so the test can pull the transport.
async fn phone(a: Accepted, hold: Arc<Mutex<Option<mpsc::Sender<()>>>>, uploads: Arc<Mutex<Vec<usize>>>) {
    let mut io = a.io;
    let mut upload_left = 0usize;
    let mut upload_rid = 0u64;
    loop {
        let f = match wire::read(&mut io).await {
            Ok(Some(f)) => f,
            _ => return,
        };
        let m = match f {
            Frame::Json(m) => m,
            Frame::Data(d) => {
                upload_left -= d.len();
                uploads.lock().unwrap().push(d.len());
                if upload_left == 0 {
                    let _ = io.write_all(&wire::json(&json!({"t": "uploaded", "rid": upload_rid, "id": "NEW/L0/001"}))).await;
                }
                continue;
            }
        };
        let rid = m["rid"].as_u64().unwrap_or(0);
        let out: Vec<u8> = match m["op"].as_str().unwrap_or("") {
            "albums" => wire::json(&json!({"t": "albums", "rid": rid, "albums": [{"id": "", "title": "Library", "kind": "library", "count": 2}]})),
            "list" => wire::json(&json!({"t": "list", "rid": rid, "total": 2, "offset": 0, "items": [
                {"id": "A/L0/001", "kind": "photo", "created": 1_700_000_000_000i64, "modified": 1, "w": 4032, "h": 3024, "fav": false},
                {"id": "B/L0/001", "kind": "live", "created": 1_700_000_100_000i64, "modified": 2, "w": 4032, "h": 3024, "fav": true}]})),
            "subscribe" => wire::json(&json!({"t": "subscribed", "rid": rid})),
            "info" => wire::json(&json!({"t": "info", "rid": rid, "id": m["id"], "name": "IMG_0001.HEIC", "make": "Apple", "iso": 50})),
            "favorite" => wire::json(&json!({"t": "favorite", "rid": rid, "id": m["id"], "fav": m["on"]})),
            "create_album" => wire::json(&json!({"t": "album", "rid": rid, "id": "ALB/L0/040", "title": m["title"]})),
            "thumb" => {
                let mut b = wire::json(&json!({"t": "thumb", "rid": rid, "w": 256, "h": 192, "px": m["px"], "data": true}));
                b.extend(wire::data(&[0xff, 0xd8, 0xff, 0xd9]));
                b
            }
            "original" => {
                if m["h264"].as_bool() == Some(true) {
                    H264_ASKED.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                let mut b = wire::json(&json!({"t": "meta", "rid": rid, "id": m["id"], "created": 1_700_000_000_000i64,
                    "parts": [{"part": 0, "name": "IMG_0001.HEIC", "size": ORIGINAL, "converted": false}]}));
                if m["meta_only"].as_bool() == Some(true) {
                    let _ = io.write_all(&b).await;
                    continue;
                }
                let offset = m["skip"]["0"].as_u64().unwrap_or(0) as usize;
                b.extend(wire::json(&json!({"t": "part", "rid": rid, "part": 0, "name": "IMG_0001.HEIC", "size": ORIGINAL, "offset": offset})));
                let _ = io.write_all(&b).await;
                let data = body();
                let mut at = offset;
                while at < ORIGINAL {
                    let end = (at + 64 * 1024).min(ORIGINAL);
                    if io.write_all(&wire::data(&data[at..end])).await.is_err() {
                        return;
                    }
                    at = end;
                    if at >= ORIGINAL / 2 && offset == 0 {
                        let tx = hold.lock().unwrap().take();
                        if let Some(tx) = tx {
                            let _ = io.flush().await;
                            let _ = tx.send(());
                            // the cable is pulled now; this channel never finishes
                            std::future::pending::<()>().await;
                        }
                    }
                }
                let mut e = wire::json(&json!({"t": "part_end", "rid": rid, "part": 0, "bytes": ORIGINAL}));
                e.extend(wire::json(&json!({"t": "done", "rid": rid})));
                e
            }
            "upload" => {
                upload_rid = rid;
                upload_left = m["files"].as_array().unwrap().iter().map(|f| f["size"].as_u64().unwrap() as usize).sum();
                continue;
            }
            _ => continue,
        };
        if io.write_all(&out).await.is_err() {
            return;
        }
    }
}

#[test]
fn browse_thumbs_download_resume_upload() {
    let tmp = std::env::temp_dir().join(format!("photos-link-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::env::set_var("TETHERLY_PHOTOS_CACHE", tmp.join("cache"));
    let p = FakePhone::start().expect("fake phone");
    let _g = p.lock();
    let mut svc = p.serve(photos_ios::SERVICE);

    let (hold_tx, hold_rx) = mpsc::channel();
    let hold = Arc::new(Mutex::new(Some(hold_tx)));
    let uploads = Arc::new(Mutex::new(Vec::new()));
    {
        let (hold, uploads) = (hold.clone(), uploads.clone());
        std::thread::spawn(move || {
            while let Some(a) = svc.accept(Duration::from_secs(30)) {
                photos_ios::rt().spawn(phone(a, hold.clone(), uploads.clone()));
            }
        });
    }

    let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let ev = events.clone();
    Photos::global().set_sink(Arc::new(move |name, v| ev.lock().unwrap().push((name.to_string(), v))));

    let rt = photos_ios::rt();
    let photos = Photos::global();
    let albums = rt.block_on(photos.albums()).unwrap();
    assert_eq!(albums[0]["title"], "Library");
    let page = rt.block_on(photos.list(None, 0, 100)).unwrap();
    assert_eq!(page["total"], 2);
    assert!(page.get("rid").is_none());

    // a miss goes to the phone and fills the cache; the second call is served from disk
    let prefetch = vec![photos_windows::api::ThumbRef { id: "B/L0/001".into(), modified: Some(2) }];
    let t = rt.block_on(photos.thumb("A/L0/001".into(), Some(1), 200, prefetch)).unwrap();
    assert_eq!(t, vec![0xff, 0xd8, 0xff, 0xd9]);
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while !(photos_windows::cache::has("A/L0/001", Some(1), 256) && photos_windows::cache::has("B/L0/001", Some(2), 256)) {
        assert!(std::time::Instant::now() < until, "thumbnails not cached");
        std::thread::sleep(Duration::from_millis(20));
    }

    // download: the transport goes away half way, comes back, and the job resumes
    let folder = tmp.join("out");
    let job = jobs::download(vec!["A/L0/001".into()], DownloadOptions { folder: Some(folder.display().to_string()), ..Default::default() }).unwrap();
    hold_rx.recv_timeout(Duration::from_secs(10)).expect("half way");
    p.unplug();
    p.plug().unwrap();
    let state = |s: &str| events.lock().unwrap().iter().any(|(n, v)| n == "photos://progress" && v["job"] == job && v["state"] == s);
    let until = std::time::Instant::now() + Duration::from_secs(15);
    while !state("finished") && !state("failed") {
        assert!(std::time::Instant::now() < until, "download did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(state("moved"), "the move was reported");
    assert!(state("item_done"), "{:?}", events.lock().unwrap());
    assert_eq!(std::fs::read(folder.join("IMG_0001.HEIC")).unwrap(), body());
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "no .part left behind");

    // the same download again: complete on disk, nothing is fetched
    let again = jobs::download(vec!["A/L0/001".into()], DownloadOptions { folder: Some(folder.display().to_string()), ..Default::default() }).unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(10);
    let done = |j: u64| events.lock().unwrap().iter().any(|(_, v)| v["job"] == j && v["state"] == "finished");
    while !done(again) {
        assert!(std::time::Instant::now() < until, "repeat download did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "no duplicate");

    // upload: a photo and its .mov go up as one Live Photo
    let src = tmp.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("IMG_9.HEIC"), vec![1u8; 300_000]).unwrap();
    std::fs::write(src.join("IMG_9.MOV"), vec![2u8; 10]).unwrap();
    let up = jobs::upload(vec![src.join("IMG_9.HEIC").display().to_string(), src.join("IMG_9.MOV").display().to_string()], None).unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while !done(up) {
        assert!(std::time::Instant::now() < until, "upload did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(events.lock().unwrap().iter().any(|(_, v)| v["job"] == up && v["state"] == "item_done" && v["id"] == "NEW/L0/001"));
    assert_eq!(uploads.lock().unwrap().iter().sum::<usize>(), 300_010);

    // viewer: details, favorite, a new album, and the original into the viewer cache
    let info = rt.block_on(photos.info("A/L0/001".into())).unwrap();
    assert_eq!(info["make"], "Apple");
    assert!(info.get("rid").is_none());
    assert!(rt.block_on(photos.favorite("A/L0/001".into(), true)).unwrap());
    assert_eq!(rt.block_on(photos.create_album("Trip".into())).unwrap()["id"], "ALB/L0/040");
    assert!(rt.block_on(photos.create_album("  ".into())).is_err());
    assert!(!H264_ASKED.load(std::sync::atomic::Ordering::Relaxed), "downloads keep the original video");
    let view = jobs::open_view("A/L0/001".into(), Some(1), true).unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while !done(view) {
        assert!(std::time::Instant::now() < until, "view did not finish");
        std::thread::sleep(Duration::from_millis(20));
    }
    let file = events.lock().unwrap().iter().find(|(_, v)| v["job"] == view && v["state"] == "item_done").map(|(_, v)| v["files"][0].as_str().unwrap().to_string()).unwrap();
    assert!(events.lock().unwrap().iter().any(|(_, v)| v["job"] == view && v["kind"] == "view"));
    assert!(H264_ASKED.load(std::sync::atomic::Ordering::Relaxed), "the viewer asks for H.264 video");
    assert_eq!(rt.block_on(jobs::view_file(file)).unwrap(), body());
    let outside = src.join("IMG_9.MOV").display().to_string();
    assert!(rt.block_on(jobs::view_file(outside)).is_err(), "only the viewer cache is served");
    let _ = std::fs::remove_dir_all(&tmp);
}
