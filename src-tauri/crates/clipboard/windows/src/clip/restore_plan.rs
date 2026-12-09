//! Restore planning. Pure: no Win32 calls.

use std::collections::HashSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use bytes::Bytes;

use crate::core::*;

pub const CF_TEXT: u32 = 1;
pub const CF_BITMAP: u32 = 2;
pub const CF_METAFILEPICT: u32 = 3;
pub const CF_OEMTEXT: u32 = 7;
pub const CF_DIB: u32 = 8;
pub const CF_PALETTE: u32 = 9;
pub const CF_UNICODETEXT: u32 = 13;
pub const CF_ENHMETAFILE: u32 = 14;
pub const CF_HDROP: u32 = 15;
pub const CF_LOCALE: u32 = 16;
pub const CF_DIBV5: u32 = 17;
pub const CF_OWNERDISPLAY: u32 = 0x80;
pub const CF_DSPBITMAP: u32 = 0x82;
pub const CF_DSPMETAFILEPICT: u32 = 0x83;
pub const CF_DSPENHMETAFILE: u32 = 0x8E;

pub const HTML_FORMAT: &str = "HTML Format";
pub const RTF_FORMAT: &str = "Rich Text Format";
pub const PNG_FORMAT: &str = "PNG";
pub const URL_W: &str = "UniformResourceLocatorW";
pub const PREFERRED_DROP_EFFECT: &str = "Preferred DropEffect";
/// In process only, never on the wire: the CF_DIB the image conversion built next to its PNG.
pub const DIB_REP: &str = "com.clipbridge.local.cf-dib";

pub fn standard_name(id: u32) -> Option<&'static str> {
    Some(match id {
        0x80 => "CF_OWNERDISPLAY",
        0x81 => "CF_DSPTEXT",
        0x82 => "CF_DSPBITMAP",
        0x83 => "CF_DSPMETAFILEPICT",
        0x8E => "CF_DSPENHMETAFILE",
        _ => {
            let n = super::classifier::standard_name(id);
            if n.is_empty() {
                return None;
            }
            n
        }
    })
}

pub fn standard_id(name: &str) -> Option<u32> {
    (1..=17u32).chain([0x80, 0x81, 0x82, 0x83, 0x8E]).find(|&id| standard_name(id).is_some_and(|n| n.eq_ignore_ascii_case(name)))
}

pub fn describe(id: u32, registered: Option<&str>) -> String {
    if let Some(s) = standard_name(id) {
        return s.into();
    }
    match id {
        0x200..=0x2FF => format!("private 0x{id:X}"),
        0x300..=0x3FF => format!("gdiobj 0x{id:X}"),
        0x80..=0xFF => format!("display 0x{id:X}"),
        _ => match registered {
            Some(n) if !n.is_empty() => n.into(),
            _ => format!("#{id}"),
        },
    }
}

pub fn is_safe(standard: Option<u32>, name: &str) -> bool {
    match standard {
        Some(id) => matches!(id, CF_TEXT | CF_OEMTEXT | CF_UNICODETEXT | CF_DIB | CF_HDROP),
        None => [HTML_FORMAT, RTF_FORMAT, PNG_FORMAT].iter().any(|n| n.eq_ignore_ascii_case(name)),
    }
}

pub fn synth_group(id: u32) -> i32 {
    match id {
        CF_TEXT | CF_OEMTEXT | CF_UNICODETEXT => 1,
        CF_BITMAP | CF_DIB | CF_DIBV5 => 2,
        CF_METAFILEPICT | CF_ENHMETAFILE => 3,
        _ => 0,
    }
}

pub fn image_mime(u: &str) -> Option<&'static str> {
    Some(match u {
        uti::PNG => "image/png",
        uti::JPEG => "image/jpeg",
        "public.heic" => "image/heic",
        "public.heif" => "image/heif",
        "com.compuserve.gif" => "image/gif",
        "public.tiff" => "image/tiff",
        "org.webmproject.webp" => "image/webp",
        "com.microsoft.bmp" => "image/bmp",
        _ => return None,
    })
}

pub const DEFAULT_ATTEMPTS: usize = 12;

pub const CLIPBRD_E_CANT_OPEN: i32 = 0x800401D0u32 as i32;
pub const CLIPBRD_E_CANT_EMPTY: i32 = 0x800401D1u32 as i32;
pub const CLIPBRD_E_CANT_SET: i32 = 0x800401D2u32 as i32;
pub const CLIPBRD_E_CANT_CLOSE: i32 = 0x800401D4u32 as i32;
pub const RPC_E_CALL_REJECTED: i32 = 0x80010001u32 as i32;
pub const RPC_E_SERVERCALL_RETRYLATER: i32 = 0x8001010Au32 as i32;

pub fn is_busy(hr: i32) -> bool {
    matches!(
        hr,
        CLIPBRD_E_CANT_OPEN | CLIPBRD_E_CANT_EMPTY | CLIPBRD_E_CANT_SET | CLIPBRD_E_CANT_CLOSE | RPC_E_CALL_REJECTED | RPC_E_SERVERCALL_RETRYLATER
    )
}

/// Delay before retry n (1-based): 2, 5, 10, 20, 40, 80, 160, then 200 ms.
// another app usually lets go within a few ms; 12 attempts still wait about 1.1 s in all
pub fn retry_delay(retry: usize) -> u64 {
    const DELAYS: [u64; 7] = [2, 5, 10, 20, 40, 80, 160];
    DELAYS.get(retry.saturating_sub(1)).copied().unwrap_or(200)
}

pub fn retry_run<T>(mut op: impl FnMut() -> T, retryable: impl Fn(&T) -> bool, attempts: usize, sleep: &dyn Fn(u64)) -> T {
    let mut r = op();
    let mut i = 1;
    while i < attempts && retryable(&r) {
        sleep(retry_delay(i));
        r = op();
        i += 1;
    }
    r
}

pub fn std_sleep(ms: u64) {
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandleKind {
    HGlobal,
    PrivateHGlobal,
    Bitmap,
    Palette,
    MetafilePict,
    EnhMetafile,
    IStream,
    IStorage,
}

pub fn tymed_for(k: HandleKind) -> u32 {
    match k {
        HandleKind::Bitmap | HandleKind::Palette => tymed::GDI,
        HandleKind::MetafilePict => tymed::MFPICT,
        HandleKind::EnhMetafile => tymed::ENHMF,
        HandleKind::IStream => tymed::ISTREAM,
        HandleKind::IStorage => tymed::ISTORAGE,
        _ => tymed::HGLOBAL,
    }
}

#[derive(Clone)]
pub struct RestorePayload {
    bytes: Option<Bytes>,
    rep: Option<ClipRepresentation>,
    pinned: Option<PathBuf>,
    pub length: u64,
}

impl RestorePayload {
    pub fn of_bytes(b: impl Into<Bytes>) -> Self {
        let b: Bytes = b.into();
        Self { length: b.len() as u64, bytes: Some(b), rep: None, pinned: None }
    }
    pub fn of_rep(r: &ClipRepresentation) -> Self {
        Self { length: r.length, bytes: None, rep: Some(r.clone()), pinned: None }
    }
    pub fn file_path(&self) -> Option<&Path> {
        self.pinned.as_deref().or_else(|| self.rep.as_ref().and_then(|r| r.backing_path()))
    }
    pub fn is_file_backed(&self) -> bool {
        self.file_path().is_some()
    }
    pub fn open_read(&self) -> io::Result<Box<dyn Read + Send>> {
        if let Some(p) = &self.pinned {
            return Ok(Box::new(io::BufReader::with_capacity(81920, std::fs::File::open(p)?)));
        }
        if let Some(b) = &self.bytes {
            return Ok(Box::new(io::Cursor::new(b.clone())));
        }
        self.rep.as_ref().unwrap().open_read()
    }
    pub fn read_all(&self) -> io::Result<Bytes> {
        if let Some(b) = &self.bytes {
            return Ok(b.clone());
        }
        if let Some(p) = &self.pinned {
            return Ok(Bytes::from(std::fs::read(p)?));
        }
        self.rep.as_ref().unwrap().read_all()
    }
    pub fn pin(&mut self, dir: &Path) -> io::Result<()> {
        if self.pinned.is_some() {
            return Ok(());
        }
        let Some(src) = self.rep.as_ref().and_then(|r| r.backing_path()).map(Path::to_path_buf) else { return Ok(()) };
        std::fs::create_dir_all(dir)?;
        let dst = dir.join(format!("{}.bin", new_guid_hex()));
        if std::fs::hard_link(&src, &dst).is_err() {
            std::fs::copy(&src, &dst)?;
        }
        self.pinned = Some(dst);
        Ok(())
    }
}

#[derive(Clone)]
pub struct RestorePlanEntry {
    pub name: String,
    pub id: Option<u32>,
    pub kind: HandleKind,
    pub tymed: u32,
    pub aspect: u32,
    pub lindex: i32,
    pub payload: RestorePayload,
    pub delayed: bool,
}

impl RestorePlanEntry {
    fn new(name: &str, id: Option<u32>, kind: HandleKind, payload: RestorePayload) -> Self {
        Self { name: name.into(), id, kind, tymed: tymed::HGLOBAL, aspect: 1, lindex: -1, payload, delayed: false }
    }
    pub fn label(&self) -> String {
        let mut s = self.name.clone();
        if self.lindex != -1 {
            s.push_str(&format!(" [lindex {}]", self.lindex));
        }
        s.push_str(&format!(" ({} bytes", self.payload.length));
        if self.delayed {
            s.push_str(", delayed");
        }
        if self.tymed != tymed::HGLOBAL {
            s.push_str(&format!(", tymed {}", self.tymed));
        }
        s.push(')');
        s
    }
}

pub struct RestoreFileSpec {
    pub payload: RestorePayload,
    pub path: PathBuf,
    pub reuse: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Existing {
    Nothing,
    Same,
    Different,
}

pub type ExistingFn<'a> = &'a dyn Fn(&Path, &ClipRepresentation) -> Existing;

#[derive(Default)]
pub struct RestorePlan {
    pub entries: Vec<RestorePlanEntry>,
    pub skipped: Vec<String>,
    pub notes: Vec<String>,
    pub files: Vec<RestoreFileSpec>,
    pub use_ole: bool,
    pub hdrop: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct RestoreOptions {
    pub safe_subset_only: bool,
    pub restore_history_flags: bool,
    pub file_directory: Option<PathBuf>,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self { safe_subset_only: false, restore_history_flags: true, file_directory: None }
    }
}

pub const DELAY_THRESHOLD: u64 = 8 * 1024 * 1024;

fn add(plan: &mut RestorePlan, o: &RestoreOptions, name: &str, id: Option<u32>, kind: HandleKind, payload: RestorePayload) -> Option<usize> {
    if o.safe_subset_only && !is_safe(id, name) {
        plan.skipped.push(format!("{name}: not in safe subset"));
        return None;
    }
    plan.entries.push(RestorePlanEntry::new(name, id, kind, payload));
    Some(plan.entries.len() - 1)
}

fn utf16z(s: &str) -> Vec<u8> {
    let mut b: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    b.extend_from_slice(&[0, 0]);
    b
}

fn utf8_lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

pub fn build(content: &ClipContent, o: &RestoreOptions, file_dir: &Path, existing: Option<ExistingFn>) -> RestorePlan {
    let mut plan = RestorePlan::default();
    let Some(item0) = content.items.first() else { return plan };
    let use_win = item0.reps.iter().any(|r| r.descriptor.is_some());
    if use_win {
        plan_windows_entries(item0, o, &mut plan);
    } else if !item0.is_file() {
        plan_native(item0, o, &mut plan);
    }

    let mut file_reps: Vec<ClipRepresentation> = Vec::new();
    for (i, item) in content.items.iter().enumerate() {
        if i > 0 && item.reps.iter().any(|r| r.descriptor.is_some()) {
            plan.skipped.push(format!("item {i}: Windows entries outside item 0"));
        }
        if !item.is_file() {
            if i > 0 {
                plan.skipped.push(format!("item {i}: not a file item"));
            }
            continue;
        }
        if i == 0 && use_win {
            continue;
        }
        let ri = item.reps.iter().position(|r| r.file_name.is_some()).unwrap();
        let rep = &item.reps[ri];
        if use_win && rep.derived {
            plan.skipped.push(format!("item {i}: derived file"));
            continue;
        }
        file_reps.push(rep.clone());
        for (j, other) in item.reps.iter().enumerate() {
            if j != ri {
                plan.skipped.push(format!("item {i}: {}: extra rep of a file item", other.uti));
            }
        }
    }

    if !file_reps.is_empty() {
        if plan.entries.iter().any(|e| e.id == Some(CF_HDROP)) {
            plan.skipped.push("files: Windows entries already carry CF_HDROP".into());
        } else {
            let names_in: Vec<Option<String>> = file_reps.iter().map(|r| r.file_name.clone()).collect();
            // only names within this bundle are made unique; an earlier file is reused or the new one gets a subfolder
            let names = super::restore_files::unique_names(&names_in, None);
            let mut sub: Option<PathBuf> = None;
            for (r, n) in file_reps.iter().zip(&names) {
                let mut path = file_dir.join(n);
                let mut reuse = false;
                match existing.map_or(Existing::Nothing, |f| f(&path, r)) {
                    Existing::Nothing => {}
                    Existing::Same => reuse = true,
                    Existing::Different => {
                        path = sub.get_or_insert_with(|| file_dir.join(super::restore_files::new_session_name())).join(n);
                    }
                }
                plan.files.push(RestoreFileSpec { payload: RestorePayload::of_rep(r), path, reuse });
            }
            let paths: Vec<String> = plan.files.iter().map(|f| f.path.to_string_lossy().into_owned()).collect();
            let hd = add(
                &mut plan,
                o,
                "CF_HDROP",
                Some(CF_HDROP),
                HandleKind::HGlobal,
                RestorePayload::of_bytes(super::restore_files::build_hdrop(&paths)),
            );
            if hd.is_none() {
                plan.files.clear();
            }
            plan.hdrop = hd;
            if hd.is_some() {
                add(&mut plan, o, PREFERRED_DROP_EFFECT, None, HandleKind::HGlobal, RestorePayload::of_bytes(1u32.to_le_bytes().to_vec()));
            }
        }
    }
    let use_ole = plan.use_ole;
    for e in &mut plan.entries {
        e.delayed = !use_ole && (e.payload.length >= DELAY_THRESHOLD || e.payload.is_file_backed());
    }
    plan
}

fn plan_native(item: &ClipItem, o: &RestoreOptions, plan: &mut RestorePlan) {
    let text = item.find(uti::PLAIN_TEXT);
    let url = item.find(uti::URL);
    let html = item.find(uti::HTML);
    let rtf = item.find(uti::RTF);
    let image = item.reps.iter().find(|r| image_mime(&r.uti).is_some());
    let dib = item.find(DIB_REP);
    // further images keep their bytes under their MIME name (a photo next to its PNG)
    let mut extra: Vec<&ClipRepresentation> = Vec::new();
    if let Some(img) = image {
        for r in &item.reps {
            let m = image_mime(&r.uti);
            if !std::ptr::eq(r, img) && m.is_some() && m != image_mime(&img.uti) && !extra.iter().any(|e| image_mime(&e.uti) == m) {
                extra.push(r);
            }
        }
    }
    let used: Vec<*const ClipRepresentation> =
        [text, url, html, rtf, image, dib].into_iter().flatten().chain(extra.iter().copied()).map(|r| r as *const _).collect();

    if let Some(h) = html {
        let b = h.read_all().unwrap_or_default();
        add(plan, o, HTML_FORMAT, None, HandleKind::HGlobal, RestorePayload::of_bytes(super::restore_cfhtml::from_html(&b)));
    }
    if let Some(r) = rtf {
        let mut b = r.read_all().unwrap_or_default().to_vec();
        if b.last() != Some(&0) {
            b.push(0);
        }
        add(plan, o, RTF_FORMAT, None, HandleKind::HGlobal, RestorePayload::of_bytes(b));
    }
    if let Some(img) = image {
        plan_image(img, dib, o, plan);
    }
    for r in extra {
        add(plan, o, image_mime(&r.uti).unwrap(), None, HandleKind::HGlobal, RestorePayload::of_rep(r));
    }
    if let Some(u) = url {
        let s = utf8_lossy(&u.read_all().unwrap_or_default());
        add(plan, o, URL_W, None, HandleKind::HGlobal, RestorePayload::of_bytes(utf16z(s.trim())));
    }
    if let Some(t) = text.or(url) {
        // exact text, no line-ending rewrite
        let s = utf8_lossy(&t.read_all().unwrap_or_default());
        add(plan, o, "CF_UNICODETEXT", Some(CF_UNICODETEXT), HandleKind::HGlobal, RestorePayload::of_bytes(utf16z(&s)));
    }
    for r in &item.reps {
        if !used.contains(&(r as *const _)) {
            plan.skipped.push(format!("{}: no Windows mapping", r.uti));
        }
    }
}

fn plan_image(image: &ClipRepresentation, dib: Option<&ClipRepresentation>, o: &RestoreOptions, plan: &mut RestorePlan) {
    if image.uti == uti::PNG {
        add(plan, o, PNG_FORMAT, None, HandleKind::HGlobal, RestorePayload::of_rep(image));
        if let Some(d) = dib {
            add(plan, o, "CF_DIB", Some(CF_DIB), HandleKind::HGlobal, RestorePayload::of_rep(d));
            return;
        }
        let dib = if image.length <= 256 * 1024 * 1024 { image.read_all().ok().and_then(|b| super::image::png_to_dib(&b)) } else { None };
        match dib {
            None => plan.notes.push(format!("{}: not decodable, CF_DIB not set", uti::PNG)),
            Some(dib) => {
                add(plan, o, "CF_DIB", Some(CF_DIB), HandleKind::HGlobal, RestorePayload::of_bytes(dib));
            }
        }
        return;
    }
    let mime = image_mime(&image.uti).unwrap();
    // a photo decoded straight to a DIB (HEIC without an ICC profile) gets no PNG
    if let Some(d) = dib {
        add(plan, o, "CF_DIB", Some(CF_DIB), HandleKind::HGlobal, RestorePayload::of_rep(d));
        add(plan, o, mime, None, HandleKind::HGlobal, RestorePayload::of_rep(image));
        return;
    }
    add(plan, o, mime, None, HandleKind::HGlobal, RestorePayload::of_rep(image));
    if image.uti == "com.microsoft.bmp" {
        let b = image.read_all().unwrap_or_default();
        if b.len() > 54 && b[0] == b'B' && b[1] == b'M' {
            add(plan, o, "CF_DIB", Some(CF_DIB), HandleKind::HGlobal, RestorePayload::of_bytes(b.slice(14..)));
            return;
        }
    }
    plan.notes.push(format!("{}: set as {mime} only, no CF_DIB", image.uti));
}

fn entry_name(d: &WinFormatDescriptor) -> String {
    match d.kind {
        WinFormatKind::Registered => d.name.clone(),
        WinFormatKind::Standard if !d.name.is_empty() => d.name.clone(),
        _ => describe(d.format_id, None),
    }
}

fn classify(d: &WinFormatDescriptor) -> Result<HandleKind, String> {
    if d.kind == WinFormatKind::Registered && d.name.is_empty() {
        return Err("registered format without a name".into());
    }
    if d.source == WinFormatSource::Ole {
        match d.tymed {
            tymed::HGLOBAL => {}
            tymed::ISTREAM => return Ok(HandleKind::IStream),
            tymed::ISTORAGE => return Ok(HandleKind::IStorage),
            tymed::GDI => return Ok(if d.format_id == CF_PALETTE { HandleKind::Palette } else { HandleKind::Bitmap }),
            tymed::MFPICT => return Ok(HandleKind::MetafilePict),
            tymed::ENHMF => return Ok(HandleKind::EnhMetafile),
            t => return Err(format!("unsupported tymed {t}")),
        }
    }
    match d.kind {
        WinFormatKind::Registered => return Ok(HandleKind::HGlobal),
        WinFormatKind::Private => return Ok(HandleKind::PrivateHGlobal),
        WinFormatKind::GdiObj => return Err("owner-specific GDI object range".into()),
        _ => {}
    }
    match d.format_id {
        CF_BITMAP | CF_DSPBITMAP => Ok(HandleKind::Bitmap),
        CF_PALETTE => Ok(HandleKind::Palette),
        CF_METAFILEPICT | CF_DSPMETAFILEPICT => Ok(HandleKind::MetafilePict),
        CF_ENHMETAFILE | CF_DSPENHMETAFILE => Ok(HandleKind::EnhMetafile),
        CF_OWNERDISPLAY => Err("owner display needs the original owner window".into()),
        0x200..=0x2FF => Ok(HandleKind::PrivateHGlobal),
        0x300..=0x3FF => Err("owner-specific GDI object range".into()),
        _ => Ok(HandleKind::HGlobal),
    }
}

fn plan_windows_entries(item: &ClipItem, o: &RestoreOptions, plan: &mut RestorePlan) {
    struct Cand {
        entry: RestorePlanEntry,
        d: WinFormatDescriptor,
        synth: bool,
    }
    let mut cands: Vec<Cand> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for rep in &item.reps {
        let Some(d) = &rep.descriptor else {
            plan.skipped.push(if rep.derived {
                format!("{}: derived rep", rep.uti)
            } else {
                format!("{}: native rep ignored, item has Windows entries", rep.uti)
            });
            continue;
        };
        let name = entry_name(d);
        if d.status != WinEntryStatus::Ok {
            plan.skipped.push(format!("{name}: status {}", d.status.name()));
            continue;
        }
        if !o.restore_history_flags && d.has_flag(dflags::HISTORY_FLAG) {
            plan.skipped.push(format!("{name}: history flag dropped"));
            continue;
        }
        let id = if d.kind == WinFormatKind::Registered { standard_id(&name) } else { Some(d.format_id) };
        if o.safe_subset_only && !is_safe(id, &name) {
            plan.skipped.push(format!("{name}: not in safe subset"));
            continue;
        }
        let kind = match classify(d) {
            Ok(k) => k,
            Err(why) => {
                plan.skipped.push(format!("{name}: {why}"));
                continue;
            }
        };
        let plain = d.source == WinFormatSource::Clipboard || (d.tymed == tymed::HGLOBAL && d.aspect == 1 && d.lindex == -1);
        let ty = if plain { tymed_for(kind) } else { d.tymed };
        let aspect = if plain { 1 } else { d.aspect };
        let lindex = if plain { -1 } else { d.lindex };
        let key = match id {
            Some(i) => format!("i:{i}"),
            None => format!("r:{}", name.to_lowercase()),
        } + &format!("|{aspect}|{lindex}|{ty}");
        if !seen.insert(key) {
            plan.skipped.push(format!("{name}: duplicate"));
            continue;
        }
        let entry = RestorePlanEntry { name, id, kind, tymed: ty, aspect, lindex, payload: RestorePayload::of_rep(rep), delayed: false };
        cands.push(Cand { entry, d: d.clone(), synth: d.has_flag(dflags::SYNTHESIZED) });
        if !plain {
            plan.use_ole = true;
        }
    }

    let mut drop = vec![false; cands.len()];
    for g in 1..=3 {
        let members: Vec<usize> = (0..cands.len()).filter(|&i| cands[i].entry.id.is_some_and(|id| synth_group(id) == g)).collect();
        if members.is_empty() {
            continue;
        }
        let synth: Vec<usize> = members.iter().copied().filter(|&i| cands[i].synth).collect();
        let keep = if members.iter().any(|&i| !cands[i].synth) { None } else { synth.first().copied() };
        for i in synth {
            if Some(i) != keep {
                drop[i] = true;
                plan.skipped.push(format!("{}: synthesized", cands[i].entry.name));
            }
        }
    }
    let has_text = (0..cands.len()).any(|i| !drop[i] && cands[i].entry.id.is_some_and(|id| synth_group(id) == 1));
    for i in 0..cands.len() {
        if cands[i].synth && cands[i].entry.id == Some(CF_LOCALE) && has_text {
            drop[i] = true;
            plan.skipped.push(format!("{}: synthesized", cands[i].entry.name));
        }
    }
    for (i, c) in cands.into_iter().enumerate() {
        if drop[i] {
            continue;
        }
        if plan.use_ole && matches!(c.d.kind, WinFormatKind::Private | WinFormatKind::Display | WinFormatKind::GdiObj) {
            plan.skipped.push(format!("{}: owner-specific, not settable through the OLE clipboard", c.entry.name));
            continue;
        }
        plan.entries.push(c.entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(kind: WinFormatKind, id: u32, name: &str, flags: u8) -> WinFormatDescriptor {
        WinFormatDescriptor {
            kind,
            source: WinFormatSource::Clipboard,
            status: WinEntryStatus::Ok,
            flags,
            format_id: id,
            tymed: 1,
            aspect: 1,
            lindex: -1,
            name: name.into(),
        }
    }

    #[test]
    fn native_text_html_png() {
        let png = super::super::image::png_encode(&[1, 2, 3, 255], 1, 1, false);
        let item = ClipItem::new(vec![
            ClipRepresentation::from_text("<b>x</b>", uti::HTML, false),
            ClipRepresentation::from_text("x", uti::PLAIN_TEXT, false),
            ClipRepresentation::from_bytes(uti::PNG, png, None, None, false),
        ]);
        let p = build(&ClipContent::new(vec![item]), &RestoreOptions::default(), Path::new("C:\\x"), None);
        let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec![HTML_FORMAT, PNG_FORMAT, "CF_DIB", "CF_UNICODETEXT"]);
        assert_eq!(&p.entries[3].payload.read_all().unwrap()[..], &[b'x', 0, 0, 0]);
        assert!(!p.use_ole);
    }

    #[test]
    fn converted_photo_uses_its_dib_and_keeps_the_jpeg() {
        let png = super::super::image::png_encode(&[1, 2, 3, 255], 1, 1, false);
        let item = ClipItem::new(vec![
            ClipRepresentation::from_bytes(uti::PNG, png, None, None, true),
            ClipRepresentation::from_bytes(DIB_REP, vec![7u8; 44], None, None, true),
            ClipRepresentation::from_bytes(uti::JPEG, vec![0xFF, 0xD8, 0xFF], None, None, false),
        ]);
        let p = build(&ClipContent::new(vec![item]), &RestoreOptions::default(), Path::new("C:\\x"), None);
        let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec![PNG_FORMAT, "CF_DIB", "image/jpeg"]);
        assert_eq!(&p.entries[1].payload.read_all().unwrap()[..], &[7u8; 44][..]);
        assert_eq!(&p.entries[2].payload.read_all().unwrap()[..], &[0xFF, 0xD8, 0xFF]);
        assert!(p.skipped.is_empty(), "{:?}", p.skipped);
    }

    #[test]
    fn a_photo_with_only_a_dib_gets_cf_dib_without_png() {
        let item = ClipItem::new(vec![
            ClipRepresentation::from_bytes(DIB_REP, vec![7u8; 44], None, None, true),
            ClipRepresentation::from_bytes("public.heic", vec![0, 0, 0, 0x18], None, None, false),
        ]);
        let p = build(&ClipContent::new(vec![item]), &RestoreOptions::default(), Path::new("C:\\x"), None);
        let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["CF_DIB", "image/heic"]);
        assert_eq!(&p.entries[0].payload.read_all().unwrap()[..], &[7u8; 44][..]);
        assert!(p.skipped.is_empty() && p.notes.is_empty(), "{:?} {:?}", p.skipped, p.notes);
    }

    #[test]
    fn windows_entries_drop_synthesized_and_derived() {
        let item = ClipItem::new(vec![
            ClipRepresentation::from_text("x", uti::PLAIN_TEXT, true),
            ClipRepresentation::from_win_entry(d(WinFormatKind::Standard, 13, "CF_UNICODETEXT", 0), vec![b'x', 0, 0, 0]),
            ClipRepresentation::from_win_entry(d(WinFormatKind::Standard, 16, "CF_LOCALE", dflags::SYNTHESIZED), vec![9, 4, 0, 0]),
            ClipRepresentation::from_win_entry(d(WinFormatKind::Standard, 1, "CF_TEXT", dflags::SYNTHESIZED), vec![b'x', 0]),
            ClipRepresentation::from_win_entry(d(WinFormatKind::Private, 0x210, "", 0), vec![1]),
        ]);
        let p = build(&ClipContent::new(vec![item]), &RestoreOptions::default(), Path::new("C:\\x"), None);
        let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["CF_UNICODETEXT", "private 0x210"]);
        assert_eq!(p.entries[1].kind, HandleKind::PrivateHGlobal);
        assert_eq!(p.skipped.len(), 3);
    }

    #[test]
    fn files_get_hdrop_and_drop_effect() {
        let c = ClipContent::new(vec![
            ClipItem::single(ClipRepresentation::from_bytes(uti::DATA, vec![1, 2], Some("a.bin".into()), None, false)),
            ClipItem::single(ClipRepresentation::from_bytes(uti::DATA, vec![3], Some("a.bin".into()), None, false)),
        ]);
        let p = build(&c, &RestoreOptions::default(), Path::new("C:\\dir"), None);
        assert_eq!(p.files.len(), 2);
        assert_eq!(p.files[1].path, Path::new("C:\\dir\\a (2).bin"));
        assert_eq!(p.entries[0].id, Some(CF_HDROP));
        assert_eq!(p.entries[1].name, PREFERRED_DROP_EFFECT);
    }

    fn pdf(name: &str) -> ClipContent {
        ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes("com.adobe.pdf", vec![1, 2, 3], Some(name.into()), None, false))])
    }

    fn hdrop_paths(p: &RestorePlan) -> Vec<String> {
        super::super::shell::parse_drop_files(&p.entries[p.hdrop.unwrap()].payload.read_all().unwrap())
    }

    #[test]
    fn an_earlier_file_never_renames_a_received_one() {
        let dir = Path::new("C:\\files");
        for (found, reuse) in [(Existing::Nothing, false), (Existing::Same, true), (Existing::Different, false)] {
            let f = move |p: &Path, r: &ClipRepresentation| {
                assert_eq!(r.file_name.as_deref(), Some("phone test.pdf"));
                if p == dir.join("phone test.pdf") { found } else { Existing::Nothing }
            };
            let p = build(&pdf("phone test.pdf"), &RestoreOptions::default(), dir, Some(&f));
            assert_eq!(p.files.len(), 1);
            let path = &p.files[0].path;
            assert_eq!(path.file_name().unwrap(), "phone test.pdf", "{found:?}");
            assert_eq!(p.files[0].reuse, reuse, "{found:?}");
            if found == Existing::Different {
                assert_eq!(path.parent().unwrap().parent().unwrap(), dir, "one subfolder down");
            } else {
                assert_eq!(path.parent().unwrap(), dir);
            }
            assert_eq!(hdrop_paths(&p), [path.to_string_lossy()]);
        }
    }

    #[test]
    fn only_the_clashing_file_moves_to_a_subfolder() {
        let c = ClipContent::new(vec![
            ClipItem::single(ClipRepresentation::from_bytes(uti::DATA, vec![1], Some("a.bin".into()), None, false)),
            ClipItem::single(ClipRepresentation::from_bytes(uti::DATA, vec![2], Some("b.bin".into()), None, false)),
        ]);
        let f = |p: &Path, _: &ClipRepresentation| if p.ends_with("a.bin") { Existing::Different } else { Existing::Nothing };
        let p = build(&c, &RestoreOptions::default(), Path::new("C:\\files"), Some(&f));
        assert_eq!(p.files[0].path.file_name().unwrap(), "a.bin");
        assert_ne!(p.files[0].path.parent().unwrap(), Path::new("C:\\files"));
        assert_eq!(p.files[1].path, Path::new("C:\\files\\b.bin"));
    }

    #[test]
    fn retry_delays() {
        let v: Vec<u64> = (1..=10).map(retry_delay).collect();
        assert_eq!(v, vec![2, 5, 10, 20, 40, 80, 160, 200, 200, 200]);
        let total: u64 = (1..DEFAULT_ATTEMPTS).map(retry_delay).sum();
        assert!((1000..=1200).contains(&total), "{total}");
        let mut n = 0;
        let r = retry_run(
            || {
                n += 1;
                n < 4
            },
            |ok| *ok,
            10,
            &|_| {},
        );
        assert!(!r);
        assert_eq!(n, 4);
    }
}
