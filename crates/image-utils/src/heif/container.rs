//! HEIF container: the primary image as HEVC tiles plus how to put them together.
//! Every read is bounds checked: the bytes come from another device.

use std::ops::Range;

/// Why a file is not taken by this path (the caller falls back).
pub type Error = String;

fn be16(b: &[u8], at: usize) -> Result<u16, Error> {
    b.get(at..at + 2).map(|s| u16::from_be_bytes([s[0], s[1]])).ok_or_else(|| "truncated".into())
}

fn be32(b: &[u8], at: usize) -> Result<u32, Error> {
    b.get(at..at + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]])).ok_or_else(|| "truncated".into())
}

fn be_n(b: &[u8], at: usize, n: usize) -> Result<u64, Error> {
    let s = b.get(at..at + n).ok_or("truncated")?;
    Ok(s.iter().fold(0u64, |a, &x| (a << 8) | x as u64))
}

fn byte(b: &[u8], at: usize) -> Result<u8, Error> {
    b.get(at).copied().ok_or_else(|| "truncated".into())
}

struct Box {
    ty: [u8; 4],
    body: Range<usize>,
}

/// The boxes in `r` of `b`.
fn boxes(b: &[u8], r: Range<usize>) -> Result<Vec<Box>, Error> {
    let mut out = Vec::new();
    let mut at = r.start;
    while at + 8 <= r.end {
        let size = be32(b, at)? as u64;
        let ty: [u8; 4] = b[at + 4..at + 8].try_into().unwrap();
        let (head, size) = match size {
            0 => (8, (r.end - at) as u64),
            1 => (16, be_n(b, at + 8, 8)?),
            s => (8, s),
        };
        if size < head || at as u64 + size > r.end as u64 {
            return Err(format!("box {} size", String::from_utf8_lossy(&ty)));
        }
        out.push(Box { ty, body: at + head as usize..at + size as usize });
        at += size as usize;
        if out.len() > 100_000 {
            return Err("too many boxes".into());
        }
    }
    Ok(out)
}

/// `nclx` colour (H.273 code points).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nclx {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: bool,
}

/// One transformative property, in the order it applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transform {
    /// Left, top, width, height of the kept area.
    Crop(u32, u32, u32, u32),
    /// Anticlockwise quarter turns.
    Rotate(u8),
    /// true: left-right (about a vertical axis); false: top-bottom.
    Mirror(bool),
}

/// HEVC decoder configuration of the tiles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hvcc {
    pub chroma_format: u8,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub length_size: usize,
    /// VPS, SPS, PPS (and SEI) as Annex B.
    pub params: Vec<u8>,
}

/// The primary image: `rows` x `cols` tiles of `tile_w` x `tile_h`, cropped to `width` x
/// `height` from the top left, then `transforms`.
#[derive(Clone, Debug)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rows: u32,
    pub cols: u32,
    pub tile_w: u32,
    pub tile_h: u32,
    pub hvcc: Hvcc,
    /// Each tile's coded data (length-prefixed NAL units), row by row.
    pub tiles: Vec<Vec<u8>>,
    pub transforms: Vec<Transform>,
    pub nclx: Option<Nclx>,
    pub icc: Option<Vec<u8>>,
}

impl Image {
    /// Size after the transforms.
    pub fn output_size(&self) -> (u32, u32) {
        let (mut w, mut h) = (self.width, self.height);
        for t in &self.transforms {
            match *t {
                Transform::Crop(_, _, cw, ch) => (w, h) = (cw, ch),
                Transform::Rotate(q) if q & 1 == 1 => (w, h) = (h, w),
                _ => {}
            }
        }
        (w, h)
    }

    /// One tile as an Annex B access unit (start codes instead of lengths).
    pub fn tile_annexb(&self, i: usize, out: &mut Vec<u8>) -> Result<(), Error> {
        out.clear();
        let t = &self.tiles[i];
        let n = self.hvcc.length_size;
        let mut at = 0;
        while at < t.len() {
            let len = be_n(t, at, n)? as usize;
            at += n;
            let nal = t.get(at..at + len).ok_or("tile NAL unit runs past its data")?;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
            at += len;
        }
        if out.is_empty() {
            return Err("empty tile".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct Prop {
    ty: [u8; 4],
    body: Range<usize>,
}

/// Where an item's data is: construction method, base offset, extents (offset, length).
#[derive(Clone)]
struct Loc {
    method: u8,
    base: u64,
    extents: Vec<(u64, u64)>,
}

#[derive(Default, Clone)]
struct Item {
    ty: [u8; 4],
    protected: bool,
    loc: Option<Loc>,
    /// (property index from 1, essential).
    props: Vec<(usize, bool)>,
    dimg: Vec<u32>,
    aux_of: Option<u32>,
}

struct Meta<'a> {
    b: &'a [u8],
    items: std::collections::HashMap<u32, Item>,
    props: Vec<Prop>,
    idat: Range<usize>,
}

impl Meta<'_> {
    fn item(&self, id: u32) -> Result<&Item, Error> {
        self.items.get(&id).ok_or_else(|| format!("item {id} missing"))
    }

    fn data(&self, id: u32) -> Result<Vec<u8>, Error> {
        let it = self.item(id)?;
        let Loc { method, base, extents: ext } = it.loc.as_ref().ok_or_else(|| format!("item {id} has no location"))?;
        let src: &[u8] = match method {
            0 => self.b,
            1 => &self.b[self.idat.clone()],
            m => return Err(format!("item {id}: construction method {m}")),
        };
        let mut out = Vec::new();
        for &(off, len) in ext {
            let s = base.checked_add(off).ok_or("extent offset")? as usize;
            let e = if len == 0 { src.len() } else { s.checked_add(len as usize).ok_or("extent length")? };
            out.extend_from_slice(src.get(s..e).ok_or_else(|| format!("item {id} data past the end"))?);
            if out.len() > 256 << 20 {
                return Err("item too large".into());
            }
        }
        Ok(out)
    }

    fn props_of(&self, id: u32) -> Result<Vec<(&Prop, bool)>, Error> {
        let mut out = Vec::new();
        for &(i, ess) in &self.item(id)?.props {
            out.push((self.props.get(i - 1).ok_or("property index")?, ess));
        }
        Ok(out)
    }

    fn prop(&self, id: u32, ty: &[u8; 4]) -> Result<Option<&Prop>, Error> {
        Ok(self.props_of(id)?.into_iter().map(|(p, _)| p).find(|p| &p.ty == ty))
    }
}

fn parse_iloc(b: &[u8], r: Range<usize>, items: &mut std::collections::HashMap<u32, Item>) -> Result<(), Error> {
    let v = byte(b, r.start)?;
    if v > 2 {
        return Err(format!("iloc version {v}"));
    }
    let mut at = r.start + 4;
    let s1 = byte(b, at)?;
    let s2 = byte(b, at + 1)?;
    at += 2;
    let (off_sz, len_sz, base_sz) = ((s1 >> 4) as usize, (s1 & 15) as usize, (s2 >> 4) as usize);
    let idx_sz = if v >= 1 { (s2 & 15) as usize } else { 0 };
    for s in [off_sz, len_sz, base_sz, idx_sz] {
        if !matches!(s, 0 | 4 | 8) {
            return Err("iloc field size".into());
        }
    }
    let count = if v < 2 {
        at += 2;
        be16(b, at - 2)? as u32
    } else {
        at += 4;
        be32(b, at - 4)?
    };
    for _ in 0..count {
        let id = if v < 2 {
            at += 2;
            be16(b, at - 2)? as u32
        } else {
            at += 4;
            be32(b, at - 4)?
        };
        let method = if v >= 1 {
            at += 2;
            (be16(b, at - 2)? & 15) as u8
        } else {
            0
        };
        if be16(b, at)? != 0 {
            return Err("item data in another file".into());
        }
        at += 2;
        let base = be_n(b, at, base_sz)?;
        at += base_sz;
        let n = be16(b, at)? as usize;
        at += 2;
        let mut ext = Vec::with_capacity(n.min(1024));
        for _ in 0..n {
            at += idx_sz;
            let off = be_n(b, at, off_sz)?;
            at += off_sz;
            let len = be_n(b, at, len_sz)?;
            at += len_sz;
            ext.push((off, len));
        }
        if at > r.end {
            return Err("iloc truncated".into());
        }
        items.entry(id).or_default().loc = Some(Loc { method, base, extents: ext });
    }
    Ok(())
}

fn parse_iinf(b: &[u8], r: Range<usize>, items: &mut std::collections::HashMap<u32, Item>) -> Result<(), Error> {
    let v = byte(b, r.start)?;
    let first = r.start + if v == 0 { 6 } else { 8 };
    for e in boxes(b, first..r.end)? {
        if &e.ty != b"infe" {
            continue;
        }
        let ev = byte(b, e.body.start)?;
        if ev < 2 {
            continue;
        }
        let mut at = e.body.start + 4;
        let id = if ev == 2 {
            at += 2;
            be16(b, at - 2)? as u32
        } else {
            at += 4;
            be32(b, at - 4)?
        };
        let protection = be16(b, at)?;
        let ty: [u8; 4] = b.get(at + 2..at + 6).ok_or("truncated")?.try_into().unwrap();
        let it = items.entry(id).or_default();
        it.ty = ty;
        it.protected = protection != 0;
    }
    Ok(())
}

fn parse_iref(b: &[u8], r: Range<usize>, items: &mut std::collections::HashMap<u32, Item>) -> Result<(), Error> {
    let v = byte(b, r.start)?;
    let w = if v == 0 { 2 } else { 4 };
    for rb in boxes(b, r.start + 4..r.end)? {
        let mut at = rb.body.start;
        let from = be_n(b, at, w)? as u32;
        at += w;
        let n = be16(b, at)? as usize;
        at += 2;
        let mut to = Vec::with_capacity(n.min(4096));
        for _ in 0..n {
            to.push(be_n(b, at, w)? as u32);
            at += w;
        }
        let it = items.entry(from).or_default();
        match &rb.ty {
            b"dimg" => it.dimg = to,
            b"auxl" => it.aux_of = to.first().copied(),
            _ => {}
        }
    }
    Ok(())
}

fn parse_iprp(b: &[u8], r: Range<usize>, props: &mut Vec<Prop>, items: &mut std::collections::HashMap<u32, Item>) -> Result<(), Error> {
    for bx in boxes(b, r)? {
        match &bx.ty {
            b"ipco" => {
                for p in boxes(b, bx.body.clone())? {
                    props.push(Prop { ty: p.ty, body: p.body });
                }
            }
            b"ipma" => {
                let (body, end) = (bx.body.start, bx.body.end);
                let v = byte(b, body)?;
                let flags = be32(b, body)? & 0xFF_FFFF;
                let count = be32(b, body + 4)?;
                let mut at = body + 8;
                for _ in 0..count {
                    let id = if v < 1 {
                        at += 2;
                        be16(b, at - 2)? as u32
                    } else {
                        at += 4;
                        be32(b, at - 4)?
                    };
                    let n = byte(b, at)? as usize;
                    at += 1;
                    let it = items.entry(id).or_default();
                    for _ in 0..n {
                        let (idx, ess) = if flags & 1 != 0 {
                            let x = be16(b, at)?;
                            at += 2;
                            ((x & 0x7FFF) as usize, x & 0x8000 != 0)
                        } else {
                            let x = byte(b, at)?;
                            at += 1;
                            ((x & 0x7F) as usize, x & 0x80 != 0)
                        };
                        if idx > 0 {
                            it.props.push((idx, ess));
                        }
                    }
                    if at > end {
                        return Err("ipma truncated".into());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn parse_hvcc(b: &[u8], r: Range<usize>) -> Result<Hvcc, Error> {
    let s = r.start;
    if r.len() < 23 {
        return Err("hvcC too short".into());
    }
    let chroma_format = byte(b, s + 16)? & 3;
    let bit_depth_luma = (byte(b, s + 17)? & 7) + 8;
    let bit_depth_chroma = (byte(b, s + 18)? & 7) + 8;
    let length_size = (byte(b, s + 21)? & 3) as usize + 1;
    let arrays = byte(b, s + 22)?;
    let mut at = s + 23;
    let mut params = Vec::new();
    for _ in 0..arrays {
        let n = be16(b, at + 1)? as usize;
        at += 3;
        for _ in 0..n {
            let len = be16(b, at)? as usize;
            at += 2;
            let nal = b.get(at..at + len).filter(|_| at + len <= r.end).ok_or("hvcC truncated")?;
            params.extend_from_slice(&[0, 0, 0, 1]);
            params.extend_from_slice(nal);
            at += len;
        }
    }
    if params.is_empty() {
        return Err("hvcC without parameter sets".into());
    }
    Ok(Hvcc { chroma_format, bit_depth_luma, bit_depth_chroma, length_size, params })
}

fn ispe(m: &Meta, id: u32) -> Result<Option<(u32, u32)>, Error> {
    match m.prop(id, b"ispe")? {
        Some(p) => Ok(Some((be32(m.b, p.body.start + 4)?, be32(m.b, p.body.start + 8)?))),
        None => Ok(None),
    }
}

/// (nclx, icc) of an item.
fn colour(m: &Meta, id: u32) -> Result<(Option<Nclx>, Option<Vec<u8>>), Error> {
    let (mut nclx, mut icc) = (None, None);
    for (p, _) in m.props_of(id)? {
        if &p.ty != b"colr" || p.body.len() < 4 {
            continue;
        }
        let s = p.body.start;
        match &m.b[s..s + 4] {
            b"nclx" if nclx.is_none() => {
                nclx = Some(Nclx {
                    primaries: be16(m.b, s + 4)?,
                    transfer: be16(m.b, s + 6)?,
                    matrix: be16(m.b, s + 8)?,
                    full_range: byte(m.b, s + 10)? & 0x80 != 0,
                })
            }
            b"prof" | b"rICC" if icc.is_none() => icc = Some(m.b[s + 4..p.body.end].to_vec()),
            _ => {}
        }
    }
    Ok((nclx, icc))
}

/// clap as a crop of a `w` x `h` image (libheif's rounding: left rounded down, size rounded).
fn clap(b: &[u8], r: Range<usize>, w: u32, h: u32) -> Result<Transform, Error> {
    let s = r.start;
    let frac = |i: usize, signed: bool| -> Result<f64, Error> {
        let n = be32(b, s + i * 8)?;
        let d = be32(b, s + i * 8 + 4)?;
        if d == 0 {
            return Err("clap denominator".into());
        }
        Ok(if signed { n as i32 as f64 } else { n as f64 } / d as f64)
    };
    let (cw, ch, ho, vo) = (frac(0, false)?, frac(1, false)?, frac(2, true)?, frac(3, true)?);
    let edge = |size: u32, clean: f64, off: f64| -> (u32, u32) {
        let lo = (off + (size as f64 - 1.0) / 2.0 - (clean - 1.0) / 2.0).floor().clamp(0.0, size as f64 - 1.0) as u32;
        let n = (clean.round() as u32).clamp(1, size - lo);
        (lo, n)
    };
    let (l, cw) = edge(w, cw, ho);
    let (t, ch) = edge(h, ch, vo);
    Ok(Transform::Crop(l, t, cw, ch))
}

const ALPHA_URNS: [&[u8]; 2] = [b"urn:mpeg:hevc:2015:auxid:1", b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha"];

/// The primary image of a HEIF file, if this path can decode it.
pub fn parse(b: &[u8]) -> Result<Image, Error> {
    if b.len() < 16 || &b[4..8] != b"ftyp" {
        return Err("not HEIF".into());
    }
    let top = boxes(b, 0..b.len())?;
    let meta = top.iter().find(|x| &x.ty == b"meta").ok_or("no meta box")?;
    let mut m = Meta { b, items: Default::default(), props: Vec::new(), idat: 0..0 };
    let mut primary = None;
    for bx in boxes(b, meta.body.start + 4..meta.body.end)? {
        let r = bx.body.clone();
        match &bx.ty {
            b"pitm" => primary = Some(if byte(b, r.start)? == 0 { be16(b, r.start + 4)? as u32 } else { be32(b, r.start + 4)? }),
            b"iinf" => parse_iinf(b, r, &mut m.items)?,
            b"iloc" => parse_iloc(b, r, &mut m.items)?,
            b"iref" => parse_iref(b, r, &mut m.items)?,
            b"iprp" => parse_iprp(b, r, &mut m.props, &mut m.items)?,
            b"idat" => m.idat = r,
            _ => {}
        }
    }
    let pid = primary.ok_or("no primary item")?;
    let p = m.item(pid)?.clone();
    if p.protected {
        return Err("protected item".into());
    }
    // an alpha plane would be lost: left to the general path
    for (id, it) in &m.items {
        if it.aux_of == Some(pid) {
            if let Some(c) = m.prop(*id, b"auxC")? {
                let urn = b.get(c.body.start + 4..c.body.end).unwrap_or_default();
                let urn = &urn[..urn.iter().position(|&x| x == 0).unwrap_or(urn.len())];
                if ALPHA_URNS.contains(&urn) {
                    return Err("has an alpha plane".into());
                }
            }
        }
    }
    let (rows, cols, width, height, tile_ids) = match &p.ty {
        b"grid" => {
            let d = m.data(pid)?;
            let flags = byte(&d, 1)?;
            let (rows, cols) = (byte(&d, 2)? as u32 + 1, byte(&d, 3)? as u32 + 1);
            let (w, h) = if flags & 1 != 0 { (be32(&d, 4)?, be32(&d, 8)?) } else { (be16(&d, 4)? as u32, be16(&d, 6)? as u32) };
            if p.dimg.len() != (rows * cols) as usize {
                return Err(format!("grid of {rows}x{cols} with {} tiles", p.dimg.len()));
            }
            (rows, cols, w, h, p.dimg.clone())
        }
        b"hvc1" => {
            let (w, h) = ispe(&m, pid)?.ok_or("no image size")?;
            (1, 1, w, h, vec![pid])
        }
        t => return Err(format!("primary item type {}", String::from_utf8_lossy(t))),
    };
    let known: [&[u8; 4]; 9] = [b"hvcC", b"ispe", b"irot", b"imir", b"clap", b"colr", b"pixi", b"pasp", b"lsel"];
    let (mut hvcc_prop, mut tile_size) = (None::<Range<usize>>, None);
    let mut tiles = Vec::with_capacity(tile_ids.len());
    for &t in &tile_ids {
        let it = m.item(t)?;
        if &it.ty != b"hvc1" || it.protected {
            return Err(format!("tile type {}", String::from_utf8_lossy(&it.ty)));
        }
        for (pr, ess) in m.props_of(t)? {
            if ess && !known.contains(&&pr.ty) {
                return Err(format!("tile property {}", String::from_utf8_lossy(&pr.ty)));
            }
            if t != pid && matches!(&pr.ty, b"irot" | b"imir" | b"clap") {
                return Err("transformed tile".into());
            }
        }
        let hv = m.prop(t, b"hvcC")?.ok_or("tile without hvcC")?.body.clone();
        match &hvcc_prop {
            None => hvcc_prop = Some(hv),
            Some(h) if b[h.clone()] == b[hv.clone()] => {}
            Some(_) => return Err("tiles with different hvcC".into()),
        }
        let sz = ispe(&m, t)?.ok_or("tile without size")?;
        if *tile_size.get_or_insert(sz) != sz {
            return Err("tiles of different sizes".into());
        }
        tiles.push(m.data(t)?);
    }
    let hvcc = parse_hvcc(b, hvcc_prop.ok_or("no tiles")?)?;
    let (tile_w, tile_h) = tile_size.unwrap();
    let (gw, gh) = (tile_w as u64 * cols as u64, tile_h as u64 * rows as u64);
    if tile_w == 0 || tile_h == 0 || width == 0 || height == 0 || width as u64 > gw || height as u64 > gh || gw * gh > 2 * super::MAX_PIXELS {
        return Err("grid geometry".into());
    }
    if width as u64 * height as u64 > super::MAX_PIXELS {
        return Err("too large".into());
    }
    let mut transforms = Vec::new();
    let (mut cw, mut ch) = (width, height);
    for (pr, ess) in m.props_of(pid)? {
        let s = pr.body.start;
        match &pr.ty {
            b"irot" => {
                let q = byte(b, s)? & 3;
                if q != 0 {
                    transforms.push(Transform::Rotate(q));
                    if q & 1 == 1 {
                        (cw, ch) = (ch, cw);
                    }
                }
            }
            b"imir" => transforms.push(Transform::Mirror(byte(b, s)? & 1 == 0)),
            b"clap" => {
                let c = clap(b, pr.body.clone(), cw, ch)?;
                if let Transform::Crop(_, _, w2, h2) = c {
                    if (w2, h2) != (cw, ch) {
                        transforms.push(c);
                        (cw, ch) = (w2, h2);
                    }
                }
            }
            t if ess && !known.contains(&t) => return Err(format!("property {}", String::from_utf8_lossy(t))),
            _ => {}
        }
    }
    let (mut nclx, mut icc) = colour(&m, pid)?;
    if nclx.is_none() || icc.is_none() {
        let (n2, i2) = colour(&m, tile_ids[0])?;
        nclx = nclx.or(n2);
        icc = icc.or(i2);
    }
    Ok(Image { width, height, rows, cols, tile_w, tile_h, hvcc, tiles, transforms, nclx, icc })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(ty);
        v.extend_from_slice(body);
        v
    }

    fn full(ty: &[u8; 4], v: u8, body: &[u8]) -> Vec<u8> {
        let mut b = vec![v, 0, 0, 0];
        b.extend_from_slice(body);
        bx(ty, &b)
    }

    fn hvcc(bit_depth: u8) -> Vec<u8> {
        let d = bit_depth - 8;
        let mut h = vec![1, 1, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 90, 0xF0, 0, 0xFC, 0xFD, 0xF8 | d, 0xF8 | d, 0, 0, 0x0F];
        h.push(3);
        for (t, nal) in [(32u8, &[0x40u8, 1, 0xAA][..]), (33, &[0x42, 1, 0xBB]), (34, &[0x44, 1, 0xCC])] {
            h.push(0x80 | t);
            h.extend_from_slice(&1u16.to_be_bytes());
            h.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            h.extend_from_slice(nal);
        }
        h
    }

    struct Opt {
        rows: u8,
        cols: u8,
        size: (u32, u32),
        tile: u32,
        irot: Option<u8>,
        imir: Option<u8>,
        alpha: bool,
        bit_depth: u8,
        extra_essential: bool,
    }

    const DEF: Opt = Opt { rows: 2, cols: 3, size: (1000, 600), tile: 512, irot: Some(3), imir: None, alpha: false, bit_depth: 8, extra_essential: false };

    /// A grid HEIF laid out like an iPhone's: tiles in mdat, the grid description in idat.
    fn heif(o: &Opt) -> Vec<u8> {
        let n = (o.rows as u32 * o.cols as u32) as usize;
        let ids: Vec<u16> = (2..2 + n as u16).collect();
        let tile_data: Vec<Vec<u8>> = (0..n).map(|i| vec![0, 0, 0, 3, 0x26, 0x01, i as u8]).collect();
        let mut infe = Vec::new();
        let mut add_infe = |id: u16, ty: &[u8; 4], flags: u8| {
            let mut b = vec![2, 0, 0, flags];
            b.extend_from_slice(&id.to_be_bytes());
            b.extend_from_slice(&0u16.to_be_bytes());
            b.extend_from_slice(ty);
            b.push(0);
            infe.extend(bx(b"infe", &b));
        };
        add_infe(1, b"grid", 0);
        for &id in &ids {
            add_infe(id, b"hvc1", 1);
        }
        let alpha_id = 100u16;
        if o.alpha {
            add_infe(alpha_id, b"hvc1", 1);
        }
        let mut iinf = ((n + 1 + o.alpha as usize) as u16).to_be_bytes().to_vec();
        iinf.extend(infe);
        let mut dimg = 1u16.to_be_bytes().to_vec();
        dimg.extend_from_slice(&(n as u16).to_be_bytes());
        for id in &ids {
            dimg.extend_from_slice(&id.to_be_bytes());
        }
        let mut iref = bx(b"dimg", &dimg);
        if o.alpha {
            let mut a = alpha_id.to_be_bytes().to_vec();
            a.extend_from_slice(&1u16.to_be_bytes());
            a.extend_from_slice(&1u16.to_be_bytes());
            iref.extend(bx(b"auxl", &a));
        }
        // properties: 1 hvcC, 2 tile ispe, 3 grid ispe, 4 colr, 5 irot, 6 imir, 7 auxC, 8 unknown
        let mut ipco = bx(b"hvcC", &hvcc(o.bit_depth));
        let ispe = |w: u32, h: u32| {
            let mut b = w.to_be_bytes().to_vec();
            b.extend_from_slice(&h.to_be_bytes());
            full(b"ispe", 0, &b)
        };
        ipco.extend(ispe(o.tile, o.tile));
        ipco.extend(ispe(o.size.0, o.size.1));
        let mut colr = b"nclx".to_vec();
        colr.extend_from_slice(&[0, 12, 0, 13, 0, 6, 0x80]);
        ipco.extend(bx(b"colr", &colr));
        ipco.extend(bx(b"irot", &[o.irot.unwrap_or(0)]));
        ipco.extend(bx(b"imir", &[o.imir.unwrap_or(0)]));
        ipco.extend(full(b"auxC", 0, b"urn:mpeg:hevc:2015:auxid:1\0"));
        ipco.extend(bx(b"zzzz", &[0]));
        let mut ipma = Vec::new();
        let mut entries = 0u32;
        let mut entry = |id: u16, props: &[u8]| {
            ipma.extend_from_slice(&id.to_be_bytes());
            ipma.push(props.len() as u8);
            ipma.extend_from_slice(props);
            entries += 1;
        };
        let mut gp = vec![0x83, 4];
        if o.irot.is_some() {
            gp.push(0x85);
        }
        if o.imir.is_some() {
            gp.push(0x86);
        }
        if o.extra_essential {
            gp.push(0x88);
        }
        entry(1, &gp);
        for &id in &ids {
            entry(id, &[0x81, 2]);
        }
        if o.alpha {
            entry(alpha_id, &[0x81, 2, 0x87]);
        }
        let mut ipma_b = entries.to_be_bytes().to_vec();
        ipma_b.extend(ipma);
        let mut iprp = bx(b"ipco", &ipco);
        iprp.extend(full(b"ipma", 0, &ipma_b));
        let mut grid = vec![0, 0, o.rows - 1, o.cols - 1];
        grid.extend_from_slice(&(o.size.0 as u16).to_be_bytes());
        grid.extend_from_slice(&(o.size.1 as u16).to_be_bytes());
        let build = |mdat_at: u32| {
            // iloc v1: offset 4, length 4, base 0, index 0
            let mut il = vec![0x44, 0x00];
            il.extend_from_slice(&((n + 1) as u16).to_be_bytes());
            il.extend_from_slice(&1u16.to_be_bytes());
            il.extend_from_slice(&1u16.to_be_bytes()); // construction method 1: idat
            il.extend_from_slice(&[0, 0, 0, 1]);
            il.extend_from_slice(&0u32.to_be_bytes());
            il.extend_from_slice(&(grid.len() as u32).to_be_bytes());
            let mut off = mdat_at + 8;
            for (k, &id) in ids.iter().enumerate() {
                il.extend_from_slice(&id.to_be_bytes());
                il.extend_from_slice(&[0, 0, 0, 0, 0, 1]);
                il.extend_from_slice(&off.to_be_bytes());
                il.extend_from_slice(&(tile_data[k].len() as u32).to_be_bytes());
                off += tile_data[k].len() as u32;
            }
            let mut pitm = vec![0, 0, 0, 0];
            pitm.extend_from_slice(&1u16.to_be_bytes());
            let mut meta = vec![0, 0, 0, 0];
            meta.extend(full(b"hdlr", 0, b"\0\0\0\0pict\0\0\0\0\0\0\0\0\0\0\0\0\0"));
            meta.extend(bx(b"pitm", &pitm));
            meta.extend(full(b"iinf", 0, &iinf));
            meta.extend(full(b"iref", 0, &iref));
            meta.extend(bx(b"iprp", &iprp));
            meta.extend(full(b"iloc", 1, &il));
            meta.extend(bx(b"idat", &grid));
            let mut f = bx(b"ftyp", b"heic\0\0\0\0mif1heic");
            f.extend(bx(b"meta", &meta));
            f
        };
        let head_len = build(0).len() as u32;
        let mut f = build(head_len);
        f.extend(bx(b"mdat", &tile_data.concat()));
        f
    }

    #[test]
    fn iphone_like_grid() {
        let f = heif(&DEF);
        let i = parse(&f).unwrap();
        assert_eq!((i.width, i.height, i.rows, i.cols, i.tile_w, i.tile_h), (1000, 600, 2, 3, 512, 512));
        assert_eq!(i.transforms, vec![Transform::Rotate(3)]);
        assert_eq!(i.output_size(), (600, 1000));
        assert_eq!(i.nclx, Some(Nclx { primaries: 12, transfer: 13, matrix: 6, full_range: true }));
        assert_eq!((i.hvcc.chroma_format, i.hvcc.bit_depth_luma, i.hvcc.length_size), (1, 8, 4));
        assert_eq!(i.hvcc.params, [0, 0, 0, 1, 0x40, 1, 0xAA, 0, 0, 0, 1, 0x42, 1, 0xBB, 0, 0, 0, 1, 0x44, 1, 0xCC]);
        assert_eq!(i.tiles.len(), 6);
        let mut au = Vec::new();
        i.tile_annexb(4, &mut au).unwrap();
        assert_eq!(au, [0, 0, 0, 1, 0x26, 0x01, 4]);
        let i = parse(&heif(&Opt { imir: Some(1), irot: None, ..DEF })).unwrap();
        assert_eq!(i.transforms, vec![Transform::Mirror(false)]);
    }

    #[test]
    fn refusals() {
        assert!(parse(&heif(&Opt { alpha: true, ..DEF })).unwrap_err().contains("alpha"));
        assert!(parse(&heif(&Opt { extra_essential: true, ..DEF })).unwrap_err().contains("property"));
        assert!(parse(&heif(&Opt { size: (1600, 600), ..DEF })).unwrap_err().contains("geometry"));
        // 10-bit parses; the decoders refuse it
        assert_eq!(parse(&heif(&Opt { bit_depth: 10, ..DEF })).unwrap().hvcc.bit_depth_luma, 10);
        let f = heif(&DEF);
        for cut in [0, 10, 40, f.len() / 2, f.len() - 3] {
            assert!(parse(&f[..cut]).is_err(), "cut at {cut}");
        }
    }

    #[test]
    fn noise_never_panics() {
        let mut x: u32 = 0x9E37_79B9;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let seed = heif(&DEF);
        for _ in 0..3000 {
            let mut b = seed.clone();
            for _ in 0..(next() % 8) {
                let i = next() as usize % b.len();
                b[i] = next() as u8;
            }
            b.truncate(b.len() - next() as usize % 8);
            if let Ok(i) = parse(&b) {
                let mut au = Vec::new();
                for t in 0..i.tiles.len() {
                    let _ = i.tile_annexb(t, &mut au);
                }
                let _ = i.output_size();
            }
        }
    }
}
