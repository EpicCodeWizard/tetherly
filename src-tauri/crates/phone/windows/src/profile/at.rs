//! AT layer: a tolerant line parser that surfaces unsolicited lines immediately,
//! even mid round trip, plus builders for the commands the HF sends.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AtLine {
    Ok,
    Error,
    CmeError(u16),
    NoCarrier,
    Busy,
    NoAnswer,
    Delayed,
    Blacklisted,
    Ring,
    /// An unsolicited or intermediate `+NAME: args` (or `+NAME` with no args).
    Response {
        name: String,
        args: String,
    },
    /// Unclassified; callers log it at debug and ignore it.
    Unknown(String),
}

impl AtLine {
    /// A final result code ends a command round trip.
    pub fn is_final(&self) -> bool {
        matches!(
            self,
            AtLine::Ok
                | AtLine::Error
                | AtLine::CmeError(_)
                | AtLine::NoCarrier
                | AtLine::Busy
                | AtLine::NoAnswer
                | AtLine::Delayed
                | AtLine::Blacklisted
        )
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, AtLine::Ok)
    }

    fn classify(line: &str) -> AtLine {
        let t = line.trim();
        match t {
            "OK" => AtLine::Ok,
            "ERROR" => AtLine::Error,
            "RING" => AtLine::Ring,
            "BUSY" => AtLine::Busy,
            "NO CARRIER" => AtLine::NoCarrier,
            "NO ANSWER" => AtLine::NoAnswer,
            "DELAYED" => AtLine::Delayed,
            "BLACKLISTED" => AtLine::Blacklisted,
            _ => {
                if let Some(rest) = t.strip_prefix("+CME ERROR:") {
                    return AtLine::CmeError(rest.trim().parse().unwrap_or(0));
                }
                if let Some(rest) = t.strip_prefix('+') {
                    if let Some((name, args)) = rest.split_once(':') {
                        return AtLine::Response {
                            name: name.trim().to_string(),
                            args: args.trim().to_string(),
                        };
                    }
                    return AtLine::Response {
                        name: rest.trim().to_string(),
                        args: String::new(),
                    };
                }
                AtLine::Unknown(t.to_string())
            }
        }
    }
}

/// Accumulates bytes and yields complete AT lines. Handles `\r\n`, `\n`, `\r`,
/// and lines split across RFCOMM frames.
#[derive(Default)]
pub struct AtParser {
    buf: String,
}

impl AtParser {
    pub fn new() -> Self {
        AtParser::default()
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<AtLine> {
        // AT is ASCII; lossy decoding keeps the parser infallible
        self.buf.push_str(&String::from_utf8_lossy(bytes));
        let mut out = Vec::new();
        // a trailing partial line stays buffered
        while let Some(term) = self.buf.find(['\r', '\n']) {
            let line: String = self.buf[..term].to_string();
            let mut end = term;
            let bytes = self.buf.as_bytes();
            while end < bytes.len() && (bytes[end] == b'\r' || bytes[end] == b'\n') {
                end += 1;
            }
            self.buf.drain(..end);
            if !line.trim().is_empty() {
                out.push(AtLine::classify(&line));
            }
        }
        out
    }
}

pub fn command_line(body: &str) -> Vec<u8> {
    format!("AT{body}\r").into_bytes()
}

pub mod cmd {
    use super::command_line;

    pub fn brsf(features: u16) -> Vec<u8> {
        command_line(&format!("+BRSF={features}"))
    }
    pub fn bac(codec_ids: &[u8]) -> Vec<u8> {
        let list = codec_ids
            .iter()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(",");
        command_line(&format!("+BAC={list}"))
    }
    pub fn cind_test() -> Vec<u8> {
        command_line("+CIND=?")
    }
    pub fn cind_read() -> Vec<u8> {
        command_line("+CIND?")
    }
    pub fn cmer_enable() -> Vec<u8> {
        command_line("+CMER=3,0,0,1")
    }
    pub fn chld_test() -> Vec<u8> {
        command_line("+CHLD=?")
    }
    pub fn clip(enable: bool) -> Vec<u8> {
        command_line(&format!("+CLIP={}", enable as u8))
    }
    pub fn ccwa(enable: bool) -> Vec<u8> {
        command_line(&format!("+CCWA={}", enable as u8))
    }
    pub fn cmee(enable: bool) -> Vec<u8> {
        command_line(&format!("+CMEE={}", enable as u8))
    }
    pub fn nrec(enable: bool) -> Vec<u8> {
        command_line(&format!("+NREC={}", enable as u8))
    }
    pub fn bcs(codec_id: u8) -> Vec<u8> {
        command_line(&format!("+BCS={codec_id}"))
    }
    pub fn clcc() -> Vec<u8> {
        command_line("+CLCC")
    }
    pub fn answer() -> Vec<u8> {
        command_line("A")
    }
    pub fn chup() -> Vec<u8> {
        command_line("+CHUP")
    }
    pub fn dial(number: &str) -> Vec<u8> {
        command_line(&format!("D{number};"))
    }
    pub fn dial_last() -> Vec<u8> {
        command_line("+BLDN")
    }
    pub fn chld(arg: &str) -> Vec<u8> {
        command_line(&format!("+CHLD={arg}"))
    }
    pub fn btrh(arg: &str) -> Vec<u8> {
        command_line(&format!("+BTRH={arg}"))
    }
    pub fn vts(digit: char) -> Vec<u8> {
        command_line(&format!("+VTS={digit}"))
    }
    pub fn vgs(level: u8) -> Vec<u8> {
        command_line(&format!("+VGS={level}"))
    }
    pub fn vgm(level: u8) -> Vec<u8> {
        command_line(&format!("+VGM={level}"))
    }
    pub fn bcc() -> Vec<u8> {
        command_line("+BCC")
    }
    pub fn bind_set() -> Vec<u8> {
        command_line("+BIND=1,2")
    }
    pub fn bind_test() -> Vec<u8> {
        command_line("+BIND=?")
    }
    pub fn bind_read() -> Vec<u8> {
        command_line("+BIND?")
    }
    pub fn xapl(vendor: &str, features: u8) -> Vec<u8> {
        command_line(&format!("+XAPL={vendor},{features}"))
    }
    pub fn iphoneaccev_battery(level_0_9: u8) -> Vec<u8> {
        command_line(&format!("+IPHONEACCEV=1,1,{}", level_0_9.min(9)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_finals() {
        assert_eq!(AtLine::classify("OK"), AtLine::Ok);
        assert_eq!(AtLine::classify("ERROR"), AtLine::Error);
        assert_eq!(AtLine::classify("+CME ERROR: 30"), AtLine::CmeError(30));
        assert_eq!(AtLine::classify("NO CARRIER"), AtLine::NoCarrier);
        assert!(AtLine::classify("OK").is_final());
    }

    #[test]
    fn classify_unsolicited() {
        assert_eq!(
            AtLine::classify("+CIEV: 2,1"),
            AtLine::Response {
                name: "CIEV".into(),
                args: "2,1".into()
            }
        );
        assert_eq!(AtLine::classify("RING"), AtLine::Ring);
    }

    #[test]
    fn split_lines_across_frames() {
        // split mid-line across two pushes must reassemble
        let mut p = AtParser::new();
        assert!(p.push(b"\r\n+BRSF:").is_empty());
        let lines = p.push(b" 4079\r\nOK\r\n");
        assert_eq!(
            lines,
            vec![
                AtLine::Response {
                    name: "BRSF".into(),
                    args: "4079".into()
                },
                AtLine::Ok
            ]
        );
    }

    #[test]
    fn interleaved_unsolicited_within_roundtrip() {
        // unsolicited +CIEV between the intermediate response and OK
        let mut p = AtParser::new();
        let lines = p.push(b"\r\n+CLCC: 1,1,0,0,0,\"+15551234567\",145\r\n+CIEV: 2,1\r\nOK\r\n");
        assert_eq!(lines.len(), 3);
        assert!(matches!(lines[0], AtLine::Response { .. }));
        assert!(matches!(lines[1], AtLine::Response { .. }));
        assert_eq!(lines[2], AtLine::Ok);
    }

    #[test]
    fn tolerates_lone_cr_and_lf() {
        let mut p = AtParser::new();
        let lines = p.push(b"RING\rOK\n+CIEV: 1,0\r\n");
        assert_eq!(lines[0], AtLine::Ring);
        assert_eq!(lines[1], AtLine::Ok);
        assert!(matches!(lines[2], AtLine::Response { .. }));
    }

    #[test]
    fn command_serialization() {
        assert_eq!(cmd::brsf(1015), b"AT+BRSF=1015\r".to_vec());
        assert_eq!(cmd::bac(&[1, 2, 3]), b"AT+BAC=1,2,3\r".to_vec());
        assert_eq!(cmd::dial("+15551234567"), b"ATD+15551234567;\r".to_vec());
        assert_eq!(cmd::answer(), b"ATA\r".to_vec());
        assert_eq!(cmd::chld("2"), b"AT+CHLD=2\r".to_vec());
    }
}
