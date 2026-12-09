//! COM IDataObject serving the planned formats lazily; agile (free-threaded marshaler).

use std::ffi::c_void;
use std::io::Read;
use std::mem::ManuallyDrop;
use std::sync::Mutex;

use windows::Win32::Foundation::*;
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::ReleaseStgMedium;
use windows::Win32::UI::Shell::{SHCreateStdEnumFmtEtc, SHCreateStreamOnFileEx};
use windows::core::{BOOL, HRESULT, HSTRING, Ref, implement};

use super::handles;
use super::restore_plan::{HandleKind, RestorePayload, RestorePlanEntry, describe, tymed_for};
use crate::core::tymed;

const DV_E_FORMATETC: HRESULT = HRESULT(0x80040064u32 as i32);
const DV_E_LINDEX: HRESULT = HRESULT(0x80040068u32 as i32);
const DV_E_TYMED: HRESULT = HRESULT(0x80040069u32 as i32);
const DV_E_DVASPECT: HRESULT = HRESULT(0x8004006Bu32 as i32);
const DATA_S_SAMEFORMATETC: HRESULT = HRESULT(0x00040130);
const OLE_E_ADVISENOTSUPPORTED: HRESULT = HRESULT(0x80040003u32 as i32);
const OLE_E_NOCONNECTION: HRESULT = HRESULT(0x80040004u32 as i32);
const STG_E_MEDIUMFULL: HRESULT = HRESULT(0x80030070u32 as i32);

#[derive(Clone)]
pub struct OleFormat {
    pub format: u16,
    pub entry: RestorePlanEntry,
}

impl OleFormat {
    pub fn to_formatetc(&self) -> FORMATETC {
        FORMATETC {
            cfFormat: self.format,
            ptd: std::ptr::null_mut(),
            dwAspect: self.entry.aspect,
            lindex: self.entry.lindex,
            tymed: self.entry.tymed,
        }
    }
}

#[implement(IDataObject)]
pub struct RestoreDataObject {
    formats: Mutex<Vec<OleFormat>>,
}

impl RestoreDataObject {
    pub fn new(formats: Vec<OleFormat>) -> Self {
        Self { formats: Mutex::new(formats) }
    }

    pub fn formats(&self) -> Vec<OleFormat> {
        self.formats.lock().unwrap().clone()
    }

    fn find(&self, fe: &FORMATETC) -> Result<OleFormat, HRESULT> {
        let all = self.formats();
        let same_format: Vec<&OleFormat> = all.iter().filter(|f| f.format == fe.cfFormat).collect();
        if same_format.is_empty() {
            return Err(DV_E_FORMATETC);
        }
        let aspect = if fe.dwAspect == 0 { 1 } else { fe.dwAspect };
        let same_aspect: Vec<&OleFormat> = same_format.into_iter().filter(|f| f.entry.aspect == aspect).collect();
        if same_aspect.is_empty() {
            return Err(DV_E_DVASPECT);
        }
        let mut same_index: Vec<&OleFormat> = same_aspect.iter().copied().filter(|f| f.entry.lindex == fe.lindex).collect();
        if same_index.is_empty() {
            same_index = same_aspect.iter().copied().filter(|f| f.entry.lindex == -1).collect();
        }
        // lindex -1 ("all") on an index-addressed format such as FileContents: serve the first index
        if same_index.is_empty()
            && fe.lindex == -1
            && let Some(first) = same_aspect.iter().copied().min_by_key(|f| f.entry.lindex)
        {
            same_index.push(first);
        }
        if same_index.is_empty() {
            return Err(DV_E_LINDEX);
        }
        let want = fe.tymed;
        same_index
            .iter()
            .find(|f| f.entry.tymed & want != 0)
            .or_else(|| same_index.iter().find(|f| f.entry.kind == HandleKind::IStream && want & tymed::HGLOBAL != 0))
            .map(|f| (*f).clone())
            .ok_or(DV_E_TYMED)
    }
}

fn open_stream(p: &RestorePayload) -> Option<IStream> {
    unsafe {
        if let Some(path) = p.file_path()
            && let Ok(s) = SHCreateStreamOnFileEx(&HSTRING::from(path), (STGM_READ | STGM_SHARE_DENY_WRITE).0, 0, false, None)
        {
            return Some(s);
        }
        let h = handles::alloc_hglobal(p);
        if h.0.is_null() {
            return None;
        }
        match CreateStreamOnHGlobal(h, true) {
            Ok(s) => {
                // CreateStreamOnHGlobal sizes the stream from GlobalSize, which can exceed the payload
                let _ = s.SetSize(p.length);
                Some(s)
            }
            Err(_) => {
                let _ = GlobalFree(Some(h));
                None
            }
        }
    }
}

fn open_storage(p: &RestorePayload) -> Option<IStorage> {
    unsafe {
        let h = handles::alloc_hglobal(p);
        if h.0.is_null() {
            return None;
        }
        let Ok(lb) = CreateILockBytesOnHGlobal(Some(h), true) else {
            let _ = GlobalFree(Some(h));
            return None;
        };
        StgOpenStorageOnILockBytes(&lb, None, STGM_READ | STGM_SHARE_DENY_WRITE, None, None)
            .or_else(|_| StgOpenStorageOnILockBytes(&lb, None, STGM_READWRITE | STGM_SHARE_EXCLUSIVE, None, None))
            .ok()
    }
}

fn hglobal_medium(ty: u32, h: *mut c_void) -> STGMEDIUM {
    STGMEDIUM { tymed: ty, u: STGMEDIUM_0 { hGlobal: HGLOBAL(h) }, pUnkForRelease: ManuallyDrop::new(None) }
}

// signatures are fixed by the COM vtable; OLE guarantees valid pointers for each call
#[allow(non_snake_case, clippy::not_unsafe_ptr_arg_deref)]
impl IDataObject_Impl for RestoreDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        let fe = unsafe { pformatetcin.as_ref() }.ok_or(E_INVALIDARG)?;
        let f = self.find(fe)?;
        let e = &f.entry;
        let m = match e.kind {
            HandleKind::IStream if fe.tymed & tymed::ISTREAM != 0 => {
                let s = open_stream(&e.payload).ok_or(E_OUTOFMEMORY)?;
                STGMEDIUM { tymed: tymed::ISTREAM, u: STGMEDIUM_0 { pstm: ManuallyDrop::new(Some(s)) }, pUnkForRelease: ManuallyDrop::new(None) }
            }
            HandleKind::IStream => {
                let h = handles::alloc_hglobal(&e.payload);
                if h.0.is_null() {
                    return Err(E_OUTOFMEMORY.into());
                }
                hglobal_medium(tymed::HGLOBAL, h.0)
            }
            HandleKind::IStorage => {
                let s = open_storage(&e.payload).ok_or(E_OUTOFMEMORY)?;
                STGMEDIUM { tymed: tymed::ISTORAGE, u: STGMEDIUM_0 { pstg: ManuallyDrop::new(Some(s)) }, pUnkForRelease: ManuallyDrop::new(None) }
            }
            k => {
                let h = handles::create(k, &e.payload);
                if h.0.is_null() {
                    return Err(E_OUTOFMEMORY.into());
                }
                hglobal_medium(tymed_for(k), h.0)
            }
        };
        Ok(m)
    }

    fn GetDataHere(&self, pformatetc: *const FORMATETC, pmedium: *mut STGMEDIUM) -> windows::core::Result<()> {
        let fe = unsafe { pformatetc.as_ref() }.ok_or(E_INVALIDARG)?;
        let m = unsafe { pmedium.as_mut() }.ok_or(E_INVALIDARG)?;
        let f = self.find(fe)?;
        let e = &f.entry;
        unsafe {
            if m.tymed == tymed::HGLOBAL && matches!(e.kind, HandleKind::HGlobal | HandleKind::PrivateHGlobal | HandleKind::IStream) {
                let h = m.u.hGlobal;
                if (GlobalSize(h) as u64) < e.payload.length {
                    return Err(STG_E_MEDIUMFULL.into());
                }
                let bytes = e.payload.read_all().map_err(|_| E_OUTOFMEMORY)?;
                let p = GlobalLock(h) as *mut u8;
                if p.is_null() {
                    return Err(E_OUTOFMEMORY.into());
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
                let _ = GlobalUnlock(h);
                return Ok(());
            }
            if m.tymed == tymed::ISTREAM && matches!(e.kind, HandleKind::IStream | HandleKind::HGlobal) {
                let s = (*m.u.pstm).clone().ok_or(E_INVALIDARG)?;
                let mut src = e.payload.open_read().map_err(|_| E_OUTOFMEMORY)?;
                let mut buf = vec![0u8; 1 << 16];
                loop {
                    let n = src.read(&mut buf).map_err(|_| E_OUTOFMEMORY)?;
                    if n == 0 {
                        break;
                    }
                    s.Write(buf.as_ptr() as *const c_void, n as u32, None).ok()?;
                }
                return Ok(());
            }
        }
        Err(DV_E_TYMED.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        match unsafe { pformatetc.as_ref() } {
            None => E_INVALIDARG,
            Some(fe) => match self.find(fe) {
                Ok(_) => S_OK,
                Err(hr) => hr,
            },
        }
    }

    fn GetCanonicalFormatEtc(&self, pformatectin: *const FORMATETC, pformatetcout: *mut FORMATETC) -> HRESULT {
        unsafe {
            if let (Some(i), Some(o)) = (pformatectin.as_ref(), pformatetcout.as_mut()) {
                *o = *i;
                o.ptd = std::ptr::null_mut();
            }
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(&self, pformatetc: *const FORMATETC, pmedium: *const STGMEDIUM, frelease: BOOL) -> windows::core::Result<()> {
        let fe = unsafe { pformatetc.as_ref() }.ok_or(E_INVALIDARG)?;
        let m = unsafe { pmedium.as_ref() }.ok_or(E_INVALIDARG)?;
        if m.tymed != tymed::HGLOBAL {
            return Err(DV_E_TYMED.into());
        }
        let bytes = unsafe { handles::hglobal_bytes(m.u.hGlobal) };
        if frelease.as_bool() {
            unsafe { ReleaseStgMedium(pmedium as *mut STGMEDIUM) };
        }
        let cf = fe.cfFormat;
        let name = describe(cf as u32, Some(&super::capture::registered_name(cf as u32)));
        let entry = RestorePlanEntry {
            name,
            id: Some(cf as u32),
            kind: HandleKind::HGlobal,
            tymed: tymed::HGLOBAL,
            aspect: 1,
            lindex: fe.lindex,
            payload: RestorePayload::of_bytes(bytes),
            delayed: false,
        };
        let mut l = self.formats.lock().unwrap();
        l.retain(|f| !(f.format == cf && f.entry.lindex == fe.lindex && f.entry.kind == HandleKind::HGlobal));
        l.push(OleFormat { format: cf, entry });
        Ok(())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let fes: Vec<FORMATETC> = self.formats().iter().map(OleFormat::to_formatetc).collect();
        unsafe { SHCreateStdEnumFmtEtc(&fes) }
    }

    fn DAdvise(&self, _f: *const FORMATETC, _advf: u32, _sink: Ref<IAdviseSink>) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _c: u32) -> windows::core::Result<()> {
        Err(OLE_E_NOCONNECTION.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}
