//! Property lists for the usbmux and lockdownd control path: one value type, one XML writer
//! (each caller picks the layout its wire bytes always had) and one tolerant XML reader.
//! `parse_any` also reads `bplist00` (pair records, some lockdown replies) through the `plist`
//! crate.

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Node {
    #[default]
    None,
    Dict(Vec<(String, Node)>),
    Array(Vec<Node>),
    Str(String),
    Int(i64),
    Bool(bool),
    Data(Vec<u8>),
    /// `<real>` and `<date>`, as their text.
    Real(String),
}

impl Node {
    pub fn get(&self, key: &str) -> Option<&Node> {
        match self {
            Node::Dict(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn get_string(&self, key: &str) -> Option<&str> {
        self.get(key)?.as_str()
    }

    /// Integers, and booleans as 0/1.
    pub fn get_int(&self, key: &str) -> Option<i64> {
        self.get(key)?.as_int()
    }

    pub fn get_data(&self, key: &str) -> Option<&[u8]> {
        match self.get(key)? {
            Node::Data(d) => Some(d),
            _ => None,
        }
    }

    pub fn is_true(&self, key: &str) -> bool {
        matches!(self.get(key), Some(Node::Bool(true)))
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Node::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Node::Int(i) => Some(*i),
            Node::Bool(b) => Some(*b as i64),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Node]> {
        match self {
            Node::Array(a) => Some(a),
            _ => None,
        }
    }

    /// The element's text as it stood in the XML: strings, numbers, `true`/`false`, base64 data;
    /// empty for a missing key or a container.
    pub fn text(&self, key: &str) -> String {
        match self.get(key) {
            Some(Node::Str(s) | Node::Real(s)) => s.clone(),
            Some(Node::Int(i)) => i.to_string(),
            Some(Node::Bool(b)) => b.to_string(),
            Some(Node::Data(d)) => {
                let mut s = String::new();
                base64(&mut s, d);
                s
            }
            _ => String::new(),
        }
    }
}

impl From<&str> for Node {
    fn from(s: &str) -> Self {
        Node::Str(s.to_string())
    }
}

impl From<String> for Node {
    fn from(s: String) -> Self {
        Node::Str(s)
    }
}

impl From<i64> for Node {
    fn from(i: i64) -> Self {
        Node::Int(i)
    }
}

impl From<bool> for Node {
    fn from(b: bool) -> Self {
        Node::Bool(b)
    }
}

/// `& < > " '`, the .NET SecurityElement.Escape set.
pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    escape_into(&mut o, s);
    o
}

fn escape_into(o: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c => o.push(c),
        }
    }
}

fn base64(o: &mut String, p: &[u8]) {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for c in p.chunks(3) {
        let v = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for (i, s) in [18, 12, 6, 0].into_iter().enumerate() {
            o.push(if i <= c.len() { T[((v >> s) & 63) as usize] as char } else { '=' });
        }
    }
}

const XML_HEAD: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">";

/// Where line breaks go. Every layout starts with the XML declaration and DOCTYPE lines and ends
/// with `</plist>\n`; the readers on the other end do not care, the bytes stay as each feature
/// always sent them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// `<plist version="1.0"><dict><key>..</key><string>..</string></dict></plist>`
    /// (camera, microphone, files, status).
    Compact,
    /// `<plist version="1.0">\n<dict>..</dict>\n</plist>`, the entries compact (csmuxd).
    DictLines,
    /// Like `DictLines`, plus a break after `<dict>` and after every top-level entry (the mirror's
    /// lockdown requests).
    EntryLines,
    /// A break after every element (clipboard).
    Lines,
}

/// The whole document for `root` (normally a `Node::Dict`).
pub fn to_xml(root: &Node, layout: Layout) -> String {
    let mut s = String::with_capacity(256);
    s.push_str(XML_HEAD);
    if layout != Layout::Compact {
        s.push('\n');
    }
    write_value(&mut s, root, layout, 0);
    if matches!(layout, Layout::DictLines | Layout::EntryLines) {
        s.push('\n');
    }
    s.push_str("</plist>\n");
    s
}

fn write_value(s: &mut String, v: &Node, layout: Layout, depth: u32) {
    let nl = layout == Layout::Lines;
    let brk = |s: &mut String| {
        if nl {
            s.push('\n');
        }
    };
    match v {
        Node::None => {}
        Node::Str(x) => {
            s.push_str("<string>");
            escape_into(s, x);
            s.push_str("</string>");
            brk(s);
        }
        Node::Int(i) => {
            s.push_str("<integer>");
            s.push_str(&i.to_string());
            s.push_str("</integer>");
            brk(s);
        }
        Node::Bool(b) => {
            s.push_str(if *b { "<true/>" } else { "<false/>" });
            brk(s);
        }
        Node::Real(x) => {
            s.push_str("<real>");
            s.push_str(x);
            s.push_str("</real>");
            brk(s);
        }
        Node::Data(d) => {
            s.push_str("<data>");
            base64(s, d);
            s.push_str("</data>");
            brk(s);
        }
        Node::Dict(kv) => {
            let entry_lines = layout == Layout::EntryLines && depth == 0;
            s.push_str("<dict>");
            if nl || entry_lines {
                s.push('\n');
            }
            for (k, x) in kv {
                s.push_str("<key>");
                escape_into(s, k);
                s.push_str("</key>");
                brk(s);
                write_value(s, x, layout, depth + 1);
                if entry_lines {
                    s.push('\n');
                }
            }
            s.push_str("</dict>");
            brk(s);
        }
        Node::Array(a) => {
            s.push_str("<array>");
            brk(s);
            for x in a {
                write_value(s, x, layout, depth + 1);
            }
            s.push_str("</array>");
            brk(s);
        }
    }
}

/// A flat dict built in call order, written compact. Request builders use it.
#[derive(Clone, Debug, Default)]
pub struct Writer {
    entries: Vec<(String, Node)>,
}

impl Writer {
    pub fn kv(&mut self, k: &str, v: impl Into<Node>) -> &mut Self {
        self.entries.push((k.to_string(), v.into()));
        self
    }
    pub fn kv_str(&mut self, k: &str, v: &str) -> &mut Self {
        self.kv(k, v)
    }
    pub fn kv_int(&mut self, k: &str, v: i64) -> &mut Self {
        self.kv(k, v)
    }
    pub fn node(&self) -> Node {
        Node::Dict(self.entries.clone())
    }
    pub fn into_node(self) -> Node {
        Node::Dict(self.entries)
    }
    pub fn finish(&self) -> String {
        to_xml(&self.node(), Layout::Compact)
    }
    pub fn finish_with(&self, layout: Layout) -> String {
        to_xml(&self.node(), layout)
    }
}

struct Parser<'a> {
    s: &'a [u8],
    p: usize,
}

impl Parser<'_> {
    fn starts(&self, pat: &[u8]) -> bool {
        self.s[self.p.min(self.s.len())..].starts_with(pat)
    }

    fn find(&self, from: usize, pat: &[u8]) -> Option<usize> {
        if from > self.s.len() {
            return None;
        }
        self.s[from..].windows(pat.len()).position(|w| w == pat).map(|i| i + from)
    }

    fn skip_ws(&mut self) {
        while self.p < self.s.len() {
            let c = self.s[self.p];
            if matches!(c, b' ' | b'\t' | b'\r' | b'\n') {
                self.p += 1;
                continue;
            }
            if self.starts(b"<!--") {
                self.p = self.find(self.p + 4, b"-->").map(|e| e + 3).unwrap_or(self.s.len());
                continue;
            }
            if self.starts(b"<?") || self.starts(b"<!") {
                while self.p < self.s.len() && self.s[self.p] != b'>' {
                    self.p += 1;
                }
                if self.p < self.s.len() {
                    self.p += 1;
                }
                continue;
            }
            break;
        }
    }

    fn open_tag(&mut self) -> Option<(String, bool)> {
        self.skip_ws();
        if self.p >= self.s.len() || self.s[self.p] != b'<' || self.s.get(self.p + 1) == Some(&b'/') {
            return None;
        }
        self.p += 1;
        let st = self.p;
        while self.p < self.s.len() && !matches!(self.s[self.p], b'>' | b' ' | b'/') {
            self.p += 1;
        }
        let name = String::from_utf8_lossy(&self.s[st..self.p]).into_owned();
        while self.p < self.s.len() && self.s[self.p] != b'>' {
            self.p += 1;
        }
        if self.p >= self.s.len() {
            return None;
        }
        let sc = self.s[self.p - 1] == b'/';
        self.p += 1;
        Some((name, sc))
    }

    fn close_tag(&mut self, name: &str) -> bool {
        self.skip_ws();
        let pat = format!("</{name}>");
        if self.starts(pat.as_bytes()) {
            self.p += pat.len();
            true
        } else {
            false
        }
    }

    fn text(&mut self, tag: &str) -> Option<String> {
        let close = format!("</{tag}>");
        let e = self.find(self.p, close.as_bytes())?;
        let raw = &self.s[self.p..e];
        let mut out = Vec::with_capacity(raw.len());
        let mut i = 0;
        while i < raw.len() {
            if raw[i] == b'&' {
                let rest = &raw[i..];
                let ent: &[(&[u8], u8)] = &[
                    (b"&amp;", b'&'),
                    (b"&lt;", b'<'),
                    (b"&gt;", b'>'),
                    (b"&quot;", b'"'),
                    (b"&apos;", b'\''),
                ];
                if let Some((pat, c)) = ent.iter().find(|(p, _)| rest.starts_with(p)) {
                    out.push(*c);
                    i += pat.len();
                    continue;
                }
            }
            out.push(raw[i]);
            i += 1;
        }
        self.p = e + close.len();
        Some(String::from_utf8_lossy(&out).into_owned())
    }

    fn value(&mut self, depth: u32) -> Option<Node> {
        if depth > 32 {
            return None;
        }
        let (name, sc) = self.open_tag()?;
        match name.as_str() {
            "dict" => {
                let mut kv = Vec::new();
                if sc {
                    return Some(Node::Dict(kv));
                }
                loop {
                    self.skip_ws();
                    if self.close_tag("dict") {
                        return Some(Node::Dict(kv));
                    }
                    let (kname, ksc) = self.open_tag()?;
                    if kname != "key" {
                        return None;
                    }
                    let k = if ksc { String::new() } else { self.text("key")? };
                    let v = self.value(depth + 1)?;
                    kv.push((k, v));
                }
            }
            "array" => {
                let mut items = Vec::new();
                if sc {
                    return Some(Node::Array(items));
                }
                loop {
                    self.skip_ws();
                    if self.close_tag("array") {
                        return Some(Node::Array(items));
                    }
                    items.push(self.value(depth + 1)?);
                }
            }
            "true" | "false" => {
                let b = name == "true";
                (sc || self.close_tag(&name)).then_some(Node::Bool(b))
            }
            "string" => {
                if sc {
                    return Some(Node::Str(String::new()));
                }
                self.text("string").map(Node::Str)
            }
            "integer" => {
                let t = self.text("integer")?;
                Some(Node::Int(parse_i64_prefix(&t)))
            }
            "real" | "date" => {
                if sc {
                    return Some(Node::Real(String::new()));
                }
                self.text(&name).map(Node::Real)
            }
            "data" => {
                let mut d = Vec::new();
                if sc {
                    return Some(Node::Data(d));
                }
                let t = self.text("data")?;
                let (mut acc, mut bits) = (0u32, 0);
                for c in t.bytes() {
                    let v = match c {
                        b'A'..=b'Z' => c - b'A',
                        b'a'..=b'z' => c - b'a' + 26,
                        b'0'..=b'9' => c - b'0' + 52,
                        b'+' => 62,
                        b'/' => 63,
                        _ => continue,
                    };
                    acc = (acc << 6) | v as u32;
                    bits += 6;
                    if bits >= 8 {
                        bits -= 8;
                        d.push((acc >> bits) as u8);
                    }
                }
                Some(Node::Data(d))
            }
            _ => None,
        }
    }
}

/// strtoll semantics: leading whitespace, optional sign, digits up to the first non-digit.
fn parse_i64_prefix(t: &str) -> i64 {
    let t = t.trim_start();
    let (neg, d) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let mut v: i64 = 0;
    for c in d.bytes() {
        if !c.is_ascii_digit() {
            break;
        }
        v = v.saturating_mul(10).saturating_add((c - b'0') as i64);
    }
    if neg { -v } else { v }
}

/// The root element of an XML plist; None for anything malformed.
pub fn parse(xml: &[u8]) -> Option<Node> {
    let mut p = Parser { s: xml, p: 0 };
    let (name, _) = p.open_tag()?;
    if name != "plist" {
        return None;
    }
    let root = p.value(0)?;
    p.close_tag("plist").then_some(root)
}

/// XML, or `bplist00` through the `plist` crate.
pub fn parse_any(bytes: &[u8]) -> Option<Node> {
    if bytes.starts_with(b"bplist00") {
        let v = ::plist::Value::from_reader(std::io::Cursor::new(bytes)).ok()?;
        return Some(from_value(v));
    }
    parse(bytes)
}

fn from_value(v: ::plist::Value) -> Node {
    use ::plist::Value as V;
    match v {
        V::Dictionary(d) => Node::Dict(d.into_iter().map(|(k, v)| (k, from_value(v))).collect()),
        V::Array(a) => Node::Array(a.into_iter().map(from_value).collect()),
        V::String(s) => Node::Str(s),
        V::Integer(i) => Node::Int(i.as_signed().or_else(|| i.as_unsigned().map(|u| u as i64)).unwrap_or(0)),
        V::Boolean(b) => Node::Bool(b),
        V::Data(d) => Node::Data(d),
        V::Real(r) => Node::Real(r.to_string()),
        V::Date(d) => Node::Real(d.to_xml_format()),
        V::Uid(u) => Node::Int(u.get() as i64),
        _ => Node::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(kv: &[(&str, Node)]) -> Node {
        Node::Dict(kv.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
    }

    #[test]
    fn compact_matches_the_old_writers() {
        let mut w = Writer::default();
        w.kv_str("MessageType", "ListDevices").kv_int("kLibUSBMuxVersion", 3);
        let s = w.finish();
        assert!(s.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist"));
        assert!(s.ends_with("<plist version=\"1.0\"><dict><key>MessageType</key><string>ListDevices</string><key>kLibUSBMuxVersion</key><integer>3</integer></dict></plist>\n"));
        // status: the exact Connect request for device 3, port 7310
        let expected = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\
<key>ClientVersionString</key><string>statusmirror</string><key>ProgName</key><string>statusmirror</string>\
<key>MessageType</key><string>Connect</string><key>DeviceID</key><integer>3</integer>\
<key>PortNumber</key><integer>36380</integer></dict></plist>\n";
        let got = Writer::default()
            .kv("ClientVersionString", "statusmirror")
            .kv("ProgName", "statusmirror")
            .kv("MessageType", "Connect")
            .kv("DeviceID", 3i64)
            .kv("PortNumber", 7310u16.swap_bytes() as i64)
            .finish();
        assert_eq!(got, expected);
    }

    #[test]
    fn escapes_like_security_element() {
        let got = Writer::default().kv("a<&>", "\"'x").kv("t", true).finish();
        assert!(got.contains("<key>a&lt;&amp;&gt;</key><string>&quot;&apos;x</string><key>t</key><true/>"));
    }

    #[test]
    fn lines_layout_is_the_clipboard_one() {
        let root = dict(&[
            ("MessageType", "ListDevices".into()),
            ("B", Node::Bool(true)),
            ("D", Node::Data(vec![1, 2, 3, 4])),
            ("A", Node::Array(vec![dict(&[("N", 5i64.into())])])),
        ]);
        let s = to_xml(&root, Layout::Lines);
        assert_eq!(
            s,
            format!(
                "{XML_HEAD}\n<dict>\n<key>MessageType</key>\n<string>ListDevices</string>\n<key>B</key>\n<true/>\n<key>D</key>\n<data>AQIDBA==</data>\n<key>A</key>\n<array>\n<dict>\n<key>N</key>\n<integer>5</integer>\n</dict>\n</array>\n</dict>\n</plist>\n"
            )
        );
        assert_eq!(parse(s.as_bytes()).unwrap(), root);
    }

    #[test]
    fn dict_and_entry_lines() {
        let root = dict(&[("MessageType", "Result".into()), ("Number", 0i64.into())]);
        assert_eq!(
            to_xml(&root, Layout::DictLines),
            format!("{XML_HEAD}\n<dict><key>MessageType</key><string>Result</string><key>Number</key><integer>0</integer></dict>\n</plist>\n")
        );
        assert_eq!(
            to_xml(&dict(&[("DeviceList", Node::Array(vec![]))]), Layout::DictLines),
            format!("{XML_HEAD}\n<dict><key>DeviceList</key><array></array></dict>\n</plist>\n")
        );
        assert_eq!(
            to_xml(&root, Layout::EntryLines),
            format!("{XML_HEAD}\n<dict>\n<key>MessageType</key><string>Result</string>\n<key>Number</key><integer>0</integer>\n</dict>\n</plist>\n")
        );
    }

    #[test]
    fn base64_round_trip() {
        for n in 0..8 {
            let d: Vec<u8> = (0..n).map(|i| (i * 37 + 1) as u8).collect();
            let s = to_xml(&dict(&[("d", Node::Data(d.clone()))]), Layout::Compact);
            assert_eq!(parse(s.as_bytes()).unwrap().get_data("d"), Some(&d[..]));
        }
    }

    #[test]
    fn parses_usbmux_reply() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>DeviceList</key>
	<array>
		<dict>
			<key>DeviceID</key>
			<integer>12</integer>
			<key>Properties</key>
			<dict>
				<key>ConnectionType</key>
				<string>USB</string>
				<key>SerialNumber</key>
				<string>00008110-AB&amp;CD</string>
				<key>Flag</key>
				<true/>
				<key>Blob</key>
				<data>AAEC</data>
			</dict>
		</dict>
	</array>
	<!-- comment -->
	<key>Number</key>
	<integer>-3</integer>
</dict>
</plist>
"#;
        let root = parse(xml).unwrap();
        assert_eq!(root.get_int("Number"), Some(-3));
        let list = root.get("DeviceList").and_then(Node::as_array).unwrap();
        assert_eq!(list[0].get_int("DeviceID"), Some(12));
        let props = list[0].get("Properties").unwrap();
        assert_eq!(props.get_string("SerialNumber"), Some("00008110-AB&CD"));
        assert_eq!(props.get_int("Flag"), Some(1));
        assert!(props.is_true("Flag"));
        assert_eq!(props.get_data("Blob"), Some(&[0u8, 1, 2][..]));
        assert_eq!(props.text("Blob"), "AAEC");
        assert_eq!(props.text("Flag"), "true");
        assert_eq!(root.text("Number"), "-3");
        assert_eq!(root.text("Missing"), "");
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse(b"<dict></dict>").is_none());
        assert!(parse(b"<plist><dict><key>a</key><bogus/></dict></plist>").is_none());
        assert!(parse_any(b"bplist00garbage").is_none());
    }

    #[test]
    fn reads_binary_plists() {
        let mut d = ::plist::Dictionary::new();
        d.insert("BatteryCurrentCapacity".into(), ::plist::Value::Integer(83.into()));
        d.insert("BatteryIsCharging".into(), ::plist::Value::Boolean(true));
        d.insert("Blob".into(), ::plist::Value::Data(vec![9, 8]));
        let mut buf = Vec::new();
        ::plist::Value::Dictionary(d).to_writer_binary(&mut buf).unwrap();
        let v = parse_any(&buf).unwrap();
        assert_eq!(v.get_int("BatteryCurrentCapacity"), Some(83));
        assert!(v.is_true("BatteryIsCharging"));
        assert_eq!(v.get_data("Blob"), Some(&[9u8, 8][..]));
    }
}
