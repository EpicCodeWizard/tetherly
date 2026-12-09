//! Tests, fakes, guided phone testers, self tests and benches.

#[cfg(feature = "notifications")]
pub mod notifications;
#[cfg(feature = "clipboard")]
pub mod clipboard;
#[cfg(feature = "files")]
pub mod files;
#[cfg(feature = "camera")]
pub mod camera;
#[cfg(feature = "mirror")]
pub mod mirror;
#[cfg(feature = "microphone")]
pub mod microphone;
#[cfg(feature = "status")]
pub mod status;
#[cfg(feature = "remote")]
pub mod remote;
#[cfg(feature = "speaker")]
pub mod speaker;
#[cfg(feature = "phone")]
pub mod phone;
#[cfg(feature = "gpu")]
pub mod gpu;
#[cfg(feature = "h264")]
pub mod h264;
#[cfg(feature = "airplay")]
pub mod airplay;
