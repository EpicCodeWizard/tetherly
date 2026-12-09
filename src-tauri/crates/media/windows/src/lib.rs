//! media, Windows side: the iPhone's now-playing card in the Windows media
//! flyout (SMTC), its Start-menu identity, and the media runtime.

pub mod media;
pub mod media_identity;
pub mod registry;
pub mod smtc;

pub(crate) use media_ios::ams;
