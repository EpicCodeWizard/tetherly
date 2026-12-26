//! H.264 parameter-set and slice-header parsing that fills GPU-agnostic picture parameters
//! ([`PictureParams`]) and DXVA's directly (NVDEC's: `gpu_nvidia::cuvid`). Progressive 8-bit
//! 4:2:0, I and P slices; anything else is a [`Reject`] so the caller can fall back to the CUVID
//! parser. No input can make it panic.

mod bits;
pub mod dxva;
pub mod nal;
mod parser;
pub mod pps;
pub mod slice;
pub mod sps;

pub use dxva::{DxvaPicParamsH264, DxvaQmatrixH264, DxvaSliceH264Short};
pub use parser::{Config, DpbEntry, MAX_SLICES, Parser, Picture, PictureInfo, PictureParams, SequenceInfo, SliceSpan};

/// Why the parser refused an access unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectKind {
    /// Valid H.264 outside the supported subset (interlaced, FMO, B-slices, 4:2:2, ...).
    Unsupported,
    /// Bytes that are not valid H.264.
    Malformed,
    /// A slice refers to an SPS or PPS the parser has not seen.
    MissingParams,
    /// The parser is waiting for an IDR picture (at start, or after an earlier refusal).
    NeedIdr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reject {
    pub kind: RejectKind,
    pub reason: &'static str,
}

impl Reject {
    pub(crate) const fn unsupported(reason: &'static str) -> Self {
        Reject { kind: RejectKind::Unsupported, reason }
    }
    pub(crate) const fn malformed(reason: &'static str) -> Self {
        Reject { kind: RejectKind::Malformed, reason }
    }
    pub(crate) const fn missing(reason: &'static str) -> Self {
        Reject { kind: RejectKind::MissingParams, reason }
    }
    pub(crate) const fn need_idr(reason: &'static str) -> Self {
        Reject { kind: RejectKind::NeedIdr, reason }
    }
}

impl core::fmt::Display for Reject {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let k = match self.kind {
            RejectKind::Unsupported => "unsupported",
            RejectKind::Malformed => "malformed",
            RejectKind::MissingParams => "missing parameter set",
            RejectKind::NeedIdr => "waiting for an idr",
        };
        write!(f, "{k}: {}", self.reason)
    }
}

impl std::error::Error for Reject {}

/// Zig-zag (frame) scan: position `i` in bitstream order -> raster index.
pub(crate) const ZIGZAG_4X4: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
pub(crate) const ZIGZAG_8X8: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28, 35, 42,
    49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];
