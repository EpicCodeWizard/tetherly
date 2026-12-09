//! Process exit codes, part of the CLI contract.

/// The numeric values are a public contract: do not renumber.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ExitCode {
    Ok = 0,
    Generic = 1,
    BadArgs = 2,
    NotFoundOrNotOwned = 3,
    PairingFailed = 4,
    /// `RequestTimedOut`.
    OpenTimedOut = 5,
    /// `DeniedBySystem`: another owner holds the sink.
    OpenDenied = 6,
    /// OS older than build 19041 or the A2DP sink API is missing.
    Unsupported = 7,
    /// Radio off or no radio.
    RadioOff = 8,
    Interrupted = 130,
}

impl ExitCode {
    pub fn code(self) -> i32 {
        self as u8 as i32
    }
}

impl From<ExitCode> for std::process::ExitCode {
    fn from(e: ExitCode) -> Self {
        std::process::ExitCode::from(e as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_match_the_contract() {
        assert_eq!(ExitCode::Ok.code(), 0);
        assert_eq!(ExitCode::Generic.code(), 1);
        assert_eq!(ExitCode::BadArgs.code(), 2);
        assert_eq!(ExitCode::NotFoundOrNotOwned.code(), 3);
        assert_eq!(ExitCode::PairingFailed.code(), 4);
        assert_eq!(ExitCode::OpenTimedOut.code(), 5);
        assert_eq!(ExitCode::OpenDenied.code(), 6);
        assert_eq!(ExitCode::Unsupported.code(), 7);
        assert_eq!(ExitCode::RadioOff.code(), 8);
        assert_eq!(ExitCode::Interrupted.code(), 130);
    }
}
