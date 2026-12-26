//! Plain-data mirror of NVDEC's `CUVIDPICPARAMS` laid out as in `dynlink_cuviddec.h` (x86_64:
//! 4280 bytes, H.264 part at 184), to pass to `cuvidDecodePicture` as `*mut CUVIDPICPARAMS`,
//! and [`fill`], which builds it from h264-config's GPU-agnostic [`Picture`].

#![allow(non_snake_case)]

use h264_config::Picture;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CuvidH264DpbEntry {
    /// Decode surface of the reference frame; -1 for an unused entry or a non-existing frame.
    pub PicIdx: i32,
    /// frame_num (short-term) or LongTermFrameIdx (long-term).
    pub FrameIdx: i32,
    pub is_long_term: i32,
    pub not_existing: i32,
    /// 0 unused, 1 top, 2 bottom, 3 both (frames are always 3).
    pub used_for_reference: i32,
    pub FieldOrderCnt: [i32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CuvidH264PicParams {
    pub log2_max_frame_num_minus4: i32,
    pub pic_order_cnt_type: i32,
    pub log2_max_pic_order_cnt_lsb_minus4: i32,
    pub delta_pic_order_always_zero_flag: i32,
    pub frame_mbs_only_flag: i32,
    pub direct_8x8_inference_flag: i32,
    pub num_ref_frames: i32,
    pub residual_colour_transform_flag: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub qpprime_y_zero_transform_bypass_flag: u8,
    pub entropy_coding_mode_flag: i32,
    pub pic_order_present_flag: i32,
    pub num_ref_idx_l0_active_minus1: i32,
    pub num_ref_idx_l1_active_minus1: i32,
    pub weighted_pred_flag: i32,
    pub weighted_bipred_idc: i32,
    pub pic_init_qp_minus26: i32,
    pub deblocking_filter_control_present_flag: i32,
    pub redundant_pic_cnt_present_flag: i32,
    pub transform_8x8_mode_flag: i32,
    pub MbaffFrameFlag: i32,
    pub constrained_intra_pred_flag: i32,
    pub chroma_qp_index_offset: i32,
    pub second_chroma_qp_index_offset: i32,
    pub ref_pic_flag: i32,
    pub frame_num: i32,
    pub CurrFieldOrderCnt: [i32; 2],
    pub dpb: [CuvidH264DpbEntry; 16],
    /// Raster order.
    pub WeightScale4x4: [[u8; 16]; 6],
    /// Raster order: [0] intra Y, [1] inter Y.
    pub WeightScale8x8: [[u8; 64]; 2],
    pub fmo_aso_enable: u8,
    pub num_slice_groups_minus1: u8,
    pub slice_group_map_type: u8,
    pub pic_init_qs_minus26: i8,
    pub slice_group_change_rate_minus1: u32,
    pub fmo_slice_group_map_addr: u64,
    /// Bit 0: SPS mb_adaptive_frame_field_flag; bit 1: bit 0 is valid.
    pub mb_adaptive_frame_field_flag_bits: u32,
    pub Reserved: [u32; 11],
    /// MVC / SVC extension union, always zero here.
    pub ext: [u64; 18],
}

impl Default for CuvidH264PicParams {
    fn default() -> Self {
        // SAFETY: plain integers and arrays of integers; all-zero is a valid value.
        unsafe { core::mem::zeroed() }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CuvidPicParams {
    pub PicWidthInMbs: i32,
    pub FrameHeightInMbs: i32,
    pub CurrPicIdx: i32,
    pub field_pic_flag: i32,
    pub bottom_field_flag: i32,
    pub second_field: i32,
    pub nBitstreamDataLen: u32,
    /// Points into the caller's access unit buffer (at the start code of the first slice).
    pub pBitstreamData: *const u8,
    pub nNumSlices: u32,
    /// Points into the parser; nNumSlices offsets of each slice's `00 00 01` from pBitstreamData.
    pub pSliceDataOffsets: *const u32,
    pub ref_pic_flag: i32,
    pub intra_pic_flag: i32,
    pub Reserved: [u32; 30],
    pub h264: CuvidH264PicParams,
    /// Rest of the codec-specific union (CodecReserved[1024] is the largest member).
    pub codec_reserved: [u8; 4096 - 984],
}

// SAFETY: the pointers are only used during the borrow that produced them; nothing is owned.
unsafe impl Send for CuvidPicParams {}
unsafe impl Sync for CuvidPicParams {}

impl Default for CuvidPicParams {
    fn default() -> Self {
        // SAFETY: integers, arrays and raw pointers; all-zero (null) is valid.
        unsafe { core::mem::zeroed() }
    }
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(core::mem::size_of::<CuvidH264DpbEntry>() == 28);
    assert!(core::mem::size_of::<CuvidH264PicParams>() == 984);
    assert!(core::mem::offset_of!(CuvidH264PicParams, entropy_coding_mode_flag) == 32);
    assert!(core::mem::offset_of!(CuvidH264PicParams, dpb) == 104);
    assert!(core::mem::offset_of!(CuvidH264PicParams, WeightScale4x4) == 552);
    assert!(core::mem::offset_of!(CuvidH264PicParams, fmo_aso_enable) == 776);
    assert!(core::mem::offset_of!(CuvidH264PicParams, slice_group_change_rate_minus1) == 780);
    assert!(core::mem::offset_of!(CuvidH264PicParams, fmo_slice_group_map_addr) == 784);
    assert!(core::mem::offset_of!(CuvidH264PicParams, Reserved) == 796);
    assert!(core::mem::offset_of!(CuvidH264PicParams, ext) == 840);
    assert!(core::mem::size_of::<CuvidPicParams>() == 4280);
    assert!(core::mem::offset_of!(CuvidPicParams, nBitstreamDataLen) == 24);
    assert!(core::mem::offset_of!(CuvidPicParams, pBitstreamData) == 32);
    assert!(core::mem::offset_of!(CuvidPicParams, nNumSlices) == 40);
    assert!(core::mem::offset_of!(CuvidPicParams, pSliceDataOffsets) == 48);
    assert!(core::mem::offset_of!(CuvidPicParams, ref_pic_flag) == 56);
    assert!(core::mem::offset_of!(CuvidPicParams, Reserved) == 64);
    assert!(core::mem::offset_of!(CuvidPicParams, h264) == 184);
};

/// Fills `out` from one parsed picture, ready for
/// `cuvidDecodePicture(decoder, out as *const _ as *mut CUVIDPICPARAMS)`. `pBitstreamData` points
/// into the caller's access unit and `pSliceDataOffsets` into the parser: both stay valid until
/// the next parse call. Fields CUVID does not use for progressive H.264 keep their value (zero
/// from [`Default`]).
pub fn fill(out: &mut CuvidPicParams, pic: &Picture<'_>) {
    let p = pic.params;
    out.PicWidthInMbs = p.width_in_mbs as i32;
    out.FrameHeightInMbs = p.frame_height_in_mbs as i32;
    out.CurrPicIdx = p.curr_pic_idx;
    out.field_pic_flag = 0;
    out.bottom_field_flag = 0;
    out.second_field = 0;
    out.nBitstreamDataLen = pic.bitstream.len() as u32;
    out.pBitstreamData = pic.bitstream.as_ptr();
    out.nNumSlices = pic.slice_offsets.len() as u32;
    out.pSliceDataOffsets = pic.slice_offsets.as_ptr();
    out.ref_pic_flag = p.ref_pic as i32;
    out.intra_pic_flag = p.intra as i32;
    let h = &mut out.h264;
    h.log2_max_frame_num_minus4 = p.log2_max_frame_num_minus4 as i32;
    h.pic_order_cnt_type = p.pic_order_cnt_type as i32;
    h.log2_max_pic_order_cnt_lsb_minus4 = p.log2_max_pic_order_cnt_lsb_minus4 as i32;
    h.delta_pic_order_always_zero_flag = p.delta_pic_order_always_zero_flag as i32;
    h.frame_mbs_only_flag = p.frame_mbs_only_flag as i32;
    h.direct_8x8_inference_flag = p.direct_8x8_inference_flag as i32;
    h.num_ref_frames = p.max_num_ref_frames as i32;
    h.residual_colour_transform_flag = p.separate_colour_plane_flag as u8;
    h.bit_depth_luma_minus8 = p.bit_depth_luma_minus8;
    h.bit_depth_chroma_minus8 = p.bit_depth_chroma_minus8;
    h.qpprime_y_zero_transform_bypass_flag = p.qpprime_y_zero_transform_bypass_flag as u8;
    h.entropy_coding_mode_flag = p.entropy_coding_mode_flag as i32;
    h.pic_order_present_flag = p.bottom_field_pic_order_in_frame_present_flag as i32;
    h.num_ref_idx_l0_active_minus1 = p.num_ref_idx_l0_default_active_minus1 as i32;
    h.num_ref_idx_l1_active_minus1 = p.num_ref_idx_l1_default_active_minus1 as i32;
    h.weighted_pred_flag = p.weighted_pred_flag as i32;
    h.weighted_bipred_idc = p.weighted_bipred_idc as i32;
    h.pic_init_qp_minus26 = p.pic_init_qp_minus26 as i32;
    h.deblocking_filter_control_present_flag = p.deblocking_filter_control_present_flag as i32;
    h.redundant_pic_cnt_present_flag = p.redundant_pic_cnt_present_flag as i32;
    h.transform_8x8_mode_flag = p.transform_8x8_mode_flag as i32;
    h.MbaffFrameFlag = p.mb_adaptive_frame_field_flag as i32;
    h.constrained_intra_pred_flag = p.constrained_intra_pred_flag as i32;
    h.chroma_qp_index_offset = p.chroma_qp_index_offset as i32;
    h.second_chroma_qp_index_offset = p.second_chroma_qp_index_offset as i32;
    h.ref_pic_flag = p.ref_pic as i32;
    h.frame_num = p.frame_num as i32;
    h.CurrFieldOrderCnt = p.curr_poc;
    for (d, s) in h.dpb.iter_mut().zip(p.dpb.iter()) {
        *d = if s.used {
            CuvidH264DpbEntry {
                PicIdx: s.pic_idx,
                FrameIdx: s.frame_idx as i32,
                is_long_term: s.long_term as i32,
                not_existing: s.non_existing as i32,
                used_for_reference: 3,
                FieldOrderCnt: s.field_order_cnt,
            }
        } else {
            CuvidH264DpbEntry { PicIdx: -1, ..Default::default() }
        };
    }
    h.WeightScale4x4 = p.weight_scale_4x4;
    h.WeightScale8x8 = p.weight_scale_8x8;
    h.fmo_aso_enable = 0;
    h.num_slice_groups_minus1 = p.num_slice_groups_minus1 as u8;
    h.slice_group_map_type = p.slice_group_map_type as u8;
    h.pic_init_qs_minus26 = p.pic_init_qs_minus26;
    h.slice_group_change_rate_minus1 = 0;
    h.fmo_slice_group_map_addr = 0;
    h.mb_adaptive_frame_field_flag_bits = 2 | p.mb_adaptive_frame_field_flag as u32;
}
