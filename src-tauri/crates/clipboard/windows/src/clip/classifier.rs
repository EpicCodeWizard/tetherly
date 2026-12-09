//! Naming, classifying and flagging Windows clipboard formats.

use crate::core::*;

pub const CF_OWNERDISPLAY: u32 = 0x80;

pub fn standard_name(id: u32) -> &'static str {
    match id {
        1 => "CF_TEXT",
        2 => "CF_BITMAP",
        3 => "CF_METAFILEPICT",
        4 => "CF_SYLK",
        5 => "CF_DIF",
        6 => "CF_TIFF",
        7 => "CF_OEMTEXT",
        8 => "CF_DIB",
        9 => "CF_PALETTE",
        10 => "CF_PENDATA",
        11 => "CF_RIFF",
        12 => "CF_WAVE",
        13 => "CF_UNICODETEXT",
        14 => "CF_ENHMETAFILE",
        15 => "CF_HDROP",
        16 => "CF_LOCALE",
        17 => "CF_DIBV5",
        _ => "",
    }
}

pub fn classify(id: u32) -> WinFormatKind {
    match id {
        0xC000..=0xFFFF => WinFormatKind::Registered,
        0x200..=0x2FF => WinFormatKind::Private,
        0x300..=0x3FF => WinFormatKind::GdiObj,
        0x80 | 0x81 | 0x82 | 0x83 | 0x8E => WinFormatKind::Display,
        _ => WinFormatKind::Standard,
    }
}

pub fn name_flags(name: &str) -> u8 {
    match name {
        "Preferred DropEffect" | "Shell IDList Array" => dflags::BEHAVIOR,
        "ExcludeClipboardContentFromMonitorProcessing" | "CanIncludeInClipboardHistory" | "CanUploadToCloudClipboard" => dflags::HISTORY_FLAG,
        _ => dflags::NONE,
    }
}

pub fn native_tymed(id: u32) -> u32 {
    match id {
        2 | 9 | 0x82 => tymed::GDI,
        3 | 0x83 => tymed::MFPICT,
        14 | 0x8E => tymed::ENHMF,
        0x300..=0x3FF => tymed::GDI,
        _ => tymed::HGLOBAL,
    }
}

// position in the order Windows appends synthesized formats (measured on Windows 11 26200)
fn synth_rank(id: u32) -> i32 {
    match id {
        16 => 0,
        1 => 1,
        7 => 2,
        13 => 3,
        3 => 4,
        14 => 5,
        2 => 6,
        8 => 7,
        17 => 8,
        9 => 9,
        _ => -1,
    }
}

fn synth_group(id: u32) -> i32 {
    match id {
        1 | 7 | 13 | 16 => 1,
        3 | 14 => 2,
        2 | 8 | 17 | 9 => 3,
        _ => 0,
    }
}

// CF_LOCALE and CF_PALETTE are never the source of a synthesis
fn is_source(id: u32) -> bool {
    !matches!(id, 16 | 9) && synth_group(id) != 0
}

/// Longest suffix with rising synthesis rank, shrunk past any format whose group has no source before it.
pub fn mark_synthesized(ids: &[u32]) -> Vec<bool> {
    let n = ids.len();
    let mut marks = vec![false; n];
    let mut k = n;
    while k > 0 {
        let r = synth_rank(ids[k - 1]);
        if r < 0 || (k < n && r >= synth_rank(ids[k])) {
            break;
        }
        k -= 1;
    }
    let mut i = k;
    while i < n {
        let g = synth_group(ids[i]);
        let has_source = (0..k).any(|j| synth_group(ids[j]) == g && is_source(ids[j]));
        if !has_source {
            k = i + 1;
        }
        i += 1;
    }
    for m in marks.iter_mut().skip(k) {
        *m = true;
    }
    marks
}

pub fn describe(
    id: u32,
    registered_name: &str,
    source: WinFormatSource,
    tymed_override: Option<u32>,
    aspect: u32,
    lindex: i32,
) -> WinFormatDescriptor {
    let kind = classify(id);
    let name = match kind {
        WinFormatKind::Registered => truncate_utf8(registered_name, limits::MAX_NAME).to_string(),
        WinFormatKind::Standard => standard_name(id).to_string(),
        _ => String::new(),
    };
    let flags = if kind == WinFormatKind::Registered { name_flags(&name) } else { dflags::NONE };
    WinFormatDescriptor {
        kind,
        source,
        status: WinEntryStatus::Ok,
        flags,
        format_id: id,
        tymed: tymed_override.unwrap_or_else(|| native_tymed(id)),
        aspect,
        lindex,
        name,
    }
}

pub fn describe_win32(id: u32, registered_name: &str) -> WinFormatDescriptor {
    describe(id, registered_name, WinFormatSource::Clipboard, None, 1, -1)
}

pub fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut n = max;
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesized_tail_is_marked() {
        // owner sets CF_UNICODETEXT; Windows appends CF_LOCALE, CF_TEXT, CF_OEMTEXT
        assert_eq!(mark_synthesized(&[0xC0A1, 13, 16, 1, 7]), vec![false, false, true, true, true]);
        // owner sets CF_DIB only: CF_BITMAP and CF_DIBV5 follow
        assert_eq!(mark_synthesized(&[8, 2, 17]), vec![false, true, true]);
        // CF_LOCALE has no source before it, so it and the next format are owner formats
        assert_eq!(mark_synthesized(&[16, 1, 7]), vec![false, false, true]);
        assert_eq!(mark_synthesized(&[16, 9]), vec![false, false]);
        assert_eq!(mark_synthesized(&[]), Vec::<bool>::new());
        assert_eq!(mark_synthesized(&[13, 7, 1]), vec![false, false, true]);
    }

    #[test]
    fn classify_ranges() {
        assert_eq!(classify(0xC123), WinFormatKind::Registered);
        assert_eq!(classify(0x210), WinFormatKind::Private);
        assert_eq!(classify(0x310), WinFormatKind::GdiObj);
        assert_eq!(classify(0x8E), WinFormatKind::Display);
        assert_eq!(classify(13), WinFormatKind::Standard);
        assert_eq!(native_tymed(2), tymed::GDI);
        assert_eq!(native_tymed(0x83), tymed::MFPICT);
        let d = describe_win32(0xC0FF, "CanIncludeInClipboardHistory");
        assert_eq!(d.flags, dflags::HISTORY_FLAG);
        assert_eq!(describe_win32(0xC0FE, "Preferred DropEffect").flags, dflags::BEHAVIOR);
        assert_eq!(describe_win32(13, "").name, "CF_UNICODETEXT");
        assert_eq!(truncate_utf8("aé", 2), "a");
    }
}
