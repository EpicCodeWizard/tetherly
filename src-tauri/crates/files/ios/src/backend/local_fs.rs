//! Mirrors a local folder through the backend interface, for `mount --local` and
//! the tests. Junctions and symlinks become link entries.

use std::fs::OpenOptions;
use std::os::windows::fs::{FileExt, OpenOptionsExt};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, FILETIME,
    GetLastError, HANDLE, WIN32_ERROR,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, DeleteFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_ATTRIBUTES, FIND_FIRST_EX_LARGE_FETCH,
    FindClose, FindExInfoStandard, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetFileAttributesExW,
    GetFileAttributesW, GetFileExInfoStandard, GetFullPathNameW, INVALID_FILE_ATTRIBUTES, MOVEFILE_REPLACE_EXISTING,
    MoveFileExW, OPEN_EXISTING, RemoveDirectoryW, SetFileAttributesW, SetFileTime, WIN32_FILE_ATTRIBUTE_DATA,
    WIN32_FIND_DATAW,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;
use windows::Win32::System::SystemServices::{IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK};
use windows::core::{HSTRING, PCWSTR};

use super::{Entry, FsBackend};
use crate::error::FsError;
use crate::path_util::{backend_leaf, backend_to_windows_relative, normalize_backend, windows_join};
use crate::proto::{SET_ATTR_FLAG_READ_ONLY, SET_ATTR_FLAG_WRITABLE};

const SYMLINK_FLAG_RELATIVE: u32 = 1;
const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;

fn ft(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

fn win_err(e: WIN32_ERROR) -> FsError {
    match e {
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => FsError::NotFound,
        ERROR_ACCESS_DENIED => FsError::AccessDenied,
        _ => FsError::Io,
    }
}

fn last_err() -> FsError {
    win_err(unsafe { GetLastError() })
}

fn io_err(e: std::io::Error) -> FsError {
    match e.raw_os_error() {
        Some(c) => win_err(WIN32_ERROR(c as u32)),
        None => FsError::Io,
    }
}

fn wide_to_string(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

fn canonicalize(path: &str) -> String {
    let h = HSTRING::from(path);
    let mut buf = vec![0u16; 260 * 4];
    let n = unsafe { GetFullPathNameW(&h, Some(&mut buf), None) } as usize;
    if n == 0 || n >= buf.len() {
        return path.to_string();
    }
    let mut out = String::from_utf16_lossy(&buf[..n]);
    while out.len() > 3 && out.ends_with('\\') {
        out.pop();
    }
    out
}

fn starts_with_no_case(s: &str, prefix: &str) -> bool {
    let (a, b): (Vec<u16>, Vec<u16>) = (s.encode_utf16().collect(), prefix.encode_utf16().collect());
    a.len() >= b.len() && String::from_utf16_lossy(&a[..b.len()]).to_lowercase() == prefix.to_lowercase()
}

fn entry_from_find(fd: &WIN32_FIND_DATAW) -> Entry {
    let attrs = fd.dwFileAttributes;
    let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    Entry {
        name: wide_to_string(&fd.cFileName),
        is_dir,
        is_symlink: attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            && (fd.dwReserved0 == IO_REPARSE_TAG_SYMLINK || fd.dwReserved0 == IO_REPARSE_TAG_MOUNT_POINT),
        read_only: attrs & FILE_ATTRIBUTE_READONLY.0 != 0,
        hidden: attrs & FILE_ATTRIBUTE_HIDDEN.0 != 0,
        symlink_target: String::new(),
        size: if is_dir { 0 } else { ((fd.nFileSizeHigh as u64) << 32) | fd.nFileSizeLow as u64 },
        created: ft(fd.ftCreationTime),
        modified: ft(fd.ftLastWriteTime),
        accessed: ft(fd.ftLastAccessTime),
        changed: ft(fd.ftLastWriteTime),
    }
}

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub struct LocalFsBackend {
    root: String,
}

impl LocalFsBackend {
    pub fn new(root_dir: &str) -> Self {
        Self { root: canonicalize(root_dir) }
    }

    fn to_windows_path(&self, backend_path: &str) -> String {
        let rel = backend_to_windows_relative(backend_path);
        if rel.is_empty() { self.root.clone() } else { windows_join(&self.root, &rel) }
    }

    fn resolve_reparse_target(&self, windows_path: &str) -> Option<String> {
        let h = unsafe {
            CreateFileW(
                &HSTRING::from(windows_path),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
        }
        .ok()?;
        let h = Handle(h);
        let mut buf = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE];
        let mut returned = 0u32;
        unsafe {
            DeviceIoControl(
                h.0,
                FSCTL_GET_REPARSE_POINT,
                None,
                0,
                Some(buf.as_mut_ptr() as *mut _),
                buf.len() as u32,
                Some(&mut returned),
                None,
            )
        }
        .ok()?;
        drop(h);
        // REPARSE_DATA_BUFFER; the path buffer is at 16 (mount point) or 20 (symlink)
        let u16at = |i: usize| u16::from_le_bytes([buf[i], buf[i + 1]]) as usize;
        let tag = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let (path_buf, relative) = if tag == IO_REPARSE_TAG_MOUNT_POINT {
            (16, false)
        } else if tag == IO_REPARSE_TAG_SYMLINK {
            (20, u32::from_le_bytes(buf[16..20].try_into().unwrap()) & SYMLINK_FLAG_RELATIVE != 0)
        } else {
            return None;
        };
        let (off, len) = (u16at(8), u16at(10));
        let start = path_buf + off;
        if start + len > buf.len() {
            return None;
        }
        let wide: Vec<u16> = buf[start..start + len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let mut substitute = String::from_utf16_lossy(&wide);
        // relative: verbatim, like the device sends; the volume clamps escapes at the root
        if relative {
            return Some(substitute.replace('\\', "/"));
        }
        if substitute.starts_with("\\??\\") || substitute.starts_with("\\\\?\\") {
            substitute.drain(..4);
        }
        let target = canonicalize(&substitute);
        // separator boundary, so "<root>-evil\x" is not a child
        let root = &self.root;
        if starts_with_no_case(&target, root)
            && (target.len() == root.len() || root.ends_with('\\') || target.as_bytes().get(root.len()) == Some(&b'\\'))
        {
            return Some(normalize_backend(&target[root.len()..]));
        }
        Some(normalize_backend(&target))
    }

    fn find_one(&self, pattern: &str, large: bool) -> Result<(windows::Win32::Foundation::HANDLE, WIN32_FIND_DATAW), FsError> {
        let mut fd = WIN32_FIND_DATAW::default();
        let h = unsafe {
            FindFirstFileExW(
                &HSTRING::from(pattern),
                FindExInfoStandard,
                &mut fd as *mut _ as *mut _,
                FindExSearchNameMatch,
                None,
                if large { FIND_FIRST_EX_LARGE_FETCH } else { Default::default() },
            )
        }
        .map_err(|_| last_err())?;
        Ok((h, fd))
    }
}

impl FsBackend for LocalFsBackend {
    fn enumerate(&self, path: &str) -> Result<Vec<Entry>, FsError> {
        let win_dir = self.to_windows_path(path);
        let (h, mut fd) = self.find_one(&windows_join(&win_dir, "*"), true)?;
        let mut out = Vec::new();
        loop {
            let name = wide_to_string(&fd.cFileName);
            if name != "." && name != ".." {
                let mut e = entry_from_find(&fd);
                if e.is_symlink {
                    match self.resolve_reparse_target(&windows_join(&win_dir, &e.name)) {
                        Some(t) => e.symlink_target = t,
                        None => e.is_symlink = false,
                    }
                }
                out.push(e);
            }
            if unsafe { FindNextFileW(h, &mut fd) }.is_err() {
                break;
            }
        }
        unsafe {
            let _ = FindClose(h);
        }
        Ok(out)
    }

    fn stat(&self, path: &str) -> Result<Entry, FsError> {
        let normalized = normalize_backend(path);
        let win_path = self.to_windows_path(path);
        if normalized == "/" {
            let mut a = WIN32_FILE_ATTRIBUTE_DATA::default();
            unsafe { GetFileAttributesExW(&HSTRING::from(win_path.as_str()), GetFileExInfoStandard, &mut a as *mut _ as *mut _) }
                .map_err(|_| last_err())?;
            return Ok(Entry {
                is_dir: true,
                created: ft(a.ftCreationTime),
                modified: ft(a.ftLastWriteTime),
                accessed: ft(a.ftLastAccessTime),
                changed: ft(a.ftLastWriteTime),
                ..Default::default()
            });
        }
        let (h, fd) = self.find_one(&win_path, false)?;
        unsafe {
            let _ = FindClose(h);
        }
        let mut e = entry_from_find(&fd);
        e.name = backend_leaf(&normalized);
        if e.is_symlink {
            match self.resolve_reparse_target(&win_path) {
                Some(t) => e.symlink_target = t,
                None => e.is_symlink = false,
            }
        }
        Ok(e)
    }

    fn read_range(&self, path: &str, offset: u64, out: &mut [u8]) -> Result<usize, FsError> {
        let f = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_DELETE.0)
            .open(self.to_windows_path(path))
            .map_err(io_err)?;
        // one read; a short read is fine
        f.seek_read(out, offset).map_err(io_err)
    }

    fn create_node(&self, path: &str, directory: bool) -> Result<(), FsError> {
        let win = HSTRING::from(self.to_windows_path(path));
        if directory {
            if unsafe { CreateDirectoryW(&win, None) }.is_ok() || unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                return Ok(());
            }
            return Err(last_err());
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(self.to_windows_path(path))
            .map(|_| ())
            .map_err(io_err)
    }

    fn write_range(&self, path: &str, offset: u64, data: &[u8]) -> Result<u64, FsError> {
        // the volume sends several ranges of one file at once
        let f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
            .open(self.to_windows_path(path))
            .map_err(io_err)?;
        f.seek_write(data, offset).map(|n| n as u64).map_err(io_err)
    }

    fn truncate(&self, path: &str, size: u64) -> Result<(), FsError> {
        let f = OpenOptions::new()
            .write(true)
            .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0)
            .open(self.to_windows_path(path))
            .map_err(io_err)?;
        f.set_len(size).map_err(io_err)
    }

    fn remove_node(&self, path: &str) -> Result<(), FsError> {
        let win = HSTRING::from(self.to_windows_path(path));
        let attr = unsafe { GetFileAttributesW(&win) };
        if attr == INVALID_FILE_ATTRIBUTES {
            return Err(FsError::NotFound);
        }
        if attr & FILE_ATTRIBUTE_READONLY.0 != 0 {
            let _ = unsafe { SetFileAttributesW(&win, FILE_FLAGS_AND_ATTRIBUTES(attr & !FILE_ATTRIBUTE_READONLY.0)) };
        }
        let r = if attr & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
            unsafe { RemoveDirectoryW(&win) }
        } else {
            unsafe { DeleteFileW(&win) }
        };
        r.map_err(|_| last_err())
    }

    fn rename_node(&self, from: &str, to: &str) -> Result<(), FsError> {
        let (a, b) = (HSTRING::from(self.to_windows_path(from)), HSTRING::from(self.to_windows_path(to)));
        unsafe { MoveFileExW(&a, &b, MOVEFILE_REPLACE_EXISTING) }.map_err(|_| last_err())
    }

    fn set_attr(&self, path: &str, modified: u64, flags: u8) -> Result<(), FsError> {
        let win = HSTRING::from(self.to_windows_path(path));
        let mut attr = unsafe { GetFileAttributesW(&win) };
        if attr == INVALID_FILE_ATTRIBUTES {
            return Err(FsError::NotFound);
        }
        if flags & SET_ATTR_FLAG_READ_ONLY != 0 {
            attr |= FILE_ATTRIBUTE_READONLY.0;
        }
        if flags & SET_ATTR_FLAG_WRITABLE != 0 {
            attr &= !FILE_ATTRIBUTE_READONLY.0;
        }
        let _ = unsafe { SetFileAttributesW(&win, FILE_FLAGS_AND_ATTRIBUTES(attr)) };
        if modified != 0
            && let Ok(h) = unsafe {
                CreateFileW(
                    PCWSTR(win.as_ptr()),
                    FILE_WRITE_ATTRIBUTES.0,
                    FILE_SHARE_READ,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS,
                    None,
                )
            }
        {
            let h = Handle(h);
            let t = FILETIME { dwLowDateTime: modified as u32, dwHighDateTime: (modified >> 32) as u32 };
            let _ = unsafe { SetFileTime(h.0, None, None, Some(&t)) };
        }
        Ok(())
    }

    fn display_name(&self) -> String {
        self.root.clone()
    }

    fn connected(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_mock_metadata_and_reads() {
        let dir = std::env::temp_dir().join(format!("tfw-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("hello.txt"), b"hello world").unwrap();
        let b = LocalFsBackend::new(&dir.to_string_lossy());
        let mut names: Vec<String> = b.enumerate("/").unwrap().into_iter().map(|e| e.name).collect();
        names.sort();
        assert_eq!(names, vec!["hello.txt", "sub"]);
        let st = b.stat("/hello.txt").unwrap();
        assert_eq!((st.size, st.is_dir, st.name.as_str()), (11, false, "hello.txt"));
        assert!(b.stat("/sub").unwrap().is_dir);
        assert!(b.stat("/").unwrap().is_dir);
        assert_eq!(b.stat("/nope"), Err(FsError::NotFound));
        let mut buf = [0u8; 5];
        assert_eq!(b.read_range("/hello.txt", 6, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"world");
        b.create_node("/sub/new.bin", false).unwrap();
        assert_eq!(b.write_range("/sub/new.bin", 4, b"abcd").unwrap(), 4);
        assert_eq!(b.stat("/sub/new.bin").unwrap().size, 8);
        b.truncate("/sub/new.bin", 2).unwrap();
        assert_eq!(b.stat("/sub/new.bin").unwrap().size, 2);
        b.rename_node("/sub/new.bin", "/sub/renamed.bin").unwrap();
        b.set_attr("/sub/renamed.bin", 0x01D0_0000_0000_0000, SET_ATTR_FLAG_READ_ONLY).unwrap();
        let st = b.stat("/sub/renamed.bin").unwrap();
        assert!(st.read_only);
        assert_eq!(st.modified, 0x01D0_0000_0000_0000);
        b.remove_node("/sub/renamed.bin").unwrap();
        assert_eq!(b.stat("/sub/renamed.bin"), Err(FsError::NotFound));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
