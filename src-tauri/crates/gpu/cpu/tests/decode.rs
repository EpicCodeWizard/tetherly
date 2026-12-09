//! CPU decode of the camera recordings against the GPU decoders: every picture's NV12 MD5 must
//! equal the D3D11VA one in tests/data/*.gpu.md5 (D3D11VA and NVDEC agree bit for bit; made with
//! `ffmpeg -hwaccel d3d11va -hwaccel_output_format d3d11 -i X -vf hwdownload,format=nv12 -f framemd5`).
//! Also checks zero frame delay: each access unit's picture comes out of its own decode call.

use gpu_cpu::{annexb, color, Codec, DecodeOptions, Decoder};
use md5::{Digest, Md5};
use std::path::PathBuf;

fn data(name: &str) -> Option<Vec<u8>> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/camera").join(name);
    std::fs::read(&p).ok()
}

fn reference(name: &str) -> Vec<String> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data").join(format!("{name}.gpu.md5"));
    std::fs::read_to_string(p).unwrap().lines().map(|l| l.trim().to_string()).collect()
}

fn check(name: &str, codec: Codec, threads: u32) {
    let Some(es) = data(name) else {
        eprintln!("{name} missing: skipped");
        return;
    };
    let want = reference(name);
    let aus = annexb::access_units(codec, &es);
    assert_eq!(aus.len(), want.len(), "access units in {name}");
    let mut d = Decoder::new(codec, DecodeOptions { threads, ..Default::default() }).unwrap();
    let mut nv12 = Vec::new();
    let mut bad = Vec::new();
    for (i, au) in aus.iter().enumerate() {
        let f = d.decode(au, i as i64).unwrap().unwrap_or_else(|| panic!("{name}: no picture for AU {i} (frame delay)"));
        assert_eq!(f.pts(), i as i64, "{name}: pictures out of order");
        assert!(!f.corrupt(), "{name}: AU {i} concealed");
        let p = f.planes();
        let (w, h) = (p.width as usize, p.height as usize);
        nv12.resize(w * h * 3 / 2, 0);
        let (y, uv) = nv12.split_at_mut(w * h);
        color::i420_to_nv12(&p, y, w, uv, w);
        let got = format!("{:x}", Md5::digest(&nv12));
        if got != want[i] {
            bad.push(i);
        }
    }
    assert_eq!(d.delay(), 0, "{name}: decoder reports reordering delay");
    assert!(d.receive().unwrap().is_none(), "{name}: pictures left queued");
    assert!(bad.is_empty(), "{name} ({threads} threads): {} of {} pictures differ from the GPU, first {:?}", bad.len(), want.len(), &bad[..bad.len().min(8)]);
}

#[test]
fn h264_matches_gpu_single_thread() {
    check("1080p60_4slice_aud.h264", Codec::H264, 1);
}

#[test]
fn h264_matches_gpu_slice_threads() {
    check("1080p60_4slice_aud.h264", Codec::H264, 4);
}

#[test]
fn hevc_matches_gpu() {
    check("1080p60_hevc_aud.hevc", Codec::Hevc, 1);
}

#[test]
fn hevc_matches_gpu_threads() {
    check("1080p60_hevc_aud.hevc", Codec::Hevc, 4);
}

#[test]
fn frames_outlive_the_next_decode() {
    let Some(es) = data("1080p60_4slice_aud.h264") else { return };
    let aus = annexb::access_units(Codec::H264, &es);
    let mut d = Decoder::new(Codec::H264, DecodeOptions::default()).unwrap();
    let first = d.decode(aus[0], 0).unwrap().unwrap();
    let h0 = first.planes().hash();
    let owned = first.take();
    for (i, au) in aus.iter().enumerate().take(30).skip(1) {
        d.decode(au, i as i64).unwrap().unwrap();
    }
    // another thread can hold it while decode goes on
    let h1 = std::thread::spawn(move || owned.planes().hash()).join().unwrap();
    assert_eq!(h0, h1);
}

#[test]
fn garbage_does_not_crash() {
    let mut d = Decoder::new(Codec::H264, DecodeOptions::default()).unwrap();
    let mut x = 0x1234_5678u32;
    for i in 0..200 {
        let mut b = vec![0, 0, 0, 1];
        for _ in 0..(i * 37 % 4000) {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            b.push(x as u8);
        }
        let _ = d.decode(&b, i as i64);
    }
    let mut h = Decoder::new(Codec::Hevc, DecodeOptions::default()).unwrap();
    for i in 0..200 {
        let b: Vec<u8> = [0u8, 0, 1].iter().copied().chain((0..i * 13).map(|k| (k * 31 + i) as u8)).collect();
        let _ = h.decode(&b, i as i64);
    }
}
