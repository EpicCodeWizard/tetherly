//! Compares our CUVIDPICPARAMS field by field with NVIDIA's CUVID parser (nvcuvid.dll, CPU only)
//! on the test streams. Skips without the DLL; `-- --nocapture` prints the report.

#![cfg(windows)]
#![allow(non_snake_case, clippy::upper_case_acronyms)]

use common::Unit;
use gpu_nvidia::cuvid::CuvidPicParams;
use h264_config::Parser;
use tetherly_tests::h264::common;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::time::Instant;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct CUVIDEOFORMAT {
    codec: i32,
    frame_rate_num: u32,
    frame_rate_den: u32,
    progressive_sequence: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    min_num_decode_surfaces: u8,
    coded_width: u32,
    coded_height: u32,
    display_left: i32,
    display_top: i32,
    display_right: i32,
    display_bottom: i32,
    chroma_format: i32,
    bitrate: u32,
    dar_x: i32,
    dar_y: i32,
    vsd_bits: u8,
    colour_primaries: u8,
    transfer_characteristics: u8,
    matrix_coefficients: u8,
    seqhdr_data_length: u32,
}

#[repr(C)]
struct CUVIDSOURCEDATAPACKET {
    flags: u32,
    payload_size: u32,
    payload: *const u8,
    timestamp: i64,
}

type SeqCb = unsafe extern "system" fn(*mut c_void, *mut CUVIDEOFORMAT) -> i32;
type DecCb = unsafe extern "system" fn(*mut c_void, *mut CuvidPicParams) -> i32;
type DispCb = unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32;

#[repr(C)]
struct CUVIDPARSERPARAMS {
    CodecType: i32,
    ulMaxNumDecodeSurfaces: u32,
    ulClockRate: u32,
    ulErrorThreshold: u32,
    ulMaxDisplayDelay: u32,
    bits: u32,
    uReserved1: [u32; 4],
    pUserData: *mut c_void,
    pfnSequenceCallback: Option<SeqCb>,
    pfnDecodePicture: Option<DecCb>,
    pfnDisplayPicture: Option<DispCb>,
    pfnGetOperatingPoint: *mut c_void,
    pfnGetSEIMsg: *mut c_void,
    pvReserved2: [*mut c_void; 5],
    pExtVideoInfo: *mut c_void,
}

const CUVID_PKT_TIMESTAMP: u32 = 2;
const CUVID_PKT_ENDOFPICTURE: u32 = 8;

struct Captured {
    pp: CuvidPicParams,
    bitstream: Vec<u8>,
    offsets: Vec<u32>,
}

#[derive(Default)]
struct Sink {
    formats: Vec<CUVIDEOFORMAT>,
    pics: Vec<Captured>,
    surfaces: u32,
}

unsafe extern "system" fn on_seq(u: *mut c_void, f: *mut CUVIDEOFORMAT) -> i32 {
    let s = unsafe { &mut *(u as *mut Sink) };
    let f = unsafe { *f };
    s.formats.push(f);
    // min + 4, as the camera and the mirror do
    s.surfaces = f.min_num_decode_surfaces as u32 + 4;
    s.surfaces as i32
}

unsafe extern "system" fn on_dec(u: *mut c_void, p: *mut CuvidPicParams) -> i32 {
    let s = unsafe { &mut *(u as *mut Sink) };
    let pp = unsafe { *p };
    let bitstream = unsafe { std::slice::from_raw_parts(pp.pBitstreamData, pp.nBitstreamDataLen as usize) }.to_vec();
    let offsets = unsafe { std::slice::from_raw_parts(pp.pSliceDataOffsets, pp.nNumSlices as usize) }.to_vec();
    s.pics.push(Captured { pp, bitstream, offsets });
    1
}

unsafe extern "system" fn on_disp(_: *mut c_void, _: *mut c_void) -> i32 {
    1
}

struct Cuvid {
    _lib: libloading::Library,
    parse: unsafe extern "system" fn(*mut c_void, *mut CUVIDSOURCEDATAPACKET) -> i32,
    destroy: unsafe extern "system" fn(*mut c_void) -> i32,
    parser: *mut c_void,
    sink: Box<Sink>,
}

impl Cuvid {
    fn open() -> Option<Cuvid> {
        let sys = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
        let lib = unsafe { libloading::Library::new(format!("{sys}\\System32\\nvcuvid.dll")) }.ok()?;
        unsafe {
            let create: libloading::Symbol<unsafe extern "system" fn(*mut *mut c_void, *mut CUVIDPARSERPARAMS) -> i32> =
                lib.get(b"cuvidCreateVideoParser\0").ok()?;
            let parse = *lib.get(b"cuvidParseVideoData\0").ok()?;
            let destroy = *lib.get(b"cuvidDestroyVideoParser\0").ok()?;
            let mut sink = Box::<Sink>::default();
            let mut pp: CUVIDPARSERPARAMS = std::mem::zeroed();
            pp.CodecType = 4; // H.264
            pp.ulMaxNumDecodeSurfaces = 1;
            pp.ulMaxDisplayDelay = 0;
            pp.ulClockRate = 10_000_000;
            pp.ulErrorThreshold = 100;
            pp.pUserData = &mut *sink as *mut Sink as *mut c_void;
            pp.pfnSequenceCallback = Some(on_seq);
            pp.pfnDecodePicture = Some(on_dec);
            pp.pfnDisplayPicture = Some(on_disp);
            let mut parser = std::ptr::null_mut();
            if create(&mut parser, &mut pp) != 0 || parser.is_null() {
                return None;
            }
            Some(Cuvid { parse, destroy, parser, sink, _lib: lib })
        }
    }

    fn feed(&mut self, data: &[u8], eop: bool) -> bool {
        let mut pkt = CUVIDSOURCEDATAPACKET {
            flags: if eop { CUVID_PKT_ENDOFPICTURE | CUVID_PKT_TIMESTAMP } else { 0 },
            payload_size: data.len() as u32,
            payload: data.as_ptr(),
            timestamp: 0,
        };
        unsafe { (self.parse)(self.parser, &mut pkt) == 0 }
    }
}

impl Drop for Cuvid {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.parser) };
    }
}

#[derive(Default)]
struct Tally {
    fields: BTreeMap<&'static str, (u64, u64, String)>,
}

impl Tally {
    fn check<T: PartialEq + std::fmt::Debug>(&mut self, name: &'static str, frame: usize, cuvid: T, ours: T) {
        let e = self.fields.entry(name).or_default();
        e.1 += 1;
        if cuvid == ours {
            e.0 += 1;
        } else if e.2.is_empty() {
            e.2 = format!("first mismatch at picture {frame}: cuvid {cuvid:?}, ours {ours:?}");
        }
    }
}

fn trim_zeros(mut s: &[u8]) -> &[u8] {
    while let [rest @ .., 0] = s {
        s = rest;
    }
    s
}

fn compare_picture(t: &mut Tally, k: usize, c: &Captured, o: &h264_config::Picture) {
    let a = &c.pp;
    let mut ours = Box::<CuvidPicParams>::default();
    gpu_nvidia::cuvid::fill(&mut ours, o);
    let b = &*ours;
    macro_rules! f {
        ($($n:ident),*) => { $( t.check(stringify!($n), k, a.$n, b.$n); )* };
    }
    macro_rules! h {
        ($($n:ident),*) => { $( t.check(concat!("h264.", stringify!($n)), k, a.h264.$n, b.h264.$n); )* };
    }
    f!(PicWidthInMbs, FrameHeightInMbs, CurrPicIdx, field_pic_flag, bottom_field_flag, second_field, nNumSlices, ref_pic_flag, intra_pic_flag);
    h!(
        log2_max_frame_num_minus4,
        pic_order_cnt_type,
        log2_max_pic_order_cnt_lsb_minus4,
        delta_pic_order_always_zero_flag,
        frame_mbs_only_flag,
        direct_8x8_inference_flag,
        num_ref_frames,
        residual_colour_transform_flag,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
        qpprime_y_zero_transform_bypass_flag,
        entropy_coding_mode_flag,
        pic_order_present_flag,
        num_ref_idx_l0_active_minus1,
        num_ref_idx_l1_active_minus1,
        weighted_pred_flag,
        weighted_bipred_idc,
        pic_init_qp_minus26,
        deblocking_filter_control_present_flag,
        redundant_pic_cnt_present_flag,
        transform_8x8_mode_flag,
        MbaffFrameFlag,
        constrained_intra_pred_flag,
        chroma_qp_index_offset,
        second_chroma_qp_index_offset,
        ref_pic_flag,
        frame_num,
        CurrFieldOrderCnt,
        WeightScale4x4,
        WeightScale8x8,
        fmo_aso_enable,
        num_slice_groups_minus1,
        slice_group_map_type,
        pic_init_qs_minus26,
        slice_group_change_rate_minus1,
        fmo_slice_group_map_addr,
        mb_adaptive_frame_field_flag_bits,
        Reserved
    );
    t.check("h264.dpb (all 16 entries, in order)", k, a.h264.dpb, b.h264.dpb);
    let key = |e: &gpu_nvidia::cuvid::CuvidH264DpbEntry| (e.PicIdx, e.FrameIdx, e.is_long_term, e.not_existing, e.used_for_reference, e.FieldOrderCnt);
    let mut sa: Vec<_> = a.h264.dpb.iter().filter(|e| e.used_for_reference != 0).map(key).collect();
    let mut sb: Vec<_> = b.h264.dpb.iter().filter(|e| e.used_for_reference != 0).map(key).collect();
    sa.sort();
    sb.sort();
    t.check("h264.dpb (used entries as a set)", k, sa, sb);
    let mut pp = h264_config::DxvaPicParamsH264::default();
    let mut qm = h264_config::DxvaQmatrixH264::default();
    let mut sl = [h264_config::DxvaSliceH264Short::default(); h264_config::MAX_SLICES];
    o.fill_dxva(1, &mut pp, &mut qm, &mut sl).expect("slices fit");
    let mut sd: Vec<_> = (0..16)
        .filter(|&j| (pp.UsedForReferenceFlags >> (2 * j)) & 3 != 0)
        .map(|j| {
            let nonex = pp.NonExistingFrameFlags & (1 << j) != 0;
            let e = pp.RefFrameList[j];
            (if nonex { -1 } else { (e & 0x7F) as i32 }, pp.FrameNumList[j] as i32, (e >> 7) as i32, nonex as i32, pp.FieldOrderCntList[j])
        })
        .collect();
    let mut sc: Vec<_> = a
        .h264
        .dpb
        .iter()
        .filter(|e| e.used_for_reference != 0)
        .map(|e| (if e.not_existing != 0 { -1 } else { e.PicIdx }, e.FrameIdx, e.is_long_term, e.not_existing, e.FieldOrderCnt))
        .collect();
    sd.sort();
    sc.sort();
    t.check("dxva reference frames (as a set)", k, sc, sd);
    // CUVID copies each slice behind a start code into its own buffer
    let n = c.offsets.len();
    let mut same = n == o.slices.len();
    if same {
        for i in 0..n {
            let s = c.offsets[i] as usize;
            let e = if i + 1 < n { c.offsets[i + 1] as usize } else { c.bitstream.len() };
            let theirs = c.bitstream.get(s..e).map(trim_zeros).unwrap_or(&[]);
            let sp = o.slices[i];
            let ours = &o.bitstream[sp.offset as usize..(sp.offset + sp.len) as usize];
            let strip = |x: &[u8]| -> Vec<u8> {
                let mut x = x;
                while x.first() == Some(&0) {
                    x = &x[1..];
                }
                x.to_vec()
            };
            if strip(theirs) != strip(ours) {
                same = false;
            }
        }
    }
    t.check("slice bytes (each slice: start code + NAL)", k, true, same);
    t.check("nBitstreamDataLen", k, a.nBitstreamDataLen, b.nBitstreamDataLen);
    t.check("pSliceDataOffsets values", k, c.offsets.clone(), o.slices.iter().map(|s| s.offset).collect::<Vec<_>>());
}

fn compare_format(t: &mut Tally, k: usize, f: &CUVIDEOFORMAT, s: &h264_config::SequenceInfo) {
    t.check("format.coded_width", k, f.coded_width, s.coded_width);
    t.check("format.coded_height", k, f.coded_height, s.coded_height);
    t.check(
        "format.display_area",
        k,
        (f.display_left, f.display_top, f.display_right, f.display_bottom),
        (s.display_left as i32, s.display_top as i32, s.display_right as i32, s.display_bottom as i32),
    );
    t.check("format.min_num_decode_surfaces", k, f.min_num_decode_surfaces as u32, s.min_num_decode_surfaces);
    t.check("format.progressive_sequence", k, f.progressive_sequence != 0, s.progressive_sequence);
    t.check("format.bit_depth", k, (f.bit_depth_luma_minus8, f.bit_depth_chroma_minus8), (s.bit_depth_luma_minus8, s.bit_depth_chroma_minus8));
    t.check("format.chroma_format", k, f.chroma_format, s.chroma_format_idc as i32);
    t.check("format.frame_rate", k, (f.frame_rate_num, f.frame_rate_den), (s.frame_rate_num, s.frame_rate_den));
    t.check("format.display_aspect_ratio", k, (f.dar_x, f.dar_y), (s.dar_x as i32, s.dar_y as i32));
    t.check("format.video_format", k, f.vsd_bits & 7, s.video_format);
    t.check("format.video_full_range_flag", k, (f.vsd_bits >> 3) & 1 != 0, s.video_full_range_flag);
    t.check(
        "format.colour (primaries, transfer, matrix)",
        k,
        (f.colour_primaries, f.transfer_characteristics, f.matrix_coefficients),
        (s.colour_primaries, s.transfer_characteristics, s.matrix_coefficients),
    );
    t.check("format.bitrate", k, f.bitrate, s.bitrate);
}

#[test]
fn compare_with_cuvid_parser() {
    if Cuvid::open().is_none() {
        eprintln!("nvcuvid.dll not available: CUVID comparison skipped");
        return;
    }
    let streams = common::all_streams();
    assert!(!streams.is_empty(), "no test streams found");
    let mut total_mismatch = 0u64;
    for (name, units) in streams {
        let mut cu = Cuvid::open().unwrap();
        let mut ours = Parser::new();
        let mut t = Tally::default();
        let (mut pics, mut rejected) = (0usize, 0usize);
        let mut first_reject = String::new();
        let (mut cu_ns, mut our_ns) = (0u128, 0u128);
        let mut formats_seen = 0usize;
        for u in &units {
            match u {
                Unit::Params(p) => {
                    cu.feed(p, false);
                    ours.put_params(p).expect("params");
                }
                Unit::Picture(_) | Unit::PictureAvcc(_) => {
                    let (annexb, mut avcc) = match u {
                        Unit::Picture(a) => (a.clone(), None),
                        Unit::PictureAvcc(s) => (common::avcc_to_annexb(s).unwrap(), Some(s.clone())),
                        _ => unreachable!(),
                    };
                    let before = cu.sink.pics.len();
                    let t0 = Instant::now();
                    cu.feed(&annexb, true);
                    cu_ns += t0.elapsed().as_nanos();
                    if cu.sink.formats.len() > formats_seen {
                        formats_seen = cu.sink.formats.len();
                        ours.set_num_surfaces(cu.sink.surfaces);
                    }
                    let t1 = Instant::now();
                    let r = match avcc.as_mut() {
                        Some(s) => ours.parse_avcc(s),
                        None => ours.parse_annexb(&annexb),
                    };
                    our_ns += t1.elapsed().as_nanos();
                    let got = cu.sink.pics.len() > before;
                    match r {
                        Ok(Some(p)) => {
                            if got {
                                let c = cu.sink.pics.last().unwrap();
                                compare_picture(&mut t, pics, c, &p);
                                if p.info.sequence_changed {
                                    if let Some(f) = cu.sink.formats.last() {
                                        compare_format(&mut t, pics, f, p.sequence);
                                    }
                                }
                            } else {
                                t.check("cuvid produced a picture too", pics, false, true);
                            }
                            pics += 1;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            rejected += 1;
                            if first_reject.is_empty() {
                                first_reject = format!("{e}");
                            }
                        }
                    }
                    cu.sink.pics.clear();
                }
            }
        }
        println!("\n== {name}: {pics} pictures compared, {rejected} refused{}", if first_reject.is_empty() { String::new() } else { format!(" (first: {first_reject})") });
        if pics > 0 {
            println!(
                "   cuvidParseVideoData {:.1} us/AU (includes the capture copy), ours {:.2} us/AU",
                cu_ns as f64 / pics as f64 / 1000.0,
                our_ns as f64 / pics as f64 / 1000.0
            );
        }
        for (k, (m, n, why)) in &t.fields {
            if m == n {
                println!("   match {m}/{n}  {k}");
            } else {
                println!("   DIFF  {m}/{n}  {k}  {why}");
                if !k.contains("in order") {
                    total_mismatch += n - m;
                }
            }
        }
        assert_eq!(rejected, 0, "{name}: parser refused pictures: {first_reject}");
    }
    assert_eq!(total_mismatch, 0, "fields differ from CUVID (see report above)");
}
