//! CF_HTML header reading and shell formats: CF_HDROP, FileGroupDescriptor, UTI guessing.

use std::collections::HashMap;

use crate::core::{limits, uti};

/// Between StartFragment and EndFragment, else the comment markers, else StartHTML..EndHTML.
pub fn extract_fragment(data: &[u8]) -> Option<Vec<u8>> {
    let mut len = data.len();
    while len > 0 && data[len - 1] == 0 {
        len -= 1;
    }
    let data = &data[..len];
    let header = parse_header(data)?;
    let get = |k: &str| header.get(&k.to_ascii_lowercase()).copied().unwrap_or(-1);
    let (sf, ef) = (get("StartFragment"), get("EndFragment"));
    if sf >= 0 && ef >= sf && ef <= len as i64 {
        return Some(data[sf as usize..ef as usize].to_vec());
    }
    let s = find(data, b"<!--StartFragment-->");
    let e = find(data, b"<!--EndFragment-->");
    if let (Some(s), Some(e)) = (s, e)
        && e >= s + 20
    {
        return Some(data[s + 20..e].to_vec());
    }
    let (sh, eh) = (get("StartHTML"), get("EndHTML"));
    if sh >= 0 && eh >= sh && eh <= len as i64 {
        return Some(data[sh as usize..eh as usize].to_vec());
    }
    None
}

fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    if h.len() < n.len() {
        return None;
    }
    (0..=h.len() - n.len()).find(|&i| &h[i..i + n.len()] == n)
}

// "Key:value" lines (CRLF, LF or CR) before the first '<'; needs at least Version
fn parse_header(data: &[u8]) -> Option<HashMap<String, i64>> {
    let limit = data.len().min(4096);
    let lt = data[..limit].iter().position(|&c| c == b'<');
    let head: String = data[..lt.unwrap_or(limit)].iter().map(|&b| if b < 0x80 { b as char } else { '?' }).collect();
    let mut map = HashMap::new();
    let mut saw_version = false;
    for line in head.split(['\r', '\n']) {
        let Some(c) = line.find(':') else { continue };
        if c == 0 {
            continue;
        }
        let key = line[..c].trim();
        let val = line[c + 1..].trim();
        if key.eq_ignore_ascii_case("Version") {
            saw_version = true;
        }
        if let Some(n) = parse_long(val) {
            map.insert(key.to_ascii_lowercase(), n);
        }
    }
    saw_version.then_some(map)
}

fn parse_long(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let (neg, digits) = match b.first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let v: i64 = digits.parse().ok()?;
    Some(if neg { -v } else { v })
}

pub fn parse_drop_files(data: &[u8]) -> Vec<String> {
    let mut list = Vec::new();
    if data.len() < 20 {
        return list;
    }
    let off = i32::from_le_bytes(data[..4].try_into().unwrap());
    let wide = i32::from_le_bytes(data[16..20].try_into().unwrap()) != 0;
    if off < 20 || off as usize >= data.len() {
        return list;
    }
    let body = &data[off as usize..];
    if wide {
        let units: Vec<u16> = body.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        for p in units.split(|&u| u == 0) {
            if p.is_empty() {
                break;
            }
            list.push(String::from_utf16_lossy(p));
        }
    } else {
        let mut s = 0;
        for i in 0..body.len() {
            if body[i] != 0 {
                continue;
            }
            if i == s {
                break;
            }
            list.push(body[s..i].iter().map(|&b| b as char).collect());
            s = i + 1;
        }
    }
    list
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualFileInfo {
    pub name: String,
    pub is_directory: bool,
    pub size: Option<u64>,
}

const FD_W: usize = 592;
const FD_A: usize = 332;
const FD_ATTRIBUTES: u32 = 0x4;
const FD_FILESIZE: u32 = 0x40;

pub fn parse_file_group_descriptor(data: &[u8], wide: bool) -> Vec<VirtualFileInfo> {
    let mut list = Vec::new();
    if data.len() < 4 {
        return list;
    }
    let count = u32::from_le_bytes(data[..4].try_into().unwrap()) as u64;
    let size = if wide { FD_W } else { FD_A };
    let mut i = 0u64;
    while i < count && 4 + (i + 1) * size as u64 <= data.len() as u64 {
        let fd = &data[4 + i as usize * size..4 + (i as usize + 1) * size];
        let flags = u32::from_le_bytes(fd[..4].try_into().unwrap());
        let attrs = u32::from_le_bytes(fd[36..40].try_into().unwrap());
        let hi = u32::from_le_bytes(fd[64..68].try_into().unwrap()) as u64;
        let lo = u32::from_le_bytes(fd[68..72].try_into().unwrap()) as u64;
        let nb = &fd[72..];
        let name = if wide {
            let units: Vec<u16> = nb.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            let z = units.iter().position(|&u| u == 0).unwrap_or(units.len());
            String::from_utf16_lossy(&units[..z])
        } else {
            let z = nb.iter().position(|&b| b == 0).unwrap_or(nb.len());
            nb[..z].iter().map(|&b| b as char).collect()
        };
        list.push(VirtualFileInfo {
            name,
            is_directory: flags & FD_ATTRIBUTES != 0 && attrs & 0x10 != 0,
            size: if flags & FD_FILESIZE != 0 { Some((hi << 32) | lo) } else { None },
        });
        i += 1;
    }
    list
}

pub use clipboard_ios::core::shell::extension;

pub fn guess_uti(file_name: &str) -> &'static str {
    match extension(file_name).to_lowercase().as_str() {
        ".png" => uti::PNG,
        ".jpg" | ".jpeg" | ".jpe" => uti::JPEG,
        ".pdf" => "com.adobe.pdf",
        ".txt" | ".text" | ".log" => "public.plain-text",
        _ => uti::DATA,
    }
}

pub fn safe_file_name(name: &str, fallback: &str) -> String {
    let seg = name.replace('/', "\\");
    let seg = match seg.rfind('\\') {
        Some(i) => seg[i + 1..].to_string(),
        None => seg,
    };
    let seg: String = seg.chars().filter(|&c| c as u32 >= 0x20 && c != ':' && c != '\0').collect();
    let mut seg = seg.trim().to_string();
    if seg.is_empty() || seg == "." || seg == ".." {
        seg = fallback.to_string();
    }
    if seg.len() > limits::MAX_NAME {
        let mut ext = extension(&seg).to_string();
        if ext.len() > 32 {
            ext.clear();
        }
        let stem = &seg[..seg.len() - ext.len()];
        let stem = super::classifier::truncate_utf8(stem, limits::MAX_NAME - ext.len()).to_string();
        seg = stem + &ext;
    }
    seg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cf_html_fragment() {
        let doc = b"Version:0.9\r\nStartHTML:0000000105\r\nEndHTML:0000000215\r\nStartFragment:0000000139\r\nEndFragment:0000000181\r\n<html><body>\r\n<!--StartFragment--><p>Hello <b>bold</b> and <i>italic</i></p><!--EndFragment-->\r\n</body></html>";
        assert_eq!(extract_fragment(doc).unwrap(), b"<p>Hello <b>bold</b> and <i>italic</i></p>");
        assert!(extract_fragment(b"<html>no header</html>").is_none());
    }

    #[test]
    fn drop_files_round_trip() {
        let paths = vec![r"C:\a\b.txt".to_string(), r"C:\é\c.pdf".to_string()];
        let b = crate::clip::restore_files::build_hdrop(&paths);
        assert_eq!(parse_drop_files(&b), paths);
    }

    #[test]
    fn names() {
        assert_eq!(safe_file_name(r"dir\sub/na:me.txt", "file"), "name.txt");
        assert_eq!(safe_file_name("..", "file1"), "file1");
        assert_eq!(guess_uti("A.JPEG"), uti::JPEG);
        assert_eq!(extension("a.tar.gz"), ".gz");
        assert_eq!(extension("noext."), "");
        let long = format!("{}.txt", "é".repeat(200));
        let s = safe_file_name(&long, "f");
        assert!(s.len() <= 255 && s.ends_with(".txt"));
    }
}
