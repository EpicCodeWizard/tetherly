//! Real clipboard round trips in one test; the user's clipboard is captured first and put back.

use std::time::Instant;

use clipboard_windows::clip::adapter::WindowsClipboardAdapter;
use clipboard_windows::clip::capture::CaptureOptions;
use clipboard_windows::clip::restore_plan::RestoreOptions;
use clipboard_windows::core::*;

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

fn entry(c: &ClipContent, pred: impl Fn(&WinFormatDescriptor) -> bool) -> Option<&ClipRepresentation> {
    c.items.first()?.reps.iter().find(|r| r.descriptor.as_ref().is_some_and(&pred))
}

fn reg<'a>(c: &'a ClipContent, name: &str) -> Option<&'a ClipRepresentation> {
    entry(c, |d| d.kind == WinFormatKind::Registered && d.name == name && d.source == WinFormatSource::Clipboard)
}

fn std_fmt(c: &ClipContent, id: u32) -> Option<&ClipRepresentation> {
    entry(c, |d| d.kind == WinFormatKind::Standard && d.format_id == id && d.source == WinFormatSource::Clipboard)
}

fn native<'a>(c: &'a ClipContent, uti: &str) -> Option<&'a ClipRepresentation> {
    c.items.first()?.reps.iter().find(|r| r.descriptor.is_none() && r.uti == uti)
}

fn bytes(r: &ClipRepresentation) -> Vec<u8> {
    r.read_all().unwrap().to_vec()
}

fn utf16z(s: &str) -> Vec<u8> {
    let mut v: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    v.extend_from_slice(&[0, 0]);
    v
}

fn owner_entries(c: &ClipContent) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = c.items[0]
        .reps
        .iter()
        .filter_map(|r| {
            let d = r.descriptor.as_ref()?;
            if d.source != WinFormatSource::Clipboard || d.has_flag(dflags::SYNTHESIZED) || d.status != WinEntryStatus::Ok {
                return None;
            }
            // Windows and history listeners add these on their own
            if d.has_flag(dflags::HISTORY_FLAG) || d.format_id == 16 {
                return None;
            }
            let key = if d.kind == WinFormatKind::Registered { d.name.clone() } else { format!("#{}", d.format_id) };
            Some((key, bytes(r)))
        })
        .collect();
    v.sort();
    v
}

#[test]
fn live_clipboard_round_trips() {
    let rt = rt();
    let a = WindowsClipboardAdapter::new(CaptureOptions::default(), RestoreOptions::default(), None).unwrap();
    let saved = rt.block_on(a.capture()).expect("save the user's clipboard");
    let t0 = Instant::now();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_cases(&rt, &a)));
    let restored = rt.block_on(a.restore_content(saved.content.clone()));
    a.dispose();
    eprintln!("clipboard cases took {} ms", t0.elapsed().as_millis());
    assert!(restored.is_ok() || saved.content.items.is_empty(), "restoring the saved clipboard failed");
    if let Err(p) = result {
        std::panic::resume_unwind(p);
    }
}

fn real(m: &[String]) -> Vec<&String> {
    m.iter().filter(|x| x.as_str() != "verify: clipboard busy").collect()
}

fn round_trip(rt: &tokio::runtime::Runtime, a: &WindowsClipboardAdapter, what: &str, content: ClipContent) -> ClipContent {
    let rep = rt.block_on(a.restore_content(content)).unwrap();
    assert!(real(&rep.mismatches).is_empty(), "{what}: restore mismatches {:?}", rep.mismatches);
    let first = rt.block_on(a.capture()).unwrap().content;
    // restore the capture (the Windows-entry path) and capture again: owner formats must match
    let rep2 = rt.block_on(a.restore_content(first.clone())).unwrap();
    assert!(real(&rep2.mismatches).is_empty(), "{what}: second restore mismatches {:?}", rep2.mismatches);
    let second = rt.block_on(a.capture()).unwrap().content;
    assert_eq!(owner_entries(&first), owner_entries(&second), "{what}: owner formats differ after a Windows-entry round trip");
    first
}

fn run_cases(rt: &tokio::runtime::Runtime, a: &WindowsClipboardAdapter) {
    let text = "Hello ✓ 😀\r\nsecond line\nthird";
    let c = round_trip(rt, a, "text", ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_text(text, uti::PLAIN_TEXT, false))]));
    assert_eq!(bytes(std_fmt(&c, 13).unwrap()), utf16z(text));
    assert_eq!(bytes(native(&c, uti::PLAIN_TEXT).unwrap()), text.as_bytes());
    assert!(std_fmt(&c, 1).unwrap().descriptor.as_ref().unwrap().has_flag(dflags::SYNTHESIZED));

    let url = "https://example.com/a?b=1";
    let c = round_trip(rt, a, "url", ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_text(url, uti::URL, false))]));
    assert_eq!(bytes(reg(&c, "UniformResourceLocatorW").unwrap()), utf16z(url));
    assert_eq!(bytes(native(&c, uti::URL).unwrap()), url.as_bytes());

    let rtf = br"{\rtf1\ansi Rich {\b bold}\par}";
    let c = round_trip(
        rt,
        a,
        "rich",
        ClipContent::new(vec![ClipItem::new(vec![
            ClipRepresentation::from_text("<p>Rich <b>bold</b> ✓</p>", uti::HTML, false),
            ClipRepresentation::from_bytes(uti::RTF, rtf.to_vec(), None, None, false),
            ClipRepresentation::from_text("Rich bold ✓", uti::PLAIN_TEXT, false),
        ])]),
    );
    assert_eq!(bytes(native(&c, uti::HTML).unwrap()), "<p>Rich <b>bold</b> ✓</p>".as_bytes());
    assert_eq!(bytes(native(&c, uti::RTF).unwrap()), rtf);
    let mut rtfz = rtf.to_vec();
    rtfz.push(0);
    assert_eq!(bytes(reg(&c, "Rich Text Format").unwrap()), rtfz);

    let mut rgba = Vec::new();
    for i in 0..(7 * 5) {
        rgba.extend_from_slice(&[(i * 7) as u8, (i * 3) as u8, 200, if i % 3 == 0 { 255 } else { 90 }]);
    }
    let png = clipboard_windows::clip::image::png_encode(&rgba, 7, 5, true);
    let c = round_trip(
        rt,
        a,
        "image",
        ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes(uti::PNG, png.clone(), None, None, false))]),
    );
    assert_eq!(bytes(reg(&c, "PNG").unwrap()), png);
    assert_eq!(bytes(native(&c, uti::PNG).unwrap()), png, "derived PNG must be the PNG format as is");
    let dib = bytes(std_fmt(&c, 8).unwrap());
    let (px, w, h, alpha) = clipboard_windows::clip::image::decode_dib(&dib).unwrap();
    assert_eq!((w, h, alpha), (7, 5, true));
    assert_eq!(px, rgba);
    assert!(std_fmt(&c, 2).is_some(), "CF_BITMAP synthesized");

    let dir = tempfile::tempdir().unwrap();
    let opts_dir = dir.path().to_path_buf();
    let c_in = ClipContent::new(vec![
        ClipItem::single(ClipRepresentation::from_bytes("com.adobe.pdf", vec![1u8; 3000], Some("report ✓.pdf".into()), None, false)),
        ClipItem::single(ClipRepresentation::from_bytes(uti::DATA, vec![2u8; 10], Some("data.bin".into()), None, false)),
    ]);
    let rep = rt.block_on(a.restore_content(c_in)).unwrap();
    assert!(real(&rep.mismatches).is_empty(), "files: {:?}", rep.mismatches);
    let c = rt.block_on(a.capture()).unwrap().content;
    let drop = clipboard_windows::clip::shell::parse_drop_files(&bytes(std_fmt(&c, 15).unwrap()));
    assert_eq!(drop.len(), 2);
    assert!(drop[0].ends_with("report ✓.pdf"));
    assert_eq!(bytes(reg(&c, "Preferred DropEffect").unwrap()), 1u32.to_le_bytes());
    assert_eq!(c.items.len(), 3, "two derived file items");
    assert_eq!(c.items[1].reps[0].file_name.as_deref(), Some("report ✓.pdf"));
    assert_eq!(bytes(&c.items[1].reps[0]), vec![1u8; 3000]);
    let again = round_trip(rt, a, "files", c);
    assert_eq!(clipboard_windows::clip::shell::parse_drop_files(&bytes(std_fmt(&again, 15).unwrap())), drop);
    drop_dir(opts_dir);

    // virtual file (FileGroupDescriptorW + FileContents as ISTREAM, lindex 0) served by our IDataObject
    let mut fgd = vec![0u8; 4 + 592];
    fgd[..4].copy_from_slice(&1u32.to_le_bytes());
    fgd[4..8].copy_from_slice(&0x40u32.to_le_bytes());
    fgd[4 + 68..4 + 72].copy_from_slice(&2000u32.to_le_bytes());
    for (i, u) in "virtual mail.msg".encode_utf16().enumerate() {
        fgd[4 + 72 + i * 2..4 + 74 + i * 2].copy_from_slice(&u.to_le_bytes());
    }
    let contents: Vec<u8> = (0..2000u32).map(|i| (i * 31 % 251) as u8).collect();
    let d = |kind, source, id, name: &str, ty, lindex| WinFormatDescriptor {
        kind,
        source,
        status: WinEntryStatus::Ok,
        flags: 0,
        format_id: id,
        tymed: ty,
        aspect: 1,
        lindex,
        name: name.into(),
    };
    let bundle = ClipContent::new(vec![ClipItem::new(vec![
        ClipRepresentation::from_win_entry(
            d(WinFormatKind::Registered, WinFormatSource::Clipboard, 0xC0B2, "FileGroupDescriptorW", 1, -1),
            fgd.clone(),
        ),
        ClipRepresentation::from_win_entry(
            d(WinFormatKind::Registered, WinFormatSource::Ole, 0xC0B3, "FileContents", tymed::ISTREAM, 0),
            contents.clone(),
        ),
        ClipRepresentation::from_win_entry(d(WinFormatKind::Standard, WinFormatSource::Clipboard, 13, "CF_UNICODETEXT", 1, -1), utf16z("virtual")),
    ])]);
    let rep = rt.block_on(a.restore_content(bundle)).unwrap();
    assert!(real(&rep.mismatches).is_empty(), "ole: {:?}", rep.mismatches);
    let c = rt.block_on(a.capture()).unwrap().content;
    let fc = entry(&c, |d| d.name == "FileContents" && d.source == WinFormatSource::Ole && d.lindex == 0).expect("FileContents through OLE");
    assert_eq!(fc.descriptor.as_ref().unwrap().tymed, tymed::ISTREAM);
    assert_eq!(bytes(fc), contents);
    assert_eq!(bytes(reg(&c, "FileGroupDescriptorW").unwrap()), fgd);
    let vf = c.items.iter().skip(1).find(|i| i.reps[0].file_name.as_deref() == Some("virtual mail.msg")).expect("derived virtual file item");
    assert_eq!(bytes(&vf.reps[0]), contents);
}

fn drop_dir(p: std::path::PathBuf) {
    let _ = std::fs::remove_dir_all(p);
}
