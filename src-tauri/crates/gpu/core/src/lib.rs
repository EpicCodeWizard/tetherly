//! The contract between the `gpu` crate and its backends. A backend (gpu-nvidia, gpu-general,
//! gpu-amd, gpu-intel, gpu-cpu) implements [`Backend`] and, for the jobs it can do, the traits
//! in [`hw`]; the `gpu` crate registers it and features reach it only through `gpu`.
//! Nothing here is vendor-specific. See `crates/gpu/docs/API.md`.

pub mod backend;
pub mod hw;
pub mod image;
pub mod surfaces;
pub mod video;

pub use backend::*;
