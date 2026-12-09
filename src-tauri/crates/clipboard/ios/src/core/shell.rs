//! File name helpers both transports and the clipboard side use.

/// Path.GetExtension semantics: from the last '.' of the last segment, empty when none or trailing.
pub fn extension(name: &str) -> &str {
    let seg_start = name.rfind(['\\', '/', ':']).map(|i| i + 1).unwrap_or(0);
    let seg = &name[seg_start..];
    match seg.rfind('.') {
        Some(i) if i + 1 < seg.len() => &seg[i..],
        _ => "",
    }
}
