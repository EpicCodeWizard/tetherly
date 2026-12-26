//! `clipboard dump`: identity, sizes and hashes of every clipboard entry, never contents unless --hex.

use std::io::Read;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::clip::capture::{self, CaptureOptions, default_spill_root};
use crate::core::*;

pub struct DumpOptions {
    pub json: bool,
    pub ole: bool,
    pub derived: bool,
    pub hex: usize,
    pub timeout_ms: u64,
}

struct Row {
    item: usize,
    rep: usize,
    kind: String,
    source: String,
    id: String,
    uti: String,
    tymed: Option<u32>,
    aspect: Option<u32>,
    lindex: Option<i32>,
    size: u64,
    status: String,
    derived: bool,
    synthesized: bool,
    behavior: bool,
    history: bool,
    is_file: bool,
    sha: String,
    hex: Option<String>,
}

fn row(item: usize, rep: usize, r: &ClipRepresentation, hex: usize) -> Row {
    let d = r.descriptor.as_ref();
    let mut h = Sha256::new();
    let mut hex_text = String::new();
    if let Ok(mut s) = r.open_read() {
        let mut buf = vec![0u8; 81920];
        let mut first = true;
        while let Ok(n) = s.read(&mut buf) {
            if n == 0 {
                break;
            }
            if first && hex > 0 {
                hex_text = buf[..n.min(hex)].iter().map(|b| format!("{b:02x}")).collect();
            }
            first = false;
            h.update(&buf[..n]);
        }
    }
    let sha: String = h.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect();
    let id = match d {
        None => String::new(),
        Some(d) if d.kind == WinFormatKind::Registered => d.name.clone(),
        Some(d) if d.kind == WinFormatKind::Standard && !d.name.is_empty() => format!("{}({})", d.name, d.format_id),
        Some(d) => format!("0x{:x}", d.format_id),
    };
    Row {
        item,
        rep,
        kind: d.map(|d| d.kind.lower_name().to_string()).unwrap_or_else(|| "native".into()),
        source: d.map(|d| if d.source == WinFormatSource::Ole { "ole" } else { "win32" }).unwrap_or("").into(),
        id,
        uti: r.uti.clone(),
        tymed: d.map(|d| d.tymed),
        aspect: d.map(|d| d.aspect),
        lindex: d.map(|d| d.lindex),
        size: r.length,
        status: d.map(|d| d.status.name().to_lowercase()).unwrap_or_else(|| "ok".into()),
        derived: r.derived,
        synthesized: d.is_some_and(|d| d.has_flag(dflags::SYNTHESIZED)),
        behavior: d.is_some_and(|d| d.has_flag(dflags::BEHAVIOR)),
        history: d.is_some_and(|d| d.has_flag(dflags::HISTORY_FLAG)),
        is_file: r.file_name.is_some(),
        sha,
        hex: (hex > 0).then_some(hex_text),
    }
}

fn opt<T: ToString>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_default()
}

pub struct DumpOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Captures on its own thread, never COM on the caller's. Exit codes: 0 ok, 3 clipboard busy, 1 other.
pub fn collect(o: &DumpOptions) -> DumpOutput {
    let o = DumpOptions { json: o.json, ole: o.ole, derived: o.derived, hex: o.hex, timeout_ms: o.timeout_ms };
    std::thread::spawn(move || collect_here(&o)).join().unwrap_or_else(|_| DumpOutput {
        code: 1,
        stdout: String::new(),
        stderr: "capture failed: panic".into(),
    })
}

pub fn run(o: &DumpOptions) -> i32 {
    let d = collect(o);
    print!("{}", d.stdout);
    eprint!("{}", d.stderr);
    d.code
}

const NL: char = '\n';

fn collect_here(o: &DumpOptions) -> DumpOutput {
    let mut out = String::new();
    macro_rules! println {
        () => { out.push(NL) };
        ($($t:tt)*) => {{ out.push_str(&format!($($t)*)); out.push(NL); }};
    }
    capture::cleanup_stale(Duration::from_secs(6 * 3600));
    let options =
        CaptureOptions { include_ole: o.ole, include_derived: o.derived, render_timeout: Duration::from_millis(o.timeout_ms), ..Default::default() };
    let ole_ok = unsafe { windows::Win32::System::Ole::OleInitialize(None) }.is_ok();
    let result = capture::capture(&options, &AtomicBool::new(false));
    let r = match result {
        Err(CbError::Busy(_)) => {
            if ole_ok {
                unsafe { windows::Win32::System::Ole::OleUninitialize() };
            }
            return DumpOutput {
                code: 3,
                stdout: String::new(),
                stderr: "clipboard busy
"
                .into(),
            };
        }
        Err(e) => {
            if ole_ok {
                unsafe { windows::Win32::System::Ole::OleUninitialize() };
            }
            return DumpOutput {
                code: 1,
                stdout: String::new(),
                stderr: format!(
                    "capture failed: {e}
"
                ),
            };
        }
        Ok(r) => r,
    };
    let mut rows = Vec::new();
    for (i, item) in r.content.items.iter().enumerate() {
        for (j, rep) in item.reps.iter().enumerate() {
            rows.push(row(i, j, rep, o.hex));
        }
    }
    if o.json {
        let entries: Vec<serde_json::Value> = rows
            .iter()
            .map(|r| {
                let mut m = serde_json::Map::new();
                m.insert("item".into(), r.item.into());
                m.insert("index".into(), r.rep.into());
                m.insert("kind".into(), r.kind.clone().into());
                m.insert("uti".into(), r.uti.clone().into());
                if r.kind != "native" {
                    m.insert("source".into(), r.source.clone().into());
                    m.insert("id".into(), r.id.clone().into());
                    m.insert("tymed".into(), r.tymed.unwrap_or(0).into());
                    m.insert("aspect".into(), r.aspect.unwrap_or(0).into());
                    m.insert("lindex".into(), r.lindex.unwrap_or(0).into());
                }
                m.insert("size".into(), r.size.into());
                m.insert("status".into(), r.status.clone().into());
                m.insert("derived".into(), r.derived.into());
                m.insert("synthesized".into(), r.synthesized.into());
                m.insert("behavior".into(), r.behavior.into());
                m.insert("history".into(), r.history.into());
                m.insert("file".into(), r.is_file.into());
                m.insert("sha256_16".into(), r.sha.clone().into());
                if let Some(h) = &r.hex {
                    m.insert("hex".into(), h.clone().into());
                }
                serde_json::Value::Object(m)
            })
            .collect();
        let ms = (r.elapsed.as_secs_f64() * 1000.0 * 10.0).round() / 10.0;
        let ms_v: serde_json::Value = if ms.fract() == 0.0 { (ms as i64).into() } else { ms.into() };
        let v = serde_json::json!({
            "sequence": r.sequence_number,
            "items": r.content.items.len(),
            "skipped": r.skipped.len(),
            "elapsedMs": ms_v,
            "entries": entries,
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap());
    } else {
        println!(
            "sequence {}  items {}  entries {}  skipped {}  elapsed {:.0} ms",
            r.sequence_number,
            r.content.items.len(),
            rows.len(),
            r.skipped.len(),
            r.elapsed.as_secs_f64() * 1000.0
        );
        println!(
            "{:<7} {:<10} {:<5} {:<44} {:>5} {:>3} {:>4} {:>10} {:<11} {:<6} sha256",
            "idx", "kind", "src", "id / name", "tymed", "asp", "lidx", "size", "status", "flags"
        );
        for x in &rows {
            let flags = format!(
                "{}{}{}{}{}",
                if x.derived { "D" } else { "" },
                if x.synthesized { "S" } else { "" },
                if x.behavior { "B" } else { "" },
                if x.history { "H" } else { "" },
                if x.is_file { "F" } else { "" }
            );
            let mut id = if x.kind == "native" { x.uti.clone() } else { x.id.clone() };
            if id.chars().count() > 44 {
                id = id.chars().take(41).collect::<String>() + "...";
            }
            println!(
                "{:<7} {:<10} {:<5} {:<44} {:>5} {:>3} {:>4} {:>10} {:<11} {:<6} {}",
                format!("{}.{}", x.item, x.rep),
                x.kind,
                x.source,
                id,
                opt(x.tymed),
                opt(x.aspect),
                opt(x.lindex),
                x.size,
                x.status,
                flags,
                x.sha
            );
            if let Some(h) = &x.hex {
                println!("        hex {h}");
            }
        }
        println!("flags: D derived, S synthesized, B behavior, H history/cloud, F file item");
    }
    let root = default_spill_root();
    for p in backing_paths(&r.content) {
        if p.starts_with(&root) {
            let _ = std::fs::remove_file(p);
        }
    }
    if ole_ok {
        unsafe { windows::Win32::System::Ole::OleUninitialize() };
    }
    DumpOutput { code: 0, stdout: out, stderr: String::new() }
}
