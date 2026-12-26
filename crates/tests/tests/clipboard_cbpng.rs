//! The bundled cbpng converter through libloading, plus a timing on a 12 MP image.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clipboard_windows::app::cbpng::{CbPng, PngConverter, PngOutcome, default_directory};
use clipboard_windows::app::image_to_png::ImageToPngClipboard;
use clipboard_windows::core::*;

fn bmp(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    let stride = (w * 3).div_ceil(4) * 4;
    let size = 54 + stride * h;
    let mut b = Vec::with_capacity(size as usize);
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&size.to_le_bytes());
    b.extend_from_slice(&[0, 0, 0, 0]);
    b.extend_from_slice(&54u32.to_le_bytes());
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&(w as i32).to_le_bytes());
    b.extend_from_slice(&(h as i32).to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&24u16.to_le_bytes());
    b.extend_from_slice(&[0u8; 24]);
    for y in (0..h).rev() {
        let mut row = Vec::with_capacity(stride as usize);
        for x in 0..w {
            let [r, g, bb] = f(x, y);
            row.extend_from_slice(&[bb, g, r]);
        }
        row.resize(stride as usize, 0);
        b.extend_from_slice(&row);
    }
    b
}

fn converter() -> Option<Arc<CbPng>> {
    static C: std::sync::OnceLock<Option<Arc<CbPng>>> = std::sync::OnceLock::new();
    C.get_or_init(|| match CbPng::try_load(&default_directory(), -1) {
        Ok(c) => Some(Arc::new(c)),
        Err(e) => {
            eprintln!("cbpng not available, skipping: {e}");
            None
        }
    })
    .clone()
}

#[test]
fn converts_bmp_losslessly_and_reports() {
    let Some(c) = converter() else { return };
    let dir = tempfile::tempdir().unwrap();
    let px = |x: u32, y: u32| [(x * 5) as u8, (y * 3) as u8, ((x + y) * 7) as u8];
    let input = dir.path().join("in.bmp");
    std::fs::write(&input, bmp(64, 48, px)).unwrap();
    let out = dir.path().join("out.png");
    let r = c.convert(&input, &out);
    assert_eq!(r.outcome, PngOutcome::Ok, "{:?}", r.error);
    assert_eq!((r.width, r.height), (64, 48));
    let img = clipboard_windows::clip::image::png_decode(&std::fs::read(&out).unwrap()).expect("our decoder reads fpnge output");
    for y in 0..48u32 {
        for x in 0..64u32 {
            let i = ((y * 64 + x) * 4) as usize;
            let [r, g, b] = px(x, y);
            assert_eq!(&img.bgra[i..i + 3], &[b, g, r]);
        }
    }
    let not = dir.path().join("x.txt");
    std::fs::write(&not, b"plain text, not an image").unwrap();
    assert_eq!(c.convert(&not, &dir.path().join("x.png")).outcome, PngOutcome::NotImage);
    eprintln!("encoder {}", c.encoder());
}

#[test]
fn twelve_megapixel_timing() {
    let Some(c) = converter() else { return };
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("big.bmp");
    std::fs::write(&input, bmp(4032, 3024, |x, y| [(x ^ y) as u8, (x / 16) as u8, (y / 12) as u8])).unwrap();
    let mut best = Duration::MAX;
    for i in 0..3 {
        let t = Instant::now();
        let r = c.convert(&input, &dir.path().join(format!("o{i}.png")));
        assert_eq!(r.outcome, PngOutcome::Ok);
        best = best.min(t.elapsed());
        eprintln!("12 MP BMP -> PNG: decode {} ms, encode {} ms, call {} ms ({})", r.decode_ms, r.encode_ms, t.elapsed().as_millis(), c.encoder());
    }
    eprintln!("best of 3: {} ms", best.as_millis());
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

struct NullLog;
impl EventLog for NullLog {
    fn write(&self, _: ClipEvent) {}
}

#[tokio::test]
async fn image_from_phone_gets_png_first_then_original_file() {
    let Some(c) = converter() else { return };
    let mem = Arc::new(Mem::default());
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));
    let dir = tempfile::tempdir().unwrap();
    let mut w = ImageToPngClipboard::new(mem.clone(), c, dir.path().to_path_buf(), Arc::new(NullLog)).with_sequence(Arc::new(|| 42));
    w.converted = Some(Arc::new(move |applied| {
        if let Some(t) = tx.lock().unwrap().take() {
            let _ = t.send(applied);
        }
    }));
    let item = ClipItem::single(ClipRepresentation::from_bytes("com.microsoft.bmp", bmp(8, 8, |_, _| [1, 2, 3]), None, None, false));
    w.write(ClipContent::new(vec![item])).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(20), rx).await.unwrap().unwrap(), "png applied");
    let writes = mem.writes.lock().unwrap();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].items[0].reps[0].file_name.as_deref(), Some("image.bmp"), "original written at once as a file");
    assert_eq!(writes[1].items[0].reps[0].uti, uti::PNG);
    assert!(writes[1].items[0].reps[0].derived);
    assert_eq!(writes[1].items[1].reps[0].file_name.as_deref(), Some("image.bmp"));
}

struct WhereConverter;
impl PngConverter for WhereConverter {
    fn encoder(&self) -> &str {
        "where"
    }
    fn convert(&self, _: &std::path::Path, _: &std::path::Path) -> clipboard_windows::app::cbpng::PngResult {
        clipboard_windows::app::cbpng::PngResult {
            outcome: PngOutcome::NotImage,
            loader: String::new(),
            width: 0,
            height: 0,
            bits: 0,
            lossy: false,
            decode_ms: 0,
            encode_ms: 0,
            decode_us: 0,
            encode_us: 0,
            error: None,
        }
    }
}

#[tokio::test]
async fn conversion_runs_on_the_clipboard_convert_cpus() {
    use clipboard_windows::clip::placement;
    let mut want = placement::background();
    want.sort_unstable();
    for (ids, expect) in [(placement::background(), want), (Vec::new(), Vec::new())] {
        placement::forget("convert");
        let mem = Arc::new(Mem::default());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = Mutex::new(Some(tx));
        let dir = tempfile::tempdir().unwrap();
        let mut w = ImageToPngClipboard::new(mem.clone(), Arc::new(WhereConverter), dir.path().to_path_buf(), Arc::new(NullLog))
            .with_sequence(Arc::new(|| 42))
            .with_cpus(ids);
        w.converted = Some(Arc::new(move |applied| {
            if let Some(t) = tx.lock().unwrap().take() {
                let _ = t.send(applied);
            }
        }));
        let item = ClipItem::single(ClipRepresentation::from_bytes("com.microsoft.bmp", bmp(2, 2, |_, _| [1, 2, 3]), None, None, false));
        w.write(ClipContent::new(vec![item])).await.unwrap();
        assert!(!tokio::time::timeout(Duration::from_secs(20), rx).await.unwrap().unwrap());
        assert_eq!(placement::last("convert"), Some(expect));
    }
}
