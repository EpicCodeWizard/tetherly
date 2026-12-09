//! Sequence parameter set (7.3.2.1.1) with VUI (E.1.1) and scaling lists (7.3.2.1.1.1).

use super::Reject;
use super::bits::BitReader;

pub(crate) const DEFAULT_4X4_INTRA: [u8; 16] = [6, 13, 13, 20, 20, 20, 28, 28, 28, 28, 32, 32, 32, 37, 37, 42];
pub(crate) const DEFAULT_4X4_INTER: [u8; 16] = [10, 14, 14, 20, 20, 20, 24, 24, 24, 24, 27, 27, 27, 30, 30, 34];
pub(crate) const DEFAULT_8X8_INTRA: [u8; 64] = [
    6, 10, 10, 13, 11, 13, 16, 16, 16, 16, 18, 18, 18, 18, 18, 23, 23, 23, 23, 23, 23, 25, 25, 25, 25, 25, 25, 25, 27, 27, 27,
    27, 27, 27, 27, 27, 29, 29, 29, 29, 29, 29, 29, 31, 31, 31, 31, 31, 31, 33, 33, 33, 33, 33, 36, 36, 36, 36, 38, 38, 38, 40,
    40, 42,
];
pub(crate) const DEFAULT_8X8_INTER: [u8; 64] = [
    9, 13, 13, 15, 13, 15, 17, 17, 17, 17, 19, 19, 19, 19, 19, 21, 21, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 24, 24, 24,
    24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 27, 27, 27, 27, 27, 27, 28, 28, 28, 28, 28, 30, 30, 30, 30, 32, 32, 32, 33,
    33, 35,
];

/// Scaling matrices in zig-zag order. 8x8: Intra Y, Inter Y, then Cb and Cr (chroma 4:4:4 only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalingMatrices {
    pub m4x4: [[u8; 16]; 6],
    pub m8x8: [[u8; 64]; 6],
}

impl ScalingMatrices {
    pub const FLAT: ScalingMatrices = ScalingMatrices { m4x4: [[16; 16]; 6], m8x8: [[16; 64]; 6] };
}

impl Default for ScalingMatrices {
    fn default() -> Self {
        Self::FLAT
    }
}

/// Raw scaling-list syntax: which lists were sent, and their values (zig-zag order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScalingLists {
    /// Bit i: list i present (0..5 4x4, 6..11 8x8).
    pub present: u16,
    /// Bit i: list i present and signalled "use default".
    pub use_default: u16,
    pub l4: [[u8; 16]; 6],
    pub l8: [[u8; 64]; 6],
}

impl Default for ScalingLists {
    fn default() -> Self {
        ScalingLists { present: 0, use_default: 0, l4: [[16; 16]; 6], l8: [[16; 64]; 6] }
    }
}

fn read_list(r: &mut BitReader, out: &mut [u8]) -> Result<bool, Reject> {
    let (mut last, mut next) = (8i32, 8i32);
    let mut use_default = false;
    for (j, o) in out.iter_mut().enumerate() {
        if next != 0 {
            let delta = r.se_range(-128, 127, "scaling list delta out of range")?;
            next = (last + delta + 256) % 256;
            use_default = j == 0 && next == 0;
        }
        *o = if next == 0 { last as u8 } else { next as u8 };
        last = *o as i32;
    }
    Ok(use_default)
}

/// Reads `count` scaling_list() entries (6 4x4 then up to 6 8x8).
pub(crate) fn read_scaling_lists(r: &mut BitReader, count: usize) -> Result<ScalingLists, Reject> {
    let mut s = ScalingLists::default();
    for i in 0..count {
        if r.flag()? {
            s.present |= 1 << i;
            let d = if i < 6 { read_list(r, &mut s.l4[i])? } else { read_list(r, &mut s.l8[i - 6])? };
            if d {
                s.use_default |= 1 << i;
            }
        }
    }
    Ok(s)
}

/// Resolves the lists with fall-back rule A (`base` = None) or B (`base` = the SPS matrices),
/// table 7-2. `count` = how many lists the syntax could carry (8 or 12, or 6 for a PPS
/// without transform_8x8_mode_flag: the 8x8 lists then keep the SPS values).
pub(crate) fn resolve(s: &ScalingLists, count: usize, base: Option<&ScalingMatrices>) -> ScalingMatrices {
    let mut m = base.copied().unwrap_or(ScalingMatrices::FLAT);
    for i in 0..12 {
        let present = s.present & (1 << i) != 0;
        let dflt = s.use_default & (1 << i) != 0;
        if i < 6 {
            m.m4x4[i] = if present && !dflt {
                s.l4[i]
            } else if present {
                if i < 3 { DEFAULT_4X4_INTRA } else { DEFAULT_4X4_INTER }
            } else if i == 0 || i == 3 {
                match base {
                    Some(b) => b.m4x4[i],
                    None => {
                        if i == 0 {
                            DEFAULT_4X4_INTRA
                        } else {
                            DEFAULT_4X4_INTER
                        }
                    }
                }
            } else {
                m.m4x4[i - 1]
            };
        } else {
            let k = i - 6;
            if i >= count {
                // not in the syntax: keep the base (or flat) values
                if base.is_none() {
                    m.m8x8[k] = [16; 64];
                }
                continue;
            }
            let intra = k % 2 == 0;
            m.m8x8[k] = if present && !dflt {
                s.l8[k]
            } else if present {
                if intra { DEFAULT_8X8_INTRA } else { DEFAULT_8X8_INTER }
            } else if k < 2 {
                match base {
                    Some(b) => b.m8x8[k],
                    None => {
                        if intra {
                            DEFAULT_8X8_INTRA
                        } else {
                            DEFAULT_8X8_INTER
                        }
                    }
                }
            } else {
                m.m8x8[k - 2]
            };
        }
    }
    m
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Vui {
    pub aspect_ratio_idc: u8,
    pub sar_width: u16,
    pub sar_height: u16,
    pub video_signal_type_present: bool,
    pub video_format: u8,
    pub video_full_range_flag: bool,
    pub colour_description_present: bool,
    pub colour_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub timing_info_present: bool,
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    pub fixed_frame_rate_flag: bool,
    pub nal_hrd_present: bool,
    pub vcl_hrd_present: bool,
    /// From the first NAL (else VCL) HRD: bit rate of SchedSelIdx 0 in bits/s.
    pub hrd_bit_rate: u32,
    pub pic_struct_present_flag: bool,
    pub bitstream_restriction_flag: bool,
    pub max_num_reorder_frames: u32,
    pub max_dec_frame_buffering: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Sps {
    pub profile_idc: u8,
    /// constraint_set0..5 flags in bits 7..2 as in the bitstream.
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub sps_id: u8,
    pub chroma_format_idc: u8,
    pub separate_colour_plane_flag: bool,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub qpprime_y_zero_transform_bypass_flag: bool,
    pub seq_scaling_matrix_present_flag: bool,
    pub scaling: ScalingMatrices,
    pub log2_max_frame_num_minus4: u8,
    pub pic_order_cnt_type: u8,
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    pub delta_pic_order_always_zero_flag: bool,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub num_ref_frames_in_pic_order_cnt_cycle: u8,
    pub offset_for_ref_frame: [i32; 255],
    pub max_num_ref_frames: u8,
    pub gaps_in_frame_num_value_allowed_flag: bool,
    pub pic_width_in_mbs_minus1: u32,
    pub pic_height_in_map_units_minus1: u32,
    pub frame_mbs_only_flag: bool,
    pub mb_adaptive_frame_field_flag: bool,
    pub direct_8x8_inference_flag: bool,
    pub frame_cropping_flag: bool,
    pub frame_crop_left_offset: u32,
    pub frame_crop_right_offset: u32,
    pub frame_crop_top_offset: u32,
    pub frame_crop_bottom_offset: u32,
    pub vui_parameters_present_flag: bool,
    pub vui: Vui,
}

impl Sps {
    pub fn max_frame_num(&self) -> u32 {
        1 << (self.log2_max_frame_num_minus4 + 4)
    }
    pub fn pic_width_in_mbs(&self) -> u32 {
        self.pic_width_in_mbs_minus1 + 1
    }
    pub fn frame_height_in_mbs(&self) -> u32 {
        (2 - self.frame_mbs_only_flag as u32) * (self.pic_height_in_map_units_minus1 + 1)
    }
    pub fn chroma_array_type(&self) -> u8 {
        if self.separate_colour_plane_flag { 0 } else { self.chroma_format_idc }
    }
    /// (left, top, right, bottom) of the cropped picture in luma samples.
    pub fn crop_rect(&self) -> (u32, u32, u32, u32) {
        let w = self.pic_width_in_mbs() * 16;
        let h = self.frame_height_in_mbs() * 16;
        if !self.frame_cropping_flag {
            return (0, 0, w, h);
        }
        let (cx, cy) = match self.chroma_array_type() {
            0 => (1, 2 - self.frame_mbs_only_flag as u32),
            1 => (2, 2 * (2 - self.frame_mbs_only_flag as u32)),
            2 => (2, 2 - self.frame_mbs_only_flag as u32),
            _ => (1, 2 - self.frame_mbs_only_flag as u32),
        };
        let l = (cx * self.frame_crop_left_offset).min(w);
        let r = w.saturating_sub(cx * self.frame_crop_right_offset).max(l);
        let t = (cy * self.frame_crop_top_offset).min(h);
        let b = h.saturating_sub(cy * self.frame_crop_bottom_offset).max(t);
        (l, t, r, b)
    }
    /// MaxDpbFrames from the level limits (A.3.1 h, table A-1), capped at 16, and raised to
    /// max_num_ref_frames / max_dec_frame_buffering where those are larger.
    pub fn dpb_frames(&self) -> u32 {
        let max_dpb_mbs: u32 = match self.level_idc {
            9 => 396,
            10 => 396,
            11 if self.constraint_flags & 0x10 != 0 && self.profile_idc != 100 => 396, // level 1b
            11 => 900,
            12 | 13 | 20 => 2376,
            21 => 4752,
            22 | 30 => 8100,
            31 => 18000,
            32 => 20480,
            40 | 41 => 32768,
            42 => 34816,
            50 => 110400,
            51 | 52 => 184320,
            60..=62 => 696320,
            _ => 184320,
        };
        let frame_mbs = (self.pic_width_in_mbs() * self.frame_height_in_mbs()).max(1);
        let mut n = (max_dpb_mbs / frame_mbs).clamp(1, 16);
        if self.vui.bitstream_restriction_flag {
            n = self.vui.max_dec_frame_buffering.max(1);
        }
        n.max(self.max_num_ref_frames as u32).min(16)
    }
}

fn read_hrd(r: &mut BitReader) -> Result<u32, Reject> {
    let cpb_cnt_minus1 = r.ue_max(31, "cpb_cnt_minus1 out of range")?;
    let bit_rate_scale = r.u(4)?;
    let _cpb_size_scale = r.u(4)?;
    let mut first_rate = 0u32;
    for i in 0..=cpb_cnt_minus1 {
        let v = r.ue()?;
        let _cpb_size = r.ue()?;
        let _cbr = r.u(1)?;
        if i == 0 {
            first_rate = ((v as u64 + 1) << (6 + bit_rate_scale)).min(u32::MAX as u64) as u32;
        }
    }
    r.u(5)?; // initial_cpb_removal_delay_length_minus1
    r.u(5)?; // cpb_removal_delay_length_minus1
    r.u(5)?; // dpb_output_delay_length_minus1
    r.u(5)?; // time_offset_length
    Ok(first_rate)
}

fn read_vui(r: &mut BitReader) -> Result<Vui, Reject> {
    let mut v = Vui { video_format: 5, colour_primaries: 2, transfer_characteristics: 2, matrix_coefficients: 2, ..Default::default() };
    if r.flag()? {
        v.aspect_ratio_idc = r.u(8)? as u8;
        if v.aspect_ratio_idc == 255 {
            v.sar_width = r.u(16)? as u16;
            v.sar_height = r.u(16)? as u16;
        }
    }
    if r.flag()? {
        r.u(1)?; // overscan_appropriate_flag
    }
    v.video_signal_type_present = r.flag()?;
    if v.video_signal_type_present {
        v.video_format = r.u(3)? as u8;
        v.video_full_range_flag = r.flag()?;
        v.colour_description_present = r.flag()?;
        if v.colour_description_present {
            v.colour_primaries = r.u(8)? as u8;
            v.transfer_characteristics = r.u(8)? as u8;
            v.matrix_coefficients = r.u(8)? as u8;
        }
    }
    if r.flag()? {
        r.ue_max(5, "chroma_sample_loc_type out of range")?;
        r.ue_max(5, "chroma_sample_loc_type out of range")?;
    }
    v.timing_info_present = r.flag()?;
    if v.timing_info_present {
        v.num_units_in_tick = r.u(32)?;
        v.time_scale = r.u(32)?;
        v.fixed_frame_rate_flag = r.flag()?;
    }
    v.nal_hrd_present = r.flag()?;
    if v.nal_hrd_present {
        v.hrd_bit_rate = read_hrd(r)?;
    }
    v.vcl_hrd_present = r.flag()?;
    if v.vcl_hrd_present {
        let b = read_hrd(r)?;
        if !v.nal_hrd_present {
            v.hrd_bit_rate = b;
        }
    }
    if v.nal_hrd_present || v.vcl_hrd_present {
        r.u(1)?; // low_delay_hrd_flag
    }
    v.pic_struct_present_flag = r.flag()?;
    v.bitstream_restriction_flag = r.flag()?;
    if v.bitstream_restriction_flag {
        r.u(1)?; // motion_vectors_over_pic_boundaries_flag
        r.ue()?; // max_bytes_per_pic_denom
        r.ue()?; // max_bits_per_mb_denom
        r.ue()?; // log2_max_mv_length_horizontal
        r.ue()?; // log2_max_mv_length_vertical
        v.max_num_reorder_frames = r.ue_max(16, "max_num_reorder_frames out of range")?;
        v.max_dec_frame_buffering = r.ue_max(16, "max_dec_frame_buffering out of range")?;
    }
    Ok(v)
}

/// `payload` = the SPS NAL after its header byte.
pub(crate) fn parse_sps(payload: &[u8]) -> Result<Sps, Reject> {
    let mut r = BitReader::new(payload);
    let profile_idc = r.u(8)? as u8;
    let constraint_flags = r.u(8)? as u8;
    let level_idc = r.u(8)? as u8;
    let sps_id = r.ue_max(31, "sps id out of range")? as u8;
    let mut s = Sps {
        profile_idc,
        constraint_flags,
        level_idc,
        sps_id,
        chroma_format_idc: 1,
        separate_colour_plane_flag: false,
        bit_depth_luma_minus8: 0,
        bit_depth_chroma_minus8: 0,
        qpprime_y_zero_transform_bypass_flag: false,
        seq_scaling_matrix_present_flag: false,
        scaling: ScalingMatrices::FLAT,
        log2_max_frame_num_minus4: 0,
        pic_order_cnt_type: 0,
        log2_max_pic_order_cnt_lsb_minus4: 0,
        delta_pic_order_always_zero_flag: false,
        offset_for_non_ref_pic: 0,
        offset_for_top_to_bottom_field: 0,
        num_ref_frames_in_pic_order_cnt_cycle: 0,
        offset_for_ref_frame: [0; 255],
        max_num_ref_frames: 0,
        gaps_in_frame_num_value_allowed_flag: false,
        pic_width_in_mbs_minus1: 0,
        pic_height_in_map_units_minus1: 0,
        frame_mbs_only_flag: true,
        mb_adaptive_frame_field_flag: false,
        direct_8x8_inference_flag: false,
        frame_cropping_flag: false,
        frame_crop_left_offset: 0,
        frame_crop_right_offset: 0,
        frame_crop_top_offset: 0,
        frame_crop_bottom_offset: 0,
        vui_parameters_present_flag: false,
        vui: Vui { video_format: 5, colour_primaries: 2, transfer_characteristics: 2, matrix_coefficients: 2, ..Default::default() },
    };
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        s.chroma_format_idc = r.ue_max(3, "chroma_format_idc out of range")? as u8;
        if s.chroma_format_idc == 3 {
            s.separate_colour_plane_flag = r.flag()?;
        }
        s.bit_depth_luma_minus8 = r.ue_max(6, "bit depth out of range")? as u8;
        s.bit_depth_chroma_minus8 = r.ue_max(6, "bit depth out of range")? as u8;
        s.qpprime_y_zero_transform_bypass_flag = r.flag()?;
        s.seq_scaling_matrix_present_flag = r.flag()?;
        if s.seq_scaling_matrix_present_flag {
            let count = if s.chroma_format_idc == 3 { 12 } else { 8 };
            let lists = read_scaling_lists(&mut r, count)?;
            s.scaling = resolve(&lists, count, None);
        }
    }
    s.log2_max_frame_num_minus4 = r.ue_max(12, "log2_max_frame_num out of range")? as u8;
    s.pic_order_cnt_type = r.ue_max(2, "pic_order_cnt_type out of range")? as u8;
    match s.pic_order_cnt_type {
        0 => s.log2_max_pic_order_cnt_lsb_minus4 = r.ue_max(12, "log2_max_poc_lsb out of range")? as u8,
        1 => {
            s.delta_pic_order_always_zero_flag = r.flag()?;
            s.offset_for_non_ref_pic = r.se()?;
            s.offset_for_top_to_bottom_field = r.se()?;
            s.num_ref_frames_in_pic_order_cnt_cycle = r.ue_max(255, "poc cycle too long")? as u8;
            for i in 0..s.num_ref_frames_in_pic_order_cnt_cycle as usize {
                s.offset_for_ref_frame[i] = r.se()?;
            }
        }
        _ => {}
    }
    s.max_num_ref_frames = r.ue_max(16, "max_num_ref_frames out of range")? as u8;
    s.gaps_in_frame_num_value_allowed_flag = r.flag()?;
    s.pic_width_in_mbs_minus1 = r.ue_max(1023, "picture too wide")?;
    s.pic_height_in_map_units_minus1 = r.ue_max(1023, "picture too tall")?;
    s.frame_mbs_only_flag = r.flag()?;
    if !s.frame_mbs_only_flag {
        s.mb_adaptive_frame_field_flag = r.flag()?;
    }
    s.direct_8x8_inference_flag = r.flag()?;
    s.frame_cropping_flag = r.flag()?;
    if s.frame_cropping_flag {
        s.frame_crop_left_offset = r.ue_max(8192, "crop out of range")?;
        s.frame_crop_right_offset = r.ue_max(8192, "crop out of range")?;
        s.frame_crop_top_offset = r.ue_max(8192, "crop out of range")?;
        s.frame_crop_bottom_offset = r.ue_max(8192, "crop out of range")?;
    }
    s.vui_parameters_present_flag = r.flag()?;
    if s.vui_parameters_present_flag {
        s.vui = read_vui(&mut r)?;
    }
    Ok(s)
}
