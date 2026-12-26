//! JPEG and HEIC photos from the phone: recognition and a bounds-checked header check before decoding.

use std::fmt;

/// Fits a 48 MP iPhone HEIF (8064 x 6048) and caps one conversion near 1 GB.
pub const MAX_PIXELS: u64 = 50_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhotoKind {
    Jpeg,
    Heif,
}

impl PhotoKind {
    pub fn name(self) -> &'static str {
        match self {
            PhotoKind::Jpeg => "jpeg",
            PhotoKind::Heif => "heic",
        }
    }
}

const JPEG_TYPES: [&str; 5] = ["public.jpeg", "image/jpeg", "image/jpg", "image/pjpeg", "public.jfif"];
const HEIF_TYPES: [&str; 4] = ["public.heic", "public.heif", "image/heic", "image/heif"];
const JPEG_EXT: [&str; 4] = ["jpg", "jpeg", "jpe", "jfif"];
const HEIF_EXT: [&str; 3] = ["heic", "heif", "hif"];
// still-image brands only: heics, hevc sequences and AVIF take the generic path
const HEIF_BRANDS: [&[u8; 4]; 6] = [b"heic", b"heix", b"heim", b"heis", b"mif1", b"mif2"];

pub fn kind_of(uti: &str, file_name: Option<&str>, head: &[u8]) -> Option<PhotoKind> {
    if JPEG_TYPES.iter().any(|t| t.eq_ignore_ascii_case(uti)) {
        return Some(PhotoKind::Jpeg);
    }
    if HEIF_TYPES.iter().any(|t| t.eq_ignore_ascii_case(uti)) {
        return Some(PhotoKind::Heif);
    }
    if let Some(ext) = file_name.and_then(|n| n.rsplit_once('.')).map(|(_, e)| e.to_ascii_lowercase()) {
        if JPEG_EXT.contains(&ext.as_str()) {
            return Some(PhotoKind::Jpeg);
        }
        if HEIF_EXT.contains(&ext.as_str()) {
            return Some(PhotoKind::Heif);
        }
    }
    sniff(head)
}

pub fn sniff(b: &[u8]) -> Option<PhotoKind> {
    if b.len() >= 3 && b[..3] == [0xFF, 0xD8, 0xFF] {
        return Some(PhotoKind::Jpeg);
    }
    if b.len() >= 12 && &b[4..8] == b"ftyp" {
        let size = be32(b, 0)? as usize;
        let end = size.clamp(12, b.len().min(4096));
        let brands = std::iter::once(&b[8..12]).chain(b.get(16..end).unwrap_or(&[]).chunks_exact(4));
        let mut heif = false;
        for br in brands {
            if br == b"avif" || br == b"avis" {
                return None;
            }
            heif |= HEIF_BRANDS.iter().any(|h| &h[..] == br);
        }
        return heif.then_some(PhotoKind::Heif);
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub kind: PhotoKind,
    pub width: u32,
    pub height: u32,
    /// EXIF orientation 1..8 (1 when absent). JPEG only; HEIF carries its rotation in the container.
    pub orientation: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeError {
    Malformed(&'static str),
    Truncated,
    TooLarge { width: u32, height: u32 },
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProbeError::Malformed(w) => write!(f, "malformed ({w})"),
            ProbeError::Truncated => f.write_str("truncated"),
            ProbeError::TooLarge { width, height } => {
                write!(f, "{width}x{height} is over the {} megapixel limit", MAX_PIXELS / 1_000_000)
            }
        }
    }
}

pub fn probe(kind: PhotoKind, b: &[u8], max_pixels: u64) -> Result<Header, ProbeError> {
    let h = match kind {
        PhotoKind::Jpeg => probe_jpeg(b)?,
        PhotoKind::Heif => probe_heif(b)?,
    };
    if h.width == 0 || h.height == 0 {
        return Err(ProbeError::Malformed("zero size"));
    }
    if h.width as u64 * h.height as u64 > max_pixels {
        return Err(ProbeError::TooLarge { width: h.width, height: h.height });
    }
    Ok(h)
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

fn probe_jpeg(b: &[u8]) -> Result<Header, ProbeError> {
    if b.len() < 4 || b[..2] != [0xFF, 0xD8] {
        return Err(if b.len() < 4 && b.starts_with(&[0xFF, 0xD8][..b.len().min(2)]) {
            ProbeError::Truncated
        } else {
            ProbeError::Malformed("no jpeg signature")
        });
    }
    let mut at = 2usize;
    let mut orientation = 1u8;
    let mut size: Option<(u32, u32)> = None;
    loop {
        // markers may be preceded by any number of 0xFF fill bytes
        if *b.get(at).ok_or(ProbeError::Truncated)? != 0xFF {
            return Err(ProbeError::Malformed("bad marker"));
        }
        while b.get(at) == Some(&0xFF) {
            at += 1;
        }
        let m = *b.get(at).ok_or(ProbeError::Truncated)?;
        at += 1;
        match m {
            0x01 | 0xD0..=0xD7 => continue,
            0xD8 => return Err(ProbeError::Malformed("nested start of image")),
            0xD9 => return Err(ProbeError::Malformed("end of image before the frame")),
            _ => {}
        }
        let len = be16(b, at).ok_or(ProbeError::Truncated)? as usize;
        if len < 2 {
            return Err(ProbeError::Malformed("segment length"));
        }
        let body = b.get(at + 2..at + len).ok_or(ProbeError::Truncated)?;
        match m {
            0xC0..=0xCF if !matches!(m, 0xC4 | 0xC8 | 0xCC) => {
                if body.len() < 6 {
                    return Err(ProbeError::Malformed("frame header"));
                }
                let h = be16(body, 1).unwrap_or(0) as u32;
                let w = be16(body, 3).unwrap_or(0) as u32;
                size = Some((w, h));
            }
            0xE1 if body.starts_with(b"Exif\0\0") => {
                if let Some(o) = exif_orientation(&body[6..]) {
                    orientation = o;
                }
            }
            0xDA => {
                let Some((width, height)) = size else { return Err(ProbeError::Malformed("scan before the frame header")) };
                // entropy data follows; a complete file ends with EOI, and some writers pad after it
                let from = (at + len).max(b.len().saturating_sub(4096)).min(b.len());
                let tail = &b[from..];
                if !tail.windows(2).any(|w| w == [0xFF, 0xD9]) {
                    return Err(ProbeError::Truncated);
                }
                return Ok(Header { kind: PhotoKind::Jpeg, width, height, orientation });
            }
            _ => {}
        }
        at += len;
    }
}

pub fn exif_orientation(t: &[u8]) -> Option<u8> {
    let le = match t.get(..4)? {
        [b'I', b'I', 42, 0] => true,
        [b'M', b'M', 0, 42] => false,
        _ => return None,
    };
    let u16_at = |at: usize| -> Option<u16> {
        let s: [u8; 2] = t.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if le { u16::from_le_bytes(s) } else { u16::from_be_bytes(s) })
    };
    let u32_at = |at: usize| -> Option<u32> {
        let s: [u8; 4] = t.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if le { u32::from_le_bytes(s) } else { u32::from_be_bytes(s) })
    };
    let ifd = u32_at(4)? as usize;
    let n = u16_at(ifd)? as usize;
    for i in 0..n.min(512) {
        let e = ifd.checked_add(2 + i * 12)?;
        if u16_at(e)? == 0x0112 {
            // SHORT, count 1: the value sits in the first two bytes of the value field
            let v = u16_at(e + 8)?;
            return (1..=8).contains(&v).then_some(v as u8);
        }
    }
    None
}

fn next_box(b: &[u8], at: usize, end: usize) -> Result<Option<([u8; 4], usize, usize)>, ProbeError> {
    if at >= end {
        return Ok(None);
    }
    let size = be32(b, at).ok_or(ProbeError::Truncated)? as u64;
    let ty: [u8; 4] = b.get(at + 4..at + 8).ok_or(ProbeError::Truncated)?.try_into().map_err(|_| ProbeError::Truncated)?;
    let (head, size) = match size {
        0 => (8u64, (end - at) as u64),
        1 => (16, be64(b, at + 8).ok_or(ProbeError::Truncated)?),
        s => (8, s),
    };
    if size < head {
        return Err(ProbeError::Malformed("box size"));
    }
    let box_end = (at as u64).checked_add(size).ok_or(ProbeError::Malformed("box size"))?;
    if box_end > end as u64 {
        return Err(ProbeError::Truncated);
    }
    Ok(Some((ty, at + head as usize, box_end as usize)))
}

fn probe_heif(b: &[u8]) -> Result<Header, ProbeError> {
    if b.len() < 12 || &b[4..8] != b"ftyp" {
        return Err(ProbeError::Malformed("no ftyp box"));
    }
    let mut meta = None;
    let mut data = false;
    let mut at = 0;
    // walking every top-level box also catches one running past the end (a cut-off mdat)
    while let Some((ty, body, end)) = next_box(b, at, b.len())? {
        if &ty == b"meta" && meta.is_none() {
            meta = Some((body, end));
        }
        data |= &ty == b"mdat";
        at = end;
    }
    let (mbody, mend) = meta.ok_or(ProbeError::Malformed("no meta box"))?;
    let mut primary: Option<u32> = None;
    let mut iprp = None;
    let mut at = mbody + 4; // full box: version and flags
    while let Some((ty, body, end)) = next_box(b, at, mend)? {
        match &ty {
            b"pitm" => {
                let v = *b.get(body).ok_or(ProbeError::Truncated)?;
                primary = if v == 0 { be16(b, body + 4).map(u32::from) } else { be32(b, body + 4) };
            }
            b"iprp" => iprp = Some((body, end)),
            b"idat" => data = true,
            _ => {}
        }
        at = end;
    }
    if !data {
        return Err(ProbeError::Truncated);
    }
    let (pbody, pend) = iprp.ok_or(ProbeError::Malformed("no item properties"))?;
    let mut props: Vec<Option<(u32, u32)>> = Vec::new();
    let mut ipma: Vec<(usize, usize)> = Vec::new();
    let mut at = pbody;
    while let Some((ty, body, end)) = next_box(b, at, pend)? {
        match &ty {
            b"ipco" => {
                let mut p = body;
                while let Some((pty, pb, pe)) = next_box(b, p, end)? {
                    props.push(if &pty == b"ispe" {
                        Some((be32(b, pb + 4).ok_or(ProbeError::Truncated)?, be32(b, pb + 8).ok_or(ProbeError::Truncated)?))
                    } else {
                        None
                    });
                    if props.len() > 4096 {
                        return Err(ProbeError::Malformed("too many properties"));
                    }
                    p = pe;
                }
            }
            b"ipma" => ipma.push((body, end)),
            _ => {}
        }
        at = end;
    }
    let all: Vec<(u32, u32)> = props.iter().flatten().copied().collect();
    if all.is_empty() {
        return Err(ProbeError::Malformed("no image size"));
    }
    let mut size = primary.and_then(|id| primary_size(b, &ipma, &props, id));
    // any image in the file may be decoded (tiles, thumbnails): the limit uses the largest
    let largest = *all.iter().max_by_key(|(w, h)| *w as u64 * *h as u64).unwrap();
    if size.is_none_or(|(w, h)| (w as u64 * h as u64) < largest.0 as u64 * largest.1 as u64) {
        size = Some(largest);
    }
    let (width, height) = size.unwrap();
    Ok(Header { kind: PhotoKind::Heif, width, height, orientation: 1 })
}

fn primary_size(b: &[u8], ipma: &[(usize, usize)], props: &[Option<(u32, u32)>], id: u32) -> Option<(u32, u32)> {
    for &(body, end) in ipma {
        let version = *b.get(body)?;
        let flags = be32(b, body)? & 0x00FF_FFFF;
        let count = be32(b, body + 4)?;
        let mut at = body + 8;
        for _ in 0..count.min(65536) {
            let item = if version < 1 {
                let v = be16(b, at)? as u32;
                at += 2;
                v
            } else {
                let v = be32(b, at)?;
                at += 4;
                v
            };
            let n = *b.get(at)? as usize;
            at += 1;
            for _ in 0..n {
                let idx = if flags & 1 != 0 {
                    let v = be16(b, at)? & 0x7FFF;
                    at += 2;
                    v as usize
                } else {
                    let v = *b.get(at)? & 0x7F;
                    at += 1;
                    v as usize
                };
                if item == id && idx > 0 {
                    if let Some(Some(s)) = props.get(idx - 1) {
                        return Some(*s);
                    }
                }
            }
            if at > end {
                return None;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg_header(w: u16, h: u16, exif: Option<&[u8]>) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8];
        if let Some(e) = exif {
            v.extend_from_slice(&[0xFF, 0xE1]);
            v.extend_from_slice(&((e.len() + 8) as u16).to_be_bytes());
            v.extend_from_slice(b"Exif\0\0");
            v.extend_from_slice(e);
        }
        v.extend_from_slice(&[0xFF, 0xC0, 0, 11, 8]);
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&[1, 1, 0x11, 0]);
        v.extend_from_slice(&[0xFF, 0xDA, 0, 8, 1, 1, 0, 0, 63, 0]);
        v.extend_from_slice(&[0x12, 0x34, 0xFF, 0xD9]);
        v
    }

    fn tiff_orientation(le: bool, o: u16) -> Vec<u8> {
        let mut t = Vec::new();
        let p16 = |t: &mut Vec<u8>, v: u16| t.extend_from_slice(&if le { v.to_le_bytes() } else { v.to_be_bytes() });
        let p32 = |t: &mut Vec<u8>, v: u32| t.extend_from_slice(&if le { v.to_le_bytes() } else { v.to_be_bytes() });
        t.extend_from_slice(if le { b"II" } else { b"MM" });
        p16(&mut t, 42);
        p32(&mut t, 8);
        p16(&mut t, 1);
        p16(&mut t, 0x0112);
        p16(&mut t, 3);
        p32(&mut t, 1);
        p16(&mut t, o);
        p16(&mut t, 0);
        p32(&mut t, 0);
        t
    }

    #[test]
    fn jpeg_size_and_orientation() {
        for le in [true, false] {
            for o in 1..=8u16 {
                let b = jpeg_header(4032, 3024, Some(&tiff_orientation(le, o)));
                let h = probe(PhotoKind::Jpeg, &b, MAX_PIXELS).unwrap();
                assert_eq!((h.width, h.height, h.orientation), (4032, 3024, o as u8));
            }
        }
        assert_eq!(probe(PhotoKind::Jpeg, &jpeg_header(10, 20, None), MAX_PIXELS).unwrap().orientation, 1);
    }

    #[test]
    fn jpeg_limits_and_damage() {
        let big = jpeg_header(65535, 65535, None);
        assert_eq!(probe(PhotoKind::Jpeg, &big, MAX_PIXELS), Err(ProbeError::TooLarge { width: 65535, height: 65535 }));
        let ok = jpeg_header(100, 100, None);
        assert!(matches!(probe(PhotoKind::Jpeg, &ok, 9_999), Err(ProbeError::TooLarge { .. })));
        assert_eq!(probe(PhotoKind::Jpeg, &ok[..ok.len() - 2], MAX_PIXELS), Err(ProbeError::Truncated));
        for cut in 0..ok.len() - 4 {
            assert!(probe(PhotoKind::Jpeg, &ok[..cut], MAX_PIXELS).is_err(), "cut at {cut}");
        }
        assert!(matches!(probe(PhotoKind::Jpeg, b"not a jpeg at all", MAX_PIXELS), Err(ProbeError::Malformed(_))));
        assert!(probe(PhotoKind::Jpeg, &jpeg_header(0, 10, None), MAX_PIXELS).is_err());
    }

    #[test]
    fn noise_never_panics() {
        let mut x: u32 = 0x1234_5678;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let seeds = [jpeg_header(64, 64, Some(&tiff_orientation(true, 6))), heif(&[(640, 480)], Some(1))];
        for _ in 0..4000 {
            let mut b = seeds[(next() % 2) as usize].clone();
            for _ in 0..(next() % 6) {
                let i = next() as usize % b.len();
                b[i] = next() as u8;
            }
            b.truncate(next() as usize % (b.len() + 1));
            for k in [PhotoKind::Jpeg, PhotoKind::Heif] {
                let _ = probe(k, &b, MAX_PIXELS);
            }
            let _ = sniff(&b);
            let _ = exif_orientation(&b);
        }
    }

    fn bx(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(ty);
        v.extend_from_slice(body);
        v
    }

    fn heif(sizes: &[(u32, u32)], primary: Option<u16>) -> Vec<u8> {
        let mut ipco = Vec::new();
        for &(w, h) in sizes {
            let mut b = vec![0, 0, 0, 0];
            b.extend_from_slice(&w.to_be_bytes());
            b.extend_from_slice(&h.to_be_bytes());
            ipco.extend(bx(b"ispe", &b));
        }
        let mut ipma = vec![0, 0, 0, 0];
        ipma.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
        for i in 0..sizes.len() {
            ipma.extend_from_slice(&(i as u16 + 1).to_be_bytes());
            ipma.extend_from_slice(&[1, 0x80 | (i as u8 + 1)]);
        }
        let mut iprp = bx(b"ipco", &ipco);
        iprp.extend(bx(b"ipma", &ipma));
        let mut meta = vec![0, 0, 0, 0];
        if let Some(p) = primary {
            let mut pb = vec![0, 0, 0, 0];
            pb.extend_from_slice(&p.to_be_bytes());
            meta.extend(bx(b"pitm", &pb));
        }
        meta.extend(bx(b"iprp", &iprp));
        let mut f = bx(b"ftyp", b"heic\0\0\0\0mif1heic");
        f.extend(bx(b"meta", &meta));
        f.extend(bx(b"mdat", &[0u8; 32]));
        f
    }

    #[test]
    fn heif_size_limits_and_damage() {
        let b = heif(&[(4032, 3024), (512, 512)], Some(1));
        assert_eq!(sniff(&b), Some(PhotoKind::Heif));
        let h = probe(PhotoKind::Heif, &b, MAX_PIXELS).unwrap();
        assert_eq!((h.width, h.height), (4032, 3024));
        // a small primary must not hide a huge hidden image
        let sneaky = heif(&[(64, 64), (60000, 60000)], Some(1));
        assert!(matches!(probe(PhotoKind::Heif, &sneaky, MAX_PIXELS), Err(ProbeError::TooLarge { .. })));
        assert_eq!(probe(PhotoKind::Heif, &b[..b.len() - 1], MAX_PIXELS), Err(ProbeError::Truncated));
        for cut in 0..b.len() {
            assert!(probe(PhotoKind::Heif, &b[..cut], MAX_PIXELS).is_err(), "cut at {cut}");
        }
        let mut avif = b.clone();
        avif[8..12].copy_from_slice(b"avif");
        assert_eq!(sniff(&avif), None);
    }

    #[test]
    fn kinds() {
        assert_eq!(kind_of("public.jpeg", None, &[]), Some(PhotoKind::Jpeg));
        assert_eq!(kind_of("image/JPEG", None, &[]), Some(PhotoKind::Jpeg));
        assert_eq!(kind_of("public.heic", None, &[]), Some(PhotoKind::Heif));
        assert_eq!(kind_of("public.heif", None, &[]), Some(PhotoKind::Heif));
        assert_eq!(kind_of("public.data", Some("IMG_0001.HEIC"), &[]), Some(PhotoKind::Heif));
        assert_eq!(kind_of("public.data", Some("a.Jpeg"), &[]), Some(PhotoKind::Jpeg));
        assert_eq!(kind_of("public.image", None, &[0xFF, 0xD8, 0xFF, 0xE0]), Some(PhotoKind::Jpeg));
        assert_eq!(kind_of("public.png", Some("a.png"), &[0x89, b'P']), None);
    }
}
