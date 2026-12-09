//! Plain-data mirrors of `DXVA_PicParams_H264`, `DXVA_Qmatrix_H264` and `DXVA_Slice_H264_Short`
//! from dxva.h (packed, 1040, 224 and 10 bytes), copied byte for byte into the decoder buffers.

#![allow(non_snake_case)]

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct DxvaPicParamsH264 {
    pub wFrameWidthInMbsMinus1: u16,
    pub wFrameHeightInMbsMinus1: u16,
    /// DXVA_PicEntry_H264: Index7Bits | AssociatedFlag << 7.
    pub CurrPic: u8,
    pub num_ref_frames: u8,
    /// field_pic_flag:1 MbaffFrameFlag:1 residual_colour_transform_flag:1 sp_for_switch_flag:1
    /// chroma_format_idc:2 RefPicFlag:1 constrained_intra_pred_flag:1 weighted_pred_flag:1
    /// weighted_bipred_idc:2 MbsConsecutiveFlag:1 frame_mbs_only_flag:1
    /// transform_8x8_mode_flag:1 MinLumaBipredSize8x8Flag:1 IntraPicFlag:1 (LSB first).
    pub wBitFields: u16,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub Reserved16Bits: u16,
    pub StatusReportFeedbackNumber: u32,
    pub RefFrameList: [u8; 16],
    pub CurrFieldOrderCnt: [i32; 2],
    pub FieldOrderCntList: [[i32; 2]; 16],
    pub pic_init_qs_minus26: i8,
    pub chroma_qp_index_offset: i8,
    pub second_chroma_qp_index_offset: i8,
    pub ContinuationFlag: u8,
    pub pic_init_qp_minus26: i8,
    pub num_ref_idx_l0_active_minus1: u8,
    pub num_ref_idx_l1_active_minus1: u8,
    pub Reserved8BitsA: u8,
    pub FrameNumList: [u16; 16],
    pub UsedForReferenceFlags: u32,
    pub NonExistingFrameFlags: u16,
    pub frame_num: u16,
    pub log2_max_frame_num_minus4: u8,
    pub pic_order_cnt_type: u8,
    pub log2_max_pic_order_cnt_lsb_minus4: u8,
    pub delta_pic_order_always_zero_flag: u8,
    pub direct_8x8_inference_flag: u8,
    pub entropy_coding_mode_flag: u8,
    pub pic_order_present_flag: u8,
    pub num_slice_groups_minus1: u8,
    pub slice_group_map_type: u8,
    pub deblocking_filter_control_present_flag: u8,
    pub redundant_pic_cnt_present_flag: u8,
    pub Reserved8BitsB: u8,
    pub slice_group_change_rate_minus1: u16,
    pub SliceGroupMap: [u8; 810],
}

impl Default for DxvaPicParamsH264 {
    fn default() -> Self {
        // SAFETY: integers and integer arrays only.
        unsafe { core::mem::zeroed() }
    }
}

/// Scaling lists in bitstream (zig-zag) order, as DXVA expects.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DxvaQmatrixH264 {
    pub bScalingLists4x4: [[u8; 16]; 6],
    /// [0] intra Y, [1] inter Y.
    pub bScalingLists8x8: [[u8; 64]; 2],
}

impl Default for DxvaQmatrixH264 {
    fn default() -> Self {
        DxvaQmatrixH264 { bScalingLists4x4: [[16; 16]; 6], bScalingLists8x8: [[16; 64]; 2] }
    }
}

#[repr(C, packed)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DxvaSliceH264Short {
    /// Offset of the slice's `00 00 01` start code in the bitstream buffer.
    pub BSNALunitDataLocation: u32,
    /// Start code plus NAL unit bytes.
    pub SliceBytesInBuffer: u32,
    pub wBadSliceChopping: u16,
}

const _: () = {
    assert!(core::mem::size_of::<DxvaPicParamsH264>() == 1040);
    assert!(core::mem::offset_of!(DxvaPicParamsH264, RefFrameList) == 16);
    assert!(core::mem::offset_of!(DxvaPicParamsH264, pic_init_qs_minus26) == 168);
    assert!(core::mem::offset_of!(DxvaPicParamsH264, FrameNumList) == 176);
    assert!(core::mem::offset_of!(DxvaPicParamsH264, UsedForReferenceFlags) == 208);
    assert!(core::mem::offset_of!(DxvaPicParamsH264, frame_num) == 214);
    assert!(core::mem::offset_of!(DxvaPicParamsH264, log2_max_frame_num_minus4) == 216);
    assert!(core::mem::offset_of!(DxvaPicParamsH264, slice_group_change_rate_minus1) == 228);
    assert!(core::mem::offset_of!(DxvaPicParamsH264, SliceGroupMap) == 230);
    assert!(core::mem::size_of::<DxvaQmatrixH264>() == 224);
    assert!(core::mem::size_of::<DxvaSliceH264Short>() == 10);
};
