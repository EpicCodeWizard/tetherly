//! vCard 2.1 and 3.0 as the phone's PBAP server sends them: folded lines, quoted-printable
//! values, bare (2.1) and `TYPE=` (3.0) parameters, and `X-IRMC-CALL-DATETIME` on call history.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallKind {
    Missed,
    Received,
    Dialed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tel {
    /// iOS style: `mobile`, `home`, `work`, `iPhone`, `main`, `home fax`, ...; empty if none.
    pub label: String,
    pub number: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub name: String,
    pub tels: Vec<Tel>,
    /// Call history only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<CallKind>,
    /// Local time `2026-12-01T10:15:00` (`Z` kept when the phone sent UTC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

struct Prop {
    name: String,
    params: Vec<(String, String)>,
    value: String,
}

impl Prop {
    /// Every TYPE value, 2.1 bare params included, upper case.
    fn types(&self) -> Vec<String> {
        let mut v = Vec::new();
        for (k, val) in &self.params {
            if k == "TYPE" {
                v.extend(val.split(',').map(|t| t.trim().to_ascii_uppercase()));
            } else if val.is_empty() {
                v.push(k.clone());
            }
        }
        v
    }

    fn qp(&self) -> bool {
        self.params.iter().any(|(k, v)| (k == "ENCODING" && v.eq_ignore_ascii_case("QUOTED-PRINTABLE")) || k == "QUOTED-PRINTABLE")
    }
}

/// Unfolds continuation lines and joins quoted-printable soft breaks.
fn logical_lines(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut soft = false;
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if soft {
            if let Some(last) = out.last_mut() {
                last.pop(); // the '='
                last.push_str(line);
                soft = last.ends_with('=') && is_qp_line(last);
                continue;
            }
        }
        if (line.starts_with(' ') || line.starts_with('\t')) && !out.is_empty() {
            out.last_mut().unwrap().push_str(&line[1..]);
        } else if !line.is_empty() {
            out.push(line.to_string());
        }
        let last = out.last().map(String::as_str).unwrap_or("");
        soft = last.ends_with('=') && is_qp_line(last);
    }
    out
}

fn is_qp_line(l: &str) -> bool {
    let head = l.split(':').next().unwrap_or("").to_ascii_uppercase();
    head.contains("QUOTED-PRINTABLE")
}

fn parse_prop(line: &str) -> Option<Prop> {
    let colon = line.find(':')?;
    let (head, value) = (&line[..colon], &line[colon + 1..]);
    let mut parts = head.split(';');
    let name = parts.next()?.trim();
    // `item1.TEL` groups
    let name = name.rsplit('.').next().unwrap_or(name).to_ascii_uppercase();
    let params = parts
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_uppercase(), v.trim().trim_matches('"').to_string()),
            None => (p.trim().to_ascii_uppercase(), String::new()),
        })
        .collect();
    Some(Prop { name, params, value: value.to_string() })
}

fn decode_qp(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'=' && i + 3 <= b.len() && s.is_char_boundary(i + 3) {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Splits a structured value on unescaped `;`.
fn fields(s: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut esc = false;
    for c in s.chars() {
        if esc {
            out.last_mut().unwrap().push('\\');
            out.last_mut().unwrap().push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == ';' {
            out.push(String::new());
        } else {
            out.last_mut().unwrap().push(c);
        }
    }
    out.into_iter().map(|f| unescape(&f)).collect()
}

/// The label iOS shows for a TEL's types.
pub fn tel_label(types: &[String]) -> String {
    let has = |t: &str| types.iter().any(|x| x == t);
    if let Some(x) = types.iter().find(|t| t.starts_with("X-") && t.len() > 2) {
        return x[2..].to_lowercase();
    }
    if has("FAX") {
        return if has("HOME") { "home fax" } else if has("WORK") { "work fax" } else { "other fax" }.into();
    }
    for (t, l) in [("IPHONE", "iPhone"), ("CELL", "mobile"), ("MAIN", "main"), ("PAGER", "pager"), ("HOME", "home"), ("WORK", "work"), ("OTHER", "other")] {
        if has(t) {
            return l.into();
        }
    }
    String::new()
}

/// `20261201T101500` (or with `Z`) to `2026-12-01T10:15:00`.
pub fn call_time(v: &str) -> Option<String> {
    let v = v.trim();
    let (body, z) = match v.strip_suffix('Z') {
        Some(b) => (b, "Z"),
        None => (v, ""),
    };
    let (d, t) = body.split_once('T')?;
    if d.len() != 8 || t.len() < 6 || !d.bytes().all(|c| c.is_ascii_digit()) || !t[..6].bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(format!("{}-{}-{}T{}:{}:{}{z}", &d[..4], &d[4..6], &d[6..8], &t[..2], &t[2..4], &t[4..6]))
}

fn call_kind(types: &[String]) -> Option<CallKind> {
    types.iter().find_map(|t| match t.as_str() {
        "MISSED" => Some(CallKind::Missed),
        "RECEIVED" => Some(CallKind::Received),
        "DIALED" => Some(CallKind::Dialed),
        _ => None,
    })
}

/// Every vCard in a PBAP body, in order.
pub fn parse(text: &str) -> Vec<Card> {
    let mut out = Vec::new();
    let mut cur: Option<(Card, Option<String>)> = None;
    for line in logical_lines(text) {
        let Some(p) = parse_prop(&line) else { continue };
        let value = if p.qp() { decode_qp(&p.value) } else { p.value.clone() };
        match p.name.as_str() {
            "BEGIN" if value.eq_ignore_ascii_case("VCARD") => cur = Some((Card::default(), None)),
            "END" if value.eq_ignore_ascii_case("VCARD") => {
                if let Some((mut c, n)) = cur.take() {
                    if c.name.trim().is_empty() {
                        c.name = n.unwrap_or_default();
                    }
                    c.name = c.name.trim().to_string();
                    out.push(c);
                }
            }
            _ => {
                let Some((c, n)) = cur.as_mut() else { continue };
                match p.name.as_str() {
                    "FN" => c.name = unescape(&value),
                    "N" => {
                        // family;given;middle;prefix;suffix
                        let f = fields(&value);
                        let get = |i: usize| f.get(i).map(|s| s.trim()).filter(|s| !s.is_empty());
                        let parts: Vec<&str> = [get(3), get(1), get(2), get(0), get(4)].into_iter().flatten().collect();
                        if !parts.is_empty() {
                            *n = Some(parts.join(" "));
                        }
                    }
                    "TEL" => {
                        let number = unescape(&value).trim().to_string();
                        if !number.is_empty() {
                            c.tels.push(Tel { label: tel_label(&p.types()), number });
                        }
                    }
                    "X-IRMC-CALL-DATETIME" => {
                        c.call = call_kind(&p.types());
                        c.at = call_time(&value);
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vcard30_history() {
        let t = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Anna Bell\r\nN:Bell;Anna;;;\r\nTEL;TYPE=CELL:+44 20 7946 0018\r\n\
                 X-IRMC-CALL-DATETIME;TYPE=MISSED:20261201T101500\r\nEND:VCARD\r\n\
                 BEGIN:VCARD\r\nVERSION:3.0\r\nFN:\r\nN:;;;;\r\nTEL:+15551234567\r\nX-IRMC-CALL-DATETIME;TYPE=DIALED:20261130T235959Z\r\nEND:VCARD\r\n";
        let c = parse(t);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].name, "Anna Bell");
        assert_eq!(c[0].tels, vec![Tel { label: "mobile".into(), number: "+44 20 7946 0018".into() }]);
        assert_eq!(c[0].call, Some(CallKind::Missed));
        assert_eq!(c[0].at.as_deref(), Some("2026-12-01T10:15:00"));
        assert_eq!(c[1].name, "");
        assert_eq!(c[1].call, Some(CallKind::Dialed));
        assert_eq!(c[1].at.as_deref(), Some("2026-11-30T23:59:59Z"));
    }

    #[test]
    fn vcard21_bare_params_and_quoted_printable() {
        let t = "BEGIN:VCARD\nVERSION:2.1\nN;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:M=C3=BCller;J=\n=C3=BCrgen;;;\nTEL;WORK;FAX:0301234\nTEL;CELL:0170 1\n 23\nX-IRMC-CALL-DATETIME;RECEIVED:20260102T030405\nEND:VCARD\n";
        let c = parse(t);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].name, "Jürgen Müller");
        assert_eq!(c[0].tels[0], Tel { label: "work fax".into(), number: "0301234".into() });
        assert_eq!(c[0].tels[1].number, "0170 123");
        assert_eq!(c[0].call, Some(CallKind::Received));
    }

    #[test]
    fn labels_and_escapes() {
        assert_eq!(tel_label(&["IPHONE".into(), "CELL".into()]), "iPhone");
        assert_eq!(tel_label(&["VOICE".into()]), "");
        let c = parse("BEGIN:VCARD\nVERSION:3.0\nitem1.TEL;type=pref;type=main:1\nFN:A\\, B\nEND:VCARD");
        assert_eq!(c[0].name, "A, B");
        assert_eq!(c[0].tels[0].label, "main");
        assert_eq!(call_time("2026-01-01"), None);
    }
}
