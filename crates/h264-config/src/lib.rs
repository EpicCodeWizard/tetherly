//! H.264 parsing, GPU-agnostic: the parameter-set and slice parser ([`params`], re-exported at
//! the root), Annex-B start-code scanning ([`nal_scan`]) and the light header reader the camera's
//! assembler uses on its hot path ([`headers`]: SPS size, slice type, HEVC SPS size).

pub mod headers;
pub mod nal_scan;
pub mod params;
pub use params::*;
