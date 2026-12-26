//! TetherFS for Windows: the iPhone's files as a drive letter.
//! The WinFsp volume is C++ in `native/` (tetherfs_volume.dll), driven through `volume`;
//! the protocol, backends and the data link channel are in files-ios.

pub use files_ios::{backend, error, path_util, proto, transport, watch};
pub use files_ios::{log, logf};
pub use logging::crash;

pub mod api;
pub mod app;
pub mod bootstrap;
pub mod cfapi_cleanup;
pub mod child;
pub mod cli;
pub mod device;
pub mod folders;
pub mod setup;
pub mod volume;
