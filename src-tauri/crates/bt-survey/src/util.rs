//! Small shared pieces: the failure type every step returns, hex printing, error-code names and
//! byte readers. Pure, so the names and formatting are unit tested.

use std::fmt;

/// One failed request: a short code (the most specific one available) and a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fail {
    pub code: String,
    pub msg: String,
}

impl Fail {
    pub fn new(code: impl Into<String>, msg: impl Into<String>) -> Fail {
        Fail { code: code.into(), msg: msg.into() }
    }
    pub fn timeout(what: &str, secs: f64) -> Fail {
        Fail::new("TIMEOUT", format!("{what}: no answer within {secs:.1} s"))
    }
    pub fn hr(e: &windows_core::Error) -> Fail {
        let code = e.code().0 as u32;
        let m = e.message();
        let m = m.trim();
        let name = hresult_name(code);
        let msg = match (m.is_empty(), name) {
            (true, Some(n)) => n.to_string(),
            (true, None) => "no message".to_string(),
            (false, Some(n)) => format!("{m} ({n})"),
            (false, None) => m.to_string(),
        };
        Fail::new(format!("HRESULT 0x{code:08X}"), msg)
    }
    pub fn hr_ctx(ctx: &str, e: &windows_core::Error) -> Fail {
        let mut f = Fail::hr(e);
        f.msg = format!("{ctx}: {}", f.msg);
        f
    }
    pub fn wsa(ctx: &str, code: i32) -> Fail {
        Fail::new(format!("WSA {code} {}", wsa_name(code)), format!("{ctx}: {}", wsa_text(code)))
    }
    pub fn att(code: u8, ctx: &str) -> Fail {
        Fail::new(format!("ATT 0x{code:02X}"), format!("{ctx}: {}", att_name(code)))
    }
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.msg)
    }
}

pub type R<T> = Result<T, Fail>;

/// `0A 1B ...` (space separated, upper case).
pub fn hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 3);
    for (i, x) in b.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push_str(&format!("{x:02X}"));
    }
    s
}

/// `0a1b...` (compact, lower case), for JSON.
pub fn hex_compact(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Printable ASCII, other bytes as `.`.
pub fn ascii(b: &[u8]) -> String {
    b.iter().map(|&c| if (0x20..0x7F).contains(&c) { c as char } else { '.' }).collect()
}

/// Parses `0A 1b`, `0a1b`, `0a:1b` into bytes (test samples).
#[cfg(test)]
pub fn parse_hex(s: &str) -> Option<Vec<u8>> {
    let h: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if !h.len().is_multiple_of(2) {
        return None;
    }
    (0..h.len()).step_by(2).map(|i| u8::from_str_radix(&h[i..i + 2], 16).ok()).collect()
}

pub fn be16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]))
}
pub fn le16(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]))
}
pub fn be32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes([*b.get(i)?, *b.get(i + 1)?, *b.get(i + 2)?, *b.get(i + 3)?]))
}
pub fn le32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes([*b.get(i)?, *b.get(i + 1)?, *b.get(i + 2)?, *b.get(i + 3)?]))
}

/// Names of the set bits, from `(bit, name)` pairs, plus any unnamed bits as `bitN`.
pub fn bit_names(v: u64, table: &[(u32, &str)]) -> String {
    let mut out = Vec::new();
    let mut known = 0u64;
    for (bit, name) in table {
        known |= 1u64 << bit;
        if v & (1u64 << bit) != 0 {
            out.push((*name).to_string());
        }
    }
    for b in 0..64 {
        if v & (1u64 << b) != 0 && known & (1u64 << b) == 0 {
            out.push(format!("bit{b}"));
        }
    }
    if out.is_empty() {
        "none".into()
    } else {
        out.join(", ")
    }
}

/// Winsock error names (the ones a Bluetooth socket can produce).
pub fn wsa_name(code: i32) -> &'static str {
    match code {
        10004 => "WSAEINTR",
        10009 => "WSAEBADF",
        10013 => "WSAEACCES",
        10014 => "WSAEFAULT",
        10022 => "WSAEINVAL",
        10024 => "WSAEMFILE",
        10035 => "WSAEWOULDBLOCK",
        10036 => "WSAEINPROGRESS",
        10038 => "WSAENOTSOCK",
        10040 => "WSAEMSGSIZE",
        10041 => "WSAEPROTOTYPE",
        10042 => "WSAENOPROTOOPT",
        10043 => "WSAEPROTONOSUPPORT",
        10044 => "WSAESOCKTNOSUPPORT",
        10045 => "WSAEOPNOTSUPP",
        10046 => "WSAEPFNOSUPPORT",
        10047 => "WSAEAFNOSUPPORT",
        10048 => "WSAEADDRINUSE",
        10049 => "WSAEADDRNOTAVAIL",
        10050 => "WSAENETDOWN",
        10051 => "WSAENETUNREACH",
        10052 => "WSAENETRESET",
        10053 => "WSAECONNABORTED",
        10054 => "WSAECONNRESET",
        10055 => "WSAENOBUFS",
        10056 => "WSAEISCONN",
        10057 => "WSAENOTCONN",
        10058 => "WSAESHUTDOWN",
        10060 => "WSAETIMEDOUT",
        10061 => "WSAECONNREFUSED",
        10064 => "WSAEHOSTDOWN",
        10065 => "WSAEHOSTUNREACH",
        10091 => "WSASYSNOTREADY",
        10093 => "WSANOTINITIALISED",
        10101 => "WSAEDISCON",
        10102 => "WSAENOMORE",
        10108 => "WSASERVICE_NOT_FOUND",
        10109 => "WSATYPE_NOT_FOUND",
        10110 => "WSA_E_NO_MORE",
        10111 => "WSA_E_CANCELLED",
        11001 => "WSAHOST_NOT_FOUND",
        _ => "unknown",
    }
}

/// What a Winsock error most likely means for a Bluetooth socket to the phone.
pub fn wsa_text(code: i32) -> &'static str {
    match code {
        10013 => "access denied",
        10043 => "protocol not supported (no user-mode L2CAP)",
        10044 => "socket type not supported",
        10047 => "address family not supported (no Bluetooth socket support or no radio)",
        10050 => "network down: local radio off or absent",
        10053 => "connection aborted",
        10054 => "connection reset by the phone (link lost)",
        10060 => "timed out: phone out of range, asleep or locked",
        10061 => "connection refused: the phone rejected the channel or another host owns it",
        10064 | 10065 => "host down or unreachable",
        10108 => "service not found in the phone's SDP records",
        10110 => "no more results",
        _ => "see Winsock error codes",
    }
}

/// ATT error names (core and the Apple application errors as seen by ANCS/AMS).
pub fn att_name(code: u8) -> &'static str {
    match code {
        0x01 => "Invalid Handle",
        0x02 => "Read Not Permitted",
        0x03 => "Write Not Permitted",
        0x04 => "Invalid PDU",
        0x05 => "Insufficient Authentication",
        0x06 => "Request Not Supported",
        0x07 => "Invalid Offset",
        0x08 => "Insufficient Authorization",
        0x09 => "Prepare Queue Full",
        0x0A => "Attribute Not Found",
        0x0B => "Attribute Not Long",
        0x0C => "Insufficient Encryption Key Size",
        0x0D => "Invalid Attribute Value Length",
        0x0E => "Unlikely Error",
        0x0F => "Insufficient Encryption",
        0x10 => "Unsupported Group Type",
        0x11 => "Insufficient Resources",
        0x12 => "Database Out Of Sync",
        0x13 => "Value Not Allowed",
        0xA0 => "Application 0xA0 (ANCS Unknown command / AMS Invalid State)",
        0xA1 => "Application 0xA1 (ANCS Invalid command / AMS Invalid Command)",
        0xA2 => "Application 0xA2 (ANCS Invalid parameter / AMS Absent Attribute)",
        0xA3 => "Application 0xA3 (ANCS Action failed)",
        0xFC => "Write Request Rejected",
        0xFD => "CCCD Improperly Configured",
        0xFE => "Procedure Already in Progress",
        0xFF => "Out of Range",
        _ => "unknown ATT error",
    }
}

/// Names for HRESULTs that come up with Bluetooth, audio and devices.
pub fn hresult_name(code: u32) -> Option<&'static str> {
    Some(match code {
        0x80004001 => "E_NOTIMPL",
        0x80004002 => "E_NOINTERFACE",
        0x80004004 => "E_ABORT",
        0x80004005 => "E_FAIL",
        0x8000000B => "E_BOUNDS",
        0x8000000E => "E_ILLEGAL_METHOD_CALL",
        0x80070005 => "E_ACCESSDENIED",
        0x80070057 => "E_INVALIDARG",
        0x80070490 => "ERROR_NOT_FOUND",
        0x8007048F => "ERROR_DEVICE_NOT_CONNECTED",
        0x800710DF => "ERROR_DEVICE_NOT_AVAILABLE",
        0x800704C7 => "ERROR_CANCELLED",
        0x80070015 => "ERROR_NOT_READY",
        0x800705B4 => "ERROR_TIMEOUT",
        0x8007274C => "WSAETIMEDOUT",
        0x8007274D => "WSAECONNREFUSED",
        0x80650005 => "ATT Insufficient Authentication",
        0x80650008 => "ATT Insufficient Authorization",
        0x8065000F => "ATT Insufficient Encryption",
        0x88890004 => "AUDCLNT_E_DEVICE_INVALIDATED",
        0x88890008 => "AUDCLNT_E_UNSUPPORTED_FORMAT",
        0x8889000A => "AUDCLNT_E_DEVICE_IN_USE",
        _ => return None,
    })
}

/// Monotonic milliseconds since the run started.
pub fn t_ms() -> u64 {
    start().elapsed().as_millis() as u64
}

pub fn start() -> std::time::Instant {
    static S: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *S.get_or_init(std::time::Instant::now)
}

/// Milliseconds since 1970 (wall clock).
pub fn unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Median of a non-empty slice.
pub fn median(v: &mut [i32]) -> Option<i32> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[v.len() / 2])
}

/// p-th percentile (0..=100) of the values.
pub fn percentile(v: &[u64], p: f64) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    let mut s = v.to_vec();
    s.sort_unstable();
    let idx = ((p / 100.0) * (s.len() - 1) as f64).round() as usize;
    s.get(idx.min(s.len() - 1)).copied()
}

/// Cuts text to `max` chars with a marker.
pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}... (+{} chars)", s.chars().count() - max)
    }
}

/// Safe file name piece.
pub fn file_safe(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        assert_eq!(hex(&[0x0A, 0xFF, 0]), "0A FF 00");
        assert_eq!(hex_compact(&[0x0A, 0xFF]), "0aff");
        assert_eq!(parse_hex("0a ff:00"), Some(vec![0x0A, 0xFF, 0]));
        assert_eq!(parse_hex("abc"), None);
        assert_eq!(ascii(b"Hi\x00\x7f"), "Hi..");
    }

    #[test]
    fn readers() {
        let b = [0x12, 0x34, 0x56, 0x78];
        assert_eq!(be16(&b, 0), Some(0x1234));
        assert_eq!(le16(&b, 0), Some(0x3412));
        assert_eq!(be32(&b, 0), Some(0x12345678));
        assert_eq!(le32(&b, 0), Some(0x78563412));
        assert_eq!(be16(&b, 3), None);
    }

    #[test]
    fn names() {
        assert_eq!(wsa_name(10061), "WSAECONNREFUSED");
        assert_eq!(wsa_name(10043), "WSAEPROTONOSUPPORT");
        assert_eq!(att_name(0x05), "Insufficient Authentication");
        assert_eq!(hresult_name(0x80070005), Some("E_ACCESSDENIED"));
        assert_eq!(bit_names(0b101, &[(0, "a"), (1, "b")]), "a, bit2");
        assert_eq!(bit_names(0, &[(0, "a")]), "none");
        let f = Fail::wsa("connect", 10061);
        assert_eq!(f.code, "WSA 10061 WSAECONNREFUSED");
    }

    #[test]
    fn stats() {
        assert_eq!(median(&mut [3, 1, 2]), Some(2));
        assert_eq!(percentile(&[10, 20, 30, 40], 95.0), Some(40));
        assert_eq!(percentile(&[], 50.0), None);
        assert_eq!(clip("abcdef", 3), "abc... (+3 chars)");
        assert_eq!(file_safe("a/b c.txt"), "a_b_c.txt");
    }
}
