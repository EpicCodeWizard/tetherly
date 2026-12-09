//! Result codes shared by every backend, and their conversion to and from the wire Status.

use crate::proto::Status;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    Ok = 0,
    NotFound = 1,
    AccessDenied = 2,
    NotConnected = 3,
    Io = 4,
}

impl FsError {
    pub fn as_str(self) -> &'static str {
        match self {
            FsError::Ok => "ok",
            FsError::NotFound => "not found",
            FsError::AccessDenied => "access denied",
            FsError::NotConnected => "not connected",
            FsError::Io => "io error",
        }
    }
    pub fn from_i32(v: i32) -> Self {
        match v {
            0 => FsError::Ok,
            1 => FsError::NotFound,
            2 => FsError::AccessDenied,
            3 => FsError::NotConnected,
            _ => FsError::Io,
        }
    }
}

impl std::fmt::Display for FsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `Ok(())` for FsError::Ok, so `?` works on the C-style codes.
pub type FsResult<T> = Result<T, FsError>;

impl From<usb::pipe::PipeError> for FsError {
    fn from(e: usb::pipe::PipeError) -> Self {
        match e {
            usb::pipe::PipeError::NotConnected => FsError::NotConnected,
            usb::pipe::PipeError::Io => FsError::Io,
        }
    }
}

/// `FsError::from_status` and `to_status`; the codes have the wire Status values.
pub trait StatusCodes {
    fn from_status(s: Status) -> Self;
    fn to_status(self) -> Status;
}

impl StatusCodes for FsError {
    fn from_status(s: Status) -> Self {
        match s {
            Status::Ok => FsError::Ok,
            Status::NotFound => FsError::NotFound,
            Status::AccessDenied => FsError::AccessDenied,
            Status::NotConnected => FsError::NotConnected,
            Status::Io => FsError::Io,
        }
    }
    fn to_status(self) -> Status {
        match self {
            FsError::Ok => Status::Ok,
            FsError::NotFound => Status::NotFound,
            FsError::AccessDenied => Status::AccessDenied,
            FsError::NotConnected => Status::NotConnected,
            FsError::Io => Status::Io,
        }
    }
}
