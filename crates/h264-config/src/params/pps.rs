//! Picture parameter set (7.3.2.2).

use super::Reject;
use super::bits::{BitReader, stop_bit_index};
use super::sps::{ScalingLists, ScalingMatrices, Sps, resolve};

#[derive(Clone, Copy, Debug)]
pub struct Pps {
    pub pps_id: u8,
    pub sps_id: u8,
    pub entropy_coding_mode_flag: bool,
    pub bottom_field_pic_order_in_frame_present_flag: bool,
    pub num_slice_groups_minus1: u32,
    pub slice_group_map_type: u32,
    pub num_ref_idx_l0_default_active_minus1: u8,
    pub num_ref_idx_l1_default_active_minus1: u8,
    pub weighted_pred_flag: bool,
    pub weighted_bipred_idc: u8,
    pub pic_init_qp_minus26: i8,
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub deblocking_filter_control_present_flag: bool,
    pub constrained_intra_pred_flag: bool,
    pub redundant_pic_cnt_present_flag: bool,
    pub transform_8x8_mode_flag: bool,
    pub pic_scaling_matrix_present_flag: bool,
    pub second_chroma_qp_index_offset: i8,
    pub(crate) lists: ScalingLists,
}

impl Pps {
    /// The scaling matrices in force for this PPS under `sps` (zig-zag order).
    pub fn scaling(&self, sps: &Sps) -> ScalingMatrices {
        if !self.pic_scaling_matrix_present_flag {
            return sps.scaling;
        }
        let count = 6 + if self.transform_8x8_mode_flag { if sps.chroma_format_idc == 3 { 6 } else { 2 } } else { 0 };
        let base = if sps.seq_scaling_matrix_present_flag { Some(&sps.scaling) } else { None };
        resolve(&self.lists, count, base)
    }
}

/// `payload` = the PPS NAL after its header byte. `chroma_format_idc` of the referenced SPS
/// decides how many 8x8 lists the syntax carries (3 means six).
pub(crate) fn parse_pps(payload: &[u8], chroma_format_idc_of: impl Fn(u8) -> Option<u8>) -> Result<Pps, Reject> {
    let mut r = BitReader::new(payload);
    let pps_id = r.ue_max(255, "pps id out of range")? as u8;
    let sps_id = r.ue_max(31, "sps id out of range")? as u8;
    let mut p = Pps {
        pps_id,
        sps_id,
        entropy_coding_mode_flag: r.flag()?,
        bottom_field_pic_order_in_frame_present_flag: r.flag()?,
        num_slice_groups_minus1: r.ue_max(7, "num_slice_groups out of range")?,
        slice_group_map_type: 0,
        num_ref_idx_l0_default_active_minus1: 0,
        num_ref_idx_l1_default_active_minus1: 0,
        weighted_pred_flag: false,
        weighted_bipred_idc: 0,
        pic_init_qp_minus26: 0,
        pic_init_qs_minus26: 0,
        chroma_qp_index_offset: 0,
        deblocking_filter_control_present_flag: false,
        constrained_intra_pred_flag: false,
        redundant_pic_cnt_present_flag: false,
        transform_8x8_mode_flag: false,
        pic_scaling_matrix_present_flag: false,
        second_chroma_qp_index_offset: 0,
        lists: ScalingLists::default(),
    };
    if p.num_slice_groups_minus1 > 0 {
        // FMO: keep the id so slices that use it are refused
        return Ok(p);
    }
    p.num_ref_idx_l0_default_active_minus1 = r.ue_max(31, "num_ref_idx_default out of range")? as u8;
    p.num_ref_idx_l1_default_active_minus1 = r.ue_max(31, "num_ref_idx_default out of range")? as u8;
    p.weighted_pred_flag = r.flag()?;
    p.weighted_bipred_idc = r.u(2)? as u8;
    if p.weighted_bipred_idc > 2 {
        return Err(Reject::malformed("weighted_bipred_idc out of range"));
    }
    p.pic_init_qp_minus26 = r.se_range(-62, 25, "pic_init_qp out of range")? as i8;
    p.pic_init_qs_minus26 = r.se_range(-26, 25, "pic_init_qs out of range")? as i8;
    p.chroma_qp_index_offset = r.se_range(-12, 12, "chroma_qp_index_offset out of range")? as i8;
    p.deblocking_filter_control_present_flag = r.flag()?;
    p.constrained_intra_pred_flag = r.flag()?;
    p.redundant_pic_cnt_present_flag = r.flag()?;
    p.second_chroma_qp_index_offset = p.chroma_qp_index_offset;
    let stop = stop_bit_index(payload).ok_or(Reject::malformed("pps has no stop bit"))?;
    if r.consumed() > stop {
        return Err(Reject::malformed("pps truncated"));
    }
    if r.consumed() < stop {
        p.transform_8x8_mode_flag = r.flag()?;
        p.pic_scaling_matrix_present_flag = r.flag()?;
        if p.pic_scaling_matrix_present_flag {
            let chroma = chroma_format_idc_of(sps_id).ok_or(Reject::missing("pps with scaling lists before its sps"))?;
            let count = 6 + if p.transform_8x8_mode_flag { if chroma == 3 { 6 } else { 2 } } else { 0 };
            p.lists = super::sps::read_scaling_lists(&mut r, count)?;
        }
        p.second_chroma_qp_index_offset = r.se_range(-12, 12, "second_chroma_qp_index_offset out of range")? as i8;
        if r.consumed() > stop {
            return Err(Reject::malformed("pps truncated"));
        }
    }
    Ok(p)
}
