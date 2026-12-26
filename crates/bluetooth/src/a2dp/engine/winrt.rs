//! WinRT plumbing for the sink: speaker error mapping, blocking `.join()` bridges and OS probes.
//! Apartments, the OS build and type probes are the shared [`crate::com`].

use crate::a2dp::engine::error::{Error, Result};

pub use crate::com::Apartment;

/// The calling thread's MTA for the run (left on drop when this call entered it).
pub fn init_mta() -> Result<Apartment> {
    Apartment::mta().ctx("RoInitialize(MTA)")
}

pub fn winrt_err(context: &str, e: windows_core::Error) -> Error {
    Error::Winrt {
        context: context.to_string(),
        hresult: e.code().0,
        message: e.message(),
    }
}

pub trait Ctx<T> {
    fn ctx(self, context: &str) -> Result<T>;
}

impl<T> Ctx<T> for core::result::Result<T, windows_core::Error> {
    fn ctx(self, context: &str) -> Result<T> {
        self.map_err(|e| winrt_err(context, e))
    }
}

/// Block the current (MTA) thread on an `IAsyncOperation`, mapping errors.
pub fn block_op<T: windows_core::RuntimeType>(
    op: windows_future::IAsyncOperation<T>,
    context: &str,
) -> Result<T> {
    crate::com::block_op(op).ctx(context)
}

/// Block the current (MTA) thread on an `IAsyncAction`, mapping errors.
pub fn block_action(action: windows_future::IAsyncAction, context: &str) -> Result<()> {
    crate::com::block_action(action).ctx(context)
}

pub use crate::com::{api_type_present, os_build};

pub const AUDIO_PLAYBACK_CONNECTION_TYPE: &str = "Windows.Media.Audio.AudioPlaybackConnection";

/// Windows 10 build 19041+.
pub fn a2dp_sink_api_present() -> bool {
    api_type_present(AUDIO_PLAYBACK_CONNECTION_TYPE)
}

/// Windows 10, version 2004.
pub const MIN_OS_BUILD: u32 = 19041;
