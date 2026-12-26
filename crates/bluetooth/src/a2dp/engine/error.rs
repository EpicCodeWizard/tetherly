//! The engine error type and its mapping to exit codes.

use crate::a2dp::exit::ExitCode;

/// Cross-platform: WinRT failures are kept as a raw HRESULT and message in [`Error::Winrt`].
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("unsupported: {0}")]
    Unsupported(String),

    #[error("bluetooth radio is off")]
    RadioOff,

    #[error("no bluetooth radio found")]
    NoRadio,

    #[error("radio access denied: {0}")]
    RadioAccessDenied(String),

    #[error("no device matched selector: {0}")]
    DeviceNotFound(String),

    #[error("selector is ambiguous; candidates: {}", .0.join(", "))]
    AmbiguousSelector(Vec<String>),

    #[error("this process does not own a connection for {0}")]
    NotOwned(String),

    #[error("pairing failed: {0}")]
    PairingFailed(String),

    #[error("open timed out (RequestTimedOut)")]
    OpenTimedOut,

    #[error("open denied by system (DeniedBySystem) — another owner may hold the sink")]
    OpenDenied,

    #[error("open failed: {0}")]
    OpenFailed(String),

    /// Also used for other bad arguments (exit 2).
    #[error("bad selector: {0}")]
    BadSelector(String),

    #[error("{context}: {}", crate::a2dp::engine::hresult::describe(*.hresult, .message))]
    Winrt {
        context: String,
        hresult: i32,
        message: String,
    },

    #[error("config error: {0}")]
    Config(String),

    /// A stop arrived while the operation was still running.
    #[error("interrupted")]
    Interrupted,

    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Error {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Error::Unsupported(_) => ExitCode::Unsupported,
            Error::RadioOff | Error::NoRadio | Error::RadioAccessDenied(_) => ExitCode::RadioOff,
            Error::DeviceNotFound(_) | Error::AmbiguousSelector(_) | Error::NotOwned(_) => {
                ExitCode::NotFoundOrNotOwned
            }
            Error::PairingFailed(_) => ExitCode::PairingFailed,
            Error::OpenTimedOut => ExitCode::OpenTimedOut,
            Error::OpenDenied => ExitCode::OpenDenied,
            Error::BadSelector(_) => ExitCode::BadArgs,
            Error::Interrupted => ExitCode::Interrupted,
            Error::OpenFailed(_) | Error::Winrt { .. } | Error::Config(_) | Error::Other(_) => {
                ExitCode::Generic
            }
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_code_mapping_covers_the_contract() {
        assert_eq!(
            Error::Unsupported("x".into()).exit_code(),
            ExitCode::Unsupported
        );
        assert_eq!(Error::RadioOff.exit_code(), ExitCode::RadioOff);
        assert_eq!(Error::NoRadio.exit_code(), ExitCode::RadioOff);
        assert_eq!(
            Error::DeviceNotFound("aa".into()).exit_code(),
            ExitCode::NotFoundOrNotOwned
        );
        assert_eq!(
            Error::AmbiguousSelector(vec!["a".into(), "b".into()]).exit_code(),
            ExitCode::NotFoundOrNotOwned
        );
        assert_eq!(
            Error::NotOwned("aa".into()).exit_code(),
            ExitCode::NotFoundOrNotOwned
        );
        assert_eq!(
            Error::PairingFailed("Failed".into()).exit_code(),
            ExitCode::PairingFailed
        );
        assert_eq!(Error::OpenTimedOut.exit_code(), ExitCode::OpenTimedOut);
        assert_eq!(Error::OpenDenied.exit_code(), ExitCode::OpenDenied);
        assert_eq!(
            Error::BadSelector("?".into()).exit_code(),
            ExitCode::BadArgs
        );
        assert_eq!(
            Error::Winrt {
                context: "Open".into(),
                hresult: 0x8007_0490u32 as i32,
                message: "not found".into(),
            }
            .exit_code(),
            ExitCode::Generic
        );
    }

    #[test]
    fn winrt_display_uses_friendly_hresult() {
        let e = Error::Winrt {
            context: "OpenAsync".into(),
            hresult: 0x8007_0005u32 as i32,
            message: "raw".into(),
        };
        let s = e.to_string();
        assert!(s.contains("OpenAsync"));
        assert!(s.contains("0x80070005"));
        assert!(s.contains("access denied"));
    }
}
