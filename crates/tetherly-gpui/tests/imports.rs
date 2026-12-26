//! the GPUI exe's import table against the start build (`compat::START_BUILD`, Windows 10 1607).
//! Windows resolves every static import before `main`, so one function or API set newer than
//! that is "entry point not found" on an older PC. Anything newer must be looked up at run time
//! (GetProcAddress, QueryInterface, ApiInformation) instead. A DLL nobody has classified fails
//! too, so a new dependency gets a look. The same check by hand: `dumpbin /imports tetherly.exe`.
//! Minimum versions are Microsoft Learn's "Minimum supported client".

use std::collections::BTreeMap;

/// Functions known to be newer than the start build: (name, first build).
const NEWER: &[(&str, u32)] = &[
    ("MFCreateVirtualCamera", 22000),
    ("MFIsVirtualCameraTypeSupported", 22000),
    ("MapViewOfFile3", 17134),
    ("UnmapViewOfFile2", 15063),
    ("SetProcessDpiAwarenessContext", 15063),
    ("DiUninstallDriverW", 15063),
    ("OpenThemeDataForDpi", 15063),
];

/// DLLs an import may name, all present on Windows 10 1607. API sets are listed with their
/// own version suffix: a newer suffix is a different, newer contract.
const DLLS: &[&str] = &[
    "kernel32.dll", "ntdll.dll", "advapi32.dll", "user32.dll", "gdi32.dll", "ole32.dll", "oleaut32.dll",
    "combase.dll", "shell32.dll", "shlwapi.dll", "comctl32.dll", "dwmapi.dll", "ws2_32.dll", "bcrypt.dll",
    "bcryptprimitives.dll", "crypt32.dll", "ncrypt.dll", "secur32.dll", "wintrust.dll", "mssign32.dll",
    "avrt.dll", "iphlpapi.dll", "dnsapi.dll", "psapi.dll", "mfplat.dll", "setupapi.dll", "msi.dll",
    "dxgi.dll", "d3d11.dll", "d2d1.dll", "dcomp.dll", "dwrite.dll", "dbghelp.dll", "winmm.dll", "newdev.dll", "cfgmgr32.dll", "imm32.dll",
    "sfc.dll", "powrprof.dll", "bluetoothapis.dll", "wlanapi.dll",
    // gpui: uxtheme (caption hit test), uiautomationcore (accessibility), userenv, and media
    // foundation for the camera preview (like mfplat, part of every non-N edition)
    "uxtheme.dll", "uiautomationcore.dll", "userenv.dll", "mf.dll", "mfreadwrite.dll",
    // GDI+ 1.0 (every Windows since XP): gpui-component's native menu icons. Unused by us, so
    // /OPT:REF drops it from fast and dist; only a dev build (no /OPT:REF) keeps the import.
    "gdiplus.dll",
    "api-ms-win-core-synch-l1-2-0.dll",
    "api-ms-win-core-winrt-l1-1-0.dll",
    "api-ms-win-core-winrt-error-l1-1-0.dll",
    "api-ms-win-shcore-scaling-l1-1-1.dll",
];

fn u16_at(b: &[u8], o: usize) -> usize {
    u16::from_le_bytes([b[o], b[o + 1]]) as usize
}
fn u32_at(b: &[u8], o: usize) -> usize {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as usize
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn cstr(b: &[u8], o: usize) -> String {
    let end = b[o..].iter().position(|&c| c == 0).map(|n| o + n).unwrap_or(b.len());
    String::from_utf8_lossy(&b[o..end]).into_owned()
}

/// Static imports of a PE32+ image: DLL (lower case) -> function names (`#n` for ordinals).
pub fn imports(b: &[u8]) -> BTreeMap<String, Vec<String>> {
    let pe = u32_at(b, 0x3C);
    assert_eq!(&b[pe..pe + 4], b"PE\0\0", "not a PE image");
    let coff = pe + 4;
    let nsec = u16_at(b, coff + 2);
    let opt = coff + 20;
    assert_eq!(u16_at(b, opt), 0x20B, "not PE32+");
    let opt_size = u16_at(b, coff + 16);
    let dirs = opt + 112;
    let (imp_rva, imp_size) = (u32_at(b, dirs + 8), u32_at(b, dirs + 12));
    let secs: Vec<(usize, usize, usize)> = (0..nsec)
        .map(|i| {
            let s = opt + opt_size + i * 40;
            (u32_at(b, s + 12), u32_at(b, s + 8).max(u32_at(b, s + 16)), u32_at(b, s + 20))
        })
        .collect();
    let off = |rva: usize| -> usize {
        secs.iter()
            .find(|(va, size, _)| rva >= *va && rva < va + size)
            .map(|(va, _, raw)| rva - va + raw)
            .expect("rva outside every section")
    };
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if imp_rva == 0 || imp_size == 0 {
        return out;
    }
    let mut d = off(imp_rva);
    loop {
        let (oft, name, ft) = (u32_at(b, d), u32_at(b, d + 12), u32_at(b, d + 16));
        if name == 0 {
            break;
        }
        let dll = cstr(b, off(name)).to_ascii_lowercase();
        let mut t = off(if oft != 0 { oft } else { ft });
        let list = out.entry(dll).or_default();
        loop {
            let v = u64_at(b, t);
            if v == 0 {
                break;
            }
            list.push(if v & (1 << 63) != 0 { format!("#{}", v & 0xFFFF) } else { cstr(b, off(v as usize & 0x7FFF_FFFF) + 2) });
            t += 8;
        }
        d += 20;
    }
    out
}

fn problems(imports: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut bad = Vec::new();
    for (dll, funcs) in imports {
        // the C runtime's API sets ship with Windows 10 itself (UCRT)
        if !dll.starts_with("api-ms-win-crt-") && !DLLS.contains(&dll.as_str()) {
            bad.push(format!("{dll}: not classified (add it to DLLS once its minimum is checked)"));
        }
        for f in funcs {
            if let Some((_, build)) = NEWER.iter().find(|(n, _)| n == f) {
                bad.push(format!("{dll}!{f}: needs build {build}; resolve it at run time"));
            }
        }
    }
    bad
}

#[test]
fn the_checker_reads_a_real_image_and_flags_newer_imports() {
    // this test binary is a PE32+ with kernel32 imports
    let me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let im = imports(&me);
    assert!(im.get("kernel32.dll").is_some_and(|f| !f.is_empty()), "{:?}", im.keys().collect::<Vec<_>>());
    let mut fake = BTreeMap::new();
    fake.insert("mfsensorgroup.dll".to_string(), vec!["MFCreateVirtualCamera".to_string()]);
    fake.insert("api-ms-win-core-memory-l1-1-6.dll".to_string(), vec!["MapViewOfFile3".to_string()]);
    let p = problems(&fake);
    assert_eq!(p.len(), 4, "{p:?}");
}

/// The exe cargo built for this test run.
#[test]
fn gpui_exe_imports_nothing_newer_than_the_start_build() {
    let exe = env!("CARGO_BIN_EXE_tetherly");
    let b = std::fs::read(exe).unwrap_or_else(|e| panic!("{exe}: {e}"));
    let im = imports(&b);
    let bad = problems(&im);
    assert!(bad.is_empty(), "{exe} would not start on Windows 10 1607:\n{}", bad.join("\n"));
}
