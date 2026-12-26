//! Hand-built streams for the paths the recordings never take: POC types 1 and 2, MMCO,
//! long-term references, frame_num gaps, non-reference pictures, scaling lists, refusals.

use h264_config::{Parser, RejectKind};

/// The NVDEC parameters for `p`, as the decoders build them.
fn cuvid(p: &h264_config::Picture) -> Box<gpu_nvidia::cuvid::CuvidPicParams> {
    let mut c = Box::<gpu_nvidia::cuvid::CuvidPicParams>::default();
    gpu_nvidia::cuvid::fill(&mut c, p);
    c
}

#[derive(Default)]
struct W {
    bits: Vec<bool>,
}

impl W {
    fn u(&mut self, n: u32, v: u32) -> &mut Self {
        for i in (0..n).rev() {
            self.bits.push((v >> i) & 1 == 1);
        }
        self
    }
    fn ue(&mut self, v: u32) -> &mut Self {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        for _ in 0..len - 1 {
            self.bits.push(false);
        }
        for i in (0..len).rev() {
            self.bits.push((x >> i) & 1 == 1);
        }
        self
    }
    fn se(&mut self, v: i32) -> &mut Self {
        self.ue(if v > 0 { (2 * v - 1) as u32 } else { (-2 * v) as u32 })
    }
    /// NAL with start code, trailing bits and emulation prevention.
    fn nal(&mut self, header: u8) -> Vec<u8> {
        self.bits.push(true);
        while !self.bits.len().is_multiple_of(8) {
            self.bits.push(false);
        }
        let rbsp: Vec<u8> = self.bits.chunks(8).map(|c| c.iter().fold(0u8, |a, &b| (a << 1) | b as u8)).collect();
        let mut out = vec![0, 0, 0, 1, header];
        let mut zeros = 0;
        for b in rbsp {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            out.push(b);
        }
        out
    }
}

struct SpsOpt {
    profile: u32,
    poc_type: u32,
    max_refs: u32,
    gaps: bool,
    scaling: bool,
}

fn sps(o: &SpsOpt) -> Vec<u8> {
    let mut w = W::default();
    w.u(8, o.profile).u(8, 0).u(8, 31).ue(0);
    if o.profile == 100 {
        w.ue(1).ue(0).ue(0).u(1, 0).u(1, o.scaling as u32);
        if o.scaling {
            // list 0 all 20, list 1 absent (falls back to 0), list 3 "use default"
            w.u(1, 1).se(12);
            for _ in 1..16 {
                w.se(0);
            }
            w.u(1, 0).u(1, 0).u(1, 1).se(-8);
            for _ in 4..8 {
                w.u(1, 0);
            }
        }
    }
    w.ue(0); // log2_max_frame_num_minus4: MaxFrameNum 16
    w.ue(o.poc_type);
    match o.poc_type {
        0 => {
            w.ue(0);
        }
        1 => {
            w.u(1, 0).se(-1).se(0).ue(2).se(2).se(4);
        }
        _ => {}
    }
    w.ue(o.max_refs).u(1, o.gaps as u32).ue(1).ue(1).u(1, 1).u(1, 1).u(1, 0).u(1, 0);
    w.nal(0x67)
}

fn pps(transform8x8: bool) -> Vec<u8> {
    let mut w = W::default();
    w.ue(0).ue(0).u(1, 0).u(1, 0).ue(0).ue(0).ue(0).u(1, 0).u(2, 0).se(0).se(0).se(0).u(1, 1).u(1, 0).u(1, 0);
    if transform8x8 {
        w.u(1, 1).u(1, 0).se(0);
    }
    w.nal(0x68)
}

#[derive(Clone, Copy, Default)]
struct Mm {
    op: u32,
    a: u32,
    b: u32,
}

/// One-slice picture. poc_lsb only for type 0, delta for type 1.
fn slice(idr: bool, ref_idc: u8, frame_num: u32, poc_lsb: u32, mmco: &[Mm], poc_type: u32) -> Vec<u8> {
    let mut w = W::default();
    w.ue(0).ue(if idr { 7 } else { 5 }).ue(0).u(4, frame_num);
    if idr {
        w.ue(0);
    }
    if poc_type == 0 {
        w.u(4, poc_lsb);
    } else if poc_type == 1 {
        w.se(0);
    }
    if !idr {
        w.u(1, 0).u(1, 0); // num_ref_idx_override, ref_pic_list_modification_flag_l0
    }
    if ref_idc != 0 {
        if idr {
            w.u(1, 0).u(1, 0);
        } else if mmco.is_empty() {
            w.u(1, 0);
        } else {
            w.u(1, 1);
            for m in mmco {
                w.ue(m.op);
                match m.op {
                    1 => {
                        w.ue(m.a);
                    }
                    2 => {
                        w.ue(m.a);
                    }
                    3 => {
                        w.ue(m.a).ue(m.b);
                    }
                    4 => {
                        w.ue(m.a);
                    }
                    6 => {
                        w.ue(m.a);
                    }
                    _ => {}
                }
            }
            w.ue(0);
        }
    }
    w.se(0).u(1, 1); // slice_qp_delta, some slice data
    w.nal((ref_idc << 5) | if idr { 5 } else { 1 })
}

fn refs(p: &h264_config::Picture) -> Vec<(i32, i32, i32, i32, [i32; 2])> {
    let mut v: Vec<_> = cuvid(p)
        .h264
        .dpb
        .iter()
        .filter(|e| e.used_for_reference != 0)
        .map(|e| (e.FrameIdx, e.is_long_term, e.not_existing, e.PicIdx, e.FieldOrderCnt))
        .collect();
    v.sort();
    v
}

fn start(o: &SpsOpt) -> Parser {
    let mut p = Parser::new();
    let mut ps = sps(o);
    ps.extend(pps(false));
    p.put_params(&ps).unwrap();
    p
}

#[test]
fn poc_type2_sliding_window_and_non_ref() {
    let o = SpsOpt { profile: 66, poc_type: 2, max_refs: 2, gaps: false, scaling: false };
    let mut p = start(&o);
    let au = slice(true, 3, 0, 0, &[], 2);
    let pic = p.parse_annexb(&au).unwrap().unwrap();
    assert!(pic.info.idr && pic.info.intra);
    assert_eq!(cuvid(&pic).h264.CurrFieldOrderCnt, [0, 0]);
    for f in 1..=3 {
        let au = slice(false, 2, f, 0, &[], 2);
        let pic = p.parse_annexb(&au).unwrap().unwrap();
        assert_eq!(cuvid(&pic).h264.CurrFieldOrderCnt, [2 * f as i32, 2 * f as i32]);
    }
    // window of 2 dropped frames 0 and 1
    let au = slice(false, 0, 4, 0, &[], 2);
    let pic = p.parse_annexb(&au).unwrap().unwrap();
    let r = refs(&pic);
    assert_eq!(r.iter().map(|x| x.0).collect::<Vec<_>>(), vec![2, 3]);
    assert_eq!(cuvid(&pic).h264.CurrFieldOrderCnt, [7, 7]); // non-ref: 2 * 4 - 1
    assert_eq!(cuvid(&pic).ref_pic_flag, 0);
    let au = slice(false, 2, 4, 0, &[], 2);
    let pic = p.parse_annexb(&au).unwrap().unwrap();
    assert_eq!(refs(&pic).iter().map(|x| x.0).collect::<Vec<_>>(), vec![2, 3]);
}

#[test]
fn frame_num_wrap_poc_type2() {
    let o = SpsOpt { profile: 66, poc_type: 2, max_refs: 1, gaps: false, scaling: false };
    let mut p = start(&o);
    p.parse_annexb(&slice(true, 3, 0, 0, &[], 2)).unwrap().unwrap();
    for f in 1..20u32 {
        let au = slice(false, 2, f % 16, 0, &[], 2);
        let pic = p.parse_annexb(&au).unwrap().unwrap();
        assert_eq!(cuvid(&pic).h264.CurrFieldOrderCnt[0], 2 * f as i32, "frame {f}");
        assert_eq!(refs(&pic)[0].0, ((f - 1) % 16) as i32);
    }
}

#[test]
fn poc_type1() {
    let o = SpsOpt { profile: 66, poc_type: 1, max_refs: 2, gaps: false, scaling: false };
    let mut p = start(&o);
    p.parse_annexb(&slice(true, 3, 0, 0, &[], 1)).unwrap().unwrap();
    // cycle of offsets {2, 4}: ref frames at 2, 6, 8, 12; non-ref adds -1
    let want = [2, 6, 8, 12];
    for (f, w) in (1..=4).zip(want) {
        let au = slice(false, 1, f, 0, &[], 1);
        let pic = p.parse_annexb(&au).unwrap().unwrap();
        assert_eq!(cuvid(&pic).h264.CurrFieldOrderCnt, [w, w], "frame {f}");
    }
    let au = slice(false, 0, 5, 0, &[], 1);
    let pic = p.parse_annexb(&au).unwrap().unwrap();
    // abs = 5 - 1 = 4 -> expected 12, plus offset_for_non_ref_pic -1
    assert_eq!(cuvid(&pic).h264.CurrFieldOrderCnt, [11, 11]);
}

#[test]
fn poc_type0_msb_wrap() {
    let o = SpsOpt { profile: 66, poc_type: 0, max_refs: 1, gaps: false, scaling: false };
    let mut p = start(&o);
    p.parse_annexb(&slice(true, 3, 0, 0, &[], 0)).unwrap().unwrap();
    // MaxPicOrderCntLsb = 16, lsb steps by 2
    for f in 1..20u32 {
        let lsb = (2 * f) % 16;
        let au = slice(false, 2, f % 16, lsb, &[], 0);
        let pic = p.parse_annexb(&au).unwrap().unwrap();
        assert_eq!(cuvid(&pic).h264.CurrFieldOrderCnt[0], 2 * f as i32);
    }
}

#[test]
fn mmco_long_term_and_removal() {
    let o = SpsOpt { profile: 66, poc_type: 2, max_refs: 4, gaps: false, scaling: false };
    let mut p = start(&o);
    p.parse_annexb(&slice(true, 3, 0, 0, &[], 2)).unwrap().unwrap();
    p.parse_annexb(&slice(false, 2, 1, 0, &[], 2)).unwrap().unwrap();
    p.parse_annexb(&slice(false, 2, 2, 0, &[], 2)).unwrap().unwrap();
    // frame 3: drop picNum 1, mark itself long-term 0 (needs a max first)
    let m = [Mm { op: 4, a: 2, b: 0 }, Mm { op: 1, a: 1, b: 0 }, Mm { op: 6, a: 0, b: 0 }];
    p.parse_annexb(&slice(false, 2, 3, 0, &m, 2)).unwrap().unwrap();
    let au = slice(false, 0, 4, 0, &[], 2);
    let pic = p.parse_annexb(&au).unwrap().unwrap();
    let r = refs(&pic);
    assert_eq!(r.iter().map(|x| (x.0, x.1)).collect::<Vec<_>>(), vec![(0, 0), (0, 1), (2, 0)]);
    // frame 4: picNum 2 to long-term 1, then drop long-term 0
    let m = [Mm { op: 3, a: 1, b: 1 }, Mm { op: 2, a: 0, b: 0 }];
    p.parse_annexb(&slice(false, 2, 4, 0, &m, 2)).unwrap().unwrap();
    let au = slice(false, 0, 5, 0, &[], 2);
    let pic = p.parse_annexb(&au).unwrap().unwrap();
    let r = refs(&pic);
    assert_eq!(r.iter().map(|x| (x.0, x.1)).collect::<Vec<_>>(), vec![(0, 0), (1, 1), (4, 0)]);
    // MMCO 5: everything dropped, the picture becomes frame 0 with POC 0
    p.parse_annexb(&slice(false, 2, 5, 0, &[Mm { op: 5, a: 0, b: 0 }], 2)).unwrap().unwrap();
    let au = slice(false, 2, 1, 0, &[], 2);
    let pic = p.parse_annexb(&au).unwrap().unwrap();
    let r = refs(&pic);
    assert_eq!(r.len(), 1);
    assert_eq!((r[0].0, r[0].4), (0, [0, 0]));
    assert_eq!(cuvid(&pic).h264.CurrFieldOrderCnt, [2, 2]);
}

#[test]
fn frame_num_gap_inserts_non_existing() {
    let o = SpsOpt { profile: 66, poc_type: 2, max_refs: 2, gaps: true, scaling: false };
    let mut p = start(&o);
    p.parse_annexb(&slice(true, 3, 0, 0, &[], 2)).unwrap().unwrap();
    let au = slice(false, 2, 3, 0, &[], 2);
    let pic = p.parse_annexb(&au).unwrap().unwrap();
    let r = refs(&pic);
    assert_eq!(r.iter().map(|x| (x.0, x.2, x.3)).collect::<Vec<_>>(), vec![(1, 1, -1), (2, 1, -1)]);
    assert_eq!(cuvid(&pic).h264.CurrFieldOrderCnt, [6, 6]);
}

#[test]
fn scaling_lists_fall_back() {
    let o = SpsOpt { profile: 100, poc_type: 2, max_refs: 1, gaps: false, scaling: true };
    let mut p = Parser::new();
    let mut ps = sps(&o);
    ps.extend(pps(true));
    p.put_params(&ps).unwrap();
    let au = slice(true, 3, 0, 0, &[], 2);
    let pic = p.parse_annexb(&au).unwrap().unwrap();
    let ws = &cuvid(&pic).h264.WeightScale4x4;
    assert_eq!(ws[0], [20; 16]);
    assert_eq!(ws[1], [20; 16]); // rule A: previous list
    assert_eq!(ws[2], [20; 16]);
    // list 3 "use default" = Default_4x4_Inter, in raster order
    assert_eq!(ws[3][0], 10);
    assert_eq!(ws[3][1], 14);
    assert_eq!(ws[3][4], 14);
    assert_eq!(ws[3][15], 34);
    // 8x8 lists absent: rule A defaults
    assert_eq!(cuvid(&pic).h264.WeightScale8x8[0][0], 6);
    assert_eq!(cuvid(&pic).h264.WeightScale8x8[1][0], 9);
    assert_eq!(cuvid(&pic).h264.transform_8x8_mode_flag, 1);
}

#[test]
fn refusals() {
    let o = SpsOpt { profile: 66, poc_type: 2, max_refs: 1, gaps: false, scaling: false };
    let mut p = start(&o);
    assert_eq!(p.parse_annexb(&slice(false, 2, 1, 0, &[], 2)).err().unwrap().kind, RejectKind::NeedIdr);
    let mut q = Parser::new();
    assert_eq!(q.parse_annexb(&slice(true, 3, 0, 0, &[], 2)).err().unwrap().kind, RejectKind::MissingParams);
    // High 4:2:2
    let mut w = W::default();
    w.u(8, 122).u(8, 0).u(8, 31).ue(0).ue(2).ue(0).ue(0).u(1, 0).u(1, 0).ue(0).ue(2).ue(1).u(1, 0).ue(1).ue(1).u(1, 1).u(1, 1).u(1, 0).u(1, 0);
    let mut ps = w.nal(0x67);
    ps.extend(pps(false));
    let mut r = Parser::new();
    r.put_params(&ps).unwrap();
    assert_eq!(r.parse_annexb(&slice(true, 3, 0, 0, &[], 2)).err().unwrap().kind, RejectKind::Unsupported);
    let mut p = start(&o);
    let mut two = slice(true, 3, 0, 0, &[], 2);
    two.extend(slice(false, 2, 1, 0, &[], 2));
    assert!(p.parse_annexb(&two).is_err());
    let mut p = start(&o);
    assert!(p.parse_annexb(&pps(false)).unwrap().is_none());
}
