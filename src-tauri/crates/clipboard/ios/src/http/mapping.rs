//! UTI, MIME, kind and file name mapping for /clip, bearer auth, and header helpers.

use sha2::{Digest, Sha256};

use crate::core::*;

pub const WIN_PREFIX: &str = WIN_UTI_PREFIX;

const TABLE: [(&str, &str, &str); 17] = [
    (uti::PLAIN_TEXT, "text/plain", ".txt"),
    (uti::HTML, "text/html", ".html"),
    (uti::RTF, "application/rtf", ".rtf"),
    (uti::PNG, "image/png", ".png"),
    (uti::JPEG, "image/jpeg", ".jpg"),
    ("com.compuserve.gif", "image/gif", ".gif"),
    ("public.heic", "image/heic", ".heic"),
    ("public.tiff", "image/tiff", ".tiff"),
    ("com.microsoft.bmp", "image/bmp", ".bmp"),
    ("org.webmproject.webp", "image/webp", ".webp"),
    ("com.adobe.pdf", "application/pdf", ".pdf"),
    ("public.zip-archive", "application/zip", ".zip"),
    ("public.json", "application/json", ".json"),
    ("public.mpeg-4", "video/mp4", ".mp4"),
    ("com.apple.quicktime-movie", "video/quicktime", ".mov"),
    ("public.mp3", "audio/mpeg", ".mp3"),
    ("public.comma-separated-values-text", "text/csv", ".csv"),
];

const IMAGE_UTIS: [&str; 8] =
    [uti::PNG, uti::JPEG, "com.compuserve.gif", "public.heic", "public.tiff", "com.microsoft.bmp", "org.webmproject.webp", "public.image"];

pub fn is_native(r: &ClipRepresentation) -> bool {
    r.descriptor.is_none() && !r.uti.starts_with(WIN_PREFIX)
}

pub fn is_image_uti(u: &str) -> bool {
    IMAGE_UTIS.contains(&u)
}

/// JPEG and HEIC keep the name they were sent with; the conversion still adds the picture.
pub fn is_photo_uti(u: &str) -> bool {
    matches!(u, uti::JPEG | "public.heic" | "public.heif")
}

fn ext_lower(name: &str) -> String {
    crate::core::shell::extension(name).to_lowercase()
}

pub fn uti_for(mime: Option<&str>, file_name: Option<&str>) -> String {
    let mut bare = mime.map(|m| m.split(';').next().unwrap_or("").trim().to_lowercase());
    if matches!(bare.as_deref(), Some("text/rtf" | "application/x-rtf")) {
        bare = Some("application/rtf".into());
    }
    if matches!(bare.as_deref(), Some("image/jpg" | "image/pjpeg")) {
        bare = Some("image/jpeg".into());
    }
    if let Some(b) = bare.as_deref().filter(|b| !b.is_empty() && *b != "application/octet-stream")
        && let Some(e) = TABLE.iter().find(|e| e.1 == b)
    {
        return e.0.into();
    }
    let mut ext = file_name.map(ext_lower);
    match ext.as_deref() {
        Some(".jpeg") => ext = Some(".jpg".into()),
        Some(".htm") => ext = Some(".html".into()),
        Some(".tif") => ext = Some(".tiff".into()),
        _ => {}
    }
    if let Some(x) = ext.as_deref().filter(|x| !x.is_empty())
        && let Some(e) = TABLE.iter().find(|e| e.2 == x)
    {
        return e.0.into();
    }
    match bare.as_deref() {
        Some(b) if b.starts_with("image/") => "public.image".into(),
        Some(b) if b.starts_with("text/") => uti::PLAIN_TEXT.into(),
        _ => uti::DATA.into(),
    }
}

pub fn mime_for(u: &str, file_name: Option<&str>) -> String {
    if u == uti::PLAIN_TEXT || u == uti::URL {
        return "text/plain; charset=utf-8".into();
    }
    if u == uti::HTML {
        return "text/html; charset=utf-8".into();
    }
    if let Some(e) = TABLE.iter().find(|e| e.0 == u) {
        return e.1.into();
    }
    if let Some(x) = file_name.map(ext_lower).filter(|x| !x.is_empty())
        && let Some(e) = TABLE.iter().find(|e| e.2 == x)
    {
        return if e.1.starts_with("text/") { format!("{}; charset=utf-8", e.1) } else { e.1.into() };
    }
    "application/octet-stream".into()
}

pub fn kind_of(r: &ClipRepresentation) -> &'static str {
    if r.file_name.is_some() {
        return "file";
    }
    if is_image_uti(&r.uti) {
        return "image";
    }
    match r.uti.as_str() {
        uti::HTML => "html",
        uti::RTF => "rtf",
        uti::URL => "url",
        uti::PLAIN_TEXT => "text",
        _ => "file",
    }
}

fn rank(r: &ClipRepresentation) -> u8 {
    if r.file_name.is_some() {
        return 0;
    }
    if r.uti == uti::PNG {
        return 1;
    }
    if is_image_uti(&r.uti) {
        return 2;
    }
    match r.uti.as_str() {
        uti::HTML => 3,
        uti::RTF => 4,
        uti::URL => 5,
        uti::PLAIN_TEXT => 6,
        _ => 7,
    }
}

pub fn ranked_native(item: &ClipItem) -> Vec<ClipRepresentation> {
    let mut v: Vec<(usize, &ClipRepresentation)> = item.reps.iter().filter(|r| is_native(r)).enumerate().collect();
    v.sort_by_key(|(i, r)| (rank(r), *i));
    v.into_iter().map(|(_, r)| r.clone()).collect()
}

pub fn simple_items(c: &ClipContent) -> Vec<ClipItem> {
    c.items.iter().filter(|i| i.reps.iter().any(is_native)).cloned().collect()
}

pub fn is_single_absolute_url(t: &str) -> bool {
    if t.is_empty() || t.encode_utf16().count() > 8192 || t.chars().any(char::is_whitespace) {
        return false;
    }
    match url::Url::parse(t) {
        Ok(u) => u.scheme().len() > 1 && u.scheme() != "file" && t.contains(':'),
        Err(_) => false,
    }
}

pub fn sanitize_file_name(name: Option<&str>) -> Option<String> {
    let name = name?;
    if name.trim().is_empty() {
        return None;
    }
    let n = name.trim().trim_matches('"');
    let n = match n.rfind(['/', '\\']) {
        Some(i) => &n[i + 1..],
        None => n,
    };
    let n: String = n.chars().filter(|c| !c.is_control() && !matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|')).collect();
    let n = n.trim().trim_end_matches('.').to_string();
    if n.is_empty() || n == "." || n == ".." {
        return None;
    }
    let mut ext = crate::core::shell::extension(&n).to_string();
    if ext.len() > 32 {
        ext.clear();
    }
    let mut stem = n[..n.len() - ext.len()].to_string();
    while !stem.is_empty() && stem.len() + ext.len() > limits::MAX_NAME {
        stem.pop();
    }
    let n = stem + &ext;
    (!n.is_empty()).then_some(n)
}

pub fn bearer_matches(header: Option<&str>, expected: Option<&str>) -> bool {
    let (Some(h), Some(exp)) = (header, expected) else { return false };
    if exp.is_empty() || h.len() < 7 || !h[..7].eq_ignore_ascii_case("Bearer ") {
        return false;
    }
    let presented = h[7..].trim();
    let a = Sha256::digest(presented.as_bytes());
    let b = Sha256::digest(exp.as_bytes());
    let mut d = 0u8;
    for i in 0..32 {
        d |= a[i] ^ b[i];
    }
    (d == 0) & (presented.len() == exp.len())
}

pub fn attachment_disposition(name: &str) -> String {
    let fallback: String = name.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() { c } else { '_' }).collect();
    let needs_quote = fallback.chars().any(|c| " ()<>@,;:\\\"/[]?={}\t".contains(c));
    let fb = if needs_quote { format!("\"{}\"", fallback.replace('\\', "\\\\").replace('"', "\\\"")) } else { fallback };
    let enc = percent_encoding::utf8_percent_encode(name, RFC5987).to_string();
    format!("attachment; filename={fb}; filename*=UTF-8''{enc}")
}

const RFC5987: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

pub struct Disposition {
    pub kind: String,
    pub name: Option<String>,
    pub file_name: Option<String>,
    pub file_name_star: Option<String>,
}

fn split_params(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    let mut esc = false;
    for c in s.chars() {
        if esc {
            cur.push(c);
            esc = false;
            continue;
        }
        match c {
            '\\' if q => {
                cur.push(c);
                esc = true;
            }
            '"' => {
                q = !q;
                cur.push(c);
            }
            ';' if !q => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out
}

pub fn unquote(v: &str) -> String {
    let v = v.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        let inner = &v[1..v.len() - 1];
        let mut out = String::new();
        let mut esc = false;
        for c in inner.chars() {
            if esc {
                out.push(c);
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else {
                out.push(c);
            }
        }
        out
    } else {
        v.to_string()
    }
}

pub fn parse_disposition(h: &str) -> Option<Disposition> {
    let parts = split_params(h);
    let kind = parts.first()?.trim().to_string();
    if kind.is_empty() {
        return None;
    }
    let mut d = Disposition { kind, name: None, file_name: None, file_name_star: None };
    for p in &parts[1..] {
        let Some((k, v)) = p.split_once('=') else { continue };
        match k.trim().to_ascii_lowercase().as_str() {
            "name" => d.name = Some(unquote(v)),
            "filename" => d.file_name = Some(unquote(v)),
            "filename*" => {
                let v = unquote(v);
                if let Some((cs, rest)) = v.split_once('\'')
                    && let Some((_, enc)) = rest.split_once('\'')
                    && cs.eq_ignore_ascii_case("utf-8")
                {
                    d.file_name_star = percent_encoding::percent_decode_str(enc).decode_utf8().ok().map(|c| c.into_owned());
                }
            }
            _ => {}
        }
    }
    Some(d)
}

pub fn parse_content_type(h: &str) -> (String, Option<String>) {
    let parts = split_params(h);
    let mt = parts.first().map(|s| s.trim().to_lowercase()).unwrap_or_default();
    let mut boundary = None;
    for p in &parts[1..] {
        if let Some((k, v)) = p.split_once('=')
            && k.trim().eq_ignore_ascii_case("boundary")
        {
            boundary = Some(unquote(v));
        }
    }
    (mt, boundary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping() {
        assert_eq!(uti_for(Some("image/jpg"), None), uti::JPEG);
        assert_eq!(uti_for(Some("application/octet-stream"), Some("a.HTM")), uti::HTML);
        assert_eq!(uti_for(Some("image/x-foo"), None), "public.image");
        assert_eq!(uti_for(None, Some("a.xyz")), uti::DATA);
        assert_eq!(mime_for("public.data", Some("x.csv")), "text/csv; charset=utf-8");
        assert!(is_single_absolute_url("https://example.com/a"));
        assert!(!is_single_absolute_url(" https://example.com"));
        assert_eq!(sanitize_file_name(Some("\"..\\dir/a:b?.txt\"")).as_deref(), Some("ab.txt"));
        assert!(bearer_matches(Some("bearer abc"), Some("abc")));
        assert!(!bearer_matches(Some("Bearer abd"), Some("abc")));
        assert!(!bearer_matches(Some("Bearer abc"), None));
        assert_eq!(attachment_disposition("a b ✓.pdf"), "attachment; filename=\"a b _.pdf\"; filename*=UTF-8''a%20b%20%E2%9C%93.pdf");
        let d = parse_disposition("form-data; name=\"file\"; filename=\"x.jpg\"; filename*=UTF-8''%C3%A9.jpg").unwrap();
        assert_eq!(d.file_name_star.as_deref(), Some("é.jpg"));
        assert_eq!(parse_content_type("multipart/form-data; boundary=\"ab c\"").1.as_deref(), Some("ab c"));
    }
}
