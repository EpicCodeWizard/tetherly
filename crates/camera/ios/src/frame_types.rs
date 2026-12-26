//! Fixed-size `Copy` records handed between pipeline stages by value.

use crate::spsc::SpscRing;

pub const AU_IDR: u32 = 1 << 0;
pub const AU_HAS_SPS: u32 = 1 << 1;
pub const AU_HAS_PPS: u32 = 1 << 2;
pub const AU_NEEDS_PARAMS: u32 = 1 << 3; // decoder must feed the cached SPS/PPS first
pub const AU_SEQ_CHANGE: u32 = 1 << 4;
pub const AU_HEVC: u32 = 1 << 5; // assembled from an HEVC stream (the decoder switches its parser)
pub const AU_SKIP: u32 = 1 << 31; // not decodable (pre-IDR); decoder only releases the bytes

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum CloseReason {
    #[default]
    None = 0,
    Aud,
    NonVcl,
    NextSlice,
    Length,
    EndOfStream,
}

/// QPC ticks unless noted. 0 means the stage was not reached.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameTiming {
    pub seq: u64,
    pub phone_frame_id: u64,
    pub phone_capture_us: u64,
    pub phone_encode_out_us: u64,
    pub bytes: u32,
    pub flags: u32,
    pub slices: u16,
    pub close: CloseReason,
    pub t_recv_first: u64,
    pub t_recv_last: u64,
    pub t_au_complete: u64,
    pub t_decode_dequeue: u64,
    pub t_decode_submit: u64,
    pub t_parse_return: u64,
    pub t_map_dequeue: u64,
    pub t_decode_done: u64,
    pub t_mapped: u64,
    pub t_dma_done: u64,
    pub t_published_ds: u64,
    pub t_published_mf: u64,
    pub gpu_dma_us: f32,
}

/// NAL start offsets an `AuItem` carries; an AU with more NALs is scanned again by the parser.
pub const AU_MAX_NALS: usize = 72;

#[derive(Clone, Copy, Debug)]
pub struct AuItem {
    pub start: u64,
    pub end: u64,
    pub t: FrameTiming,
    /// Offset of each NAL's `00 00 01` from `start`; `n_nals` 0 means unknown.
    pub n_nals: u16,
    pub nals: [u32; AU_MAX_NALS],
}

impl Default for AuItem {
    fn default() -> Self {
        AuItem {
            start: 0,
            end: 0,
            t: FrameTiming::default(),
            n_nals: 0,
            nals: [0; AU_MAX_NALS],
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct PicItem {
    pub pic_idx: i32,
    /// 1: stale before decode (another AU was already queued), the mapper need not publish it.
    pub stale: u32,
    pub surf_gen: u32,
    pub au_hash: u64,
    pub t: FrameTiming,
}

#[derive(Clone, Copy)]
pub struct ParamBlob {
    pub len: u32,
    pub bytes: [u8; 1020], // Annex-B SPS + PPS with start codes
}

pub type AuRing = SpscRing<AuItem, 256>;
pub type PicRing = SpscRing<PicItem, 64>;
pub type ParamRing = SpscRing<ParamBlob, 16>;
pub type TimingRing = SpscRing<FrameTiming, 4096>;

/// recv to assembler: (arena end, recv QPC); qpc 0 marks the end of the source, 1 a resync.
#[derive(Clone, Copy, Default)]
pub struct RecvChunk {
    pub end: u64,
    pub qpc: u64,
}
pub type ChunkRing = SpscRing<RecvChunk, 4096>;

#[derive(Clone, Copy, Default)]
pub struct FrameLength {
    pub phone_frame_id: u64,
    pub bytes: u64,
}
pub type LengthRing = SpscRing<FrameLength, 1024>;
