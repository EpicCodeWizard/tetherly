//! Slice header (7.3.3) up to and including dec_ref_pic_marking().

use super::Reject;
use super::bits::BitReader;
use super::pps::Pps;
use super::sps::Sps;

pub const SLICE_P: u8 = 0;
pub const SLICE_B: u8 = 1;
pub const SLICE_I: u8 = 2;
pub const SLICE_SP: u8 = 3;
pub const SLICE_SI: u8 = 4;

pub(crate) const MAX_MMCO: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mmco {
    pub op: u8,
    pub difference_of_pic_nums_minus1: u32,
    pub long_term_pic_num: u32,
    pub long_term_frame_idx: u32,
    pub max_long_term_frame_idx_plus1: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct SliceHeader {
    pub first_mb_in_slice: u32,
    /// slice_type % 5.
    pub slice_type: u8,
    pub pps_id: u8,
    pub frame_num: u32,
    pub idr_pic_id: u32,
    pub pic_order_cnt_lsb: u32,
    pub delta_pic_order_cnt_bottom: i32,
    pub delta_pic_order_cnt: [i32; 2],
    pub redundant_pic_cnt: u32,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub no_output_of_prior_pics_flag: bool,
    pub long_term_reference_flag: bool,
    pub adaptive_ref_pic_marking_mode_flag: bool,
    pub num_mmco: u8,
    pub mmco: [Mmco; MAX_MMCO],
}

impl Default for SliceHeader {
    fn default() -> Self {
        SliceHeader {
            first_mb_in_slice: 0,
            slice_type: 0,
            pps_id: 0,
            frame_num: 0,
            idr_pic_id: 0,
            pic_order_cnt_lsb: 0,
            delta_pic_order_cnt_bottom: 0,
            delta_pic_order_cnt: [0; 2],
            redundant_pic_cnt: 0,
            num_ref_idx_l0_active_minus1: 0,
            num_ref_idx_l1_active_minus1: 0,
            no_output_of_prior_pics_flag: false,
            long_term_reference_flag: false,
            adaptive_ref_pic_marking_mode_flag: false,
            num_mmco: 0,
            mmco: [Mmco::default(); MAX_MMCO],
        }
    }
}

/// Reads first_mb_in_slice, slice_type and pic_parameter_set_id.
pub(crate) fn parse_slice_prefix(r: &mut BitReader) -> Result<(u32, u8, u8), Reject> {
    let first_mb = r.ue_max(139_264, "first_mb_in_slice out of range")?;
    let slice_type = r.ue_max(9, "slice_type out of range")? as u8 % 5;
    let pps_id = r.ue_max(255, "pps id out of range")? as u8;
    Ok((first_mb, slice_type, pps_id))
}

fn skip_ref_pic_list_modification(r: &mut BitReader, num_active_minus1: u8) -> Result<(), Reject> {
    if r.flag()? {
        let mut n = 0u32;
        loop {
            let idc = r.ue_max(5, "modification_of_pic_nums_idc out of range")?;
            match idc {
                0..=2 => {
                    r.ue()?;
                }
                3 => break,
                _ => return Err(Reject::unsupported("mvc ref pic list modification")),
            }
            n += 1;
            if n > num_active_minus1 as u32 + 1 {
                return Err(Reject::malformed("too many ref pic list modifications"));
            }
        }
    }
    Ok(())
}

fn skip_pred_weight_table(r: &mut BitReader, sps: &Sps, l0: u8, l1: Option<u8>) -> Result<(), Reject> {
    r.ue_max(7, "luma_log2_weight_denom out of range")?;
    let chroma = sps.chroma_array_type() != 0;
    if chroma {
        r.ue_max(7, "chroma_log2_weight_denom out of range")?;
    }
    for n in core::iter::once(l0).chain(l1) {
        for _ in 0..=n {
            if r.flag()? {
                r.se()?;
                r.se()?;
            }
            if chroma && r.flag()? {
                r.se()?;
                r.se()?;
                r.se()?;
                r.se()?;
            }
        }
    }
    Ok(())
}

/// Parses the rest of the header after the prefix. `full` = false stops after
/// redundant_pic_cnt (enough to check a later slice belongs to the same picture).
#[allow(clippy::too_many_arguments)]
pub(crate) fn parse_slice_rest(
    r: &mut BitReader,
    h: &mut SliceHeader,
    sps: &Sps,
    pps: &Pps,
    nal_type: u8,
    nal_ref_idc: u8,
    full: bool,
) -> Result<(), Reject> {
    if sps.separate_colour_plane_flag {
        r.u(2)?;
    }
    h.frame_num = r.u(sps.log2_max_frame_num_minus4 as u32 + 4)?;
    if !sps.frame_mbs_only_flag {
        return Err(Reject::unsupported("interlaced stream"));
    }
    let idr = nal_type == 5;
    if idr {
        h.idr_pic_id = r.ue_max(65535, "idr_pic_id out of range")?;
    }
    match sps.pic_order_cnt_type {
        0 => {
            h.pic_order_cnt_lsb = r.u(sps.log2_max_pic_order_cnt_lsb_minus4 as u32 + 4)?;
            if pps.bottom_field_pic_order_in_frame_present_flag {
                h.delta_pic_order_cnt_bottom = r.se()?;
            }
        }
        1 if !sps.delta_pic_order_always_zero_flag => {
            h.delta_pic_order_cnt[0] = r.se()?;
            if pps.bottom_field_pic_order_in_frame_present_flag {
                h.delta_pic_order_cnt[1] = r.se()?;
            }
        }
        _ => {}
    }
    if pps.redundant_pic_cnt_present_flag {
        h.redundant_pic_cnt = r.ue_max(127, "redundant_pic_cnt out of range")?;
    }
    if !full {
        return Ok(());
    }
    let st = h.slice_type;
    if st == SLICE_B {
        r.u(1)?; // direct_spatial_mv_pred_flag
    }
    h.num_ref_idx_l0_active_minus1 = pps.num_ref_idx_l0_default_active_minus1;
    h.num_ref_idx_l1_active_minus1 = pps.num_ref_idx_l1_default_active_minus1;
    if matches!(st, SLICE_P | SLICE_SP | SLICE_B) && r.flag()? {
        h.num_ref_idx_l0_active_minus1 = r.ue_max(31, "num_ref_idx_active out of range")? as u8;
        if st == SLICE_B {
            h.num_ref_idx_l1_active_minus1 = r.ue_max(31, "num_ref_idx_active out of range")? as u8;
        }
    }
    if h.num_ref_idx_l0_active_minus1 > 15 || h.num_ref_idx_l1_active_minus1 > 15 {
        return Err(Reject::malformed("num_ref_idx_active too large for a frame"));
    }
    if st != SLICE_I && st != SLICE_SI {
        skip_ref_pic_list_modification(r, h.num_ref_idx_l0_active_minus1)?;
    }
    if st == SLICE_B {
        skip_ref_pic_list_modification(r, h.num_ref_idx_l1_active_minus1)?;
    }
    if (pps.weighted_pred_flag && matches!(st, SLICE_P | SLICE_SP)) || (pps.weighted_bipred_idc == 1 && st == SLICE_B) {
        let l1 = (st == SLICE_B).then_some(h.num_ref_idx_l1_active_minus1);
        skip_pred_weight_table(r, sps, h.num_ref_idx_l0_active_minus1, l1)?;
    }
    h.num_mmco = 0;
    h.adaptive_ref_pic_marking_mode_flag = false;
    if nal_ref_idc != 0 {
        if idr {
            h.no_output_of_prior_pics_flag = r.flag()?;
            h.long_term_reference_flag = r.flag()?;
        } else {
            h.adaptive_ref_pic_marking_mode_flag = r.flag()?;
            if h.adaptive_ref_pic_marking_mode_flag {
                loop {
                    let op = r.ue_max(6, "mmco out of range")? as u8;
                    if op == 0 {
                        break;
                    }
                    if h.num_mmco as usize >= MAX_MMCO {
                        return Err(Reject::unsupported("too many mmco operations"));
                    }
                    let mut m = Mmco { op, ..Default::default() };
                    if op == 1 || op == 3 {
                        m.difference_of_pic_nums_minus1 = r.ue_max(131_071, "difference_of_pic_nums out of range")?;
                    }
                    if op == 2 {
                        m.long_term_pic_num = r.ue_max(131_071, "long_term_pic_num out of range")?;
                    }
                    if op == 3 || op == 6 {
                        m.long_term_frame_idx = r.ue_max(15, "long_term_frame_idx out of range")?;
                    }
                    if op == 4 {
                        m.max_long_term_frame_idx_plus1 = r.ue_max(16, "max_long_term_frame_idx out of range")?;
                    }
                    h.mmco[h.num_mmco as usize] = m;
                    h.num_mmco += 1;
                }
            }
        }
    }
    Ok(())
}
