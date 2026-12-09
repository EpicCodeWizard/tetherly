use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;

pub mod uti {
    pub const PLAIN_TEXT: &str = "public.utf8-plain-text";
    pub const URL: &str = "public.url";
    pub const HTML: &str = "public.html";
    pub const RTF: &str = "public.rtf";
    pub const PNG: &str = "public.png";
    pub const JPEG: &str = "public.jpeg";
    pub const DATA: &str = "public.data";
}

pub mod limits {
    pub const MAX_PAYLOAD: u64 = 64 * 1024 * 1024;
    pub const MAX_REPRESENTATIONS: usize = 512;
    pub const MAX_REPRESENTATIONS_PER_SESSION: usize = 1024;
    pub const MAX_ITEMS: usize = 64;
    pub const MAX_SESSION: u64 = 256 * 1024 * 1024;
    pub const MAX_UTI: usize = 1024;
    pub const MAX_NAME: usize = 255;
    pub const MAX_ERROR_MESSAGE: usize = 512;
    pub const MAX_STATUS_REPLY: usize = 4096;
}

pub const WIN_UTI_PREFIX: &str = "com.clipbridge.win.";

#[derive(Clone)]
enum Source {
    Bytes(Bytes),
    File(Arc<PathBuf>),
}

#[derive(Clone)]
pub struct ClipRepresentation {
    pub uti: String,
    pub file_name: Option<String>,
    pub length: u64,
    pub descriptor: Option<WinFormatDescriptor>,
    pub derived: bool,
    src: Source,
}

impl fmt::Debug for ClipRepresentation {
    // never prints payload bytes
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipRepresentation")
            .field("uti", &self.uti)
            .field("length", &self.length)
            .field("derived", &self.derived)
            .field("file", &self.file_name.is_some())
            .finish()
    }
}

fn norm_name(n: Option<String>) -> Option<String> {
    n.filter(|s| !s.is_empty())
}

impl ClipRepresentation {
    pub fn from_bytes(
        uti: impl Into<String>,
        bytes: impl Into<Bytes>,
        file_name: Option<String>,
        descriptor: Option<WinFormatDescriptor>,
        derived: bool,
    ) -> Self {
        let b: Bytes = bytes.into();
        Self { uti: uti.into(), file_name: norm_name(file_name), length: b.len() as u64, descriptor, derived, src: Source::Bytes(b) }
    }

    pub fn from_file(
        uti: impl Into<String>,
        path: impl AsRef<Path>,
        file_name: Option<String>,
        descriptor: Option<WinFormatDescriptor>,
        derived: bool,
    ) -> io::Result<Self> {
        let p = path.as_ref().to_path_buf();
        let len = std::fs::metadata(&p)?.len();
        Ok(Self { uti: uti.into(), file_name: norm_name(file_name), length: len, descriptor, derived, src: Source::File(Arc::new(p)) })
    }

    pub fn from_text(text: &str, uti: &str, derived: bool) -> Self {
        Self::from_bytes(uti, text.as_bytes().to_vec(), None, None, derived)
    }

    pub fn from_win_entry(d: WinFormatDescriptor, payload: impl Into<Bytes>) -> Self {
        let p: Bytes = if d.status == WinEntryStatus::Ok { payload.into() } else { Bytes::new() };
        Self::from_bytes(d.to_uti(), p, None, Some(d), false)
    }

    pub fn from_win_entry_file(d: WinFormatDescriptor, path: &Path) -> io::Result<Self> {
        Self::from_file(d.to_uti(), path, None, Some(d), false)
    }

    pub fn with_derived(&self, derived: bool) -> Self {
        let mut c = self.clone();
        c.derived = derived;
        c
    }

    pub fn retag(&self, uti: &str, file_name: Option<String>) -> Self {
        let mut c = self.clone();
        c.uti = uti.to_string();
        c.file_name = norm_name(file_name);
        c
    }

    pub fn backing_path(&self) -> Option<&Path> {
        match &self.src {
            Source::File(p) => Some(p.as_path()),
            Source::Bytes(_) => None,
        }
    }

    pub fn bytes(&self) -> Option<&Bytes> {
        match &self.src {
            Source::Bytes(b) => Some(b),
            Source::File(_) => None,
        }
    }

    pub fn open_read(&self) -> io::Result<Box<dyn Read + Send>> {
        match &self.src {
            Source::Bytes(b) => Ok(Box::new(io::Cursor::new(b.clone()))),
            Source::File(p) => Ok(Box::new(io::BufReader::with_capacity(81920, std::fs::File::open(p.as_path())?))),
        }
    }

    pub fn read_all(&self) -> io::Result<Bytes> {
        match &self.src {
            Source::Bytes(b) => Ok(b.clone()),
            Source::File(p) => Ok(Bytes::from(std::fs::read(p.as_path())?)),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ClipItem {
    pub reps: Vec<ClipRepresentation>,
}

impl ClipItem {
    pub fn new(reps: Vec<ClipRepresentation>) -> Self {
        Self { reps }
    }
    pub fn single(r: ClipRepresentation) -> Self {
        Self { reps: vec![r] }
    }
    pub fn find(&self, uti: &str) -> Option<&ClipRepresentation> {
        self.reps.iter().find(|r| r.uti == uti)
    }
    pub fn is_file(&self) -> bool {
        self.reps.iter().any(|r| r.file_name.is_some())
    }
}

#[derive(Clone, Debug, Default)]
pub struct ClipContent {
    pub items: Vec<ClipItem>,
}

impl ClipContent {
    pub fn new(items: Vec<ClipItem>) -> Self {
        Self { items }
    }
    pub fn empty() -> Self {
        Self { items: Vec::new() }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WinFormatKind {
    Standard = 1,
    Registered = 2,
    Private = 3,
    GdiObj = 4,
    Display = 5,
}

impl WinFormatKind {
    pub fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            1 => Self::Standard,
            2 => Self::Registered,
            3 => Self::Private,
            4 => Self::GdiObj,
            5 => Self::Display,
            _ => return None,
        })
    }
    pub fn lower_name(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Registered => "registered",
            Self::Private => "private",
            Self::GdiObj => "gdiobj",
            Self::Display => "display",
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WinFormatSource {
    Clipboard = 1,
    Ole = 2,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WinEntryStatus {
    Ok = 0,
    Unavailable = 1,
    TooLarge = 2,
    Timeout = 3,
}

impl WinEntryStatus {
    pub fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            0 => Self::Ok,
            1 => Self::Unavailable,
            2 => Self::TooLarge,
            3 => Self::Timeout,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Ok => "Ok",
            Self::Unavailable => "Unavailable",
            Self::TooLarge => "TooLarge",
            Self::Timeout => "Timeout",
        }
    }
}

pub mod dflags {
    pub const NONE: u8 = 0;
    pub const SYNTHESIZED: u8 = 1;
    pub const BEHAVIOR: u8 = 2;
    pub const HISTORY_FLAG: u8 = 4;
}

pub mod tymed {
    pub const HGLOBAL: u32 = 1;
    pub const FILE: u32 = 2;
    pub const ISTREAM: u32 = 4;
    pub const ISTORAGE: u32 = 8;
    pub const GDI: u32 = 16;
    pub const MFPICT: u32 = 32;
    pub const ENHMF: u32 = 64;
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WinFormatDescriptor {
    pub kind: WinFormatKind,
    pub source: WinFormatSource,
    pub status: WinEntryStatus,
    pub flags: u8,
    pub format_id: u32,
    pub tymed: u32,
    pub aspect: u32,
    pub lindex: i32,
    pub name: String,
}

impl WinFormatDescriptor {
    pub const FIXED_SIZE: usize = 20;

    pub fn to_uti(&self) -> String {
        let mut key = match self.kind {
            WinFormatKind::Registered => {
                let mut s = String::from("r.");
                for b in self.name.as_bytes() {
                    s.push_str(&format!("{b:02x}"));
                }
                s
            }
            WinFormatKind::Standard => format!("s.{}", self.format_id),
            WinFormatKind::Private => format!("p.{}", self.format_id),
            WinFormatKind::GdiObj => format!("g.{}", self.format_id),
            WinFormatKind::Display => format!("d.{}", self.format_id),
        };
        if self.source == WinFormatSource::Ole {
            key.push_str(&format!(".ole.a{}.l{}.t{}", self.aspect, self.lindex, self.tymed));
        }
        format!("{WIN_UTI_PREFIX}{key}")
    }

    pub fn encode(&self) -> Vec<u8> {
        let name = self.name.as_bytes();
        let mut b = Vec::with_capacity(Self::FIXED_SIZE + name.len());
        b.push(self.kind as u8);
        b.push(self.source as u8);
        b.push(self.status as u8);
        b.push(self.flags);
        b.extend_from_slice(&self.format_id.to_be_bytes());
        b.extend_from_slice(&self.tymed.to_be_bytes());
        b.extend_from_slice(&self.aspect.to_be_bytes());
        b.extend_from_slice(&self.lindex.to_be_bytes());
        b.extend_from_slice(name);
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, CbError> {
        if b.len() < Self::FIXED_SIZE || b.len() > Self::FIXED_SIZE + limits::MAX_NAME {
            return Err(CbError::protocol(ErrorCode::BadFrame, "descriptor length"));
        }
        if !(1..=5).contains(&b[0]) || !(1..=2).contains(&b[1]) || b[2] > 3 || (b[3] & !7) != 0 {
            return Err(CbError::protocol(ErrorCode::BadFrame, "descriptor field"));
        }
        let tymed = u32::from_be_bytes(b[8..12].try_into().unwrap());
        if !matches!(tymed, 1 | 4 | 8 | 16 | 32 | 64) {
            return Err(CbError::protocol(ErrorCode::BadFrame, "descriptor tymed"));
        }
        let name_bytes = &b[Self::FIXED_SIZE..];
        if name_bytes.contains(&0) {
            return Err(CbError::protocol(ErrorCode::BadFrame, "descriptor name"));
        }
        let name = std::str::from_utf8(name_bytes).map_err(|_| CbError::protocol(ErrorCode::BadFrame, "descriptor name"))?;
        let kind = WinFormatKind::from_u8(b[0]).unwrap();
        if kind == WinFormatKind::Registered && name.is_empty() {
            return Err(CbError::protocol(ErrorCode::BadFrame, "descriptor name"));
        }
        Ok(Self {
            kind,
            source: if b[1] == 1 { WinFormatSource::Clipboard } else { WinFormatSource::Ole },
            status: WinEntryStatus::from_u8(b[2]).unwrap(),
            flags: b[3],
            format_id: u32::from_be_bytes(b[4..8].try_into().unwrap()),
            tymed,
            aspect: u32::from_be_bytes(b[12..16].try_into().unwrap()),
            lindex: i32::from_be_bytes(b[16..20].try_into().unwrap()),
            name: name.to_string(),
        })
    }

    pub fn with_status(&self, s: WinEntryStatus) -> Self {
        let mut d = self.clone();
        d.status = s;
        d
    }

    pub fn has_flag(&self, f: u8) -> bool {
        self.flags & f != 0
    }
}

#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    BadMagic = 1,
    BadVersion = 2,
    BadFrame = 3,
    TooLarge = 4,
    Timeout = 5,
    Auth = 6,
    Unsupported = 7,
    Empty = 8,
    Busy = 9,
    Sequence = 10,
    Internal = 99,
}

impl ErrorCode {
    pub fn from_u16(v: u16) -> Self {
        match v {
            1 => Self::BadMagic,
            2 => Self::BadVersion,
            3 => Self::BadFrame,
            4 => Self::TooLarge,
            5 => Self::Timeout,
            6 => Self::Auth,
            7 => Self::Unsupported,
            8 => Self::Empty,
            9 => Self::Busy,
            10 => Self::Sequence,
            _ => Self::Internal,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::BadMagic => "BadMagic",
            Self::BadVersion => "BadVersion",
            Self::BadFrame => "BadFrame",
            Self::TooLarge => "TooLarge",
            Self::Timeout => "Timeout",
            Self::Auth => "Auth",
            Self::Unsupported => "Unsupported",
            Self::Empty => "Empty",
            Self::Busy => "Busy",
            Self::Sequence => "Sequence",
            Self::Internal => "Internal",
        }
    }
    pub fn parse_manifest_name(s: &str) -> Option<Option<Self>> {
        Some(Some(match s {
            "TRUNCATED" => return Some(None),
            "BAD_MAGIC" => Self::BadMagic,
            "BAD_VERSION" => Self::BadVersion,
            "BAD_FRAME" => Self::BadFrame,
            "TOO_LARGE" => Self::TooLarge,
            "TIMEOUT" => Self::Timeout,
            "AUTH" => Self::Auth,
            "UNSUPPORTED" => Self::Unsupported,
            "EMPTY" => Self::Empty,
            "BUSY" => Self::Busy,
            "SEQUENCE" => Self::Sequence,
            "INTERNAL" => Self::Internal,
            _ => return None,
        }))
    }
}

/// Messages are fixed literals, never content.
#[derive(Debug)]
pub enum CbError {
    Protocol {
        code: ErrorCode,
        message: String,
    },
    Truncated(String),
    Peer {
        code: ErrorCode,
        message: String,
    },
    Timeout(String),
    Io(io::Error),
    Busy(String),
    Other(String),
}

impl CbError {
    pub fn protocol(code: ErrorCode, m: impl Into<String>) -> Self {
        Self::Protocol { code, message: m.into() }
    }
    pub fn truncated(what: &str) -> Self {
        Self::Truncated(format!("truncated {what}"))
    }
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Protocol { code, .. } => Some(*code),
            _ => None,
        }
    }
    pub fn is_truncated(&self) -> bool {
        matches!(self, Self::Truncated(_))
    }
}

impl fmt::Display for CbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol { code, message } => write!(f, "{}: {message}", code.name()),
            Self::Truncated(m) => write!(f, "{m}"),
            Self::Peer { code, .. } => write!(f, "peer error {}", code.name()),
            Self::Timeout(m) => write!(f, "timeout: {m}"),
            Self::Io(e) => write!(f, "io: {:?}", e.kind()),
            Self::Busy(m) => write!(f, "busy: {m}"),
            Self::Other(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for CbError {}

impl From<io::Error> for CbError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::TimedOut {
            return Self::Timeout(e.to_string());
        }
        if let Some(inner) = e.get_ref().and_then(|i| i.downcast_ref::<CodecIoMarker>()) {
            return inner.0.clone_error();
        }
        Self::Io(e)
    }
}

/// The shared usbmux client's errors keep their variant and text.
impl From<usb::usbmux::aio::UsbmuxError> for CbError {
    fn from(e: usb::usbmux::aio::UsbmuxError) -> Self {
        use usb::usbmux::aio::UsbmuxError;
        match e {
            UsbmuxError::Timeout(m) => Self::Timeout(m),
            UsbmuxError::Io(e) => Self::from(e),
            UsbmuxError::Other(m) => Self::Other(m),
        }
    }
}

#[derive(Debug)]
pub struct CodecIoMarker(pub Box<CbError>);

impl fmt::Display for CodecIoMarker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for CodecIoMarker {}

impl CbError {
    fn clone_error(&self) -> CbError {
        match self {
            Self::Protocol { code, message } => Self::Protocol { code: *code, message: message.clone() },
            Self::Truncated(m) => Self::Truncated(m.clone()),
            Self::Peer { code, message } => Self::Peer { code: *code, message: message.clone() },
            Self::Timeout(m) => Self::Timeout(m.clone()),
            Self::Io(e) => Self::Io(io::Error::new(e.kind(), e.to_string())),
            Self::Busy(m) => Self::Busy(m.clone()),
            Self::Other(m) => Self::Other(m.clone()),
        }
    }
    pub fn into_io(self) -> io::Error {
        io::Error::other(CodecIoMarker(Box::new(self)))
    }
}

pub type CbResult<T> = Result<T, CbError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeMode {
    Wired,
    Wireless,
}

impl BridgeMode {
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Wired => "wired",
            Self::Wireless => "wireless",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeStatus {
    pub mode: String,
    pub pc_name: String,
    pub protocol: i32,
    pub capabilities: Vec<String>,
    pub formats: bool,
    pub paired: bool,
}

/// Never carries clipboard content, tokens or addresses.
#[derive(Clone, Debug, PartialEq)]
pub struct ClipEvent {
    pub at: chrono::DateTime<chrono::Local>,
    pub source: String,
    pub message: String,
    pub bytes: Option<u64>,
    pub items: Option<usize>,
    pub elapsed: Option<std::time::Duration>,
    pub is_error: bool,
}

impl ClipEvent {
    pub fn new(source: &str, message: impl Into<String>) -> Self {
        Self { at: chrono::Local::now(), source: source.into(), message: message.into(), bytes: None, items: None, elapsed: None, is_error: false }
    }
    pub fn error(source: &str, message: impl Into<String>) -> Self {
        let mut e = Self::new(source, message);
        e.is_error = true;
        e
    }
}

pub trait EventLog: Send + Sync {
    fn write(&self, e: ClipEvent);
}

pub trait BridgeContext: Send + Sync {
    fn mode(&self) -> BridgeMode;
    fn pc_name(&self) -> String;
    fn token(&self) -> Option<String>;
    fn require_pairing_on_wired(&self) -> bool;
}

pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

pub trait ClipboardAdapter: Send + Sync {
    fn read(&self) -> BoxFuture<'_, CbResult<ClipContent>>;
    fn write(&self, content: ClipContent) -> BoxFuture<'_, CbResult<()>>;
    /// Work the last `write` left running, as latency stages once it ends. Taken once.
    fn take_followup(&self) -> Option<Followup> {
        None
    }
}

pub type Followup = tokio::sync::oneshot::Receiver<Vec<(&'static str, std::time::Duration)>>;

pub type SessionHandler = Arc<dyn Fn(BridgeMode, &ClipEvent) + Send + Sync>;

pub trait TransportService: Send + Sync {
    fn mode(&self) -> BridgeMode;
    fn is_running(&self) -> bool;
    fn start(&self) -> BoxFuture<'_, CbResult<()>>;
    fn stop(&self) -> BoxFuture<'_, ()>;
    fn set_session_handler(&self, h: Option<SessionHandler>);
    fn failed(&self) -> bool {
        false
    }
}
