//! camerafy_mf.dll: the virtual camera's media source, loaded by the Frame Server and its clients.

#![allow(non_snake_case, clippy::missing_safety_doc)]
// LNK4104 wants PRIVATE on the Dll* exports; harmless, callers only use GetProcAddress
#![allow(linker_messages)]

mod gpu;
mod shared;
mod source;
mod stream;

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};
use windows::Win32::Foundation::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::core::*;

pub const CLSID_SOURCE: GUID = GUID::from_u128(0x57c43686_ec55_4716_93e7_a563fb0e70f6);
const CLSID_SOURCE_STR: &str = "{57C43686-EC55-4716-93E7-A563FB0E70F6}";

pub(crate) static OBJECTS: AtomicI32 = AtomicI32::new(0);
static LOCKS: AtomicI32 = AtomicI32::new(0);
static MODULE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

pub(crate) fn trace(msg: &str) {
    let s = format!(
        "[cf-mf {}:{}] {msg}\n\0",
        std::process::id(),
        unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
    );
    unsafe { windows::Win32::System::Diagnostics::Debug::OutputDebugStringA(PCSTR(s.as_ptr())) };
}

/// Agile MF objects (event queues, attribute stores, allocators) shared with worker threads.
pub(crate) struct Agile<T>(pub T);
unsafe impl<T> Send for Agile<T> {}
unsafe impl<T> Sync for Agile<T> {}

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Ref<IUnknown>, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if ppv.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppv = std::ptr::null_mut() };
        if !outer.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        // MFStartup is refcounted; the host may have started MF already
        unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
        }
        let r = Activator::create().and_then(|a| unsafe { a.query(riid, ppv).ok() });
        trace(&format!("ClassFactory::CreateInstance -> 0x{:08X}", r.as_ref().err().map(|e| e.code().0).unwrap_or(0)));
        r
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() {
            LOCKS.fetch_add(1, Ordering::SeqCst);
        } else {
            LOCKS.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

/// IMFActivate for the Frame Server. ShutdownObject must not shut the source down: the Frame
/// Server releases the activator right after activation and keeps using the source.
#[implement(IMFActivate)]
struct Activator {
    a: IMFAttributes,
    source: std::sync::Mutex<Option<Agile<IMFMediaSource>>>,
}

impl Activator {
    fn create() -> Result<IMFActivate> {
        let mut a = None;
        unsafe { MFCreateAttributes(&mut a, 4)? };
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        Ok(Activator { a: a.ok_or_else(|| Error::from(E_FAIL))?, source: std::sync::Mutex::new(None) }.into())
    }
}

impl Drop for Activator {
    fn drop(&mut self) {
        trace("Activator released (source kept alive)");
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

impl IMFActivate_Impl for Activator_Impl {
    fn ActivateObject(&self, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        trace("ActivateObject");
        if ppv.is_null() {
            return Err(E_POINTER.into());
        }
        let mut g = self.source.lock().unwrap();
        let r = (|| {
            if g.is_none() {
                *g = Some(Agile(source::MediaSource::create()?));
            }
            unsafe { g.as_ref().unwrap().0.query(riid, ppv).ok() }
        })();
        trace(&format!("ActivateObject -> 0x{:08X}", r.as_ref().err().map(|e| e.code().0).unwrap_or(0)));
        r
    }

    fn ShutdownObject(&self) -> Result<()> {
        trace("ShutdownObject (source left running for the Frame Server)");
        Ok(())
    }

    fn DetachObject(&self) -> Result<()> {
        trace("DetachObject");
        *self.source.lock().unwrap() = None;
        Ok(())
    }
}

macro_rules! fwd {
    ($self:ident . $m:ident ( $($a:expr),* )) => {
        unsafe { (Interface::vtable(&$self.a).$m)($self.a.as_raw(), $($a),*).ok() }
    };
}

impl IMFAttributes_Impl for Activator_Impl {
    fn GetItem(&self, k: *const GUID, v: *mut PROPVARIANT) -> Result<()> {
        fwd!(self.GetItem(k, v))
    }
    fn GetItemType(&self, k: *const GUID) -> Result<MF_ATTRIBUTE_TYPE> {
        let mut t = MF_ATTRIBUTE_TYPE::default();
        fwd!(self.GetItemType(k, &mut t)).map(|_| t)
    }
    fn CompareItem(&self, k: *const GUID, v: *const PROPVARIANT) -> Result<BOOL> {
        let mut b = BOOL::default();
        fwd!(self.CompareItem(k, v, &mut b)).map(|_| b)
    }
    fn Compare(&self, o: Ref<IMFAttributes>, t: MF_ATTRIBUTES_MATCH_TYPE) -> Result<BOOL> {
        let mut b = BOOL::default();
        let p = o.as_ref().map(|x| x.as_raw()).unwrap_or(std::ptr::null_mut());
        fwd!(self.Compare(p, t, &mut b)).map(|_| b)
    }
    fn GetUINT32(&self, k: *const GUID) -> Result<u32> {
        let mut v = 0;
        fwd!(self.GetUINT32(k, &mut v)).map(|_| v)
    }
    fn GetUINT64(&self, k: *const GUID) -> Result<u64> {
        let mut v = 0;
        fwd!(self.GetUINT64(k, &mut v)).map(|_| v)
    }
    fn GetDouble(&self, k: *const GUID) -> Result<f64> {
        let mut v = 0.0;
        fwd!(self.GetDouble(k, &mut v)).map(|_| v)
    }
    fn GetGUID(&self, k: *const GUID) -> Result<GUID> {
        let mut v = GUID::zeroed();
        fwd!(self.GetGUID(k, &mut v)).map(|_| v)
    }
    fn GetStringLength(&self, k: *const GUID) -> Result<u32> {
        let mut v = 0;
        fwd!(self.GetStringLength(k, &mut v)).map(|_| v)
    }
    fn GetString(&self, k: *const GUID, s: PWSTR, n: u32, l: *mut u32) -> Result<()> {
        fwd!(self.GetString(k, s, n, l))
    }
    fn GetAllocatedString(&self, k: *const GUID, s: *mut PWSTR, l: *mut u32) -> Result<()> {
        fwd!(self.GetAllocatedString(k, s, l))
    }
    fn GetBlobSize(&self, k: *const GUID) -> Result<u32> {
        let mut v = 0;
        fwd!(self.GetBlobSize(k, &mut v)).map(|_| v)
    }
    fn GetBlob(&self, k: *const GUID, b: *mut u8, n: u32, l: *mut u32) -> Result<()> {
        fwd!(self.GetBlob(k, b, n, l))
    }
    fn GetAllocatedBlob(&self, k: *const GUID, b: *mut *mut u8, n: *mut u32) -> Result<()> {
        fwd!(self.GetAllocatedBlob(k, b, n))
    }
    fn GetUnknown(&self, k: *const GUID, r: *const GUID, p: *mut *mut c_void) -> Result<()> {
        fwd!(self.GetUnknown(k, r, p))
    }
    fn SetItem(&self, k: *const GUID, v: *const PROPVARIANT) -> Result<()> {
        fwd!(self.SetItem(k, v))
    }
    fn DeleteItem(&self, k: *const GUID) -> Result<()> {
        fwd!(self.DeleteItem(k))
    }
    fn DeleteAllItems(&self) -> Result<()> {
        fwd!(self.DeleteAllItems())
    }
    fn SetUINT32(&self, k: *const GUID, v: u32) -> Result<()> {
        fwd!(self.SetUINT32(k, v))
    }
    fn SetUINT64(&self, k: *const GUID, v: u64) -> Result<()> {
        fwd!(self.SetUINT64(k, v))
    }
    fn SetDouble(&self, k: *const GUID, v: f64) -> Result<()> {
        fwd!(self.SetDouble(k, v))
    }
    fn SetGUID(&self, k: *const GUID, v: *const GUID) -> Result<()> {
        fwd!(self.SetGUID(k, v))
    }
    fn SetString(&self, k: *const GUID, v: &PCWSTR) -> Result<()> {
        fwd!(self.SetString(k, *v))
    }
    fn SetBlob(&self, k: *const GUID, b: *const u8, n: u32) -> Result<()> {
        fwd!(self.SetBlob(k, b, n))
    }
    fn SetUnknown(&self, k: *const GUID, u: Ref<IUnknown>) -> Result<()> {
        let p = u.as_ref().map(|x| x.as_raw()).unwrap_or(std::ptr::null_mut());
        fwd!(self.SetUnknown(k, p))
    }
    fn LockStore(&self) -> Result<()> {
        fwd!(self.LockStore())
    }
    fn UnlockStore(&self) -> Result<()> {
        fwd!(self.UnlockStore())
    }
    fn GetCount(&self) -> Result<u32> {
        let mut v = 0;
        fwd!(self.GetCount(&mut v)).map(|_| v)
    }
    fn GetItemByIndex(&self, i: u32, k: *mut GUID, v: *mut PROPVARIANT) -> Result<()> {
        fwd!(self.GetItemByIndex(i, k, v))
    }
    fn CopyAllItems(&self, d: Ref<IMFAttributes>) -> Result<()> {
        let p = d.as_ref().map(|x| x.as_raw()).unwrap_or(std::ptr::null_mut());
        fwd!(self.CopyAllItems(p))
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllMain(module: HINSTANCE, reason: u32, _: *mut c_void) -> BOOL {
    if reason == windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH {
        MODULE.store(module.0, Ordering::SeqCst);
        unsafe {
            let _ = windows::Win32::System::LibraryLoader::DisableThreadLibraryCalls(HMODULE(module.0));
        }
    }
    TRUE
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(clsid: *const GUID, riid: *const GUID, ppv: *mut *mut c_void) -> HRESULT {
    if ppv.is_null() || clsid.is_null() {
        return E_POINTER;
    }
    unsafe {
        *ppv = std::ptr::null_mut();
        if *clsid != CLSID_SOURCE {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let f: IClassFactory = Factory.into();
        f.query(riid, ppv)
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    if OBJECTS.load(Ordering::SeqCst) == 0 && LOCKS.load(Ordering::SeqCst) == 0 { S_OK } else { S_FALSE }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn set_string(root: HKEY, sub: &str, name: Option<&str>, value: &str) -> WIN32_ERROR {
    unsafe {
        let mut k = HKEY::default();
        let s = wide(sub);
        let e = RegCreateKeyExW(root, PCWSTR(s.as_ptr()), None, None, REG_OPTION_NON_VOLATILE, KEY_WRITE, None, &mut k, None);
        if e != ERROR_SUCCESS {
            return e;
        }
        let v = wide(value);
        let n = name.map(wide);
        let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
        let e = RegSetValueExW(k, n.as_ref().map(|n| PCWSTR(n.as_ptr())).unwrap_or(PCWSTR::null()), None, REG_SZ, Some(bytes));
        let _ = RegCloseKey(k);
        e
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn DllRegisterServer() -> HRESULT {
    let mut path = [0u16; 520];
    let n = unsafe {
        windows::Win32::System::LibraryLoader::GetModuleFileNameW(Some(HMODULE(MODULE.load(Ordering::SeqCst))), &mut path)
    };
    if n == 0 {
        return HRESULT::from_win32(unsafe { GetLastError().0 });
    }
    let path = String::from_utf16_lossy(&path[..n as usize]);
    let key = format!(r"Software\Classes\CLSID\{CLSID_SOURCE_STR}");
    let mut e = set_string(HKEY_LOCAL_MACHINE, &key, None, "Camerafy virtual camera source");
    if e == ERROR_SUCCESS {
        let ip = format!(r"{key}\InprocServer32");
        e = set_string(HKEY_LOCAL_MACHINE, &ip, None, &path);
        if e == ERROR_SUCCESS {
            e = set_string(HKEY_LOCAL_MACHINE, &ip, Some("ThreadingModel"), "Both");
        }
    }
    HRESULT::from_win32(e.0)
}

#[unsafe(no_mangle)]
pub extern "system" fn DllUnregisterServer() -> HRESULT {
    let key = wide(&format!(r"Software\Classes\CLSID\{CLSID_SOURCE_STR}"));
    let e = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(key.as_ptr())) };
    if e == ERROR_SUCCESS || e == ERROR_FILE_NOT_FOUND { S_OK } else { HRESULT::from_win32(e.0) }
}
