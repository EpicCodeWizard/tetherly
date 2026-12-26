//! Error types and process exit codes. Exit 5 is only for Bluetooth stack
//! errors; an unpaired phone is not an error.

use std::fmt;

/// Process exit codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    /// Clean shutdown.
    Ok = 0,
    /// Configuration, usage or generic failure.
    Usage = 1,
    /// A launch preflight check failed.
    Preflight = 3,
    /// Unrecoverable Bluetooth stack error.
    Bluetooth = 5,
    /// Another instance holds the mutex; the exe reports it as `Usage` (1).
    AlreadyRunning = 6,
}

impl ExitCode {
    pub fn code(self) -> i32 {
        self as i32
    }

    /// The code the standalone exe exits with.
    pub fn exe_code(code: i32) -> i32 {
        if code == ExitCode::AlreadyRunning.code() {
            ExitCode::Usage.code()
        } else {
            code
        }
    }
}

/// Top-level error type.
#[derive(Debug)]
pub enum AppError {
    /// Preflight failed, with a display-ready hint. The launch path exits directly instead.
    #[allow(dead_code)]
    Preflight(String),
    /// Unrecoverable Bluetooth failure.
    Bluetooth(String),
    /// Configuration or CLI usage problem.
    Config(String),
    /// A WinRT or Win32 call failed, with its HRESULT message.
    Windows(String),
    /// Any other error.
    Other(String),
}

impl AppError {
    /// The process exit code this error maps to.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            AppError::Preflight(_) => ExitCode::Preflight,
            AppError::Bluetooth(_) => ExitCode::Bluetooth,
            // never 5: these are not Bluetooth stack failures
            AppError::Config(_) | AppError::Windows(_) | AppError::Other(_) => ExitCode::Usage,
        }
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AppError::Preflight(m) => write!(f, "preflight failed: {m}"),
            AppError::Bluetooth(m) => write!(f, "bluetooth error: {m}"),
            AppError::Config(m) => write!(f, "configuration error: {m}"),
            AppError::Windows(m) => write!(f, "windows error: {m}"),
            AppError::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for AppError {}

#[cfg(windows)]
impl From<windows::core::Error> for AppError {
    fn from(e: windows::core::Error) -> Self {
        let code = e.code().0 as u32;
        // ATT security failures mean "pair again", not "retry"
        let is_security = matches!(
            code,
            0x80070005 // E_ACCESSDENIED
                | 0x80650005 // E_BLUETOOTH_ATT_INSUFFICIENT_AUTHENTICATION
                | 0x8065000F // E_BLUETOOTH_ATT_INSUFFICIENT_ENCRYPTION
                | 0x80650008 // E_BLUETOOTH_ATT_INSUFFICIENT_AUTHORIZATION
        );
        if is_security {
            AppError::Bluetooth(format!("security error: {e} (0x{code:08X})"))
        } else {
            AppError::Windows(format!("{e} (0x{code:08X})"))
        }
    }
}

impl From<std::io::Error> for AppError {
    fn from(e: std::io::Error) -> Self {
        AppError::Other(format!("io error: {e}"))
    }
}

pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_match_the_contract() {
        assert_eq!(
            AppError::Bluetooth("x".into()).exit_code(),
            ExitCode::Bluetooth
        );
        assert_eq!(ExitCode::Bluetooth.code(), 5);
        assert_eq!(
            AppError::Preflight("x".into()).exit_code(),
            ExitCode::Preflight
        );
        assert_eq!(ExitCode::Preflight.code(), 3);
        assert_eq!(AppError::Config("x".into()).exit_code(), ExitCode::Usage);
        assert_eq!(AppError::Windows("x".into()).exit_code(), ExitCode::Usage);
        assert_eq!(AppError::Other("x".into()).exit_code(), ExitCode::Usage);
        assert_eq!(ExitCode::Usage.code(), 1);
        assert_eq!(ExitCode::Ok.code(), 0);
        assert_eq!(ExitCode::AlreadyRunning.code(), 6);
        assert_eq!(ExitCode::exe_code(6), 1);
        assert_eq!(ExitCode::exe_code(3), 3);
    }
}
