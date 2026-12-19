//! JPEG and HEIC photos through the real converter bundle: orientation, clipboard formats, fallbacks.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clipboard_windows::app::cbpng::{CbPng, default_directory};
use clipboard_windows::app::image_to_png::ImageToPngClipboard;
use clipboard_windows::app::photo;
use clipboard_windows::clip::image::{decode_dib, png_decode};
use clipboard_windows::clip::restore_files;
use clipboard_windows::clip::restore_plan::{self, DIB_REP, RestoreOptions};
use clipboard_windows::core::*;

fn converter() -> Option<Arc<CbPng>> {
    static C: std::sync::OnceLock<Option<Arc<CbPng>>> = std::sync::OnceLock::new();
    C.get_or_init(|| match CbPng::try_load(&default_directory(), -1) {
        Ok(c) => Some(Arc::new(c)),
        Err(e) => {
            eprintln!("SKIPPED: the imaging bundle (cbpng) did not load: {e}");
            None
        }
    })
    .clone()
}

#[derive(Default)]
struct Mem {
    writes: Mutex<Vec<ClipContent>>,
}

impl ClipboardAdapter for Mem {
    fn read(&self) -> BoxFuture<'_, CbResult<ClipContent>> {
        Box::pin(async { Ok(ClipContent::empty()) })
    }
    fn write(&self, c: ClipContent) -> BoxFuture<'_, CbResult<()>> {
        Box::pin(async move {
            self.writes.lock().unwrap().push(c);
            Ok(())
        })
    }
}

#[derive(Default)]
struct Log(Mutex<Vec<String>>);
impl EventLog for Log {
    fn write(&self, e: ClipEvent) {
        self.0.lock().unwrap().push(e.message);
    }
}

const W: u32 = 48;
const H: u32 = 32;
const RED: [u8; 3] = [230, 20, 20];
const GREEN: [u8; 3] = [20, 210, 20];
const BLUE: [u8; 3] = [20, 20, 230];
const WHITE: [u8; 3] = [250, 250, 250];

/// Four quadrants, so every flip and turn is told apart.
fn upright(x: u32, y: u32) -> [u8; 3] {
    match (x < W / 2, y < H / 2) {
        (true, true) => RED,
        (false, true) => GREEN,
        (true, false) => BLUE,
        (false, false) => WHITE,
    }
}

/// Where stored pixel (sx, sy) of a sw x sh image shows on screen under EXIF orientation o.
fn display_of(o: u16, sx: u32, sy: u32, sw: u32, sh: u32) -> (u32, u32) {
    match o {
        1 => (sx, sy),
        2 => (sw - 1 - sx, sy),
        3 => (sw - 1 - sx, sh - 1 - sy),
        4 => (sx, sh - 1 - sy),
        5 => (sy, sx),
        6 => (sh - 1 - sy, sx),
        7 => (sh - 1 - sy, sw - 1 - sx),
        8 => (sy, sw - 1 - sx),
        _ => unreachable!(),
    }
}

fn exif_orientation(o: u16) -> Vec<u8> {
    let mut t = b"Exif\0\0II*\0".to_vec();
    t.extend_from_slice(&8u32.to_le_bytes());
    t.extend_from_slice(&1u16.to_le_bytes());
    t.extend_from_slice(&0x0112u16.to_le_bytes());
    t.extend_from_slice(&3u16.to_le_bytes());
    t.extend_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(&o.to_le_bytes());
    t.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    t
}

fn jpeg(o: u16) -> Vec<u8> {
    let (sw, sh) = if o >= 5 { (H, W) } else { (W, H) };
    let mut px = Vec::with_capacity((sw * sh * 3) as usize);
    for sy in 0..sh {
        for sx in 0..sw {
            let (dx, dy) = display_of(o, sx, sy, sw, sh);
            px.extend_from_slice(&upright(dx, dy));
        }
    }
    let mut out = Vec::new();
    let mut e = jpeg_encoder::Encoder::new(&mut out, 95);
    e.add_app_segment(1, &exif_orientation(o)).unwrap();
    e.encode(&px, sw as u16, sh as u16, jpeg_encoder::ColorType::Rgb).unwrap();
    out
}

fn near(a: &[u8], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(&x, y)| (x as i32 - y as i32).abs() <= 40)
}

fn assert_upright(bgra: &[u8], w: u32, h: u32, what: &str) {
    assert_eq!((w, h), (W, H), "{what}: size");
    for (x, y) in [(W / 4, H / 4), (3 * W / 4, H / 4), (W / 4, 3 * H / 4), (3 * W / 4, 3 * H / 4)] {
        let i = ((y * w + x) * 4) as usize;
        let rgb = [bgra[i + 2], bgra[i + 1], bgra[i]];
        assert!(near(&rgb, upright(x, y)), "{what}: pixel ({x},{y}) is {rgb:?}, want {:?}", upright(x, y));
    }
}

struct Run {
    writes: Vec<ClipContent>,
    applied: bool,
    stages: Vec<(&'static str, Duration)>,
    log: Vec<String>,
    _dir: tempfile::TempDir,
}

async fn send(item: ClipItem, max_pixels: Option<u64>) -> Option<Run> {
    let c = converter()?;
    let mem = Arc::new(Mem::default());
    let log = Arc::new(Log::default());
    let dir = tempfile::tempdir().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));
    let mut w = ImageToPngClipboard::new(mem.clone(), c, dir.path().to_path_buf(), log.clone()).with_sequence(Arc::new(|| 7));
    if let Some(n) = max_pixels {
        w = w.with_max_pixels(n);
    }
    w.converted = Some(Arc::new(move |applied| {
        if let Some(t) = tx.lock().unwrap().take() {
            let _ = t.send(applied);
        }
    }));
    w.write(ClipContent::new(vec![item])).await.unwrap();
    let followup = w.take_followup().expect("a conversion was started");
    assert!(w.take_followup().is_none(), "taken once");
    let applied = tokio::time::timeout(Duration::from_secs(30), rx).await.unwrap().unwrap();
    let stages = tokio::time::timeout(Duration::from_secs(30), followup).await.unwrap().unwrap();
    let writes = mem.writes.lock().unwrap().clone();
    let log = log.0.lock().unwrap().clone();
    Some(Run { writes, applied, stages, log, _dir: dir })
}

fn plan_names(c: &ClipContent) -> Vec<String> {
    let p = restore_plan::build(c, &RestoreOptions::default(), Path::new("C:\\files"), None);
    p.entries.iter().map(|e| e.name.clone()).collect()
}

#[tokio::test]
async fn every_exif_orientation_pastes_upright() {
    for o in 1..=8u16 {
        let b = jpeg(o);
        let h = photo::probe(photo::PhotoKind::Jpeg, &b, photo::MAX_PIXELS).unwrap();
        assert_eq!(h.orientation, o as u8);
        let item = ClipItem::single(ClipRepresentation::from_bytes(uti::JPEG, b.clone(), None, None, false));
        let Some(r) = send(item, None).await else { return };
        assert!(r.applied, "orientation {o}: {:?}", r.log);
        assert_eq!(r.writes.len(), 2);

        // at once: the photo under image/jpeg and as a file
        assert_eq!(plan_names(&r.writes[0]), ["image/jpeg", "CF_HDROP", "Preferred DropEffect"]);
        assert_eq!(&r.writes[0].items[0].reps[0].read_all().unwrap()[..], &b[..]);

        // after the conversion: what a PNG gets, plus the original and the file
        let reps = &r.writes[1].items[0].reps;
        let utis: Vec<&str> = reps.iter().map(|r| r.uti.as_str()).collect();
        assert_eq!(utis, [uti::PNG, DIB_REP, uti::JPEG]);
        assert_eq!(&reps[2].read_all().unwrap()[..], &b[..], "original bytes kept");
        assert_eq!(plan_names(&r.writes[1]), ["PNG", "CF_DIB", "image/jpeg", "CF_HDROP", "Preferred DropEffect"]);
        assert_eq!(r.writes[1].items[1].reps[0].file_name.as_deref(), Some("image.jpg"));

        let png = png_decode(&reps[0].read_all().unwrap()).unwrap();
        assert_upright(&png.bgra, png.width, png.height, &format!("png, orientation {o}"));
        let (rgba, dw, dh, _) = decode_dib(&reps[1].read_all().unwrap()).unwrap();
        let bgra: Vec<u8> = rgba.chunks(4).flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
        assert_upright(&bgra, dw, dh, &format!("dib, orientation {o}"));

        let names: Vec<&str> = r.stages.iter().map(|s| s.0).collect();
        assert_eq!(names, ["image check", "image decode", "image encode", "image dib", "image write"]);
    }
}

#[tokio::test]
async fn mime_typed_and_file_typed_jpegs_are_converted() {
    for (u, name) in [("image/jpeg", None), ("public.data", Some("IMG_0001.JPG")), (uti::JPEG, Some("photo.jpeg"))] {
        let item = ClipItem::single(ClipRepresentation::from_bytes(u, jpeg(6), name.map(String::from), None, false));
        let Some(r) = send(item, None).await else { return };
        assert!(r.applied, "{u} {name:?}: {:?}", r.log);
        assert_eq!(plan_names(&r.writes[1])[..3], ["PNG", "CF_DIB", "image/jpeg"], "{u} {name:?}");
        let png = png_decode(&r.writes[1].items[0].reps[0].read_all().unwrap()).unwrap();
        assert_upright(&png.bgra, png.width, png.height, u);
    }
}

#[tokio::test]
async fn a_named_photo_arrives_as_one_file_with_its_own_name() {
    let b = jpeg(6);
    for (u, name) in [(uti::JPEG, "IMG_0001.JPG"), ("public.data", "IMG_0002.jpeg"), (uti::JPEG, "holiday photo.jpg")] {
        let item = ClipItem::single(ClipRepresentation::from_bytes(u, b.clone(), Some(name.into()), None, false));
        let Some(r) = send(item, None).await else { return };
        assert!(r.applied, "{name}: {:?}", r.log);
        assert_eq!(plan_names(&r.writes[0]), ["image/jpeg", "CF_HDROP", "Preferred DropEffect"], "{name}");
        assert_eq!(plan_names(&r.writes[1]), ["PNG", "CF_DIB", "image/jpeg", "CF_HDROP", "Preferred DropEffect"], "{name}");
        let dir = tempfile::tempdir().unwrap();
        let mut reused = Vec::new();
        for w in &r.writes {
            let p = restore_plan::build(w, &RestoreOptions::default(), dir.path(), Some(&restore_files::existing));
            assert_eq!(p.files.len(), 1, "{name}: exactly one file");
            let f = &p.files[0];
            assert_eq!(f.path, dir.path().join(name));
            assert_eq!(&f.payload.read_all().unwrap()[..], &b[..]);
            if !f.reuse {
                std::fs::write(&f.path, f.payload.read_all().unwrap()).unwrap();
            }
            reused.push(f.reuse);
        }
        assert_eq!(reused, [false, true], "{name}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "{name}: one file on disk");
    }
}

async fn assert_kept_as_is(bytes: Vec<u8>, max_pixels: Option<u64>, why: &str) {
    let item = ClipItem::single(ClipRepresentation::from_bytes(uti::JPEG, bytes.clone(), None, None, false));
    let Some(r) = send(item, max_pixels).await else { return };
    assert!(!r.applied, "{why}");
    assert_eq!(r.writes.len(), 1, "{why}: only the originals");
    assert_eq!(plan_names(&r.writes[0]), ["image/jpeg", "CF_HDROP", "Preferred DropEffect"], "{why}");
    assert_eq!(&r.writes[0].items[0].reps[0].read_all().unwrap()[..], &bytes[..]);
    let lines: Vec<&String> = r.log.iter().filter(|l| l.starts_with("image from phone kept as is: jpeg")).collect();
    assert_eq!(lines.len(), 1, "{why}: one log line, got {:?}", r.log);
    assert!(lines[0].contains(why), "{why}: {}", lines[0]);
    assert_eq!(r.stages.iter().map(|s| s.0).collect::<Vec<_>>(), ["image check"]);
}

#[tokio::test]
async fn malformed_jpeg_keeps_the_original() {
    // a JPEG signature, then no valid marker
    let mut b = b"\xFF\xD8\x00 this is not a jpeg after its first two bytes".to_vec();
    b.extend_from_slice(&[0x55; 300]);
    assert_kept_as_is(b, None, "malformed").await;
}

#[tokio::test]
async fn truncated_jpeg_keeps_the_original() {
    let b = jpeg(1);
    assert_kept_as_is(b[..b.len() * 2 / 3].to_vec(), None, "truncated").await;
}

#[tokio::test]
async fn oversized_jpeg_header_is_not_decoded() {
    // a real small JPEG whose frame header claims 30000 x 30000
    let mut b = jpeg(1);
    let sof = b.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
    b[sof + 5..sof + 7].copy_from_slice(&30000u16.to_be_bytes());
    b[sof + 7..sof + 9].copy_from_slice(&30000u16.to_be_bytes());
    assert_kept_as_is(b, None, "over the 50 megapixel limit").await;
    // the limit counts pixels: 48 x 32 against a limit of 1000
    assert_kept_as_is(jpeg(1), Some(1000), "over the").await;
}

fn heic_fixture() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CLIPBRIDGE_TEST_HEIC") {
        return Some(PathBuf::from(p));
    }
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../clipboard/windows/native/libheif/examples/example.heic");
    p.exists().then_some(p)
}

#[tokio::test]
async fn heic_is_decoded_when_a_decoder_is_available() {
    if converter().is_none() {
        eprintln!("SKIPPED heic: no HEIC decoder on this machine (the imaging bundle did not load)");
        return;
    }
    let Some(path) = heic_fixture() else {
        eprintln!("SKIPPED heic: no sample file. Set CLIPBRIDGE_TEST_HEIC to a .heic picture to run it");
        return;
    };
    let b = std::fs::read(&path).unwrap();
    let h = photo::probe(photo::PhotoKind::Heif, &b, photo::MAX_PIXELS).expect("sample passes the header check");
    let item = ClipItem::single(ClipRepresentation::from_bytes("public.heic", b.clone(), None, None, false));
    let r = send(item, None).await.unwrap();
    assert!(r.applied, "{:?}", r.log);
    assert_eq!(plan_names(&r.writes[0]), ["image/heic", "CF_HDROP", "Preferred DropEffect"]);
    let names = plan_names(&r.writes[1]);
    let reps = &r.writes[1].items[0].reps;
    let dib_at = reps.iter().position(|x| x.uti == DIB_REP).expect("a CF_DIB");
    let (_, dw, dh, _) = decode_dib(&reps[dib_at].read_all().unwrap()).unwrap();
    // the direct path adds a PNG only for a photo with an ICC profile; cbpng always does
    if let Some(p) = reps.iter().position(|x| x.uti == uti::PNG) {
        assert_eq!(names, ["PNG", "CF_DIB", "image/heic", "CF_HDROP", "Preferred DropEffect"]);
        let png = png_decode(&reps[p].read_all().unwrap()).unwrap();
        assert_eq!((dw, dh), (png.width, png.height));
    } else {
        assert_eq!(names, ["CF_DIB", "image/heic", "CF_HDROP", "Preferred DropEffect"]);
        assert!(r.log.iter().any(|l| l.contains("dib only")), "{:?}", r.log);
    }
    assert_eq!(dw as u64 * dh as u64, h.width as u64 * h.height as u64, "header size matches the decoded picture");
    eprintln!("heic {dw}x{dh} decoded; stages {:?}", r.stages);
    // image_utils::heif decodes it directly; cbpng (heifload) takes what that path declines
    assert!(r.log.iter().any(|l| l.contains("heifload") || l.contains("converted: heic")), "{:?}", r.log);
}

#[tokio::test]
async fn damaged_scan_data_reaches_the_decoder_without_harm() {
    // header and end marker intact, data overwritten: only the decoder can tell
    let mut b = jpeg(1);
    let sos = b.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
    let end = b.len() - 2;
    for (i, v) in b[sos + 20..end].iter_mut().enumerate() {
        *v = (i * 37 % 255) as u8;
    }
    let item = ClipItem::single(ClipRepresentation::from_bytes(uti::JPEG, b, None, None, false));
    let Some(r) = send(item, None).await else { return };
    assert_eq!(plan_names(&r.writes[0]), ["image/jpeg", "CF_HDROP", "Preferred DropEffect"]);
    eprintln!("damaged scan: applied {}, log {:?}", r.applied, r.log);
}

/// libheif's fuzzing corpus through the whole path. Manual: a native crash ends the process.
#[tokio::test]
#[ignore]
async fn libheif_fuzz_corpus() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../clipboard/windows/native/libheif/fuzzing/data/corpus");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        eprintln!("SKIPPED: no corpus at {}", dir.display());
        return;
    };
    for e in rd.flatten() {
        let b = std::fs::read(e.path()).unwrap();
        let item = ClipItem::single(ClipRepresentation::from_bytes("public.heic", b, None, None, false));
        let Some(r) = send(item, None).await else { return };
        eprintln!("{}: applied {} {:?}", e.file_name().to_string_lossy(), r.applied, r.log.last());
    }
}

/// Stage times for a 12 MP phone-sized JPEG (orientation 6, as a portrait shot is stored). Manual, release:
/// `cargo test -p tetherly-tests --features clipboard --release --test clipboard_photo -- --ignored --nocapture twelve`.
#[tokio::test]
#[ignore]
async fn twelve_megapixel_photo_timing() {
    let (sw, sh) = (4032u32, 3024u32);
    let mut px = Vec::with_capacity((sw * sh * 3) as usize);
    for y in 0..sh {
        for x in 0..sw {
            px.extend_from_slice(&[(x / 16) as u8, (y / 12) as u8, ((x ^ y) & 0xFF) as u8]);
        }
    }
    let mut b = Vec::new();
    let mut e = jpeg_encoder::Encoder::new(&mut b, 90);
    e.add_app_segment(1, &exif_orientation(6)).unwrap();
    e.encode(&px, sw as u16, sh as u16, jpeg_encoder::ColorType::Rgb).unwrap();
    drop(px);
    for _ in 0..3 {
        let item = ClipItem::single(ClipRepresentation::from_bytes(uti::JPEG, b.clone(), None, None, false));
        let Some(r) = send(item, None).await else { return };
        assert!(r.applied);
        let png = png_decode(&r.writes[1].items[0].reps[0].read_all().unwrap()).unwrap();
        assert_eq!((png.width, png.height), (sh, sw), "upright: portrait");
        eprintln!("12 MP jpeg ({} KB): {:?}", b.len() / 1024, r.stages);
    }
}
