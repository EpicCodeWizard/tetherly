//! DIB to PNG for capture and PNG to DIB for restore.

use std::io::Read;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;
const BI_ALPHABITFIELDS: u32 = 6;

fn u32le(s: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(s[off..off + 4].try_into().unwrap())
}
fn i32le(s: &[u8], off: usize) -> i32 {
    i32::from_le_bytes(s[off..off + 4].try_into().unwrap())
}
fn u16le(s: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([s[off], s[off + 1]])
}

pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let (px, w, h, alpha) = decode_dib(dib)?;
    Some(png_encode(&px, w, h, alpha))
}

fn channel(v: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let m = mask >> shift;
    let c = (v & mask) >> shift;
    if m == 255 { c as u8 } else { ((c as u64 * 255 + m as u64 / 2) / m as u64) as u8 }
}

pub fn decode_dib(dib: &[u8]) -> Option<(Vec<u8>, u32, u32, bool)> {
    if dib.len() < 40 {
        return None;
    }
    let hdr = i32le(dib, 0);
    if hdr < 40 || hdr as usize > dib.len() {
        return None;
    }
    let hdr = hdr as usize;
    let w = i32le(dib, 4);
    let raw_h = i32le(dib, 8);
    let bpp = u16le(dib, 14) as u32;
    let comp = u32le(dib, 16);
    let clr_used = u32le(dib, 32);
    if w <= 0 || raw_h == 0 || raw_h == i32::MIN {
        return None;
    }
    let top_down = raw_h < 0;
    let h = raw_h.unsigned_abs() as i64;
    let w = w as i64;
    if w * h > 256 * 1024 * 1024 / 4 {
        return None;
    }
    let mut offset = hdr as i64;
    let (mut rm, mut gm, mut bm, mut am) = (0u32, 0u32, 0u32, 0u32);
    let masks = comp == BI_BITFIELDS || comp == BI_ALPHABITFIELDS;
    if masks {
        if bpp != 16 && bpp != 32 {
            return None;
        }
        if hdr >= 52 {
            rm = u32le(dib, 40);
            gm = u32le(dib, 44);
            bm = u32le(dib, 48);
            if hdr >= 56 {
                am = u32le(dib, 52);
            }
        } else {
            let n = if comp == BI_ALPHABITFIELDS { 4 } else { 3 };
            if dib.len() < hdr + n * 4 {
                return None;
            }
            rm = u32le(dib, hdr);
            gm = u32le(dib, hdr + 4);
            bm = u32le(dib, hdr + 8);
            if n == 4 {
                am = u32le(dib, hdr + 12);
            }
            offset += (n * 4) as i64;
        }
    } else if comp != BI_RGB {
        return None;
    } else if bpp == 16 {
        rm = 0x7C00;
        gm = 0x03E0;
        bm = 0x001F;
    } else if bpp == 32 && hdr >= 56 && u32le(dib, 52) != 0 {
        am = u32le(dib, 52);
    }
    if !matches!(bpp, 1 | 4 | 8 | 16 | 24 | 32) {
        return None;
    }
    let mut colors: i64 = 0;
    if bpp <= 8 {
        colors = if clr_used > 0 && clr_used <= 256 { clr_used as i64 } else { 1 << bpp };
    } else if clr_used > 0 && clr_used <= 256 {
        offset += clr_used as i64 * 4;
    }
    let pal_off = offset;
    offset += colors * 4;
    let stride = (w * bpp as i64 + 31) / 32 * 4;
    let image = stride * h;
    if masks && hdr >= 52 && dib.len() as i64 - offset - 12 == image {
        offset += 12;
    }
    if dib.len() as i64 - offset < image || pal_off + colors * 4 > dib.len() as i64 {
        return None;
    }
    let (w, h, stride) = (w as usize, h as usize, stride as usize);
    let bits = &dib[offset as usize..];
    let pal = &dib[pal_off as usize..(pal_off + colors * 4) as usize];
    let colors = colors as usize;
    let mut out = vec![0u8; w * h * 4];
    let mut any_alpha = false;
    // fast path for the common layouts (screenshots are 32-bit BI_RGB or standard masks)
    let std_masks = masks && bpp == 32 && rm == 0xFF_0000 && gm == 0xFF00 && bm == 0xFF && (am == 0 || am == 0xFF00_0000);
    let fast = bpp == 24 || (bpp == 32 && (!masks || std_masks));
    if fast {
        let opaque = std_masks && am == 0;
        let n = w * bpp as usize / 8;
        for (y, dst) in out.chunks_exact_mut(w * 4).enumerate() {
            let src_row = if top_down { y } else { h - 1 - y };
            let row = &bits[src_row * stride..src_row * stride + n];
            if bpp == 24 {
                for (d, s) in dst.chunks_exact_mut(4).zip(row.chunks_exact(3)) {
                    d.copy_from_slice(&[s[2], s[1], s[0], 255]);
                }
            } else {
                for (d, s) in dst.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                    d.copy_from_slice(&[s[2], s[1], s[0], if opaque { 255 } else { s[3] }]);
                }
            }
        }
        any_alpha = bpp == 24 || opaque || out.chunks_exact(4).any(|p| p[3] != 0);
    }
    let generic_rows = if fast { 0 } else { h };
    for y in 0..generic_rows {
        let src_row = if top_down { y } else { h - 1 - y };
        let row = &bits[src_row * stride..src_row * stride + stride];
        let mut o = y * w * 4;
        for x in 0..w {
            let (r, g, b, a);
            match bpp {
                32 | 16 => {
                    let v = if bpp == 32 { u32le(row, x * 4) } else { u16le(row, x * 2) as u32 };
                    if bpp == 32 && !masks {
                        b = v as u8;
                        g = (v >> 8) as u8;
                        r = (v >> 16) as u8;
                        a = (v >> 24) as u8;
                    } else {
                        r = channel(v, rm);
                        g = channel(v, gm);
                        b = channel(v, bm);
                        a = if am != 0 { channel(v, am) } else { 255 };
                    }
                }
                24 => {
                    b = row[x * 3];
                    g = row[x * 3 + 1];
                    r = row[x * 3 + 2];
                    a = 255;
                }
                _ => {
                    let mut idx = match bpp {
                        8 => row[x] as usize,
                        4 => ((row[x >> 1] >> if x & 1 == 0 { 4 } else { 0 }) & 0xF) as usize,
                        _ => ((row[x >> 3] >> (7 - (x & 7))) & 1) as usize,
                    };
                    if idx >= colors {
                        idx = 0;
                    }
                    b = pal[idx * 4];
                    g = pal[idx * 4 + 1];
                    r = pal[idx * 4 + 2];
                    a = 255;
                }
            }
            out[o] = r;
            out[o + 1] = g;
            out[o + 2] = b;
            out[o + 3] = a;
            if a != 0 {
                any_alpha = true;
            }
            o += 4;
        }
    }
    // 32-bit BI_RGB: the high byte is alpha only by convention; all zero means no alpha
    let mut alpha = bpp == 32 && (!masks || am != 0);
    if alpha && !any_alpha {
        for i in (3..out.len()).step_by(4) {
            out[i] = 255;
        }
        alpha = false;
    }
    if alpha {
        alpha = (3..out.len()).step_by(4).any(|i| out[i] != 255);
    }
    Some((out, w as u32, h as u32, alpha))
}

pub fn crc32(data: &[u8], crc: u32) -> u32 {
    let mut h = crc32fast::Hasher::new_with_initial(crc);
    h.update(data);
    h.finalize()
}

#[cfg(test)]
fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(ty);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(data, crc32(ty, 0)).to_be_bytes());
}

/// 8-bit RGB or RGBA, adaptive filters, fdeflate (png crate `Fast`): about 5x faster than zlib
/// level 6 on screenshots for a somewhat larger file; pixels are the same.
pub fn png_encode(rgba: &[u8], width: u32, height: u32, has_alpha: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(rgba.len() / 4 + 1024);
    let mut e = png::Encoder::new(&mut out, width, height);
    e.set_color(if has_alpha { png::ColorType::Rgba } else { png::ColorType::Rgb });
    e.set_depth(png::BitDepth::Eight);
    e.set_compression(png::Compression::Fast);
    e.set_filter(png::Filter::Adaptive);
    let mut wr = e.write_header().expect("png header to memory");
    if has_alpha {
        wr.write_image_data(&rgba[..width as usize * height as usize * 4]).expect("png data to memory");
    } else {
        let mut rgb = vec![0u8; width as usize * height as usize * 3];
        for (d, s) in rgb.chunks_exact_mut(3).zip(rgba.chunks_exact(4)) {
            d.copy_from_slice(&s[..3]);
        }
        wr.write_image_data(&rgb).expect("png data to memory");
    }
    drop(wr);
    out
}

pub struct RestoreImage {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

const MAX_PIXELS: u64 = 256 * 1024 * 1024 / 4;

pub fn png_decode(png: &[u8]) -> Option<RestoreImage> {
    const SIG: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    if png.len() < 8 || png[..8] != SIG {
        return None;
    }
    let (mut width, mut height, mut depth, mut color_type) = (0i32, 0i32, 0u32, -1i32);
    let (mut palette, mut trns): (Option<&[u8]>, Option<&[u8]>) = (None, None);
    let mut idat = Vec::new();
    let mut off = 8usize;
    let mut saw_header = false;
    while off + 12 <= png.len() {
        let len = i32::from_be_bytes(png[off..off + 4].try_into().unwrap());
        if len < 0 || off as i64 + 12 + len as i64 > png.len() as i64 {
            return None;
        }
        let len = len as usize;
        let ty = &png[off + 4..off + 8];
        let data = &png[off + 8..off + 8 + len];
        off += 12 + len;
        match ty {
            b"IHDR" => {
                if len < 13 {
                    return None;
                }
                width = i32::from_be_bytes(data[..4].try_into().unwrap());
                height = i32::from_be_bytes(data[4..8].try_into().unwrap());
                depth = data[8] as u32;
                color_type = data[9] as i32;
                if data[10] != 0 || data[11] != 0 || data[12] != 0 {
                    return None;
                }
                saw_header = true;
            }
            b"PLTE" => palette = Some(data),
            b"tRNS" => trns = Some(data),
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
    }
    if !saw_header || width <= 0 || height <= 0 || width as u64 * height as u64 > MAX_PIXELS {
        return None;
    }
    let channels: u32 = match color_type {
        0 => 1,
        2 => 3,
        3 => 1,
        4 => 2,
        6 => 4,
        _ => return None,
    };
    let ok_depth = match color_type {
        0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(depth, 1 | 2 | 4 | 8),
        _ => matches!(depth, 8 | 16),
    };
    if !ok_depth || (color_type == 3 && palette.is_none()) {
        return None;
    }
    let (w, h) = (width as usize, height as usize);
    let bits_pp = (channels * depth) as usize;
    let row_bytes = (w * bits_pp).div_ceil(8);
    let filter_bpp = (bits_pp / 8).max(1);
    let mut raw = vec![0u8; (row_bytes + 1) * h];
    let mut z = flate2::read::ZlibDecoder::new(&idat[..]);
    z.read_exact(&mut raw).ok()?;
    unfilter(&mut raw, row_bytes, h, filter_bpp)?;
    let max_sample = (1u32 << depth) - 1;
    let scale = |v: u32| -> u8 {
        match depth {
            8 => v as u8,
            16 => (v >> 8) as u8,
            _ => (v * 255 / max_sample) as u8,
        }
    };
    let be16 = |d: &[u8], o: usize| u16::from_be_bytes([d[o], d[o + 1]]) as u32;
    let mut bgra = vec![0u8; w * h * 4];
    for y in 0..h {
        let row = &raw[y * (row_bytes + 1) + 1..y * (row_bytes + 1) + 1 + row_bytes];
        let mut o = y * w * 4;
        for x in 0..w {
            let (r, g, b, mut a);
            match color_type {
                0 => {
                    let v = sample(row, x, depth);
                    let s = scale(v);
                    (r, g, b) = (s, s, s);
                    a = 255;
                    if let Some(t) = trns.filter(|t| t.len() >= 2) {
                        if v == be16(t, 0) {
                            a = 0;
                        }
                    }
                }
                2 => {
                    let (rv, gv, bv) = (sample(row, x * 3, depth), sample(row, x * 3 + 1, depth), sample(row, x * 3 + 2, depth));
                    (r, g, b) = (scale(rv), scale(gv), scale(bv));
                    a = 255;
                    if let Some(t) = trns.filter(|t| t.len() >= 6) {
                        if rv == be16(t, 0) && gv == be16(t, 2) && bv == be16(t, 4) {
                            a = 0;
                        }
                    }
                }
                3 => {
                    let i = sample(row, x, depth) as usize;
                    let p = palette.unwrap();
                    if i * 3 + 2 >= p.len() {
                        return None;
                    }
                    (r, g, b) = (p[i * 3], p[i * 3 + 1], p[i * 3 + 2]);
                    a = trns.filter(|t| i < t.len()).map(|t| t[i]).unwrap_or(255);
                }
                4 => {
                    let s = scale(sample(row, x * 2, depth));
                    (r, g, b) = (s, s, s);
                    a = scale(sample(row, x * 2 + 1, depth));
                }
                _ => {
                    r = scale(sample(row, x * 4, depth));
                    g = scale(sample(row, x * 4 + 1, depth));
                    b = scale(sample(row, x * 4 + 2, depth));
                    a = scale(sample(row, x * 4 + 3, depth));
                }
            }
            bgra[o] = b;
            bgra[o + 1] = g;
            bgra[o + 2] = r;
            bgra[o + 3] = a;
            o += 4;
        }
    }
    Some(RestoreImage { width: width as u32, height: height as u32, bgra })
}

fn sample(row: &[u8], idx: usize, depth: u32) -> u32 {
    match depth {
        8 => row[idx] as u32,
        16 => ((row[idx * 2] as u32) << 8) | row[idx * 2 + 1] as u32,
        _ => {
            let bit = idx * depth as usize;
            ((row[bit >> 3] as u32) >> (8 - depth as usize - (bit & 7))) & ((1 << depth) - 1)
        }
    }
}

fn unfilter(raw: &mut [u8], row_bytes: usize, height: usize, bpp: usize) -> Option<()> {
    let stride = row_bytes + 1;
    for y in 0..height {
        let start = y * stride;
        let filter = raw[start];
        for i in 0..row_bytes {
            let cur_i = start + 1 + i;
            let left = if i >= bpp { raw[cur_i - bpp] as i32 } else { 0 };
            let up = if y > 0 { raw[cur_i - stride] as i32 } else { 0 };
            let ul = if i >= bpp && y > 0 { raw[cur_i - stride - bpp] as i32 } else { 0 };
            let add = match filter {
                0 => 0,
                1 => left,
                2 => up,
                3 => (left + up) >> 1,
                4 => paeth(left, up, ul),
                _ => return None,
            };
            raw[cur_i] = raw[cur_i].wrapping_add(add as u8);
        }
    }
    Some(())
}

fn paeth(a: i32, b: i32, c: i32) -> i32 {
    let p = a + b - c;
    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

pub fn to_packed_dib(img: &RestoreImage) -> Vec<u8> {
    let stride = img.width as usize * 4;
    let size = stride * img.height as usize;
    let mut dib = vec![0u8; 40 + size];
    dib[0..4].copy_from_slice(&40i32.to_le_bytes());
    dib[4..8].copy_from_slice(&(img.width as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(img.height as i32).to_le_bytes());
    dib[12..14].copy_from_slice(&1i16.to_le_bytes());
    dib[14..16].copy_from_slice(&32i16.to_le_bytes());
    dib[20..24].copy_from_slice(&(size as i32).to_le_bytes());
    dib[24..28].copy_from_slice(&3780i32.to_le_bytes());
    dib[28..32].copy_from_slice(&3780i32.to_le_bytes());
    let h = img.height as usize;
    for y in 0..h {
        let dst = 40 + (h - 1 - y) * stride;
        dib[dst..dst + stride].copy_from_slice(&img.bgra[y * stride..y * stride + stride]);
    }
    dib
}

fn dib_header(dib: &mut [u8], width: u32, height: u32, size: usize) {
    dib[0..4].copy_from_slice(&40i32.to_le_bytes());
    dib[4..8].copy_from_slice(&(width as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(height as i32).to_le_bytes());
    dib[12..14].copy_from_slice(&1i16.to_le_bytes());
    dib[14..16].copy_from_slice(&32i16.to_le_bytes());
    dib[20..24].copy_from_slice(&(size as i32).to_le_bytes());
    dib[24..28].copy_from_slice(&3780i32.to_le_bytes());
    dib[28..32].copy_from_slice(&3780i32.to_le_bytes());
}

fn paeth_u8(a: u8, b: u8, c: u8) -> u8 {
    let (a16, b16, c16) = (a as i16, b as i16, c as i16);
    let pa = (b16 - c16).abs();
    let pb = (a16 - c16).abs();
    let pc = (a16 + b16 - 2 * c16).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn unfilter_pixels<const N: usize>(filter: u8, cur: &mut [u8], prev: &[u8]) -> Option<()> {
    let (mut a, mut c) = ([0u8; N], [0u8; N]);
    let pairs = cur.chunks_exact_mut(N).zip(prev.chunks_exact(N));
    match filter {
        0 => {}
        1 => {
            for (cp, _) in pairs {
                for k in 0..N {
                    cp[k] = cp[k].wrapping_add(a[k]);
                    a[k] = cp[k];
                }
            }
        }
        2 => {
            for (x, p) in cur.iter_mut().zip(prev) {
                *x = x.wrapping_add(*p);
            }
        }
        3 => {
            for (cp, pp) in pairs {
                for k in 0..N {
                    cp[k] = cp[k].wrapping_add(((a[k] as u16 + pp[k] as u16) >> 1) as u8);
                    a[k] = cp[k];
                }
            }
        }
        4 => {
            for (cp, pp) in pairs {
                for k in 0..N {
                    cp[k] = cp[k].wrapping_add(paeth_u8(a[k], pp[k], c[k]));
                    a[k] = cp[k];
                    c[k] = pp[k];
                }
            }
        }
        _ => return None,
    }
    Some(())
}

fn swizzle_row(ch: usize, src: &[u8], dst: &mut [u8]) {
    if ch == 4 {
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
        }
    } else {
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(3)) {
            d.copy_from_slice(&[s[2], s[1], s[0], 255]);
        }
    }
}

// the png crate's unfilter is vectorised: about 40% faster than ours on filtered 12 MP photos
fn png_rows_to_dib(png: &[u8], ch: usize, w: usize, h: usize, bits: &mut [u8]) -> Option<()> {
    let mut d = png::Decoder::new_with_limits(std::io::Cursor::new(png), png::Limits { bytes: 1 << 30 });
    d.ignore_checksums(true);
    d.set_transformations(png::Transformations::IDENTITY);
    let mut r = d.read_info().ok()?;
    let i = r.info();
    let want = if ch == 4 { png::ColorType::Rgba } else { png::ColorType::Rgb };
    if (i.width as usize, i.height as usize, i.color_type, i.bit_depth, i.interlaced) != (w, h, want, png::BitDepth::Eight, false) {
        return None;
    }
    let mut row = vec![0u8; w * ch];
    let stride = w * 4;
    for y in 0..h {
        r.read_row(&mut row).ok()??;
        swizzle_row(ch, &row, &mut bits[(h - 1 - y) * stride..(h - y) * stride]);
    }
    Some(())
}

/// Same bytes as `to_packed_dib(&png_decode(png)?)`, with a fast path for 8-bit RGB and RGBA.
pub fn png_to_dib(png: &[u8]) -> Option<Vec<u8>> {
    const SIG: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    if png.len() < 8 || png[..8] != SIG {
        return None;
    }
    let mut ihdr: Option<&[u8]> = None;
    let mut idat: Vec<&[u8]> = Vec::new();
    let mut simple = true;
    let mut off = 8usize;
    while off + 12 <= png.len() {
        let len = u32::from_be_bytes(png[off..off + 4].try_into().unwrap()) as usize;
        if len > i32::MAX as usize || off + 12 + len > png.len() {
            return None;
        }
        let ty = &png[off + 4..off + 8];
        let data = &png[off + 8..off + 8 + len];
        off += 12 + len;
        match ty {
            b"IHDR" if ihdr.is_none() && len >= 13 => ihdr = Some(data),
            b"IHDR" => simple = false,
            b"tRNS" | b"PLTE" => simple = false,
            b"IDAT" => idat.push(data),
            b"IEND" => break,
            _ => {}
        }
    }
    let h = ihdr?;
    let width = i32::from_be_bytes(h[..4].try_into().unwrap());
    let height = i32::from_be_bytes(h[4..8].try_into().unwrap());
    let ch = match (h[8], h[9]) {
        (8, 2) => 3,
        (8, 6) => 4,
        _ => 0,
    };
    if !simple || ch == 0 || h[10] != 0 || h[11] != 0 || h[12] != 0 {
        return png_decode(png).map(|i| to_packed_dib(&i));
    }
    if width <= 0 || height <= 0 || width as u64 * height as u64 > MAX_PIXELS {
        return None;
    }
    let (w, hh) = (width as usize, height as usize);
    let row_bytes = w * ch;
    let stride = w * 4;
    let size = stride * hh;
    let mut dib = vec![0u8; 40 + size];
    dib_header(&mut dib, width as u32, height as u32, size);
    if png_rows_to_dib(png, ch, w, hh, &mut dib[40..]).is_some() {
        return Some(dib);
    }
    // what the png crate refuses: zlib-rs inflate plus our unfilter
    let joined;
    let input: &[u8] = match idat.as_slice() {
        [one] => one,
        parts => {
            joined = parts.concat();
            &joined
        }
    };
    let rb = row_bytes + 1;
    let mut raw = vec![0u8; rb * hh];
    let (out, rc) = zlib_rs::decompress_slice(&mut raw, input, zlib_rs::InflateConfig::default());
    if out.len() != rb * hh || !matches!(rc, zlib_rs::ReturnCode::Ok | zlib_rs::ReturnCode::BufError) {
        return None;
    }
    let zero = vec![0u8; row_bytes];
    for y in 0..hh {
        let (done, rest) = raw.split_at_mut(y * rb);
        let prev = if y == 0 { &zero[..] } else { &done[(y - 1) * rb + 1..] };
        let (f, row) = rest[..rb].split_first_mut().unwrap();
        if ch == 4 {
            unfilter_pixels::<4>(*f, row, prev)?
        } else {
            unfilter_pixels::<3>(*f, row, prev)?
        };
        swizzle_row(ch, row, &mut dib[40 + (hh - 1 - y) * stride..40 + (hh - y) * stride]);
    }
    Some(dib)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn filtered_png(w: usize, h: usize, color_type: u8, ch: usize, px: impl Fn(usize, usize, usize) -> u8) -> Vec<u8> {
        let rows: Vec<Vec<u8>> = (0..h).map(|y| (0..w * ch).map(|i| px(i / ch, y, i % ch)).collect()).collect();
        let mut raw = Vec::new();
        for y in 0..h {
            let f = (y % 5) as u8;
            raw.push(f);
            let zero = vec![0u8; w * ch];
            let prev = if y > 0 { &rows[y - 1] } else { &zero };
            let cur = &rows[y];
            for i in 0..w * ch {
                let a = if i >= ch { cur[i - ch] as i32 } else { 0 };
                let b = prev[i] as i32;
                let c = if i >= ch { prev[i - ch] as i32 } else { 0 };
                let pred = match f {
                    0 => 0,
                    1 => a,
                    2 => b,
                    3 => (a + b) >> 1,
                    _ => paeth(a, b, c),
                };
                raw.push((cur[i] as i32 - pred) as u8);
            }
        }
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(&raw).unwrap();
        let idat = z.finish().unwrap();
        let mut png = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = [0u8; 13];
        ihdr[..4].copy_from_slice(&(w as i32).to_be_bytes());
        ihdr[4..8].copy_from_slice(&(h as i32).to_be_bytes());
        ihdr[8] = 8;
        ihdr[9] = color_type;
        chunk(&mut png, b"IHDR", &ihdr);
        for part in idat.chunks(97) {
            chunk(&mut png, b"IDAT", part);
        }
        chunk(&mut png, b"IEND", &[]);
        png
    }

    #[test]
    fn png_to_dib_matches_the_general_decoder() {
        let px = |x: usize, y: usize, c: usize| ((x * 31 + y * 17 + c * 101) ^ (x * y)) as u8;
        for (ct, ch) in [(2u8, 3usize), (6, 4), (0, 1), (4, 2)] {
            for (w, h) in [(1, 1), (7, 11), (64, 33)] {
                let png = filtered_png(w, h, ct, ch, px);
                let want = to_packed_dib(&png_decode(&png).unwrap());
                assert_eq!(png_to_dib(&png).unwrap(), want, "colour type {ct}, {w}x{h}");
            }
        }
        // the png crate path takes these, not the fallback
        let png = filtered_png(64, 33, 6, 4, px);
        assert!(png_rows_to_dib(&png, 4, 64, 33, &mut vec![0u8; 64 * 33 * 4]).is_some());
        let png = filtered_png(8, 8, 2, 3, px);
        for cut in [0, 8, 20, png.len() / 2, png.len() - 13] {
            assert!(png_to_dib(&png[..cut]).is_none(), "cut at {cut}");
        }
    }

    #[test]
    fn png_dib_round_trip_keeps_pixels() {
        let (w, h) = (5u32, 3u32);
        let mut rgba = Vec::new();
        for i in 0..(w * h) {
            rgba.extend_from_slice(&[(i * 13) as u8, (i * 7) as u8, (i * 3) as u8, if i % 2 == 0 { 255 } else { 128 }]);
        }
        let png = png_encode(&rgba, w, h, true);
        let img = png_decode(&png).unwrap();
        let dib = to_packed_dib(&img);
        let (back, bw, bh, alpha) = decode_dib(&dib).unwrap();
        assert_eq!((bw, bh, alpha), (w, h, true));
        assert_eq!(back, rgba);
    }

    #[test]
    fn opaque_32bit_dib_drops_alpha() {
        let img = RestoreImage { width: 2, height: 2, bgra: vec![1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0] };
        let (px, _, _, alpha) = decode_dib(&to_packed_dib(&img)).unwrap();
        assert!(!alpha);
        assert_eq!(px[3], 255);
    }

    #[test]
    fn crc_matches_reference() {
        assert_eq!(crc32(b"IEND", 0), 0xAE426082);
        assert_eq!(crc32(b"END", crc32(b"I", 0)), 0xAE426082);
    }

    // a DIB of `bpp` bits with optional masks after a 40-byte header; `alpha` picks byte 3
    fn dib(w: usize, h: usize, bpp: u16, masks: Option<[u32; 4]>, top_down: bool, alpha: impl Fn(usize) -> u8) -> Vec<u8> {
        let stride = (w * bpp as usize).div_ceil(32) * 4;
        let mut d = vec![0u8; 40];
        d[0..4].copy_from_slice(&40i32.to_le_bytes());
        d[4..8].copy_from_slice(&(w as i32).to_le_bytes());
        d[8..12].copy_from_slice(&(if top_down { -(h as i32) } else { h as i32 }).to_le_bytes());
        d[12] = 1;
        d[14..16].copy_from_slice(&bpp.to_le_bytes());
        if let Some(m) = masks {
            d[16] = if m[3] != 0 { 6 } else { 3 };
            for v in m.iter().take(if m[3] != 0 { 4 } else { 3 }) {
                d.extend_from_slice(&v.to_le_bytes());
            }
        }
        for i in 0..h * stride {
            let (x, y) = ((i % stride) / (bpp as usize / 8), i / stride);
            let b = if (i % stride) % (bpp as usize / 8) == 3 { alpha(y * w + x) } else { (i * 37 + y * 11) as u8 };
            d.push(b);
        }
        d
    }

    // the per-pixel rules the fast path must keep
    fn reference(d: &[u8], w: usize, h: usize, bpp: usize, top_down: bool, off: usize, opaque: bool) -> Vec<u8> {
        let stride = (w * bpp).div_ceil(32) * 4;
        let mut out = Vec::new();
        for y in 0..h {
            let r = if top_down { y } else { h - 1 - y };
            for x in 0..w {
                let p = &d[off + r * stride + x * bpp / 8..];
                out.extend_from_slice(&[p[2], p[1], p[0], if bpp == 24 || opaque { 255 } else { p[3] }]);
            }
        }
        out
    }

    #[test]
    fn decode_dib_fast_path_matches_the_pixel_rules() {
        let std3 = Some([0xFF_0000, 0xFF00, 0xFF, 0]);
        let std4 = Some([0xFF_0000, 0xFF00, 0xFF, 0xFF00_0000]);
        for (w, h) in [(1, 1), (3, 2), (17, 5)] {
            for top_down in [false, true] {
                let d = dib(w, h, 24, None, top_down, |_| 0);
                let (px, ..) = decode_dib(&d).unwrap();
                assert_eq!(px, reference(&d, w, h, 24, top_down, 40, true));
                for (masks, off) in [(None, 40), (std3, 52), (std4, 56)] {
                    for kind in 0..3 {
                        let a = |i: usize| match kind {
                            0 => 0,
                            1 => 255,
                            _ => (i * 50) as u8,
                        };
                        let d = dib(w, h, 32, masks, top_down, a);
                        let (px, _, _, alpha) = decode_dib(&d).unwrap();
                        let opaque = masks == std3 || (0..w * h).all(|i| a(i) == 0);
                        assert_eq!(px, reference(&d, w, h, 32, top_down, off, opaque), "{w}x{h} {masks:?} kind {kind}");
                        let want_alpha = !opaque && px.chunks_exact(4).any(|p| p[3] != 255);
                        assert_eq!(alpha, want_alpha, "{w}x{h} {masks:?} kind {kind}");
                    }
                }
            }
        }
    }
}
