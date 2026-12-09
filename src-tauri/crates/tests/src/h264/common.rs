//! Test streams: the camera's Annex-B recording and the mirror's .vrec USB recordings.
use std::path::{Path, PathBuf};

pub fn camera_stream() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("data/camera/1080p60_4slice_aud.h264")
}

pub fn mirror_captures() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../screen-mirror/testdata/captures");
    let mut v: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|it| {
            it.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    let ext = p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
                    (ext == "vrec" || ext == "csrec") && std::fs::metadata(p).map(|m| m.len() > 4096).unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// One unit of input as the decoder sees it.
pub enum Unit {
    /// SPS/PPS as Annex-B, fed before the next picture (mirror: `on_params`).
    Params(Vec<u8>),
    /// One access unit, Annex-B.
    Picture(Vec<u8>),
    /// One access unit as the 4-byte-length AVCC sample the phone sent (mirror only).
    PictureAvcc(Vec<u8>),
}

/// Splits an Annex-B stream into access units the way screen-mirror's replay does: an AU
/// starts at an AUD, SPS, PPS or SEI after a VCL NAL, or at a VCL NAL with first_mb == 0.
pub fn annexb_access_units(d: &[u8]) -> Vec<Vec<u8>> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut aus = Vec::new();
    let (mut au_start, mut saw_vcl) = (0usize, false);
    for &s in &starts {
        if s + 4 >= d.len() {
            break;
        }
        let sc = if s > 0 && d[s - 1] == 0 { s - 1 } else { s };
        let t = d[s + 3] & 0x1F;
        let vcl = t == 1 || t == 5;
        let begins = saw_vcl && (matches!(t, 6..=9) || (vcl && d[s + 4] & 0x80 != 0));
        if begins {
            aus.push(d[au_start..sc].to_vec());
            au_start = sc;
            saw_vcl = false;
        }
        saw_vcl |= vcl;
    }
    if saw_vcl {
        aus.push(d[au_start..].to_vec());
    }
    aus
}

pub fn camera_units() -> Option<Vec<Unit>> {
    let d = std::fs::read(camera_stream()).ok()?;
    Some(annexb_access_units(&d).into_iter().map(Unit::Picture).collect())
}

const fn fourcc(s: &[u8; 4]) -> u32 {
    ((s[0] as u32) << 24) | ((s[1] as u32) << 16) | ((s[2] as u32) << 8) | s[3] as u32
}
const ASYN: u32 = fourcc(b"asyn");
const FEED: u32 = fourcc(b"feed");
const SBUF: u32 = fourcc(b"sbuf");
const SDAT: u32 = fourcc(b"sdat");
const FDSC: u32 = fourcc(b"fdsc");
const EXTN: u32 = fourcc(b"extn");
const KEYV: u32 = fourcc(b"keyv");
const IDXK: u32 = fourcc(b"idxk");
const DICT: u32 = fourcc(b"dict");
const DATV: u32 = fourcc(b"datv");

fn rd32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn atoms(mut b: &[u8]) -> Vec<(u32, &[u8])> {
    let mut v = Vec::new();
    while b.len() >= 8 {
        let l = rd32(b) as usize;
        if l < 8 || l > b.len() {
            break;
        }
        v.push((rd32(&b[4..]), &b[8..l]));
        b = &b[l..];
    }
    v
}

fn dict_idx(body: &[u8], idx: u16) -> Option<(u32, &[u8])> {
    for (m, kv) in atoms(body) {
        if m != KEYV {
            continue;
        }
        let a = atoms(kv);
        if a.len() >= 2 && a[0].0 == IDXK && a[0].1.len() >= 2 && u16::from_le_bytes([a[0].1[0], a[0].1[1]]) == idx {
            return Some(a[1]);
        }
    }
    None
}

fn avcc_from_fdsc(fdsc: &[u8]) -> Option<Vec<u8>> {
    let extn = atoms(fdsc).into_iter().find(|a| a.0 == EXTN)?;
    let d49 = dict_idx(extn.1, 49).filter(|a| a.0 == DICT)?;
    let avc = dict_idx(d49.1, 105).filter(|a| a.0 == DATV)?;
    Some(avc.1.to_vec())
}

/// SPS/PPS of an avcC record as Annex-B.
pub fn avcc_params_annexb(c: &[u8]) -> Option<Vec<u8>> {
    if c.len() < 7 || c[0] != 1 {
        return None;
    }
    let mut out = Vec::new();
    let mut o = 5;
    let nsps = c[o] & 0x1F;
    o += 1;
    let mut take = |o: &mut usize| -> Option<()> {
        let l = ((*c.get(*o)? as usize) << 8) | *c.get(*o + 1)? as usize;
        *o += 2;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(c.get(*o..*o + l)?);
        *o += l;
        Some(())
    };
    for _ in 0..nsps {
        take(&mut o)?;
    }
    let npps = *c.get(o)?;
    o += 1;
    for _ in 0..npps {
        take(&mut o)?;
    }
    Some(out)
}

pub fn avcc_to_annexb(s: &[u8]) -> Option<Vec<u8>> {
    let mut v = s.to_vec();
    let mut o = 0;
    while o + 4 <= v.len() {
        let l = u32::from_be_bytes([v[o], v[o + 1], v[o + 2], v[o + 3]]) as usize;
        if l == 0 || o + 4 + l > v.len() {
            return None;
        }
        v[o..o + 4].copy_from_slice(&[0, 0, 0, 1]);
        o += 4 + l;
    }
    (o == v.len()).then_some(v)
}

/// The video units of a .vrec / .csrec recording, as screen-mirror's session hands them to the
/// decoder: parameter sets when they change, then pictures from the first IDR on.
pub fn vrec_units(path: &Path) -> Option<Vec<Unit>> {
    let f = std::fs::read(path).ok()?;
    if f.len() < 32 || &f[..4] != b"VREC" {
        return None;
    }
    let mut stream = Vec::with_capacity(f.len());
    let mut o = 32;
    while o + 16 <= f.len() {
        let len = rd32(&f[o..]) as usize;
        if o + 16 + len > f.len() {
            break;
        }
        if f[o + 4] == 0 {
            stream.extend_from_slice(&f[o + 16..o + 16 + len]);
        }
        o += 16 + len;
    }
    let mut units = Vec::new();
    let mut params: Vec<u8> = Vec::new();
    let mut params_sent = false;
    let mut seen_idr = false;
    let mut p = 0;
    while p + 8 <= stream.len() {
        let len = rd32(&stream[p..]) as usize;
        if !(8..=16 << 20).contains(&len) || p + len > stream.len() {
            break;
        }
        let pk = &stream[p..p + len];
        p += len;
        if len < 20 || rd32(&pk[4..]) != ASYN || rd32(&pk[16..]) != FEED {
            continue;
        }
        let Some((m, sbuf)) = atoms(&pk[20..]).into_iter().next() else { continue };
        if m != SBUF {
            continue;
        }
        let mut sdat: &[u8] = &[];
        for (m, body) in atoms(sbuf) {
            if m == FDSC {
                if let Some(ps) = avcc_from_fdsc(body).and_then(|c| avcc_params_annexb(&c)) {
                    if ps != params {
                        params = ps;
                        params_sent = false;
                    }
                }
            }
            if m == SDAT {
                sdat = body;
            }
        }
        if sdat.is_empty() {
            continue;
        }
        let Some(annexb) = avcc_to_annexb(sdat) else { continue };
        let idr = annexb_nal_types(&annexb).contains(&5);
        seen_idr |= idr;
        if !seen_idr {
            continue;
        }
        if !params.is_empty() && !params_sent {
            units.push(Unit::Params(params.clone()));
            params_sent = true;
        }
        units.push(Unit::PictureAvcc(sdat.to_vec()));
    }
    Some(units)
}

pub fn annexb_nal_types(d: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    let mut i = 0;
    while i + 3 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            v.push(d[i + 3] & 0x1F);
            i += 3;
        } else {
            i += 1;
        }
    }
    v
}

/// Every test stream: (name, units).
pub fn all_streams() -> Vec<(String, Vec<Unit>)> {
    let mut v = Vec::new();
    if let Some(u) = camera_units() {
        v.push(("camera 1080p60_4slice_aud.h264".to_string(), u));
    }
    for p in mirror_captures() {
        if let Some(u) = vrec_units(&p) {
            if u.iter().any(|x| matches!(x, Unit::PictureAvcc(_))) {
                v.push((format!("mirror {}", p.file_name().unwrap().to_string_lossy()), u));
            }
        }
    }
    v
}
