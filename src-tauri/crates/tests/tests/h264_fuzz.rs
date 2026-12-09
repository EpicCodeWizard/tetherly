//! Random and mutated input through the public API: nothing may panic or read out of bounds.
//! Runs in `cargo test`; H264_FUZZ_ITERS raises the iteration count.

use common::Unit;
use tetherly_tests::h264::common;
use h264_config::{DxvaPicParamsH264, DxvaQmatrixH264, DxvaSliceH264Short, MAX_SLICES, Parser};

/// The NVDEC parameters for `p`, as the decoders build them.
fn cuvid(p: &h264_config::Picture) -> Box<gpu_nvidia::cuvid::CuvidPicParams> {
    let mut c = Box::<gpu_nvidia::cuvid::CuvidPicParams>::default();
    gpu_nvidia::cuvid::fill(&mut c, p);
    c
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
}

fn iters(default: usize) -> usize {
    std::env::var("H264_FUZZ_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Touches every output so a bad pointer or length shows up.
fn consume(p: &h264_config::Picture) {
    let c = &*cuvid(p);
    assert!(c.nNumSlices as usize <= MAX_SLICES);
    assert_eq!(c.nBitstreamDataLen as usize, p.bitstream.len());
    assert_eq!(c.pBitstreamData, p.bitstream.as_ptr());
    let offs = unsafe { std::slice::from_raw_parts(c.pSliceDataOffsets, c.nNumSlices as usize) };
    for (o, s) in offs.iter().zip(p.slices) {
        assert_eq!(*o, s.offset);
        assert!((s.offset + s.len) as usize <= p.bitstream.len());
        assert_eq!(&p.bitstream[s.offset as usize..s.offset as usize + 3], &[0, 0, 1]);
    }
    let mut pp = DxvaPicParamsH264::default();
    let mut qm = DxvaQmatrixH264::default();
    let mut sl = [DxvaSliceH264Short::default(); MAX_SLICES];
    assert_eq!(p.fill_dxva(1, &mut pp, &mut qm, &mut sl), Some(p.slices.len()));
}

fn feed(parser: &mut Parser, data: &[u8], avcc: bool) {
    let mut d = data.to_vec();
    let r = if avcc { parser.parse_avcc(&mut d) } else { parser.parse_annexb(data) };
    if let Ok(Some(p)) = r {
        consume(&p);
    }
}

fn mutate(r: &mut Rng, src: &[u8]) -> Vec<u8> {
    let mut v = src.to_vec();
    let n = 1 + r.below(8);
    for _ in 0..n {
        if v.is_empty() {
            v.push(r.next() as u8);
            continue;
        }
        let i = r.below(v.len());
        match r.below(6) {
            0 => v[i] ^= 1 << r.below(8),
            1 => v[i] = r.next() as u8,
            2 => v.truncate(i),
            3 => {
                let len = r.below(16).min(v.len() - i);
                v.drain(i..i + len);
            }
            4 => {
                let b = r.next() as u8;
                v.insert(i, b);
            }
            _ => {
                v.splice(i..i, [0u8, 0, 1]);
            }
        }
    }
    v
}

#[test]
fn random_bytes_never_panic() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    let mut p = Parser::new();
    for _ in 0..iters(20_000) {
        let len = r.below(300);
        let mut v: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
        if len > 8 && r.below(2) == 0 {
            v[..4].copy_from_slice(&[0, 0, 0, 1]);
            v[4] = [0x67, 0x68, 0x65, 0x41, 0x01, 0x09, 0x06][r.below(7)];
        }
        let _ = p.put_params(&v);
        let _ = p.put_avcc_config(&v);
        feed(&mut p, &v, false);
        feed(&mut p, &v, true);
        if r.below(50) == 0 {
            p.reset();
        }
        if r.below(100) == 0 {
            p.set_num_surfaces(r.below(70) as u32);
        }
        let starts: Vec<u32> = (0..r.below(5)).map(|_| r.below(len + 4) as u32).collect();
        let _ = p.parse_annexb_with_starts(&v, &starts);
    }
}

#[test]
fn mutated_real_streams_never_panic() {
    let mut r = Rng(0xD1B5_4A32_D192_ED03);
    let streams = common::all_streams();
    if streams.is_empty() {
        eprintln!("no test streams: mutation fuzz skipped");
        return;
    }
    let budget = iters(4_000);
    for (name, units) in &streams {
        let mut p = Parser::new();
        let mut done = 0;
        // in order, so the parser has real state
        for (k, u) in units.iter().enumerate().cycle().take(budget.max(units.len())) {
            let mutate_this = r.below(4) == 0 || k < 3;
            match u {
                Unit::Params(b) => {
                    let b = if mutate_this && r.below(3) == 0 { mutate(&mut r, b) } else { b.clone() };
                    let _ = p.put_params(&b);
                }
                Unit::Picture(b) => {
                    let b = if mutate_this { mutate(&mut r, b) } else { b.clone() };
                    feed(&mut p, &b, false);
                }
                Unit::PictureAvcc(b) => {
                    let b = if mutate_this { mutate(&mut r, b) } else { b.clone() };
                    feed(&mut p, &b, true);
                }
            }
            done += 1;
        }
        eprintln!("{name}: {done} units, about a quarter mutated");
    }
}

#[test]
fn rejects_are_sticky_until_idr() {
    let Some(units) = common::camera_units() else { return };
    let mut p = Parser::new();
    let Unit::Picture(idr) = &units[0] else { panic!() };
    assert!(p.parse_annexb(idr).unwrap().unwrap().info.idr);
    let bad = [0u8, 0, 0, 1, 0x41, 0, 0, 0, 0, 0x80];
    assert!(p.parse_annexb(&bad).is_err());
    let Unit::Picture(pf) = &units[1] else { panic!() };
    let e = p.parse_annexb(pf).err().unwrap();
    assert_eq!(e.kind, h264_config::RejectKind::NeedIdr);
    assert!(p.parse_annexb(idr).unwrap().is_some());
    assert!(p.parse_annexb(pf).unwrap().is_some());
}
