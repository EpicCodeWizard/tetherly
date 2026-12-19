//! The Win32 parts of the helper: the pipe and its security descriptor, overlapped I/O with
//! timeouts, process identity checks, mitigation policies and the log folder.

use std::path::PathBuf;
use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_GROUPS, TOKEN_QUERY, TokenLogonSid,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_SHARE_NONE,
    FILE_WRITE_DATA, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken, PROCESS_NAME_NATIVE,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn err(what: &str, e: windows::core::Error) -> String {
    format!("{what}: {e}")
}

/// A kernel handle closed on drop.
pub struct Owned(pub HANDLE);

// SAFETY: a kernel handle may be used and closed from any thread.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: owned and closed once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// `%LOCALAPPDATA%\Tetherly\logs` from the known folder (not the environment).
pub fn logs_dir() -> PathBuf {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    // SAFETY: the buffer is copied, then freed.
    let local = unsafe {
        SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None).ok().map(|p| {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        })
    }
    .flatten()
    .map(PathBuf::from)
    .unwrap_or_else(std::env::temp_dir);
    local.join("Tetherly").join("logs")
}

/// The image of a process as the kernel names it (`\Device\HarddiskVolumeN\...`), so drive
/// letters mapped differently in the elevated session cannot make two paths differ or match.
pub fn image_of(process: HANDLE) -> Result<Vec<u16>, String> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` holds `len` u16s.
    unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_NATIVE, PWSTR(buf.as_mut_ptr()), &mut len) }
        .map_err(|e| err("QueryFullProcessImageNameW", e))?;
    buf.truncate(len as usize);
    Ok(buf)
}

pub fn own_image() -> Result<Vec<u16>, String> {
    // SAFETY: the pseudo handle needs no closing.
    image_of(unsafe { GetCurrentProcess() })
}

/// Case-insensitive ordinal compare, as NTFS compares names.
pub fn same_image(a: &[u16], b: &[u16]) -> bool {
    use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    // SAFETY: plain slices.
    !a.is_empty() && unsafe { CompareStringOrdinal(a, b, true) } == CSTR_EQUAL
}

pub fn image_of_pid(pid: u32) -> Result<Vec<u16>, String> {
    // SAFETY: the handle is owned below.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .map_err(|e| err(&format!("OpenProcess {pid}"), e))?;
    let h = Owned(h);
    image_of(h.0)
}

/// The logon SID of this process's token (shared by the filtered and the elevated token of
/// one logon), as an SDDL string.
pub fn logon_sid() -> Result<String, String> {
    // SAFETY: token query on our own process; buffers sized by the first call.
    unsafe {
        let mut tok = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).map_err(|e| err("OpenProcessToken", e))?;
        let tok = Owned(tok);
        let mut len = 0u32;
        let _ = GetTokenInformation(tok.0, TokenLogonSid, None, 0, &mut len);
        if len == 0 {
            return Err("no logon SID in the token".into());
        }
        // u64 storage keeps TOKEN_GROUPS aligned
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        GetTokenInformation(tok.0, TokenLogonSid, Some(buf.as_mut_ptr().cast()), len, &mut len)
            .map_err(|e| err("GetTokenInformation(TokenLogonSid)", e))?;
        let groups = &*(buf.as_ptr() as *const TOKEN_GROUPS);
        if groups.GroupCount != 1 {
            return Err(format!("{} logon SIDs in the token", groups.GroupCount));
        }
        let mut s = PWSTR::null();
        ConvertSidToStringSidW(groups.Groups[0].Sid, &mut s).map_err(|e| err("ConvertSidToStringSidW", e))?;
        let out = s.to_string().map_err(|e| e.to_string());
        let _ = LocalFree(Some(HLOCAL(s.0.cast())));
        out
    }
}

/// The pipe's DACL: read and write-data for this logon's SID, nothing for the network, nobody
/// else listed (so nobody else gets in), and a Medium mandatory label so Low and AppContainer
/// processes cannot write. No FILE_CREATE_PIPE_INSTANCE for the client.
pub fn pipe_sddl(logon_sid: &str) -> String {
    let access = FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0;
    format!("D:P(D;;GA;;;NU)(A;;0x{access:x};;;{logon_sid})S:(ML;;NW;;;ME)")
}

/// Overlapped I/O on one handle, each with an optional timeout.
pub struct Pipe {
    h: Owned,
    ev: Owned,
}

#[derive(Debug)]
pub enum IoError {
    TimedOut,
    Os(String),
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IoError::TimedOut => write!(f, "timed out"),
            IoError::Os(e) => write!(f, "{e}"),
        }
    }
}

impl Pipe {
    fn new(h: HANDLE) -> Result<Pipe, String> {
        let h = Owned(h);
        // SAFETY: an unnamed manual-reset event.
        let ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|e| err("CreateEventW", e))?;
        Ok(Pipe { h, ev: Owned(ev) })
    }

    pub fn handle(&self) -> HANDLE {
        self.h.0
    }

    /// Creates the one and only instance of `name` (fails when the name exists already), local
    /// clients only, with [`pipe_sddl`].
    pub fn create_server(name: &str, sddl: &str) -> Result<Pipe, String> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let (sddl, name) = (wide(sddl), wide(name));
        // SAFETY: the descriptor is freed after the pipe holds its own copy.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), 1, &mut sd, None)
                .map_err(|e| err("ConvertStringSecurityDescriptorToSecurityDescriptorW", e))?;
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let h = CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                super::proto::MAX_REPLY as u32 + 4,
                super::proto::MAX_REQUEST as u32 + 4,
                0,
                Some(&sa),
            );
            let last = windows::core::Error::from_thread();
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            if h.is_invalid() {
                return Err(err("CreateNamedPipeW", last));
            }
            Pipe::new(h)
        }
    }

    /// Opens the client end: identification-level impersonation only, so the elevated server
    /// can never act as this process.
    pub fn open_client(name: &str) -> Result<Pipe, windows::core::Error> {
        let name = wide(name);
        // SAFETY: plain open of a pipe path.
        let h = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        }?;
        Pipe::new(h).map_err(|e| windows::core::Error::new(windows::core::HRESULT(-1), e))
    }

    /// Waits for, and returns, the process id of the next client.
    pub fn accept(&self, timeout: Option<Duration>) -> Result<u32, IoError> {
        let mut ov = OVERLAPPED { hEvent: self.ev.0, ..Default::default() };
        // SAFETY: `ov` lives until the operation completes or is cancelled and waited for.
        let r = unsafe { ConnectNamedPipe(self.h.0, Some(&mut ov)) };
        match r {
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
            other => {
                self.finish(&mut ov, other, timeout)?;
            }
        }
        let mut pid = 0u32;
        // SAFETY: a connected server end.
        unsafe { GetNamedPipeClientProcessId(self.h.0, &mut pid) }.map_err(|e| IoError::Os(err("GetNamedPipeClientProcessId", e)))?;
        Ok(pid)
    }

    pub fn disconnect(&self) {
        // SAFETY: server end.
        unsafe {
            let _ = windows::Win32::System::Pipes::DisconnectNamedPipe(self.h.0);
        }
    }

    pub fn server_pid(&self) -> Result<u32, String> {
        let mut pid = 0u32;
        // SAFETY: a connected client end.
        unsafe { GetNamedPipeServerProcessId(self.h.0, &mut pid) }.map_err(|e| err("GetNamedPipeServerProcessId", e))?;
        Ok(pid)
    }

    fn finish(&self, ov: &mut OVERLAPPED, started: windows::core::Result<()>, timeout: Option<Duration>) -> Result<u32, IoError> {
        if let Err(e) = started
            && e.code() != ERROR_IO_PENDING.to_hresult()
        {
            return Err(IoError::Os(e.to_string()));
        }
        let ms = timeout.map_or(INFINITE, |d| d.as_millis().min(u128::from(INFINITE - 1)) as u32);
        // SAFETY: the event belongs to `ov`; on timeout the I/O is cancelled and waited for, so
        // nothing writes into a buffer after this returns.
        unsafe {
            if WaitForSingleObject(self.ev.0, ms) != WAIT_OBJECT_0 {
                let _ = CancelIoEx(self.h.0, Some(ov));
                let mut n = 0u32;
                let _ = GetOverlappedResult(self.h.0, ov, &mut n, true);
                return Err(IoError::TimedOut);
            }
            let mut n = 0u32;
            GetOverlappedResult(self.h.0, ov, &mut n, false).map_err(|e| IoError::Os(e.to_string()))?;
            Ok(n)
        }
    }

    pub fn read_exact(&self, buf: &mut [u8], timeout: Option<Duration>) -> Result<(), IoError> {
        let mut at = 0;
        while at < buf.len() {
            let mut ov = OVERLAPPED { hEvent: self.ev.0, ..Default::default() };
            // SAFETY: `buf[at..]` and `ov` outlive the operation (see `finish`).
            let r = unsafe { ReadFile(self.h.0, Some(&mut buf[at..]), None, Some(&mut ov)) };
            let n = self.finish(&mut ov, r, timeout)? as usize;
            if n == 0 {
                return Err(IoError::Os("the pipe closed".into()));
            }
            at += n;
        }
        Ok(())
    }

    pub fn write_all(&self, buf: &[u8], timeout: Option<Duration>) -> Result<(), IoError> {
        let mut at = 0;
        while at < buf.len() {
            let mut ov = OVERLAPPED { hEvent: self.ev.0, ..Default::default() };
            // SAFETY: as in `read_exact`.
            let r = unsafe { WriteFile(self.h.0, Some(&buf[at..]), None, Some(&mut ov)) };
            let n = self.finish(&mut ov, r, timeout)? as usize;
            if n == 0 {
                return Err(IoError::Os("the pipe closed".into()));
            }
            at += n;
        }
        Ok(())
    }

    /// One length-prefixed frame of at most `max` bytes. The header may take as long as it
    /// takes (`idle`); the rest must follow within `body`.
    pub fn read_frame(&self, max: usize, idle: Option<Duration>, body: Duration) -> Result<Vec<u8>, String> {
        let mut header = [0u8; 4];
        self.read_exact(&mut header, idle).map_err(|e| e.to_string())?;
        let n = super::proto::frame_len(header, max).map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; n];
        self.read_exact(&mut buf, Some(body)).map_err(|e| e.to_string())?;
        Ok(buf)
    }
}

/// Process mitigations for the helper, each best effort: no dynamic code, no legacy extension
/// points (AppInit DLLs and the like), only Microsoft-signed DLLs from here on, no DLLs from
/// remote shares or Low-labelled files, System32 first. The DLL search order is already safe
/// (`dll::harden_process` in `main`).
pub fn apply_mitigations() -> Vec<String> {
    use windows::Win32::System::Threading::{
        PROCESS_MITIGATION_POLICY, ProcessDynamicCodePolicy, ProcessExtensionPointDisablePolicy,
        ProcessImageLoadPolicy, ProcessSignaturePolicy, SetProcessMitigationPolicy,
    };
    // each policy struct is one DWORD of flags; bit 0 is the policy's main switch
    let set = |p: PROCESS_MITIGATION_POLICY, flags: u32, name: &str| -> String {
        // SAFETY: a 4-byte flags value, as every one of these policy structs is.
        match unsafe { SetProcessMitigationPolicy(p, (&flags as *const u32).cast(), 4) } {
            Ok(()) => format!("{name}: on"),
            Err(e) => format!("{name}: {e}"),
        }
    };
    vec![
        set(ProcessDynamicCodePolicy, 1, "no dynamic code"),
        set(ProcessExtensionPointDisablePolicy, 1, "no extension points"),
        // NoRemoteImages | NoLowMandatoryLabelImages | PreferSystem32Images
        set(ProcessImageLoadPolicy, 0b111, "image load"),
        set(ProcessSignaturePolicy, 1, "Microsoft-signed DLLs only"),
    ]
}
