//! Text formats received over OBEX: vCards (PBAP), bMessages and XML listings (PBAP and MAP).
//! Pure and tested.

use std::collections::BTreeMap;

/// Unfolds vCard/bMessage lines (a line starting with space or tab continues the previous).
pub fn unfold(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in s.split('\n') {
        let l = raw.trim_end_matches('\r');
        if (l.starts_with(' ') || l.starts_with('\t')) && !out.is_empty() {
            out.last_mut().unwrap().push_str(&l[1..]);
        } else {
            out.push(l.to_string());
        }
    }
    out
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct VcardStats {
    pub cards: usize,
    /// Property name (with parameters normalised) to count.
    pub props: BTreeMap<String, usize>,
    pub photos: usize,
    pub photo_bytes: usize,
    pub call_datetimes: Vec<String>,
    pub first_fn: Option<String>,
    pub uids: Vec<String>,
    pub tels: Vec<String>,
    pub names: Vec<String>,
}

/// Counts cards, every property name and parameter set, photos, call timestamps.
pub fn vcard_stats(s: &str) -> VcardStats {
    let mut st = VcardStats::default();
    for l in unfold(s) {
        if l.is_empty() {
            continue;
        }
        let Some(colon) = l.find(':') else { continue };
        let head = &l[..colon];
        let value = &l[colon + 1..];
        let mut parts = head.split(';');
        let name = parts.next().unwrap_or("").to_ascii_uppercase();
        let name = name.rsplit('.').next().unwrap_or(&name).to_string();
        let params: Vec<String> = parts.map(|p| p.to_ascii_uppercase()).collect();
        if name == "BEGIN" && value.eq_ignore_ascii_case("VCARD") {
            st.cards += 1;
            continue;
        }
        if name == "END" {
            continue;
        }
        let key = if params.is_empty() { name.clone() } else { format!("{name};{}", params.join(";")) };
        *st.props.entry(key).or_insert(0) += 1;
        match name.as_str() {
            "PHOTO" => {
                st.photos += 1;
                st.photo_bytes += value.len();
            }
            "X-IRMC-CALL-DATETIME" => {
                if st.call_datetimes.len() < 10 {
                    st.call_datetimes.push(format!("{}:{value}", params.join(";")));
                }
            }
            "FN" => {
                if st.first_fn.is_none() {
                    st.first_fn = Some(value.to_string());
                }
                if st.names.len() < 50 {
                    st.names.push(value.to_string());
                }
            }
            "X-BT-UID" => st.uids.push(value.to_string()),
            "TEL" if st.tels.len() < 50 => st.tels.push(value.to_string()),
            _ => {}
        }
    }
    st
}

/// Attribute lists of every `<tag .../>` or `<tag ...>` element.
pub fn xml_elements(xml: &str, tag: &str) -> Vec<Vec<(String, String)>> {
    let mut out = Vec::new();
    let open = format!("<{tag}");
    let mut rest = xml;
    while let Some(p) = rest.find(&open) {
        let after = &rest[p + open.len()..];
        // the tag name must end here
        if !after.starts_with(|c: char| c.is_whitespace() || c == '/' || c == '>') {
            rest = after;
            continue;
        }
        let end = after.find('>').unwrap_or(after.len());
        out.push(attributes(&after[..end]));
        rest = &after[end..];
    }
    out
}

/// `a="x" b='y'` into pairs (entities decoded).
pub fn attributes(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let ks = i;
        while i < b.len() && b[i] != b'=' && !b[i].is_ascii_whitespace() {
            i += 1;
        }
        let key = s[ks..i].to_string();
        while i < b.len() && (b[i] == b'=' || b[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let q = b[i];
        if q != b'"' && q != b'\'' {
            i += 1;
            continue;
        }
        i += 1;
        let vs = i;
        while i < b.len() && b[i] != q {
            i += 1;
        }
        let val = decode_entities(&s[vs..i.min(s.len())]);
        i += 1;
        if !key.is_empty() {
            out.push((key, val));
        }
    }
    out
}

pub fn decode_entities(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

pub fn attr<'a>(a: &'a [(String, String)], k: &str) -> Option<&'a str> {
    a.iter().find(|(x, _)| x.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
}

/// Parsed bMessage (MAP 1.0/1.1).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Bmsg {
    pub version: String,
    pub status: String,
    pub typ: String,
    pub folder: String,
    pub originators: Vec<String>,
    pub recipients: Vec<String>,
    pub encoding: String,
    pub charset: String,
    pub length: Option<usize>,
    pub body: String,
    pub extended: Option<String>,
}

pub fn parse_bmsg(s: &str) -> Bmsg {
    let mut m = Bmsg::default();
    let lines = unfold(s);
    let mut depth_benv = 0;
    let mut in_vcard = false;
    let mut cur_vcard = String::new();
    let mut in_msg = false;
    let mut body = Vec::new();
    for l in lines {
        if in_msg {
            if l == "END:MSG" {
                in_msg = false;
                continue;
            }
            body.push(l.strip_prefix('/').filter(|x| x.starts_with("END:MSG") || x.starts_with("BEGIN:MSG")).map(|x| x.to_string()).unwrap_or(l));
            continue;
        }
        match l.as_str() {
            "BEGIN:BENV" => depth_benv += 1,
            "END:BENV" => depth_benv -= 1,
            "BEGIN:VCARD" => {
                in_vcard = true;
                cur_vcard.clear();
            }
            "END:VCARD" => {
                in_vcard = false;
                let v = cur_vcard.trim_end_matches("; ").to_string();
                if depth_benv > 0 {
                    m.recipients.push(v);
                } else {
                    m.originators.push(v);
                }
            }
            "BEGIN:MSG" => in_msg = true,
            _ => {
                let (k, v) = l.split_once(':').unwrap_or((l.as_str(), ""));
                if in_vcard {
                    if !k.eq_ignore_ascii_case("VERSION") {
                        cur_vcard.push_str(&format!("{k}:{v}; "));
                    }
                    continue;
                }
                match k.to_ascii_uppercase().as_str() {
                    "VERSION" if m.version.is_empty() => m.version = v.into(),
                    "STATUS" => m.status = v.into(),
                    "TYPE" => m.typ = v.into(),
                    "FOLDER" => m.folder = v.into(),
                    "ENCODING" => m.encoding = v.into(),
                    "CHARSET" => m.charset = v.into(),
                    "LENGTH" => m.length = v.trim().parse().ok(),
                    "EXTENDEDDATA" => m.extended = Some(v.into()),
                    _ => {}
                }
            }
        }
    }
    m.body = body.join("\r\n");
    m
}

/// A bMessage for PushMessage (outbox, SMS_GSM, UTF-8). LENGTH covers BEGIN:MSG to END:MSG.
pub fn build_bmsg(number: &str, text: &str) -> String {
    let msg = format!("BEGIN:MSG\r\n{text}\r\nEND:MSG\r\n");
    format!(
        "BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:READ\r\nTYPE:SMS_GSM\r\nFOLDER:telecom/msg/outbox\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nN:\r\nEND:VCARD\r\nBEGIN:BENV\r\nBEGIN:VCARD\r\nVERSION:2.1\r\nTEL:{number}\r\nEND:VCARD\r\nBEGIN:BBODY\r\nCHARSET:UTF-8\r\nLENGTH:{}\r\n{msg}END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n",
        msg.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const VC: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nTEL;TYPE=CELL:+15551234567\r\nPHOTO;ENCODING=b;TYPE=JPEG:/9j/4AAQ\r\n SkZJRg==\r\nEND:VCARD\r\nBEGIN:VCARD\r\nVERSION:3.0\r\nFN:Bob\r\nN:;Bob;;;\r\nX-IRMC-CALL-DATETIME;MISSED:20261213T101500\r\nEND:VCARD\r\n";

    #[test]
    fn vcards() {
        let s = vcard_stats(VC);
        assert_eq!(s.cards, 2);
        assert_eq!(s.photos, 1);
        assert_eq!(s.photo_bytes, "/9j/4AAQSkZJRg==".len());
        assert_eq!(s.props.get("TEL;TYPE=CELL"), Some(&1));
        assert_eq!(s.props.get("VERSION"), Some(&2));
        assert_eq!(s.first_fn.as_deref(), Some("Jane Doe"));
        assert_eq!(s.call_datetimes, vec!["MISSED:20261213T101500".to_string()]);
        assert_eq!(s.tels, vec!["+15551234567".to_string()]);
    }

    #[test]
    fn listings() {
        let x = r#"<?xml version="1.0"?><!DOCTYPE vcard-listing SYSTEM "vcard-listing.dtd"><vCard-listing version="1.0"><card handle="0.vcf" name="Doe;Jane"/><card handle = '1.vcf' name="O&apos;Neil &amp; Co"/></vCard-listing>"#;
        let c = xml_elements(x, "card");
        assert_eq!(c.len(), 2);
        assert_eq!(attr(&c[0], "handle"), Some("0.vcf"));
        assert_eq!(attr(&c[1], "name"), Some("O'Neil & Co"));
        let m = r#"<MAP-msg-listing version="1.0"><msg handle="20000100001" subject="Hi there" datetime="20261213T101500" sender_name="Jane" type="SMS_GSM" read="no"/></MAP-msg-listing>"#;
        let e = xml_elements(m, "msg");
        assert_eq!(attr(&e[0], "type"), Some("SMS_GSM"));
        assert!(xml_elements(m, "MAP-msg-listing").len() == 1);
        let ev = r#"<MAP-event-report version="1.0"><event type="NewMessage" handle="20000100002" folder="TELECOM/MSG/INBOX" msg_type="SMS_GSM"/></MAP-event-report>"#;
        assert_eq!(attr(&xml_elements(ev, "event")[0], "type"), Some("NewMessage"));
    }

    #[test]
    fn bmessage_round_trip() {
        let b = build_bmsg("+15551234567", "Hello");
        assert!(b.contains("LENGTH:27"), "{b}");
        let m = parse_bmsg(&b);
        assert_eq!(m.version, "1.0");
        assert_eq!(m.typ, "SMS_GSM");
        assert_eq!(m.folder, "telecom/msg/outbox");
        assert_eq!(m.originators, vec!["N:".to_string()]);
        assert_eq!(m.recipients, vec!["TEL:+15551234567".to_string()]);
        assert_eq!(m.charset, "UTF-8");
        assert_eq!(m.length, Some(27));
        assert_eq!(m.body, "Hello");
    }
}
