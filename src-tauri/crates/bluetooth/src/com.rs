//! COM/WinRT apartments, blocking waits on async operations and small WinRT helpers, for every
//! Bluetooth module (was `notifications::util`, `remote::ble::init_mta`/`on_winrt`,
//! `phone::builtin::winrt` and the apartment half of `speaker::engine::winrt`).
//!
//! Every MTA entry pins the process MTA first ([`pin_mta`]): without the pin the last
//! `CoUninitialize` tears the MTA down under other threads and cached WinRT factories crash. The
//! pin is never released.

use std::cell::Cell;
use std::sync::OnceLock;

use windows::core::HSTRING;
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};
use windows::Win32::System::Com::{
    CoIncrementMTAUsage, CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
    COINIT_MULTITHREADED,
};

/// `RPC_E_CHANGED_MODE`: the thread is already in a different apartment.
pub const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;

thread_local! {
    /// This thread joined the MTA through this module and has not left it.
    static MTA: Cell<bool> = const { Cell::new(false) };
}

/// Pin the COM MTA for the life of the process. Idempotent; the cookie is never released.
pub fn pin_mta() {
    static PINNED: OnceLock<()> = OnceLock::new();
    PINNED.get_or_init(|| {
        // SAFETY: plain call; the cookie is deliberately never released.
        if let Err(e) = unsafe { CoIncrementMTAUsage() } {
            tracing::warn!("could not pin the COM MTA: {e}");
        }
    });
}

/// Join the MTA on this thread (pins the process MTA first). `S_FALSE` (already in the MTA) is
/// not an error; `RPC_E_CHANGED_MODE` (the thread is an STA) is. Never undone by this call.
pub fn init_mta() -> windows::core::Result<()> {
    pin_mta();
    // SAFETY: standard COM initialisation with a null reserved pointer.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()
}

/// [`init_mta`] once per thread, errors ignored. Never undone; the OS reclaims it at thread exit.
/// Never init and uninit around each call: that churns the runtime and can crash the threadpool
/// `windows-future` uses.
pub fn ensure_mta() {
    if !MTA.with(|m| m.get()) {
        let _ = init_mta();
        MTA.with(|m| m.set(true));
    }
}

/// Which apartment an [`Apartment`] enters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApartmentKind {
    Mta,
    Sta,
}

/// Enters an apartment and leaves it on drop, but only if it did the init: not when the thread
/// was already in the MTA through this module, and not when the thread was already in another
/// apartment (`RPC_E_CHANGED_MODE`). Must outlive every WinRT object of the run.
pub struct Apartment {
    owned: bool,
    kind: ApartmentKind,
}

impl Apartment {
    pub fn mta() -> windows::core::Result<Apartment> {
        Self::enter(ApartmentKind::Mta)
    }

    pub fn sta() -> windows::core::Result<Apartment> {
        Self::enter(ApartmentKind::Sta)
    }

    /// [`Apartment::mta`] that never fails: on any error the guard owns nothing.
    pub fn mta_or_unowned() -> Apartment {
        Self::mta().unwrap_or(Apartment { owned: false, kind: ApartmentKind::Mta })
    }

    pub fn enter(kind: ApartmentKind) -> windows::core::Result<Apartment> {
        if kind == ApartmentKind::Mta && MTA.with(|m| m.get()) {
            return Ok(Apartment { owned: false, kind });
        }
        let flags = match kind {
            ApartmentKind::Mta => {
                pin_mta();
                COINIT_MULTITHREADED
            }
            ApartmentKind::Sta => COINIT_APARTMENTTHREADED,
        };
        // SAFETY: plain apartment init; a successful one is balanced by CoUninitialize in Drop.
        let hr = unsafe { CoInitializeEx(None, flags) };
        if hr.is_ok() {
            if kind == ApartmentKind::Mta {
                MTA.with(|m| m.set(true));
            }
            Ok(Apartment { owned: true, kind })
        } else if hr.0 == RPC_E_CHANGED_MODE {
            // someone else chose this thread's apartment; don't uninit it later
            tracing::debug!("CoInitializeEx({kind:?}) returned RPC_E_CHANGED_MODE; not owning");
            Ok(Apartment { owned: false, kind })
        } else {
            Err(hr.into())
        }
    }

    pub fn owned(&self) -> bool {
        self.owned
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.owned {
            if self.kind == ApartmentKind::Mta {
                MTA.with(|m| m.set(false));
            }
            // SAFETY: balances the successful CoInitializeEx on this same thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Runs a blocking WinRT closure on a fresh MTA thread and waits for it. `None` if the thread
/// died before answering.
pub fn on_mta_thread<T, F>(f: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = init_mta();
        let _ = tx.send(f());
    });
    rx.recv().ok()
}

/// Block the current (MTA) thread on an `IAsyncOperation`.
pub fn block_op<T: windows::core::RuntimeType>(
    op: windows_future::IAsyncOperation<T>,
) -> windows::core::Result<T> {
    op.join()
}

/// Block the current (MTA) thread on an `IAsyncAction`.
pub fn block_action(action: windows_future::IAsyncAction) -> windows::core::Result<()> {
    action.join()
}

/// `context: message (0xHRESULT)`, or `context: HRESULT 0x...` when there is no message.
pub fn fmt_err(context: &str, err: &windows::core::Error) -> String {
    let code = err.code().0;
    let msg = err.message();
    let msg = msg.trim();
    if msg.is_empty() {
        format!("{context}: HRESULT 0x{code:08X}")
    } else {
        format!("{context}: {msg} (0x{code:08X})")
    }
}

/// A WinRT buffer holding a copy of `bytes`. On every notify and write, so it copies straight into
/// a `Buffer`'s backing store (one allocation) instead of going through a `DataWriter`.
pub fn buffer_from_bytes(bytes: &[u8]) -> windows::core::Result<IBuffer> {
    use windows::core::Interface;
    let buf = windows::Storage::Streams::Buffer::Create(bytes.len() as u32)?;
    if !bytes.is_empty() {
        match backing_store(&buf.cast::<IBuffer>()?) {
            Some(dst) => {
                // SAFETY: the store holds Capacity() >= bytes.len() bytes and `buf` is alive and
                // not shared yet.
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len()) };
            }
            None => {
                let writer = DataWriter::new()?;
                writer.WriteBytes(bytes)?;
                return writer.DetachBuffer();
            }
        }
    }
    buf.SetLength(bytes.len() as u32)?;
    buf.cast()
}

/// A copy of the buffer's bytes, read in place (no `DataReader`).
pub fn bytes_from_buffer(buffer: &IBuffer) -> windows::core::Result<Vec<u8>> {
    let len = buffer.Length()? as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    if let Some(src) = backing_store(buffer) {
        // SAFETY: the store holds Length() bytes while `buffer` is alive; it is only read.
        return Ok(unsafe { std::slice::from_raw_parts(src, len) }.to_vec());
    }
    let reader = DataReader::FromBuffer(buffer)?;
    let mut out = vec![0u8; reader.UnconsumedBufferLength()? as usize];
    reader.ReadBytes(&mut out)?;
    Ok(out)
}

/// The buffer's own memory through `IBufferByteAccess`, if it offers it (every in-box buffer does).
fn backing_store(buffer: &IBuffer) -> Option<*mut u8> {
    use windows::core::Interface;
    let access = buffer.cast::<windows::Win32::System::WinRT::IBufferByteAccess>().ok()?;
    // SAFETY: a plain COM call on a live interface.
    let p = unsafe { access.Buffer() }.ok()?;
    (!p.is_null()).then_some(p)
}

pub fn hs(s: &str) -> HSTRING {
    HSTRING::from(s)
}

/// Windows 11 22H2, the first build with toast `scenario="urgent"`.
pub const BUILD_22H2: u32 = 22621;

/// The OS build, cached for the run; `None` if it cannot be read or parsed.
pub fn os_build() -> Option<u32> {
    static OS_BUILD: OnceLock<Option<u32>> = OnceLock::new();
    *OS_BUILD.get_or_init(|| decode_build(&device_family_version().ok()?))
}

/// `AnalyticsInfo.VersionInfo.DeviceFamilyVersion`, uncached.
pub fn device_family_version() -> windows::core::Result<String> {
    let hs = windows::System::Profile::AnalyticsInfo::VersionInfo()?.DeviceFamilyVersion()?;
    Ok(hs.to_string_lossy())
}

/// `DeviceFamilyVersion` is a u64 of four 16-bit fields; the build is the third from the top.
pub fn decode_build(version_str: &str) -> Option<u32> {
    let v: u64 = version_str.trim().parse().ok()?;
    Some(((v >> 16) & 0xFFFF) as u32)
}

pub fn api_type_present(type_name: &str) -> bool {
    windows::Foundation::Metadata::ApiInformation::IsTypePresent(&HSTRING::from(type_name))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use windows::Data::Xml::Dom::XmlDocument;

    #[test]
    fn decodes_packed_build() {
        // 10.0.22621.1
        let packed: u64 = (10u64 << 48) | (22621u64 << 16) | 1u64;
        assert_eq!(decode_build(&packed.to_string()), Some(22621));
        assert_eq!(decode_build("garbage"), None);
    }

    #[test]
    fn ensure_mta_is_idempotent_and_guard_does_not_own_it() {
        std::thread::spawn(|| {
            ensure_mta();
            ensure_mta();
            let g = Apartment::mta().unwrap();
            assert!(!g.owned());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn on_mta_thread_returns_the_value() {
        assert_eq!(on_mta_thread(|| 7), Some(7));
    }

    // reproduces the access violation the MTA pin fixes
    #[test]
    fn mta_survives_another_thread_leaving_com() {
        let stop = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (primed_tx, primed_rx) = std::sync::mpsc::channel::<()>();
        let churn = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                init_mta().unwrap();
                entered_tx.send(()).unwrap();
                let _ = primed_rx.recv();
                while !stop.load(Ordering::Relaxed) {
                    // SAFETY: each CoUninitialize balances the init before it.
                    unsafe { CoUninitialize() };
                    init_mta().unwrap();
                }
                unsafe { CoUninitialize() };
            })
        };
        entered_rx.recv().unwrap();
        let user = std::thread::spawn(move || {
            // activate while the other thread holds the MTA: this one uses the implicit MTA
            let first = XmlDocument::new();
            let _ = primed_tx.send(());
            first.unwrap();
            for _ in 0..2000 {
                let doc = XmlDocument::new().unwrap();
                doc.LoadXml(&hs("<toast><visual/></toast>")).unwrap();
                assert!(doc.GetXml().unwrap().to_string_lossy().contains("visual"));
            }
        });
        let r = user.join();
        stop.store(true, Ordering::Relaxed);
        churn.join().unwrap();
        r.unwrap();
    }
}
