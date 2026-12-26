//! Still images from the phone also become a PNG picture, written after the ACK if the clipboard is unchanged.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use super::cbpng::{PngConverter, PngOutcome};
use super::photo::{self, PhotoKind};
use image_utils::heif;
use crate::clip::restore_plan::DIB_REP;
use crate::core::*;

type Stages = Vec<(&'static str, Duration)>;

pub const MAX_BYTES: u64 = 64 * 1024 * 1024;

const NEVER_IMAGE: [&str; 23] = [
    uti::PLAIN_TEXT,
    "public.plain-text",
    "public.text",
    uti::HTML,
    uti::RTF,
    uti::URL,
    "public.file-url",
    "com.adobe.pdf",
    "com.adobe.postscript",
    "com.adobe.encapsulated-postscript",
    "public.json",
    "public.zip-archive",
    "public.comma-separated-values-text",
    "public.mp3",
    "public.mpeg-4-audio",
    "public.mpeg-4",
    "com.apple.quicktime-movie",
    "public.movie",
    "public.audio",
    "public.audiovisual-content",
    "org.openxmlformats.wordprocessingml.document",
    "org.openxmlformats.spreadsheetml.sheet",
    "org.openxmlformats.presentationml.presentation",
];

const NEVER_IMAGE_EXT: [&str; 36] = [
    ".txt", ".html", ".htm", ".rtf", ".pdf", ".ps", ".eps", ".ai", ".json", ".xml", ".csv", ".zip", ".7z", ".rar", ".doc", ".docx", ".xls", ".xlsx",
    ".ppt", ".pptx", ".mp3", ".m4a", ".wav", ".aac", ".flac", ".mp4", ".mov", ".m4v", ".avi", ".mkv", ".webm", ".gif", ".exe", ".dll", ".md", ".log",
];

const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn image_ext(u: &str) -> Option<&'static str> {
    Some(match u {
        "public.jpeg" | "image/jpeg" | "image/jpg" | "image/pjpeg" => "jpg",
        "public.heic" | "image/heic" => "heic",
        "public.heif" | "image/heif" => "heif",
        "public.tiff" => "tiff",
        "com.microsoft.bmp" => "bmp",
        "org.webmproject.webp" => "webp",
        "public.avif" => "avif",
        "public.camera-raw-image" | "com.adobe.raw-image" => "dng",
        "public.image" => "img",
        _ => return None,
    })
}

fn is_candidate(r: &ClipRepresentation) -> bool {
    if r.length == 0
        || r.length > MAX_BYTES
        || NEVER_IMAGE.iter().any(|n| n.eq_ignore_ascii_case(&r.uti))
        || r.uti.eq_ignore_ascii_case("com.compuserve.gif")
    {
        return false;
    }
    if let Some(n) = &r.file_name {
        let e = crate::clip::shell::extension(n).to_lowercase();
        if NEVER_IMAGE_EXT.contains(&e.as_str()) {
            return false;
        }
    }
    true
}

fn source(item: &ClipItem) -> Option<&ClipRepresentation> {
    item.reps.iter().find(|r| r.file_name.is_some() && is_candidate(r)).or_else(|| item.reps.iter().find(|r| is_candidate(r)))
}

fn needs_work(item: &ClipItem) -> bool {
    item.reps.iter().all(|r| r.descriptor.is_none())
        && source(item).is_some_and(|s| !(s.uti == uti::PNG && s.file_name.is_none()) && (s.file_name.is_some() || image_ext(&s.uti).is_some()))
}

fn as_file(item: &ClipItem) -> ClipItem {
    if !needs_work(item) || item.is_file() {
        return item.clone();
    }
    let src = source(item).unwrap();
    let name = format!("image.{}", image_ext(&src.uti).unwrap());
    ClipItem::single(src.retag(&src.uti.clone(), Some(name)))
}

fn head(r: &ClipRepresentation) -> Vec<u8> {
    let mut h = Vec::with_capacity(32);
    if let Ok(s) = r.open_read() {
        let _ = std::io::Read::read_to_end(&mut std::io::Read::take(s, 32), &mut h);
    }
    h
}

fn photo_of(item: &ClipItem) -> Option<(&ClipRepresentation, PhotoKind)> {
    if !needs_work(item) {
        return None;
    }
    let src = source(item)?;
    photo::kind_of(&src.uti, src.file_name.as_deref(), &head(src)).map(|k| (src, k))
}

fn photo_original(src: &ClipRepresentation, kind: PhotoKind) -> ClipRepresentation {
    let u = match kind {
        PhotoKind::Jpeg => uti::JPEG,
        PhotoKind::Heif if src.uti.eq_ignore_ascii_case("public.heif") || src.uti.eq_ignore_ascii_case("image/heif") => "public.heif",
        PhotoKind::Heif => "public.heic",
    };
    src.retag(u, None).with_derived(false)
}

fn originals_of(content: &ClipContent) -> ClipContent {
    let mut items = Vec::with_capacity(content.items.len() + 1);
    for (i, item) in content.items.iter().enumerate() {
        if i == 0
            && let Some((src, kind)) = photo_of(item)
        {
            items.push(ClipItem::single(photo_original(src, kind)));
        }
        items.push(as_file(item));
    }
    ClipContent::new(items)
}

fn starts_with_png(r: &ClipRepresentation) -> bool {
    if r.length < 8 {
        return false;
    }
    let mut head = [0u8; 8];
    r.open_read().and_then(|mut s| std::io::Read::read_exact(&mut s, &mut head)).is_ok() && head == PNG_SIG
}

pub struct ImageToPngClipboard {
    inner: Arc<dyn ClipboardAdapter>,
    converter: Arc<dyn PngConverter>,
    work_dir: PathBuf,
    log: Arc<dyn EventLog>,
    sequence: Arc<dyn Fn() -> u32 + Send + Sync>,
    pub converted: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    cpus: Vec<u32>,
    max_pixels: u64,
    pending: Mutex<Option<Followup>>,
}

impl ImageToPngClipboard {
    pub fn new(inner: Arc<dyn ClipboardAdapter>, converter: Arc<dyn PngConverter>, work_dir: PathBuf, log: Arc<dyn EventLog>) -> Self {
        let _ = std::fs::create_dir_all(&work_dir);
        if let Ok(rd) = std::fs::read_dir(&work_dir) {
            for e in rd.flatten() {
                let old = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .is_some_and(|a| a > Duration::from_secs(24 * 3600));
                if old {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        Self {
            inner,
            converter,
            work_dir,
            log,
            sequence: Arc::new(|| unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }),
            converted: None,
            cpus: crate::clip::placement::background(),
            max_pixels: photo::MAX_PIXELS,
            pending: Mutex::new(None),
        }
    }

    pub fn with_max_pixels(mut self, n: u64) -> Self {
        self.max_pixels = n;
        self
    }

    pub fn with_cpus(mut self, ids: Vec<u32>) -> Self {
        self.cpus = ids;
        self
    }

    pub fn with_sequence(mut self, f: Arc<dyn Fn() -> u32 + Send + Sync>) -> Self {
        self.sequence = f;
        self
    }

    /// HEIC straight to pixels (image_utils::heif: tiles through the gpu API, no libvips, no PNG
    /// decode for the CF_DIB): CF_DIB, plus a PNG only when the photo has an ICC profile, or None
    /// to leave it to cbpng.
    fn heif_direct(bytes: &[u8], cpus: &[u32], log: &dyn EventLog, stages: &mut Stages) -> Option<Vec<ClipRepresentation>> {
        let t = Instant::now();
        // its worker threads go on the convert CPU sets too. No profile: apps paste the opaque
        // CF_DIB just as well and the PC-to-phone capture builds a PNG from it, so the ~35 ms
        // encode is skipped.
        let o = heif::Options { cpus: cpus.to_vec(), png: heif::Png::WithIcc, ..Default::default() };
        let d = match heif::decode(bytes, &o) {
            Ok(d) => d,
            Err(why) => {
                log.write(ClipEvent::new("app", format!("heic direct decode declined, using the converter: {why}")));
                return None;
            }
        };
        let took = |names: &[&str]| d.stages.iter().filter(|(n, _)| names.contains(n)).map(|(_, t)| *t).sum::<Duration>();
        let (decode, encode) = (took(&["heif parse", "heif decode", "heif colour", "heif dib"]), took(&["heif png"]));
        stages.push(("image decode", decode));
        stages.push(("image encode", encode));
        log.write(ClipEvent::new(
            "app",
            format!(
                "image from phone converted: heic {}x{} 8-bit, {}, decode {} ms, encode {} ms, total {} ms ({:?}: {})",
                d.width,
                d.height,
                if d.png.is_some() { "png and dib" } else { "dib only, no icc profile" },
                decode.as_millis(),
                encode.as_millis(),
                t.elapsed().as_millis(),
                d.path,
                d.decoder
            ),
        ));
        let mut reps = Vec::with_capacity(3);
        if let Some(png) = d.png {
            reps.push(ClipRepresentation::from_bytes(uti::PNG, png, None, None, true));
        }
        reps.push(ClipRepresentation::from_bytes(DIB_REP, d.dib, None, None, true));
        Some(reps)
    }

    fn convert(
        converter: &dyn PngConverter,
        work_dir: &Path,
        log: &dyn EventLog,
        max_pixels: u64,
        cpus: &[u32],
        item: &ClipItem,
        stages: &mut Stages,
    ) -> Option<Vec<ClipRepresentation>> {
        let src = source(item)?;
        if starts_with_png(src) {
            return Some(vec![src.retag(uti::PNG, None).with_derived(true)]);
        }
        let photo = photo_of(item);
        if let Some((_, kind)) = photo {
            let t = Instant::now();
            let checked = src
                .read_all()
                .map_err(|e| format!("not readable ({:?})", e.kind()))
                .and_then(|b| photo::probe(kind, &b, max_pixels).map(|_| b).map_err(|e| e.to_string()));
            stages.push(("image check", t.elapsed()));
            match checked {
                Err(why) => {
                    log.write(ClipEvent::new("app", format!("image from phone kept as is: {} {why}", kind.name())));
                    return None;
                }
                Ok(b) if kind == PhotoKind::Heif => {
                    if let Some(reps) = Self::heif_direct(&b, cpus, log, stages) {
                        let (src, kind) = photo.unwrap();
                        return Some(reps.into_iter().chain([photo_original(src, kind)]).collect());
                    }
                }
                Ok(_) => {}
            }
        }
        // the converter sniffs content; the extension matters only for formats without a signature (TGA)
        let mut ext = src.file_name.as_deref().map(|n| crate::clip::shell::extension(n).to_string()).unwrap_or_default();
        if ext.is_empty()
            && let Some(e) = image_ext(&src.uti)
        {
            ext = format!(".{e}");
        }
        let mut temp: Option<PathBuf> = None;
        let mut input = src.backing_path().map(Path::to_path_buf).unwrap_or_default();
        let res = (|| -> std::io::Result<Option<Vec<ClipRepresentation>>> {
            let ends_ok = input.to_string_lossy().to_lowercase().ends_with(&ext.to_lowercase());
            if src.backing_path().is_none() || (!ext.is_empty() && !ends_ok) {
                let t = work_dir.join(format!("{}{ext}", new_guid_hex()));
                match src.backing_path() {
                    Some(bp) => {
                        std::fs::copy(bp, &t)?;
                    }
                    None => std::fs::write(&t, src.read_all()?)?,
                }
                input = t.clone();
                temp = Some(t);
            }
            let output = work_dir.join(format!("{}.png", new_guid_hex()));
            let sw = Instant::now();
            let r = converter.convert(&input, &output);
            Ok(match r.outcome {
                PngOutcome::Ok => {
                    stages.push(("image decode", Duration::from_micros(r.decode_us.max(0) as u64)));
                    stages.push(("image encode", Duration::from_micros(r.encode_us.max(0) as u64)));
                    let t = Instant::now();
                    let png = ClipRepresentation::from_file(uti::PNG, &output, None, None, true)?;
                    // built here, off the clipboard thread, so the planner need not decode the PNG there
                    let dib = std::fs::read(&output)
                        .ok()
                        .and_then(|b| crate::clip::image::png_to_dib(&b))
                        .map(|dib| ClipRepresentation::from_bytes(DIB_REP, dib, None, None, true));
                    stages.push(("image dib", t.elapsed()));
                    log.write(ClipEvent::new(
                        "app",
                        format!(
                            "image from phone converted to png: {} {}x{} {}-bit, decode {} ms, encode {} ms, total {} ms ({}){}",
                            r.loader,
                            r.width,
                            r.height,
                            r.bits,
                            r.decode_ms,
                            r.encode_ms,
                            sw.elapsed().as_millis(),
                            converter.encoder(),
                            if r.lossy { ", colour converted to sRGB" } else { "" }
                        ),
                    ));
                    let mut reps = vec![png];
                    reps.extend(dib);
                    if let Some((src, kind)) = photo {
                        reps.push(photo_original(src, kind));
                    }
                    Some(reps)
                }
                PngOutcome::Skip => {
                    log.write(ClipEvent::new("app", format!("image from phone kept as is: {}, {}", r.loader, r.error.unwrap_or_default())));
                    None
                }
                PngOutcome::NotImage => {
                    if let Some((_, kind)) = photo {
                        log.write(ClipEvent::new("app", format!("image from phone kept as is: {} not decodable", kind.name())));
                    }
                    None
                }
                PngOutcome::Error => {
                    log.write(ClipEvent::error(
                        "app",
                        format!("image to png failed, keeping the original: {} {}", r.loader, r.error.unwrap_or_default()),
                    ));
                    None
                }
            })
        })();
        if let Some(t) = temp {
            let _ = std::fs::remove_file(t);
        }
        match res {
            Ok(r) => r,
            Err(e) => {
                log.write(ClipEvent::error("app", format!("image to png failed, keeping the original: {:?}", e.kind())));
                None
            }
        }
    }
}

impl ClipboardAdapter for ImageToPngClipboard {
    fn read(&self) -> BoxFuture<'_, CbResult<ClipContent>> {
        self.inner.read()
    }

    fn write(&self, content: ClipContent) -> BoxFuture<'_, CbResult<()>> {
        Box::pin(async move {
            let any = content.items.iter().any(needs_work);
            *self.pending.lock().unwrap() = None;
            let originals = if any { originals_of(&content) } else { content.clone() };
            self.inner.write(originals.clone()).await?;
            if !any {
                return Ok(());
            }
            let (done, followup) = tokio::sync::oneshot::channel();
            *self.pending.lock().unwrap() = Some(followup);
            let seq = (self.sequence)();
            let (inner, converter, work, log, sequence, cb, cpus, max_pixels) = (
                self.inner.clone(),
                self.converter.clone(),
                self.work_dir.clone(),
                self.log.clone(),
                self.sequence.clone(),
                self.converted.clone(),
                self.cpus.clone(),
                self.max_pixels,
            );
            tokio::spawn(async move {
                let items: Vec<ClipItem> = content.items.into_iter().filter(needs_work).collect();
                let (c2, w2, l2) = (converter.clone(), work.clone(), log.clone());
                // a panic in the job comes back as a JoinError: the originals stay
                let job = tokio::task::spawn_blocking(move || {
                    // a blocking-pool thread: placed for this job only
                    let _placed = crate::clip::placement::enter("convert", &cpus);
                    let mut stages = Stages::new();
                    let reps = items.iter().find_map(|i| Self::convert(&*c2, &w2, &*l2, max_pixels, &cpus, i, &mut stages));
                    (reps, stages)
                })
                .await;
                let (reps, mut stages) = job.unwrap_or_default();
                let mut applied = false;
                match reps {
                    Some(reps) if sequence() == seq => {
                        let mut items = vec![ClipItem::new(reps)];
                        items.extend(originals.items.into_iter().filter(ClipItem::is_file));
                        let t = Instant::now();
                        match inner.write(ClipContent::new(items)).await {
                            Ok(()) => applied = true,
                            Err(e) => log.write(ClipEvent::error("app", format!("image to png failed, keeping the original: {e}"))),
                        }
                        stages.push(("image write", t.elapsed()));
                    }
                    Some(_) => log.write(ClipEvent::new("app", "clipboard changed before the png was ready, left as is")),
                    None => {}
                }
                let _ = done.send(stages);
                if let Some(cb) = cb {
                    cb(applied);
                }
            });
            Ok(())
        })
    }

    fn take_followup(&self) -> Option<Followup> {
        self.pending.lock().unwrap().take()
    }
}
