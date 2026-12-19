//! Capture parity with ClipBridge.ClipDump.exe on the same real clipboard, entry by entry.
//! Ignored by default; needs CB_CSHARP_CLIPDUMP (path to ClipBridge.ClipDump.exe). Our dump runs in process.

use std::process::Command;

use clipboard_windows::clip::adapter::WindowsClipboardAdapter;
use clipboard_windows::clip::capture::CaptureOptions;
use clipboard_windows::clip::restore_plan::RestoreOptions;
use clipboard_windows::core::*;

fn entries(exe: &str, args: &[&str]) -> Vec<serde_json::Value> {
    let out = Command::new(exe).args(args).output().unwrap();
    parse_entries(&String::from_utf8_lossy(&out.stdout))
}

/// The in-process equivalent of `clipboard dump --json`.
fn rust_entries() -> Vec<serde_json::Value> {
    let o = clipboard_windows::api::DumpOptions { json: true, ole: true, derived: true, hex: 0, timeout_ms: 2000 };
    parse_entries(&clipboard_windows::app::dump::collect(&o).stdout)
}

fn parse_entries(text: &str) -> Vec<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap();
    v["entries"].as_array().unwrap().clone()
}

fn utf16z(s: &str) -> Vec<u8> {
    let mut v: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    v.extend_from_slice(&[0, 0]);
    v
}

#[test]
#[ignore]
fn dump_matches_reference_clipdump() {
    let Ok(cs) = std::env::var("CB_CSHARP_CLIPDUMP") else {
        eprintln!("set CB_CSHARP_CLIPDUMP");
        return;
    };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let a = WindowsClipboardAdapter::new(CaptureOptions::default(), RestoreOptions::default(), None).unwrap();
    let saved = rt.block_on(a.capture()).unwrap();

    let mut rgba = Vec::new();
    for i in 0..(9 * 4) {
        rgba.extend_from_slice(&[(i * 7) as u8, 30, (i * 5) as u8, 255]);
    }
    let png = clipboard_windows::clip::image::png_encode(&rgba, 9, 4, false);
    let dib = clipboard_windows::clip::image::to_packed_dib(&clipboard_windows::clip::image::png_decode(&png).unwrap());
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
    let mut fgd = vec![0u8; 4 + 592];
    fgd[..4].copy_from_slice(&1u32.to_le_bytes());
    for (i, u) in "mail.msg".encode_utf16().enumerate() {
        fgd[4 + 72 + i * 2..4 + 74 + i * 2].copy_from_slice(&u.to_le_bytes());
    }
    let cases: Vec<(&str, ClipContent)> = vec![
        ("text", ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_text("hello ✓ https://x.y", uti::PLAIN_TEXT, false))])),
        (
            "rich",
            ClipContent::new(vec![ClipItem::new(vec![
                ClipRepresentation::from_text("<p>a <b>b</b></p>", uti::HTML, false),
                ClipRepresentation::from_bytes(uti::RTF, br"{\rtf1 a}".to_vec(), None, None, false),
                ClipRepresentation::from_text("a b", uti::PLAIN_TEXT, false),
            ])]),
        ),
        ("png", ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes(uti::PNG, png.clone(), None, None, false))])),
        (
            "dib only",
            ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_win_entry(
                d(WinFormatKind::Standard, WinFormatSource::Clipboard, 8, "CF_DIB", 1, -1),
                dib,
            ))]),
        ),
        (
            "files",
            ClipContent::new(vec![ClipItem::single(ClipRepresentation::from_bytes(uti::DATA, vec![3u8; 100], Some("f.bin".into()), None, false))]),
        ),
        (
            "virtual file",
            ClipContent::new(vec![ClipItem::new(vec![
                ClipRepresentation::from_win_entry(
                    d(WinFormatKind::Registered, WinFormatSource::Clipboard, 0xC0B2, "FileGroupDescriptorW", 1, -1),
                    fgd,
                ),
                ClipRepresentation::from_win_entry(d(WinFormatKind::Registered, WinFormatSource::Ole, 0xC0B3, "FileContents", 4, 0), vec![9u8; 777]),
                ClipRepresentation::from_win_entry(d(WinFormatKind::Standard, WinFormatSource::Clipboard, 13, "CF_UNICODETEXT", 1, -1), utf16z("v")),
            ])]),
        ),
    ];
    let mut failures = Vec::new();
    for (name, c) in cases {
        rt.block_on(a.restore_content(c)).unwrap();
        let x = entries(&cs, &["--json"]);
        let y = rust_entries();
        let mut same = x.len() == y.len();
        for (e1, e2) in x.iter().zip(&y) {
            if e1 != e2 {
                // only the PNG made from a DIB may differ: the deflate implementations differ, pixels are equal
                let png_from_dib = e1["uti"] == "public.png" && e1["derived"] == true && name == "dib only";
                if !png_from_dib {
                    same = false;
                }
                eprintln!("{name}: C#   {e1}\n{name}: Rust {e2}");
            }
        }
        eprintln!("{name}: {} entries, {}", x.len(), if same { "same" } else { "DIFFERENT" });
        if !same {
            failures.push(name);
        }
    }
    let _ = rt.block_on(a.restore_content(saved.content));
    a.dispose();
    assert!(failures.is_empty(), "{failures:?}");
}
