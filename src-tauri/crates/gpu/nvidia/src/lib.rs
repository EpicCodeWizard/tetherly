//! NVIDIA acceleration: every CUDA, NVDEC and CUVID call in the process, under one shared CUDA
//! context ([`context`]) and through one driver table ([`cuda`]).

pub mod backend;
pub use backend::BACKEND;
pub mod context;
pub use context::*;
pub mod cuda;
pub mod cuvid;
pub mod interop;
pub mod load;
pub mod nvdec;
pub mod ptx;
pub mod readback;
