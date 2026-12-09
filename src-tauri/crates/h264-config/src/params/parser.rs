//! Access-unit parser: parameter-set store, slice collection, POC (8.2.1), reference marking
//! (8.2.5), the GPU-agnostic per-picture parameters ([`PictureParams`]) and the DXVA fill. The
//! NVDEC (`CUVIDPICPARAMS`) fill from [`PictureParams`] is in `gpu_nvidia::cuvid`.

use super::bits::BitReader;
use super::dxva::{DxvaPicParamsH264, DxvaQmatrixH264, DxvaSliceH264Short};
use super::nal::*;
use super::pps::{Pps, parse_pps};
use super::slice::*;
use super::sps::{ScalingMatrices, Sps, parse_sps};
use super::{Reject, ZIGZAG_4X4, ZIGZAG_8X8};

pub const MAX_SLICES: usize = 64;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Accept B slices. Off by default: callers assume decode order is display order.
    pub allow_b_slices: bool,
    /// Extra decode surfaces on top of the DPB size unless [`Parser::set_num_surfaces`] is called.
    pub extra_surfaces: u32,
}

impl Default for Config {
    fn default() -> Self {
        Config { allow_b_slices: false, extra_surfaces: 4 }
    }
}

/// Stream-level format, the equivalent of CUVID's `CUVIDEOFORMAT`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SequenceInfo {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub coded_width: u32,
    pub coded_height: u32,
    /// Cropped picture: left, top, right, bottom (exclusive) in luma samples.
    pub display_left: u32,
    pub display_top: u32,
    pub display_right: u32,
    pub display_bottom: u32,
    pub chroma_format_idc: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub progressive_sequence: bool,
    /// DPB frames + 1.
    pub min_num_decode_surfaces: u32,
    pub dpb_frames: u32,
    pub max_num_ref_frames: u32,
    /// From VUI timing: time_scale / (2 * num_units_in_tick); 0/0 when absent.
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    pub video_format: u8,
    pub video_full_range_flag: bool,
    pub colour_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub sar_width: u32,
    pub sar_height: u32,
    /// Display aspect ratio, reduced.
    pub dar_x: u32,
    pub dar_y: u32,
    /// HRD bit rate in bits/s, 0 if absent.
    pub bitrate: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SliceSpan {
    /// Offset of the slice's `00 00 01` from the start of [`Picture::bitstream`].
    pub offset: u32,
    /// Start code plus NAL unit bytes (trailing zero bytes excluded).
    pub len: u32,
    /// slice_type % 5.
    pub slice_type: u8,
    pub first_mb: u32,
}

/// One reference frame slot of [`PictureParams::dpb`], before this picture's reference marking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DpbEntry {
    /// False: unused entry (`pic_idx` is -1 and every other field is zero).
    pub used: bool,
    /// Decode surface of the reference frame; -1 for an unused entry or a non-existing frame.
    pub pic_idx: i32,
    /// frame_num (short-term) or LongTermFrameIdx (long-term).
    pub frame_idx: u32,
    pub long_term: bool,
    pub non_existing: bool,
    pub field_order_cnt: [i32; 2],
}

/// Everything a hardware decoder needs to decode one picture besides the slice data, GPU-agnostic.
/// Frames only (no field pictures). Filled by the parser for every picture; NVDEC's
/// `CUVIDPICPARAMS` (`gpu_nvidia::cuvid`) and DXVA's `DXVA_PicParams_H264` are built from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PictureParams {
    pub width_in_mbs: u32,
    pub frame_height_in_mbs: u32,
    /// Decode surface the picture is decoded into.
    pub curr_pic_idx: i32,
    /// nal_ref_idc != 0.
    pub ref_pic: bool,
    /// Every slice is I.
    pub intra: bool,
    // from the SPS
    pub log2_max_frame_num_minus4: u8,
    pub pic_order_cnt_type: u8,
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    pub delta_pic_order_always_zero_flag: bool,
    pub frame_mbs_only_flag: bool,
    pub direct_8x8_inference_flag: bool,
    pub max_num_ref_frames: u8,
    pub separate_colour_plane_flag: bool,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub qpprime_y_zero_transform_bypass_flag: bool,
    pub mb_adaptive_frame_field_flag: bool,
    // from the PPS
    pub entropy_coding_mode_flag: bool,
    pub bottom_field_pic_order_in_frame_present_flag: bool,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub weighted_pred_flag: bool,
    pub weighted_bipred_idc: u8,
    pub pic_init_qp_minus26: i8,
    pub pic_init_qs_minus26: i8,
    pub deblocking_filter_control_present_flag: bool,
    pub redundant_pic_cnt_present_flag: bool,
    pub transform_8x8_mode_flag: bool,
    pub constrained_intra_pred_flag: bool,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub num_slice_groups_minus1: u32,
    pub slice_group_map_type: u32,
    // from the slice header
    pub frame_num: u32,
    /// Top and bottom field order count of this picture.
    pub curr_poc: [i32; 2],
    /// Reference slots before this picture's marking, in the order CUVID lists them.
    pub dpb: [DpbEntry; 16],
    /// Scaling matrices in raster order (zig-zag order: [`Picture::fill_dxva`]).
    pub weight_scale_4x4: [[u8; 16]; 6],
    /// Raster order: [0] intra Y, [1] inter Y.
    pub weight_scale_8x8: [[u8; 64]; 2],
}

impl Default for PictureParams {
    fn default() -> Self {
        // SAFETY: integers, bools and arrays of them; all-zero is a valid value.
        unsafe { core::mem::zeroed() }
    }
}

/// Per-picture facts beyond [`PictureParams`] (DXVA needs some of them).
#[derive(Clone, Copy, Debug, Default)]
pub struct PictureInfo {
    pub idr: bool,
    pub nal_ref_idc: u8,
    pub frame_num: u32,
    pub idr_pic_id: u32,
    pub top_poc: i32,
    pub bottom_poc: i32,
    pub num_slices: u32,
    /// Every slice is I.
    pub intra: bool,
    /// At least one B slice.
    pub has_b: bool,
    /// First picture or a new sequence: (re)create the decoder before decoding.
    pub sequence_changed: bool,
    /// Offset of [`Picture::bitstream`] within the buffer passed in.
    pub bitstream_offset: u32,
    pub chroma_format_idc: u8,
    pub level_idc: u8,
    pub sps_id: u8,
    pub pps_id: u8,
    /// Decode surface the picture is decoded into (also `params.curr_pic_idx`).
    pub curr_pic_idx: i32,
    pub mmco5: bool,
}

/// One parsed picture. Borrows the parser and the input, so slices into both stay valid.
pub struct Picture<'a> {
    pub params: &'a PictureParams,
    /// Offset of each slice's `00 00 01` from the start of [`Picture::bitstream`], contiguous
    /// (NVDEC's `pSliceDataOffsets`). Stays in the parser until the next parse call.
    pub slice_offsets: &'a [u32],
    pub info: &'a PictureInfo,
    pub sequence: &'a SequenceInfo,
    /// Slice data range of the input, from the first slice's start code to the end of the last.
    pub bitstream: &'a [u8],
    pub slices: &'a [SliceSpan],
    qm_zigzag: &'a ScalingMatrices,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RefPic {
    used: bool,
    /// Not yet output by the C.4.5.3 bumping process: still holds its frame buffer.
    out: bool,
    pic_idx: i32,
    frame_num: u32,
    long_term: bool,
    long_term_frame_idx: u32,
    poc: [i32; 2],
    non_existing: bool,
}

#[derive(Default)]
struct RefState {
    slots: [RefPic; 16],
    /// -1: no long-term frame indices.
    max_lt_idx: i32,
    prev_poc_msb: i32,
    prev_poc_lsb: i32,
    prev_frame_num_offset: i32,
    prev_frame_num: u32,
    prev_ref_frame_num: u32,
    prev_has_mmco5: bool,
}

struct AuScratch {
    nslices: usize,
    first: SliceHeader,
    nal_type: u8,
    nal_ref_idc: u8,
    intra: bool,
    has_b: bool,
    last_first_mb: u32,
    non_vcl_after: bool,
    sc: [u32; MAX_SLICES],
    end: [u32; MAX_SLICES],
    types: [u8; MAX_SLICES],
    first_mbs: [u32; MAX_SLICES],
}

impl Default for AuScratch {
    fn default() -> Self {
        AuScratch {
            nslices: 0,
            first: SliceHeader::default(),
            nal_type: 0,
            nal_ref_idc: 0,
            intra: true,
            has_b: false,
            last_first_mb: 0,
            non_vcl_after: false,
            sc: [0; MAX_SLICES],
            end: [0; MAX_SLICES],
            types: [0; MAX_SLICES],
            first_mbs: [0; MAX_SLICES],
        }
    }
}

pub struct Parser {
    cfg: Config,
    sps: Vec<Option<Sps>>,
    sps_raw: Vec<Vec<u8>>,
    sps_gen: Vec<u32>,
    pps: Vec<Option<Pps>>,
    pps_raw: Vec<Vec<u8>>,
    pps_gen: Vec<u32>,
    generation: u32,
    /// (sps id, sps gen) of the active SPS.
    active_sps: Option<(u8, u32)>,
    /// (pps id, pps gen, sps gen) the matrices below were resolved for.
    qm_key: Option<(u8, u32, u32)>,
    qm: ScalingMatrices,
    seq: SequenceInfo,
    have_seq: bool,
    num_surfaces: u32,
    user_surfaces: bool,
    next_idx: u32,
    rs: RefState,
    need_idr: bool,
    au: Box<AuScratch>,
    pp: Box<PictureParams>,
    offsets: [u32; MAX_SLICES],
    spans: [SliceSpan; MAX_SLICES],
    info: PictureInfo,
    picture_count: u64,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

const SAR_TABLE: [(u32, u32); 17] = [
    (0, 0),
    (1, 1),
    (12, 11),
    (10, 11),
    (16, 11),
    (40, 33),
    (24, 11),
    (20, 11),
    (32, 11),
    (80, 33),
    (18, 11),
    (15, 11),
    (64, 33),
    (160, 99),
    (4, 3),
    (3, 2),
    (2, 1),
];

fn sequence_of(s: &Sps) -> SequenceInfo {
    let (l, t, r, b) = s.crop_rect();
    let v = &s.vui;
    let (sar_w, sar_h) = match v.aspect_ratio_idc {
        255 => (v.sar_width as u32, v.sar_height as u32),
        i if (i as usize) < SAR_TABLE.len() => SAR_TABLE[i as usize],
        _ => (0, 0),
    };
    let (w, h) = (r - l, b - t);
    let (mut dx, mut dy) = if sar_w != 0 && sar_h != 0 {
        (w as u64 * sar_w as u64, h as u64 * sar_h as u64)
    } else {
        (w as u64, h as u64)
    };
    while dx > u32::MAX as u64 || dy > u32::MAX as u64 {
        dx >>= 1;
        dy >>= 1;
    }
    let g = gcd(dx as u32, dy as u32).max(1);
    let (frn, frd) = if v.timing_info_present && v.num_units_in_tick != 0 && v.time_scale != 0 {
        let d = 2u64 * v.num_units_in_tick as u64;
        let n = v.time_scale as u64;
        let g = {
            let (mut a, mut b) = (n, d);
            while b != 0 {
                (a, b) = (b, a % b);
            }
            a.max(1)
        };
        ((n / g) as u32, (d / g) as u32)
    } else {
        (0, 0)
    };
    let dpb = s.dpb_frames();
    SequenceInfo {
        profile_idc: s.profile_idc,
        level_idc: s.level_idc,
        coded_width: s.pic_width_in_mbs() * 16,
        coded_height: s.frame_height_in_mbs() * 16,
        display_left: l,
        display_top: t,
        display_right: r,
        display_bottom: b,
        chroma_format_idc: s.chroma_format_idc,
        bit_depth_luma_minus8: s.bit_depth_luma_minus8,
        bit_depth_chroma_minus8: s.bit_depth_chroma_minus8,
        progressive_sequence: s.frame_mbs_only_flag,
        min_num_decode_surfaces: dpb + 1,
        dpb_frames: dpb,
        max_num_ref_frames: s.max_num_ref_frames as u32,
        frame_rate_num: frn,
        frame_rate_den: frd,
        video_format: v.video_format,
        video_full_range_flag: v.video_full_range_flag,
        colour_primaries: v.colour_primaries,
        transfer_characteristics: v.transfer_characteristics,
        matrix_coefficients: v.matrix_coefficients,
        sar_width: sar_w,
        sar_height: sar_h,
        dar_x: dx as u32 / g,
        dar_y: dy as u32 / g,
        bitrate: v.hrd_bit_rate,
    }
}

fn check_sps_supported(s: &Sps) -> Result<(), Reject> {
    if !matches!(s.profile_idc, 66 | 77 | 100) {
        return Err(Reject::unsupported("profile other than baseline, main or high"));
    }
    if !s.frame_mbs_only_flag {
        return Err(Reject::unsupported("interlaced stream"));
    }
    if s.chroma_format_idc != 1 || s.separate_colour_plane_flag {
        return Err(Reject::unsupported("chroma format other than 4:2:0"));
    }
    if s.bit_depth_luma_minus8 != 0 || s.bit_depth_chroma_minus8 != 0 {
        return Err(Reject::unsupported("bit depth above 8"));
    }
    if s.qpprime_y_zero_transform_bypass_flag {
        return Err(Reject::unsupported("lossless transform bypass"));
    }
    Ok(())
}

impl Parser {
    pub fn new() -> Parser {
        Self::with_config(Config::default())
    }

    pub fn with_config(cfg: Config) -> Parser {
        Parser {
            cfg,
            sps: vec![None; 32],
            sps_raw: vec![Vec::new(); 32],
            sps_gen: vec![0; 32],
            pps: vec![None; 256],
            pps_raw: vec![Vec::new(); 256],
            pps_gen: vec![0; 256],
            generation: 0,
            active_sps: None,
            qm_key: None,
            qm: ScalingMatrices::FLAT,
            seq: SequenceInfo::default(),
            have_seq: false,
            num_surfaces: 0,
            user_surfaces: false,
            next_idx: 0,
            rs: RefState { max_lt_idx: -1, ..Default::default() },
            need_idr: true,
            au: Box::default(),
            pp: Box::default(),
            offsets: [0; MAX_SLICES],
            spans: [SliceSpan::default(); MAX_SLICES],
            info: PictureInfo::default(),
            picture_count: 0,
        }
    }

    /// Forgets the reference state; the next picture must be an IDR. Parameter sets are kept.
    pub fn reset(&mut self) {
        self.rs = RefState { max_lt_idx: -1, ..Default::default() };
        self.need_idr = true;
        self.have_seq = false;
        self.active_sps = None;
        self.next_idx = 0;
    }

    /// The number of decode surfaces the decoder was created with (`ulNumDecodeSurfaces`).
    /// Without a call, [`SequenceInfo::min_num_decode_surfaces`] + `Config::extra_surfaces`.
    pub fn set_num_surfaces(&mut self, n: u32) {
        self.num_surfaces = n.clamp(1, 64);
        self.user_surfaces = true;
    }

    pub fn num_surfaces(&self) -> u32 {
        self.num_surfaces
    }

    /// The active sequence, after the first picture.
    pub fn sequence(&self) -> Option<&SequenceInfo> {
        self.have_seq.then_some(&self.seq)
    }

    pub fn sps(&self, id: u8) -> Option<&Sps> {
        self.sps.get(id as usize).and_then(|s| s.as_ref())
    }

    pub fn pps(&self, id: u8) -> Option<&Pps> {
        self.pps.get(id as usize).and_then(|s| s.as_ref())
    }

    /// Every stored SPS and PPS as Annex-B, to prime `cuvidParseVideoData` on fallback.
    pub fn params_annexb(&self) -> Vec<u8> {
        let mut v = Vec::new();
        for raw in self.sps_raw.iter().chain(self.pps_raw.iter()).filter(|r| !r.is_empty()) {
            v.extend_from_slice(&[0, 0, 0, 1]);
            v.extend_from_slice(raw);
        }
        v
    }

    /// Stores SPS / PPS units from an Annex-B buffer (other NAL types are ignored).
    pub fn put_params(&mut self, annexb: &[u8]) -> Result<(), Reject> {
        for n in AnnexB::new(annexb) {
            match n.nal_type(annexb) {
                NAL_SPS => self.store_sps(&annexb[n.header..n.end])?,
                NAL_PPS => self.store_pps(&annexb[n.header..n.end])?,
                _ => {}
            }
        }
        Ok(())
    }

    /// Stores the SPS / PPS of an AVCDecoderConfigurationRecord (`avcC`).
    pub fn put_avcc_config(&mut self, c: &[u8]) -> Result<(), Reject> {
        if c.len() < 7 || c[0] != 1 {
            return Err(Reject::malformed("not an avcC record"));
        }
        let mut o = 5usize;
        let nsps = (c[o] & 0x1F) as usize;
        o += 1;
        for i in 0..nsps + 1 {
            let count = if i < nsps { 1 } else {
                let n = *c.get(o).ok_or(Reject::malformed("avcC truncated"))? as usize;
                o += 1;
                n
            };
            for _ in 0..count {
                if o + 2 > c.len() {
                    return Err(Reject::malformed("avcC truncated"));
                }
                let l = ((c[o] as usize) << 8) | c[o + 1] as usize;
                o += 2;
                if l == 0 || o + l > c.len() {
                    return Err(Reject::malformed("avcC truncated"));
                }
                let nal = &c[o..o + l];
                match nal[0] & 0x1F {
                    NAL_SPS => self.store_sps(nal)?,
                    NAL_PPS => self.store_pps(nal)?,
                    _ => {}
                }
                o += l;
            }
        }
        Ok(())
    }

    /// `nal` includes the header byte.
    fn store_sps(&mut self, nal: &[u8]) -> Result<(), Reject> {
        if nal.len() < 2 {
            return Err(Reject::malformed("empty sps"));
        }
        let s = parse_sps(&nal[1..])?;
        let id = s.sps_id as usize;
        if self.sps_raw[id].as_slice() == nal && self.sps[id].is_some() {
            return Ok(());
        }
        self.generation = self.generation.wrapping_add(1);
        self.sps_gen[id] = self.generation;
        self.sps_raw[id].clear();
        self.sps_raw[id].extend_from_slice(nal);
        self.sps[id] = Some(s);
        Ok(())
    }

    fn store_pps(&mut self, nal: &[u8]) -> Result<(), Reject> {
        if nal.len() < 2 {
            return Err(Reject::malformed("empty pps"));
        }
        let sps = &self.sps;
        let p = parse_pps(&nal[1..], |id| sps.get(id as usize).and_then(|s| s.as_ref()).map(|s| s.chroma_format_idc))?;
        let id = p.pps_id as usize;
        if self.pps_raw[id].as_slice() == nal && self.pps[id].is_some() {
            return Ok(());
        }
        self.generation = self.generation.wrapping_add(1);
        self.pps_gen[id] = self.generation;
        self.pps_raw[id].clear();
        self.pps_raw[id].extend_from_slice(nal);
        self.pps[id] = Some(p);
        Ok(())
    }

    /// Parses one Annex-B access unit (exactly one picture). `Ok(None)`: parameter sets only.
    /// On `Err` the caller falls back to the CUVID parser.
    pub fn parse_annexb<'a>(&'a mut self, au: &'a [u8]) -> Result<Option<Picture<'a>>, Reject> {
        self.begin();
        let mut res = Ok(());
        for n in AnnexB::new(au) {
            if let Err(e) = self.on_nal(au, n) {
                res = Err(e);
                break;
            }
        }
        self.end(au, res)
    }

    /// As [`Parser::parse_annexb`] with `starts`, the ascending offsets of each `00 00 01`.
    pub fn parse_annexb_with_starts<'a>(&'a mut self, au: &'a [u8], starts: &[u32]) -> Result<Option<Picture<'a>>, Reject> {
        self.begin();
        let mut res = Ok(());
        for (k, &s) in starts.iter().enumerate() {
            let sc = s as usize;
            let next = starts.get(k + 1).map(|&x| x as usize).unwrap_or(au.len());
            if next < sc + 4 || next > au.len() || au[sc..sc + 3] != [0, 0, 1] {
                res = Err(Reject::malformed("bad nal start offset"));
                break;
            }
            let header = sc + 3;
            let mut end = next;
            while end > header && au[end - 1] == 0 {
                end -= 1;
            }
            if end == header {
                continue;
            }
            if let Err(e) = self.on_nal(au, NalRef { sc, header, end }) {
                res = Err(e);
                break;
            }
        }
        self.end(au, res)
    }

    /// As [`Parser::parse_annexb`] for a 4-byte-length AVCC sample, rewritten to Annex-B in place.
    pub fn parse_avcc<'a>(&'a mut self, au: &'a mut [u8]) -> Result<Option<Picture<'a>>, Reject> {
        self.begin();
        let mut res = Ok(());
        let ok = avcc_to_annexb_in_place(au, |buf, n| match self.on_nal(buf, n) {
            Ok(()) => true,
            Err(e) => {
                res = Err(e);
                false
            }
        });
        if !ok && res.is_ok() {
            res = Err(Reject::malformed("bad avcc nal length"));
        }
        let au: &'a [u8] = au;
        self.end(au, res)
    }

    fn begin(&mut self) {
        let a = &mut *self.au;
        a.nslices = 0;
        a.intra = true;
        a.has_b = false;
        a.non_vcl_after = false;
        a.last_first_mb = 0;
    }

    fn on_nal(&mut self, buf: &[u8], n: NalRef) -> Result<(), Reject> {
        if n.header >= n.end || n.end > buf.len() {
            return Err(Reject::malformed("empty nal"));
        }
        if buf[n.header] & 0x80 != 0 {
            return Err(Reject::malformed("forbidden_zero_bit set"));
        }
        let t = n.nal_type(buf);
        let have_slices = self.au.nslices > 0;
        match t {
            NAL_SLICE | NAL_IDR => {
                if self.au.non_vcl_after {
                    return Err(Reject::unsupported("non-slice nal between slices"));
                }
                self.on_slice(buf, n)
            }
            NAL_SPS | NAL_PPS | NAL_AUD | NAL_SEI if have_slices => Err(Reject::unsupported("more than one picture in the buffer")),
            NAL_SPS => self.store_sps(&buf[n.header..n.end]),
            NAL_PPS => self.store_pps(&buf[n.header..n.end]),
            NAL_DPA..=NAL_DPC => Err(Reject::unsupported("data partitioning")),
            NAL_PREFIX | NAL_SUBSET_SPS | NAL_SLICE_EXT | NAL_SLICE_EXT_DEPTH => Err(Reject::unsupported("svc or mvc nal")),
            _ => {
                if have_slices {
                    self.au.non_vcl_after = true;
                }
                Ok(())
            }
        }
    }

    fn on_slice(&mut self, buf: &[u8], n: NalRef) -> Result<(), Reject> {
        let t = n.nal_type(buf);
        let ref_idc = n.ref_idc(buf);
        let payload = &buf[n.header + 1..n.end];
        let mut r = BitReader::new(payload);
        let (first_mb, st, pps_id) = parse_slice_prefix(&mut r)?;
        let pps = self.pps[pps_id as usize].as_ref().ok_or(Reject::missing("slice refers to an unknown pps"))?;
        if pps.num_slice_groups_minus1 > 0 {
            return Err(Reject::unsupported("slice groups (fmo)"));
        }
        let sps = self.sps[pps.sps_id as usize].as_ref().ok_or(Reject::missing("pps refers to an unknown sps"))?;
        check_sps_supported(sps)?;
        match st {
            SLICE_P | SLICE_I => {}
            SLICE_B if self.cfg.allow_b_slices => {}
            SLICE_B => return Err(Reject::unsupported("b slices")),
            _ => return Err(Reject::unsupported("sp or si slices")),
        }
        let a = &mut *self.au;
        if a.nslices >= MAX_SLICES {
            return Err(Reject::unsupported("too many slices"));
        }
        if a.nslices == 0 {
            let mut h = SliceHeader { first_mb_in_slice: first_mb, slice_type: st, pps_id, ..Default::default() };
            parse_slice_rest(&mut r, &mut h, sps, pps, t, ref_idc, true)?;
            if h.redundant_pic_cnt != 0 {
                return Err(Reject::unsupported("redundant slices"));
            }
            if t == NAL_IDR && ref_idc == 0 {
                return Err(Reject::malformed("idr with nal_ref_idc 0"));
            }
            if t == NAL_IDR && h.frame_num != 0 {
                return Err(Reject::malformed("idr with frame_num != 0"));
            }
            if first_mb != 0 {
                return Err(Reject::unsupported("first slice does not start at macroblock 0"));
            }
            a.first = h;
            a.nal_type = t;
            a.nal_ref_idc = ref_idc;
        } else {
            let mut h = SliceHeader { first_mb_in_slice: first_mb, slice_type: st, pps_id, ..Default::default() };
            parse_slice_rest(&mut r, &mut h, sps, pps, t, ref_idc, false)?;
            let f = &a.first;
            if first_mb <= a.last_first_mb {
                return Err(Reject::unsupported("arbitrary slice order or a second picture"));
            }
            if t != a.nal_type
                || (ref_idc == 0) != (a.nal_ref_idc == 0)
                || pps_id != f.pps_id
                || h.frame_num != f.frame_num
                || h.idr_pic_id != f.idr_pic_id
                || h.pic_order_cnt_lsb != f.pic_order_cnt_lsb
                || h.delta_pic_order_cnt_bottom != f.delta_pic_order_cnt_bottom
                || h.delta_pic_order_cnt != f.delta_pic_order_cnt
            {
                return Err(Reject::unsupported("slices of different pictures in one buffer"));
            }
            if h.redundant_pic_cnt != 0 {
                return Err(Reject::unsupported("redundant slices"));
            }
        }
        let i = a.nslices;
        let mbs = sps.pic_width_in_mbs() * sps.frame_height_in_mbs();
        if first_mb >= mbs {
            return Err(Reject::malformed("first_mb_in_slice past the picture"));
        }
        a.sc[i] = n.sc as u32;
        a.end[i] = n.end as u32;
        a.types[i] = st;
        a.first_mbs[i] = first_mb;
        a.last_first_mb = first_mb;
        a.intra &= st == SLICE_I;
        a.has_b |= st == SLICE_B;
        a.nslices += 1;
        Ok(())
    }

    fn end<'a>(&'a mut self, buf: &'a [u8], res: Result<(), Reject>) -> Result<Option<Picture<'a>>, Reject> {
        if let Err(e) = res {
            return Err(self.fail(e));
        }
        if self.au.nslices == 0 {
            return Ok(None);
        }
        if let Err(e) = self.finish_picture() {
            return Err(self.fail(e));
        }
        let base = self.au.sc[0] as usize;
        let last = self.au.nslices - 1;
        let end = self.au.end[last] as usize;
        Ok(Some(Picture {
            params: &self.pp,
            slice_offsets: &self.offsets[..self.au.nslices],
            info: &self.info,
            sequence: &self.seq,
            bitstream: &buf[base..end],
            slices: &self.spans[..self.au.nslices],
            qm_zigzag: &self.qm,
        }))
    }

    /// A refusal invalidates the reference state: wait for the next IDR.
    fn fail(&mut self, e: Reject) -> Reject {
        if e.kind != super::RejectKind::NeedIdr {
            self.rs = RefState { max_lt_idx: -1, ..Default::default() };
            self.need_idr = true;
        }
        e
    }

    fn finish_picture(&mut self) -> Result<(), Reject> {
        let idr = self.au.nal_type == NAL_IDR;
        if self.need_idr && !idr {
            return Err(Reject::need_idr("waiting for an idr picture"));
        }
        let pps_id = self.au.first.pps_id;
        let pps = self.pps[pps_id as usize].ok_or(Reject::missing("pps vanished"))?;
        let sps_id = pps.sps_id;
        let sps_gen = self.sps_gen[sps_id as usize];
        let pps_gen = self.pps_gen[pps_id as usize];
        let mut sequence_changed = false;
        if self.active_sps != Some((sps_id, sps_gen)) {
            if !idr {
                return Err(Reject::malformed("new sps activated on a non-idr picture"));
            }
            let seq = sequence_of(self.sps[sps_id as usize].as_ref().ok_or(Reject::missing("sps vanished"))?);
            if !self.have_seq || seq != self.seq {
                sequence_changed = true;
                self.seq = seq;
                self.have_seq = true;
                if !self.user_surfaces {
                    self.num_surfaces = (seq.min_num_decode_surfaces + self.cfg.extra_surfaces).min(64);
                }
            }
            self.active_sps = Some((sps_id, sps_gen));
        }
        let sps_copy = *self.sps[sps_id as usize].as_ref().ok_or(Reject::missing("sps vanished"))?;
        let sps = &sps_copy;
        if self.qm_key != Some((pps_id, pps_gen, sps_gen)) {
            self.qm = pps.scaling(sps);
            self.qm_key = Some((pps_id, pps_gen, sps_gen));
            let h = &mut *self.pp;
            for i in 0..6 {
                for (j, &z) in ZIGZAG_4X4.iter().enumerate() {
                    h.weight_scale_4x4[i][z] = self.qm.m4x4[i][j];
                }
            }
            for i in 0..2 {
                for (j, &z) in ZIGZAG_8X8.iter().enumerate() {
                    h.weight_scale_8x8[i][z] = self.qm.m8x8[i][j];
                }
            }
        }

        let hdr = self.au.first;
        let ref_idc = self.au.nal_ref_idc;
        let max_fn = sps.max_frame_num();
        let max_refs = (sps.max_num_ref_frames as u32).max(1);
        // modelled as CUVID does (C.4.5.3 bumping) so dpb[] positions match its list
        let cap = (self.seq.dpb_frames.clamp(1, 16)) as usize;
        let reorder = if sps.vui.bitstream_restriction_flag { sps.vui.max_num_reorder_frames as usize } else { cap };

        if idr {
            self.rs.slots = [RefPic::default(); 16];
            self.rs.prev_ref_frame_num = 0;
            self.need_idr = false;
        } else if hdr.frame_num != self.rs.prev_ref_frame_num && hdr.frame_num != (self.rs.prev_ref_frame_num + 1) % max_fn {
            // frame_num gap (8.2.5.2): only the last max_num_ref_frames can survive the window
            let gap = (hdr.frame_num + max_fn - self.rs.prev_ref_frame_num - 1) % max_fn;
            let n = gap.min(max_refs);
            for k in 0..n {
                let fnum = (hdr.frame_num + max_fn - n + k) % max_fn;
                let fno = self.frame_num_offset(fnum, false, max_fn);
                self.sliding_window(fnum, max_fn, max_refs);
                let poc = if sps.pic_order_cnt_type != 0 { self.poc_type12(sps, fnum, fno, 1) } else { [0, 0] };
                self.store(RefPic { used: true, pic_idx: -1, frame_num: fnum, poc, non_existing: true, ..Default::default() }, cap, reorder, fnum, max_fn);
                self.rs.prev_frame_num = fnum;
                self.rs.prev_frame_num_offset = fno;
                self.rs.prev_has_mmco5 = false;
                self.rs.prev_ref_frame_num = fnum;
            }
        }

        // POC (8.2.1)
        let mut poc_msb = 0i32;
        let fno = self.frame_num_offset(hdr.frame_num, idr, max_fn);
        let poc: [i32; 2] = match sps.pic_order_cnt_type {
            0 => {
                let (pm, pl) = if idr { (0, 0) } else { (self.rs.prev_poc_msb, self.rs.prev_poc_lsb) };
                let max_lsb = 1i32 << (sps.log2_max_pic_order_cnt_lsb_minus4 + 4);
                let lsb = hdr.pic_order_cnt_lsb as i32;
                poc_msb = if lsb < pl && pl.wrapping_sub(lsb) >= max_lsb / 2 {
                    pm.wrapping_add(max_lsb)
                } else if lsb > pl && lsb.wrapping_sub(pl) > max_lsb / 2 {
                    pm.wrapping_sub(max_lsb)
                } else {
                    pm
                };
                let top = poc_msb.wrapping_add(lsb);
                [top, top.wrapping_add(hdr.delta_pic_order_cnt_bottom)]
            }
            1 => {
                let mut p = self.poc_type1(sps, hdr.frame_num, fno, ref_idc, idr);
                p[0] = p[0].wrapping_add(hdr.delta_pic_order_cnt[0]);
                p[1] = p[0].wrapping_add(sps.offset_for_top_to_bottom_field).wrapping_add(hdr.delta_pic_order_cnt[1]);
                p
            }
            _ => {
                if idr {
                    [0, 0]
                } else {
                    self.poc_type12(sps, hdr.frame_num, fno, ref_idc)
                }
            }
        };

        // round robin over surfaces no reference holds, as CUVID does
        let n = self.num_surfaces.max(1);
        let mut curr = -1i32;
        for k in 0..n {
            let idx = ((self.next_idx + k) % n) as i32;
            if !self.rs.slots.iter().any(|s| s.used && s.pic_idx == idx) {
                curr = idx;
                break;
            }
        }
        if curr < 0 {
            return Err(Reject::unsupported("not enough decode surfaces"));
        }
        self.next_idx = (curr as u32 + 1) % n;

        self.fill_params(sps, &pps, &hdr, ref_idc, poc, curr);
        self.info = PictureInfo {
            idr,
            nal_ref_idc: ref_idc,
            frame_num: hdr.frame_num,
            idr_pic_id: hdr.idr_pic_id,
            top_poc: poc[0],
            bottom_poc: poc[1],
            num_slices: self.au.nslices as u32,
            intra: self.au.intra,
            has_b: self.au.has_b,
            sequence_changed,
            bitstream_offset: self.au.sc[0],
            chroma_format_idc: sps.chroma_format_idc,
            level_idc: sps.level_idc,
            sps_id,
            pps_id,
            curr_pic_idx: curr,
            mmco5: false,
        };

        // reference marking (8.2.5), after fill_params
        let mut mmco5 = false;
        let mut cur_poc = poc;
        let mut cur_frame_num = hdr.frame_num;
        if ref_idc != 0 {
            let mut long = false;
            let mut lt_idx = 0u32;
            if idr {
                if hdr.long_term_reference_flag {
                    long = true;
                    self.rs.max_lt_idx = 0;
                } else {
                    self.rs.max_lt_idx = -1;
                }
            } else if hdr.adaptive_ref_pic_marking_mode_flag {
                let cur_pic_num = hdr.frame_num as i64;
                for m in &hdr.mmco[..hdr.num_mmco as usize] {
                    match m.op {
                        1 => {
                            let x = cur_pic_num - (m.difference_of_pic_nums_minus1 as i64 + 1);
                            if let Some(s) = self.short_by_pic_num(x, hdr.frame_num, max_fn) {
                                self.rs.slots[s].used = false;
                            }
                        }
                        2 => {
                            for s in self.rs.slots.iter_mut() {
                                if s.used && s.long_term && s.long_term_frame_idx == m.long_term_pic_num {
                                    s.used = false;
                                }
                            }
                        }
                        3 => {
                            let x = cur_pic_num - (m.difference_of_pic_nums_minus1 as i64 + 1);
                            if let Some(i) = self.short_by_pic_num(x, hdr.frame_num, max_fn) {
                                for (j, s) in self.rs.slots.iter_mut().enumerate() {
                                    if j != i && s.used && s.long_term && s.long_term_frame_idx == m.long_term_frame_idx {
                                        s.used = false;
                                    }
                                }
                                let s = &mut self.rs.slots[i];
                                s.long_term = true;
                                s.long_term_frame_idx = m.long_term_frame_idx;
                            }
                        }
                        4 => {
                            self.rs.max_lt_idx = m.max_long_term_frame_idx_plus1 as i32 - 1;
                            let max = self.rs.max_lt_idx;
                            for s in self.rs.slots.iter_mut() {
                                if s.used && s.long_term && s.long_term_frame_idx as i32 > max {
                                    s.used = false;
                                }
                            }
                        }
                        5 => {
                            self.rs.slots = [RefPic::default(); 16];
                            self.rs.max_lt_idx = -1;
                            mmco5 = true;
                        }
                        6 => {
                            for s in self.rs.slots.iter_mut() {
                                if s.used && s.long_term && s.long_term_frame_idx == m.long_term_frame_idx {
                                    s.used = false;
                                }
                            }
                            long = true;
                            lt_idx = m.long_term_frame_idx;
                        }
                        _ => {}
                    }
                }
            } else {
                self.sliding_window(hdr.frame_num, max_fn, max_refs);
            }
            if mmco5 {
                let t = cur_poc[0].min(cur_poc[1]);
                cur_poc = [cur_poc[0].wrapping_sub(t), cur_poc[1].wrapping_sub(t)];
                cur_frame_num = 0;
            }
            self.store(
                RefPic { used: true, out: true, pic_idx: curr, frame_num: cur_frame_num, long_term: long, long_term_frame_idx: lt_idx, poc: cur_poc, non_existing: false },
                cap,
                reorder,
                cur_frame_num,
                max_fn,
            );
            self.rs.prev_ref_frame_num = cur_frame_num;
            if mmco5 {
                self.rs.prev_poc_msb = 0;
                self.rs.prev_poc_lsb = cur_poc[0];
            } else {
                self.rs.prev_poc_msb = poc_msb;
                self.rs.prev_poc_lsb = hdr.pic_order_cnt_lsb as i32;
            }
        }
        if ref_idc == 0 {
            let p = RefPic { out: true, pic_idx: curr, frame_num: cur_frame_num, poc: cur_poc, ..Default::default() };
            let min_out = self.rs.slots[..cap].iter().filter(|s| s.out).map(|s| s.poc[0].min(s.poc[1])).min();
            let full = self.free_slot(cap).is_none();
            // C.4.5.2: a non-reference picture output next anyway is not stored
            if !(full && min_out.is_none_or(|m| cur_poc[0].min(cur_poc[1]) < m)) {
                self.store(p, cap, reorder, cur_frame_num, max_fn);
            }
        }
        self.info.mmco5 = mmco5;
        self.rs.prev_frame_num = cur_frame_num;
        self.rs.prev_frame_num_offset = if mmco5 { 0 } else { fno };
        self.rs.prev_has_mmco5 = mmco5;
        self.picture_count += 1;
        Ok(())
    }

    fn frame_num_offset(&self, frame_num: u32, idr: bool, max_fn: u32) -> i32 {
        if idr {
            return 0;
        }
        let prev = if self.rs.prev_has_mmco5 { 0 } else { self.rs.prev_frame_num_offset };
        if self.rs.prev_frame_num > frame_num { prev.wrapping_add(max_fn as i32) } else { prev }
    }

    fn poc_type12(&self, sps: &Sps, frame_num: u32, fno: i32, ref_idc: u8) -> [i32; 2] {
        if sps.pic_order_cnt_type == 1 {
            let mut p = self.poc_type1(sps, frame_num, fno, ref_idc, false);
            p[1] = p[0].wrapping_add(sps.offset_for_top_to_bottom_field);
            return p;
        }
        let t = 2i64 * (fno as i64 + frame_num as i64) - if ref_idc == 0 { 1 } else { 0 };
        let t = t as i32;
        [t, t]
    }

    /// expectedPicOrderCnt for type 1 (8.2.1.2), as [top, top] before the slice deltas.
    fn poc_type1(&self, sps: &Sps, frame_num: u32, fno: i32, ref_idc: u8, idr: bool) -> [i32; 2] {
        let fno = if idr { 0 } else { fno };
        let n = sps.num_ref_frames_in_pic_order_cnt_cycle as i64;
        let mut abs = if n != 0 { fno as i64 + frame_num as i64 } else { 0 };
        if ref_idc == 0 && abs > 0 {
            abs -= 1;
        }
        let mut expected = 0i64;
        if abs > 0 {
            let cycle_cnt = (abs - 1) / n;
            let in_cycle = ((abs - 1) % n) as usize;
            let delta: i64 = sps.offset_for_ref_frame[..n as usize].iter().map(|&x| x as i64).sum();
            expected = cycle_cnt.wrapping_mul(delta);
            for &o in &sps.offset_for_ref_frame[..=in_cycle] {
                expected = expected.wrapping_add(o as i64);
            }
        }
        if ref_idc == 0 {
            expected += sps.offset_for_non_ref_pic as i64;
        }
        let e = expected as i32;
        [e, e]
    }

    fn short_by_pic_num(&self, pic_num: i64, cur_frame_num: u32, max_fn: u32) -> Option<usize> {
        self.rs.slots.iter().position(|s| {
            s.used && !s.long_term && {
                let wrap = if s.frame_num > cur_frame_num { s.frame_num as i64 - max_fn as i64 } else { s.frame_num as i64 };
                wrap == pic_num
            }
        })
    }

    /// 8.2.5.3: drop the short-term frame with the smallest FrameNumWrap when the DPB is full.
    fn sliding_window(&mut self, cur_frame_num: u32, max_fn: u32, max_refs: u32) {
        let used = self.rs.slots.iter().filter(|s| s.used).count() as u32;
        if used >= max_refs {
            self.evict_oldest_short(cur_frame_num, max_fn);
        }
    }

    fn evict_oldest_short(&mut self, cur_frame_num: u32, max_fn: u32) -> bool {
        let mut best: Option<(usize, i64)> = None;
        for (i, s) in self.rs.slots.iter().enumerate() {
            if s.used && !s.long_term {
                let wrap = if s.frame_num > cur_frame_num { s.frame_num as i64 - max_fn as i64 } else { s.frame_num as i64 };
                if best.is_none_or(|(_, w)| wrap < w) {
                    best = Some((i, wrap));
                }
            }
        }
        if let Some((i, _)) = best {
            self.rs.slots[i].used = false;
            return true;
        }
        false
    }

    fn free_slot(&self, cap: usize) -> Option<usize> {
        self.rs.slots[..cap].iter().position(|s| !s.used && !s.out)
    }

    /// Outputs the waiting frame with the smallest POC; frees its buffer if it is not a reference.
    fn bump(&mut self) -> bool {
        let mut best: Option<(usize, i32)> = None;
        for (i, s) in self.rs.slots.iter().enumerate() {
            let p = s.poc[0].min(s.poc[1]);
            if s.out && best.is_none_or(|(_, b)| p < b) {
                best = Some((i, p));
            }
        }
        match best {
            Some((i, _)) => {
                self.rs.slots[i].out = false;
                true
            }
            None => false,
        }
    }

    /// C.4.5.1 / C.4.5.2: bump until a buffer is free, store, then bump while more frames wait
    /// for output than max_num_reorder_frames allows.
    fn store(&mut self, p: RefPic, cap: usize, reorder: usize, cur_frame_num: u32, max_fn: u32) {
        loop {
            if let Some(i) = self.free_slot(cap) {
                self.rs.slots[i] = p;
                break;
            }
            if self.bump() {
                continue;
            }
            // every buffer holds a reference (broken stream): make room
            if !self.evict_oldest_short(cur_frame_num, max_fn)
                && let Some(i) = (0..cap).min_by_key(|&i| self.rs.slots[i].long_term_frame_idx)
            {
                self.rs.slots[i].used = false;
            }
        }
        while self.rs.slots[..cap].iter().filter(|s| s.out).count() > reorder {
            self.bump();
        }
    }

    fn fill_params(&mut self, sps: &Sps, pps: &Pps, hdr: &SliceHeader, ref_idc: u8, poc: [i32; 2], curr: i32) {
        let a = &*self.au;
        let base = a.sc[0];
        for i in 0..a.nslices {
            self.offsets[i] = a.sc[i] - base;
            self.spans[i] = SliceSpan { offset: a.sc[i] - base, len: a.end[i] - a.sc[i], slice_type: a.types[i], first_mb: a.first_mbs[i] };
        }
        let h = &mut *self.pp;
        h.width_in_mbs = sps.pic_width_in_mbs();
        h.frame_height_in_mbs = sps.frame_height_in_mbs();
        h.curr_pic_idx = curr;
        h.ref_pic = ref_idc != 0;
        h.intra = a.intra;
        h.log2_max_frame_num_minus4 = sps.log2_max_frame_num_minus4;
        h.pic_order_cnt_type = sps.pic_order_cnt_type;
        h.log2_max_pic_order_cnt_lsb_minus4 = sps.log2_max_pic_order_cnt_lsb_minus4;
        h.delta_pic_order_always_zero_flag = sps.delta_pic_order_always_zero_flag;
        h.frame_mbs_only_flag = sps.frame_mbs_only_flag;
        h.direct_8x8_inference_flag = sps.direct_8x8_inference_flag;
        h.max_num_ref_frames = sps.max_num_ref_frames;
        h.separate_colour_plane_flag = sps.separate_colour_plane_flag;
        h.bit_depth_luma_minus8 = sps.bit_depth_luma_minus8;
        h.bit_depth_chroma_minus8 = sps.bit_depth_chroma_minus8;
        h.qpprime_y_zero_transform_bypass_flag = sps.qpprime_y_zero_transform_bypass_flag;
        h.mb_adaptive_frame_field_flag = sps.mb_adaptive_frame_field_flag;
        h.entropy_coding_mode_flag = pps.entropy_coding_mode_flag;
        h.bottom_field_pic_order_in_frame_present_flag = pps.bottom_field_pic_order_in_frame_present_flag;
        h.num_ref_idx_l0_default_active_minus1 = pps.num_ref_idx_l0_default_active_minus1;
        h.num_ref_idx_l1_default_active_minus1 = pps.num_ref_idx_l1_default_active_minus1;
        h.weighted_pred_flag = pps.weighted_pred_flag;
        h.weighted_bipred_idc = pps.weighted_bipred_idc;
        h.pic_init_qp_minus26 = pps.pic_init_qp_minus26;
        h.pic_init_qs_minus26 = pps.pic_init_qs_minus26;
        h.deblocking_filter_control_present_flag = pps.deblocking_filter_control_present_flag;
        h.redundant_pic_cnt_present_flag = pps.redundant_pic_cnt_present_flag;
        h.transform_8x8_mode_flag = pps.transform_8x8_mode_flag;
        h.constrained_intra_pred_flag = pps.constrained_intra_pred_flag;
        h.chroma_qp_index_offset = pps.chroma_qp_index_offset;
        h.second_chroma_qp_index_offset = pps.second_chroma_qp_index_offset;
        h.num_slice_groups_minus1 = pps.num_slice_groups_minus1;
        h.slice_group_map_type = pps.slice_group_map_type;
        h.frame_num = hdr.frame_num;
        h.curr_poc = poc;
        for (d, s) in h.dpb.iter_mut().zip(self.rs.slots.iter()) {
            *d = if s.used {
                DpbEntry {
                    used: true,
                    pic_idx: s.pic_idx,
                    frame_idx: if s.long_term { s.long_term_frame_idx } else { s.frame_num },
                    long_term: s.long_term,
                    non_existing: s.non_existing,
                    field_order_cnt: s.poc,
                }
            } else {
                DpbEntry { pic_idx: -1, ..Default::default() }
            };
        }
    }
}

impl Picture<'_> {
    /// Fills the DXVA structures. Slice offsets are relative to [`Picture::bitstream`]. None if
    /// `slices` is too small. `status_report_feedback` must be non-zero and unique per picture.
    pub fn fill_dxva(&self, status_report_feedback: u32, pp: &mut DxvaPicParamsH264, qm: &mut DxvaQmatrixH264, slices: &mut [DxvaSliceH264Short]) -> Option<usize> {
        if slices.len() < self.slices.len() {
            return None;
        }
        let h = self.params;
        let i = self.info;
        let mut bits: u16 = 0;
        // bit 0, field_pic_flag: frames only
        bits |= (h.mb_adaptive_frame_field_flag as u16) << 1;
        bits |= (h.separate_colour_plane_flag as u16) << 2;
        bits |= (i.chroma_format_idc as u16 & 3) << 4;
        bits |= (h.ref_pic as u16) << 6;
        bits |= (h.constrained_intra_pred_flag as u16) << 7;
        bits |= (h.weighted_pred_flag as u16) << 8;
        bits |= (h.weighted_bipred_idc as u16 & 3) << 9;
        bits |= 1 << 11; // MbsConsecutiveFlag: no FMO
        bits |= (h.frame_mbs_only_flag as u16) << 12;
        bits |= (h.transform_8x8_mode_flag as u16) << 13;
        bits |= ((i.level_idc >= 31) as u16) << 14; // MinLumaBipredSize8x8Flag
        bits |= (h.intra as u16) << 15;
        let mut out = DxvaPicParamsH264 {
            wFrameWidthInMbsMinus1: (h.width_in_mbs as i32 - 1) as u16,
            wFrameHeightInMbsMinus1: (h.frame_height_in_mbs as i32 - 1) as u16,
            CurrPic: (h.curr_pic_idx as u8) & 0x7F,
            num_ref_frames: h.max_num_ref_frames,
            wBitFields: bits,
            bit_depth_luma_minus8: h.bit_depth_luma_minus8,
            bit_depth_chroma_minus8: h.bit_depth_chroma_minus8,
            Reserved16Bits: 3,
            StatusReportFeedbackNumber: status_report_feedback,
            RefFrameList: [0xFF; 16],
            CurrFieldOrderCnt: h.curr_poc,
            FieldOrderCntList: [[0; 2]; 16],
            pic_init_qs_minus26: h.pic_init_qs_minus26,
            chroma_qp_index_offset: h.chroma_qp_index_offset,
            second_chroma_qp_index_offset: h.second_chroma_qp_index_offset,
            ContinuationFlag: 1,
            pic_init_qp_minus26: h.pic_init_qp_minus26,
            num_ref_idx_l0_active_minus1: h.num_ref_idx_l0_default_active_minus1,
            num_ref_idx_l1_active_minus1: h.num_ref_idx_l1_default_active_minus1,
            Reserved8BitsA: 0,
            FrameNumList: [0; 16],
            UsedForReferenceFlags: 0,
            NonExistingFrameFlags: 0,
            frame_num: h.frame_num as u16,
            log2_max_frame_num_minus4: h.log2_max_frame_num_minus4,
            pic_order_cnt_type: h.pic_order_cnt_type,
            log2_max_pic_order_cnt_lsb_minus4: h.log2_max_pic_order_cnt_lsb_minus4,
            delta_pic_order_always_zero_flag: h.delta_pic_order_always_zero_flag as u8,
            direct_8x8_inference_flag: h.direct_8x8_inference_flag as u8,
            entropy_coding_mode_flag: h.entropy_coding_mode_flag as u8,
            pic_order_present_flag: h.bottom_field_pic_order_in_frame_present_flag as u8,
            num_slice_groups_minus1: h.num_slice_groups_minus1 as u8,
            slice_group_map_type: h.slice_group_map_type as u8,
            deblocking_filter_control_present_flag: h.deblocking_filter_control_present_flag as u8,
            redundant_pic_cnt_present_flag: h.redundant_pic_cnt_present_flag as u8,
            Reserved8BitsB: 0,
            slice_group_change_rate_minus1: 0,
            SliceGroupMap: [0; 810],
        };
        let mut rfl = [0xFFu8; 16];
        let mut foc = [[0i32; 2]; 16];
        let mut fnl = [0u16; 16];
        let mut used = 0u32;
        let mut nonex = 0u16;
        // from the pre-marking dpb; the live slots already hold the current picture
        for (k, e) in h.dpb.iter().enumerate() {
            if !e.used {
                continue;
            }
            // non-existing frame: DXVA wants a valid index, so use the current one and flag it
            let idx = if e.pic_idx >= 0 { e.pic_idx as u8 } else { h.curr_pic_idx as u8 };
            rfl[k] = (idx & 0x7F) | ((e.long_term as u8) << 7);
            foc[k] = e.field_order_cnt;
            fnl[k] = e.frame_idx as u16;
            used |= 3 << (2 * k);
            if e.non_existing {
                nonex |= 1 << k;
            }
        }
        out.RefFrameList = rfl;
        out.FieldOrderCntList = foc;
        out.FrameNumList = fnl;
        out.UsedForReferenceFlags = used;
        out.NonExistingFrameFlags = nonex;
        *pp = out;
        qm.bScalingLists4x4 = self.qm_zigzag.m4x4;
        qm.bScalingLists8x8 = [self.qm_zigzag.m8x8[0], self.qm_zigzag.m8x8[1]];
        for (d, s) in slices.iter_mut().zip(self.slices.iter()) {
            *d = DxvaSliceH264Short { BSNALunitDataLocation: s.offset, SliceBytesInBuffer: s.len, wBadSliceChopping: 0 };
        }
        Some(self.slices.len())
    }
}
