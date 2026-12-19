//! HFP AT commands: line splitting, result classification and decoders for every reply the AG
//! may send (pure, tested), plus a client over an RFCOMM socket that logs each line raw.

use crate::log::Ctx;
use crate::sock::BtSock;
use crate::util::{bit_names, Fail};
use std::time::{Duration, Instant};

pub const HF_FEATURES: &[(u32, &str)] = &[
    (0, "EC/NR"),
    (1, "3-way calling"),
    (2, "CLI presentation"),
    (3, "voice recognition"),
    (4, "remote volume control"),
    (5, "enhanced call status"),
    (6, "enhanced call control"),
    (7, "codec negotiation"),
    (8, "HF indicators"),
    (9, "eSCO S4"),
    (10, "enhanced VR status"),
    (11, "VR text"),
];

pub const AG_FEATURES: &[(u32, &str)] = &[
    (0, "3-way calling"),
    (1, "EC/NR"),
    (2, "voice recognition"),
    (3, "in-band ring"),
    (4, "voice tag"),
    (5, "reject call"),
    (6, "enhanced call status"),
    (7, "enhanced call control"),
    (8, "extended error codes"),
    (9, "codec negotiation"),
    (10, "HF indicators"),
    (11, "eSCO S4"),
    (12, "enhanced VR status"),
    (13, "VR text"),
];

pub const XAPL_FEATURES: &[(u32, &str)] =
    &[(0, "reserved"), (1, "battery reporting"), (2, "docked or powered"), (3, "Siri status"), (4, "noise reduction status")];

/// Takes complete lines out of `buf` (CR or LF terminated); empty lines are dropped.
pub fn split_lines(buf: &mut Vec<u8>) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(p) = buf.iter().position(|&c| c == b'\r' || c == b'\n') {
        let line: Vec<u8> = buf.drain(..=p).collect();
        let s = String::from_utf8_lossy(&line[..line.len() - 1]).trim().to_string();
        if !s.is_empty() {
            out.push(s);
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Final {
    Ok,
    Error,
    Cme(i32),
    Other(String),
}

pub fn final_of(line: &str) -> Option<Final> {
    let l = line.trim();
    match l {
        "OK" => Some(Final::Ok),
        "ERROR" => Some(Final::Error),
        "NO CARRIER" | "BUSY" | "NO ANSWER" | "DELAYED" | "BLACKLISTED" => Some(Final::Other(l.to_string())),
        _ => l.strip_prefix("+CME ERROR:").map(|n| Final::Cme(n.trim().parse().unwrap_or(-1))),
    }
}

pub fn cme_name(n: i32) -> &'static str {
    match n {
        0 => "AG failure",
        1 => "no connection to phone",
        3 => "operation not allowed",
        4 => "operation not supported",
        5 => "PH-SIM PIN required",
        10 => "SIM not inserted",
        11 => "SIM PIN required",
        12 => "SIM PUK required",
        13 => "SIM failure",
        14 => "SIM busy",
        16 => "incorrect password",
        20 => "memory full",
        21 => "invalid index",
        22 => "not found",
        23 => "memory failure",
        24 => "text string too long",
        25 => "invalid characters in text string",
        26 => "dial string too long",
        27 => "invalid characters in dial string",
        30 => "no network service",
        31 => "network timeout",
        32 => "network not allowed, emergency calls only",
        _ => "unknown",
    }
}

/// Unsolicited result codes the AG sends on its own.
pub fn is_unsolicited(line: &str) -> bool {
    ["+CIEV", "RING", "+CLIP", "+CCWA", "+BSIR", "+VGS", "+VGM", "+BCS", "+BVRA", "+APLSIRI", "+BIND", "+XAPL", "+APL"]
        .iter()
        .any(|p| line.starts_with(p))
}

/// Splits the value list after `+X:` on commas outside quotes and parentheses.
pub fn fields(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut q, mut depth) = (false, 0);
    for c in s.chars() {
        match c {
            '"' => {
                q = !q;
                cur.push(c);
            }
            '(' if !q => {
                depth += 1;
                cur.push(c);
            }
            ')' if !q => {
                depth -= 1;
                cur.push(c);
            }
            ',' if !q && depth == 0 => {
                out.push(cur.trim().to_string());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() || !out.is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// The text after the `+NAME:` or `+NAME=` prefix.
pub fn value_of<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(prefix)?;
    let rest = rest.strip_prefix(':').or_else(|| rest.strip_prefix('=')).unwrap_or(rest);
    Some(rest.trim())
}

fn unq(s: &str) -> String {
    s.trim().trim_matches('"').to_string()
}

/// `+CIND: ("service",(0,1)),("call",(0,1)),...` into (name, range).
pub fn parse_cind_test(line: &str) -> Vec<(String, String)> {
    let Some(v) = value_of(line, "+CIND") else { return vec![] };
    fields(v)
        .iter()
        .filter_map(|f| {
            let inner = f.trim().strip_prefix('(')?.strip_suffix(')')?;
            let comma = inner.find(',')?;
            Some((unq(&inner[..comma]), inner[comma + 1..].trim().to_string()))
        })
        .collect()
}

pub fn parse_ints(line: &str, prefix: &str) -> Vec<i64> {
    value_of(line, prefix).map(|v| fields(v).iter().filter_map(|x| x.trim().parse().ok()).collect()).unwrap_or_default()
}

/// `+CHLD: (0,1,1x,2,2x,3,4)` into the list.
pub fn parse_chld(line: &str) -> Vec<String> {
    let Some(v) = value_of(line, "+CHLD") else { return vec![] };
    v.trim_matches(|c| c == '(' || c == ')').split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// `+XAPL=iPhone,30` into (device, features).
pub fn parse_xapl(line: &str) -> Option<(String, u32)> {
    let v = value_of(line, "+XAPL")?;
    let f = fields(v);
    Some((unq(f.first()?), f.get(1)?.trim().parse().ok()?))
}

pub fn clcc_stat(n: i64) -> &'static str {
    match n {
        0 => "active",
        1 => "held",
        2 => "dialing",
        3 => "alerting",
        4 => "incoming",
        5 => "waiting",
        6 => "held by response and hold",
        _ => "unknown",
    }
}

/// Readable meaning of any line, using the CIND names for +CIEV.
pub fn decode(line: &str, cind: &[String]) -> String {
    if let Some(f) = final_of(line) {
        return match f {
            Final::Ok => "final OK".into(),
            Final::Error => "final ERROR".into(),
            Final::Cme(n) => format!("final +CME ERROR {n} ({})", cme_name(n)),
            Final::Other(s) => format!("final {s}"),
        };
    }
    if line.starts_with("+BRSF") {
        let n = parse_ints(line, "+BRSF").first().copied().unwrap_or(0);
        return format!("AG features {n} (0x{n:X}): {}", bit_names(n as u64, AG_FEATURES));
    }
    if line.starts_with("+CIND") {
        let t = parse_cind_test(line);
        if !t.is_empty() {
            return format!(
                "indicators: {}",
                t.iter().enumerate().map(|(i, (n, r))| format!("{}={n}{r}", i + 1)).collect::<Vec<_>>().join(" ")
            );
        }
        let v = parse_ints(line, "+CIND");
        return format!(
            "indicator values: {}",
            v.iter()
                .enumerate()
                .map(|(i, x)| format!("{}={x}", cind.get(i).cloned().unwrap_or_else(|| format!("#{}", i + 1))))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    if line.starts_with("+CIEV") {
        let v = parse_ints(line, "+CIEV");
        if v.len() >= 2 {
            let name = cind.get((v[0] - 1).max(0) as usize).cloned().unwrap_or_else(|| format!("#{}", v[0]));
            let meaning = match (name.as_str(), v[1]) {
                ("callsetup", 0) => " (no call setup)",
                ("callsetup", 1) => " (incoming call)",
                ("callsetup", 2) => " (outgoing call dialing)",
                ("callsetup", 3) => " (outgoing call alerting)",
                ("call", 0) => " (no call active)",
                ("call", 1) => " (call active)",
                ("callheld", 1) => " (call on hold with another active or swapped)",
                ("callheld", 2) => " (call on hold, none active)",
                ("service", 0) => " (no network)",
                ("service", 1) => " (network available)",
                ("roam", 1) => " (roaming)",
                _ => "",
            };
            return format!("indicator {name} = {}{meaning}", v[1]);
        }
    }
    if line.starts_with("+CHLD") {
        return format!("hold options: {}", parse_chld(line).join(" "));
    }
    if line.starts_with("+XAPL") {
        if let Some((d, f)) = parse_xapl(line) {
            return format!("Apple: device {d:?}, accepted features {f}: {}", bit_names(f as u64, XAPL_FEATURES));
        }
    }
    if line.starts_with("+APLSIRI") {
        let n = parse_ints(line, "+APLSIRI").first().copied().unwrap_or(-1);
        return format!(
            "Siri: {}",
            match n {
                0 => "not available",
                1 => "available and enabled",
                2 => "available but not enabled",
                _ => "unknown value",
            }
        );
    }
    if line.starts_with("+CLCC") {
        let f = value_of(line, "+CLCC").map(fields).unwrap_or_default();
        let g = |i: usize| f.get(i).cloned().unwrap_or_default();
        let stat = g(2).parse().unwrap_or(-1);
        return format!(
            "call {} dir {} ({}) state {} ({}) mode {} mpty {} number {} type {}",
            g(0),
            g(1),
            if g(1) == "0" { "outgoing" } else { "incoming" },
            g(2),
            clcc_stat(stat),
            g(3),
            g(4),
            g(5),
            g(6)
        );
    }
    if line.starts_with("+CLIP") || line.starts_with("+CCWA") {
        let pre = if line.starts_with("+CLIP") { "+CLIP" } else { "+CCWA" };
        let f = value_of(line, pre).map(fields).unwrap_or_default();
        return format!("caller {} type {} {}", f.first().cloned().unwrap_or_default(), f.get(1).cloned().unwrap_or_default(), f[2.min(f.len())..].join(" "));
    }
    if line.starts_with("+COPS") {
        let f = value_of(line, "+COPS").map(fields).unwrap_or_default();
        return format!("operator mode {} format {} name {}", f.first().cloned().unwrap_or_default(), f.get(1).cloned().unwrap_or_default(), f.get(2).cloned().unwrap_or_default());
    }
    if line.starts_with("+CNUM") {
        let f = value_of(line, "+CNUM").map(fields).unwrap_or_default();
        return format!("subscriber number {} type {} service {}", f.get(1).cloned().unwrap_or_default(), f.get(2).cloned().unwrap_or_default(), f.get(4).cloned().unwrap_or_default());
    }
    if line.starts_with("+VGS") || line.starts_with("+VGM") {
        let p = &line[..4];
        let n = parse_ints(line, p).first().copied().unwrap_or(-1);
        return format!("{} gain {n}/15", if p == "+VGS" { "speaker" } else { "microphone" });
    }
    if line.starts_with("+BCS") {
        return format!("codec selection {} ({})", parse_ints(line, "+BCS").first().copied().unwrap_or(-1), match parse_ints(line, "+BCS").first() {
            Some(1) => "CVSD",
            Some(2) => "mSBC",
            Some(3) => "LC3-SWB",
            _ => "unknown",
        });
    }
    if line.starts_with("+BSIR") {
        return format!("in-band ring {}", if parse_ints(line, "+BSIR").first() == Some(&1) { "on" } else { "off" });
    }
    if line.starts_with("+BVRA") {
        return format!("voice recognition {}", if parse_ints(line, "+BVRA").first() == Some(&1) { "started" } else { "ended" });
    }
    if line.starts_with("+BIND") {
        return format!("HF indicators: {}", value_of(line, "+BIND").unwrap_or(""));
    }
    if line == "RING" {
        return "incoming call ringing".into();
    }
    if line.starts_with("+BTRH") {
        return format!("response and hold state {}", value_of(line, "+BTRH").unwrap_or(""));
    }
    if line.starts_with("+APL") {
        return "undocumented Apple result (logged verbatim)".into();
    }
    "unrecognised line (logged verbatim)".into()
}

/// `\r\n` shown escaped.
pub fn escaped(b: &[u8]) -> String {
    let mut s = String::new();
    for &c in b {
        match c {
            b'\r' => s.push_str("\\r"),
            b'\n' => s.push_str("\\n"),
            0x20..=0x7E => s.push(c as char),
            _ => s.push_str(&format!("\\x{c:02X}")),
        }
    }
    s
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Final(Final),
    Timeout,
    Closed(Fail),
}

#[derive(Clone, Debug)]
pub struct Reply {
    pub lines: Vec<String>,
    pub outcome: Outcome,
    pub ms: u128,
}

impl Reply {
    pub fn ok(&self) -> bool {
        self.outcome == Outcome::Final(Final::Ok)
    }
    pub fn line(&self, prefix: &str) -> Option<&String> {
        self.lines.iter().find(|l| l.starts_with(prefix))
    }
    pub fn fail(&self) -> Option<Fail> {
        match &self.outcome {
            Outcome::Final(Final::Ok) => None,
            Outcome::Final(Final::Error) => Some(Fail::new("AT ERROR", "the AG answered ERROR")),
            Outcome::Final(Final::Cme(n)) => Some(Fail::new(format!("+CME ERROR: {n}"), cme_name(*n))),
            Outcome::Final(Final::Other(s)) => Some(Fail::new(format!("AT {s}"), "final result other than OK")),
            Outcome::Timeout => Some(Fail::new("TIMEOUT", "no final result")),
            Outcome::Closed(f) => Some(f.clone()),
        }
    }
}

pub struct At {
    pub sock: BtSock,
    buf: Vec<u8>,
    pub ctx: Ctx,
    pub cind: Vec<String>,
    pub closed: bool,
}

impl At {
    pub fn new(sock: BtSock, ctx: Ctx) -> At {
        At { sock, buf: Vec::new(), ctx, cind: Vec::new(), closed: false }
    }

    /// Reads whatever arrives within `timeout`; returns complete lines (each logged).
    pub fn poll(&mut self, step: &str, timeout: Duration) -> Result<Vec<String>, Fail> {
        if self.closed {
            return Err(Fail::new("CLOSED", "channel closed"));
        }
        match self.sock.recv_some(4096, timeout) {
            Ok(Some(b)) => {
                self.ctx.ev(step, &b, &format!("<< \"{}\"", escaped(&b)));
                self.buf.extend(b);
            }
            Ok(None) => {}
            Err(e) => {
                self.closed = true;
                return Err(e);
            }
        }
        let lines = split_lines(&mut self.buf);
        for l in &lines {
            let tag = if is_unsolicited(l) { "unsolicited" } else { "line" };
            crate::log::line(&format!("              {tag}: {l}  ->  {}", decode(l, &self.cind)));
        }
        Ok(lines)
    }

    /// Sends `cmd` + CR and reads until a final result or `timeout`.
    pub fn cmd(&mut self, step: &str, cmd: &str, timeout: Duration) -> Reply {
        let t0 = Instant::now();
        let raw = format!("{cmd}\r");
        self.ctx.tx(step, raw.as_bytes(), &format!(">> \"{}\"", escaped(raw.as_bytes())));
        if let Err(e) = self.sock.send(raw.as_bytes()) {
            self.closed = true;
            return Reply { lines: vec![], outcome: Outcome::Closed(e), ms: 0 };
        }
        let mut lines = Vec::new();
        loop {
            let left = timeout.saturating_sub(t0.elapsed());
            if left.is_zero() {
                return Reply { lines, outcome: Outcome::Timeout, ms: t0.elapsed().as_millis() };
            }
            match self.poll(step, left.min(Duration::from_millis(300))) {
                Ok(ls) => {
                    for l in ls {
                        if let Some(f) = final_of(&l) {
                            return Reply { lines, outcome: Outcome::Final(f), ms: t0.elapsed().as_millis() };
                        }
                        lines.push(l);
                    }
                }
                Err(e) => return Reply { lines, outcome: Outcome::Closed(e), ms: t0.elapsed().as_millis() },
            }
        }
    }

    /// Runs a command and logs it as one request (OK / failure with the AT error code).
    pub fn run(&mut self, step: &str, cmd: &str, timeout: Duration) -> Reply {
        let r = self.cmd(step, cmd, timeout);
        let decoded: Vec<String> = r.lines.iter().map(|l| format!("{l} [{}]", decode(l, &self.cind))).collect();
        match r.fail() {
            None => self.ctx.ok(step, cmd, &[], &format!("{} ({} ms)", if decoded.is_empty() { "OK".into() } else { decoded.join("; ") }, r.ms)),
            Some(f) => {
                let mut f = f;
                if !decoded.is_empty() {
                    f.msg = format!("{} (lines: {})", f.msg, decoded.join("; "));
                }
                self.ctx.fail(step, cmd, &f)
            }
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_lines() {
        let mut b = b"\r\n+BRSF: 4079\r\n\r\nOK\r\n\r\n+CI".to_vec();
        assert_eq!(split_lines(&mut b), vec!["+BRSF: 4079".to_string(), "OK".to_string()]);
        assert_eq!(b, b"+CI".to_vec());
    }

    #[test]
    fn finals() {
        assert_eq!(final_of("OK"), Some(Final::Ok));
        assert_eq!(final_of("+CME ERROR: 4"), Some(Final::Cme(4)));
        assert_eq!(final_of("ERROR"), Some(Final::Error));
        assert_eq!(final_of("+CIEV: 1,1"), None);
        assert_eq!(cme_name(30), "no network service");
    }

    #[test]
    fn cind_and_ciev() {
        let l = r#"+CIND: ("service",(0,1)),("call",(0,1)),("callsetup",(0,3)),("callheld",(0,2)),("signal",(0,5)),("roam",(0,1)),("battchg",(0,5))"#;
        let t = parse_cind_test(l);
        assert_eq!(t.len(), 7);
        assert_eq!(t[2], ("callsetup".to_string(), "(0,3)".to_string()));
        let names: Vec<String> = t.into_iter().map(|x| x.0).collect();
        assert_eq!(decode("+CIEV: 3,1", &names), "indicator callsetup = 1 (incoming call)");
        assert!(decode("+CIND: 1,0,0,0,5,0,4", &names).contains("battchg=4"));
    }

    #[test]
    fn brsf_chld_xapl() {
        let d = decode("+BRSF: 4079", &[]);
        assert!(d.contains("3-way calling") && d.contains("codec negotiation"), "{d}");
        assert_eq!(parse_chld("+CHLD: (0,1,1x,2,2x,3,4)"), vec!["0", "1", "1x", "2", "2x", "3", "4"]);
        assert_eq!(parse_xapl("+XAPL=iPhone,30"), Some(("iPhone".to_string(), 30)));
        assert!(decode("+XAPL=iPhone,10", &[]).contains("battery reporting, Siri status"));
        assert!(decode("+APLSIRI:1", &[]).contains("available and enabled"));
    }

    #[test]
    fn clcc_clip_cops_cnum() {
        assert!(decode(r#"+CLCC: 1,1,4,0,0,"+15551234567",145"#, &[]).contains("state 4 (incoming)"));
        assert!(decode(r#"+CLIP: "+15551234567",145"#, &[]).contains("+15551234567"));
        assert!(decode(r#"+COPS: 0,0,"Carrier""#, &[]).contains("Carrier"));
        assert!(decode(r#"+CNUM: ,"+15550001111",145,,4"#, &[]).contains("+15550001111"));
        assert_eq!(decode("+BCS: 2", &[]), "codec selection 2 (mSBC)");
        assert_eq!(decode("+VGS: 7", &[]), "speaker gain 7/15");
        assert!(is_unsolicited("RING"));
        assert!(!is_unsolicited("+COPS: 0"));
        assert_eq!(escaped(b"AT\r\n"), "AT\\r\\n");
    }
}
