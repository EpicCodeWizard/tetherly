//! libusb-win32 (libusb0.dll, API 0.1) loaded at run time; byte-packed structs per lusb0_usb.h.
//! The DLL is LGPL and only loaded, never linked.

#![allow(non_snake_case)]

use std::ffi::{c_char, c_int, c_uchar, c_uint, c_void};
use std::sync::OnceLock;

pub const PATH_MAX: usize = 512;
/// libusb-win32 -ETRANSFER_TIMEDOUT
pub const TIMED_OUT: c_int = -116;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct DeviceDescriptor {
    pub bLength: u8,
    pub bDescriptorType: u8,
    pub bcdUSB: u16,
    pub bDeviceClass: u8,
    pub bDeviceSubClass: u8,
    pub bDeviceProtocol: u8,
    pub bMaxPacketSize0: u8,
    pub idVendor: u16,
    pub idProduct: u16,
    pub bcdDevice: u16,
    pub iManufacturer: u8,
    pub iProduct: u8,
    pub iSerialNumber: u8,
    pub bNumConfigurations: u8,
}

#[repr(C, packed)]
pub struct Device {
    pub next: *mut Device,
    pub prev: *mut Device,
    pub filename: [c_char; PATH_MAX],
    pub bus: *mut Bus,
    pub descriptor: DeviceDescriptor,
    pub config: *mut c_void,
    pub dev: *mut c_void,
    pub devnum: c_uchar,
    pub num_children: c_uchar,
    pub children: *mut *mut Device,
}

#[repr(C, packed)]
pub struct Bus {
    pub next: *mut Bus,
    pub prev: *mut Bus,
    pub dirname: [c_char; PATH_MAX],
    pub devices: *mut Device,
    pub location: u32,
    pub root_dev: *mut Device,
}

pub type Handle = *mut c_void;

pub struct Api {
    pub usb_init: unsafe extern "C" fn(),
    pub usb_set_debug: unsafe extern "C" fn(c_int),
    pub usb_find_busses: unsafe extern "C" fn() -> c_int,
    pub usb_find_devices: unsafe extern "C" fn() -> c_int,
    pub usb_get_busses: unsafe extern "C" fn() -> *mut Bus,
    pub usb_open: unsafe extern "C" fn(*mut Device) -> Handle,
    pub usb_close: unsafe extern "C" fn(Handle) -> c_int,
    pub usb_get_string_simple: unsafe extern "C" fn(Handle, c_int, *mut c_char, usize) -> c_int,
    pub usb_get_descriptor:
        unsafe extern "C" fn(Handle, c_uchar, c_uchar, *mut c_void, c_int) -> c_int,
    pub usb_control_msg: unsafe extern "C" fn(
        Handle,
        c_int,
        c_int,
        c_int,
        c_int,
        *mut c_char,
        c_int,
        c_int,
    ) -> c_int,
    pub usb_set_configuration: unsafe extern "C" fn(Handle, c_int) -> c_int,
    pub usb_claim_interface: unsafe extern "C" fn(Handle, c_int) -> c_int,
    pub usb_release_interface: unsafe extern "C" fn(Handle, c_int) -> c_int,
    pub usb_set_altinterface: unsafe extern "C" fn(Handle, c_int) -> c_int,
    pub usb_clear_halt: unsafe extern "C" fn(Handle, c_uint) -> c_int,
    pub usb_reset: unsafe extern "C" fn(Handle) -> c_int,
    pub usb_bulk_write: unsafe extern "C" fn(Handle, c_int, *mut c_char, c_int, c_int) -> c_int,
    pub usb_bulk_read: unsafe extern "C" fn(Handle, c_int, *mut c_char, c_int, c_int) -> c_int,
    pub usb_strerror: unsafe extern "C" fn() -> *mut c_char,
    pub usb_bulk_setup_async: unsafe extern "C" fn(Handle, *mut *mut c_void, c_uchar) -> c_int,
    pub usb_submit_async: unsafe extern "C" fn(*mut c_void, *mut c_char, c_int) -> c_int,
    pub usb_reap_async: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    pub usb_reap_async_nocancel: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
    pub usb_cancel_async: unsafe extern "C" fn(*mut c_void) -> c_int,
    pub usb_free_async: unsafe extern "C" fn(*mut *mut c_void) -> c_int,
}

impl Api {
    pub fn last_error(&self) -> String {
        let p = unsafe { (self.usb_strerror)() };
        if p.is_null() {
            "?".into()
        } else {
            unsafe { std::ffi::CStr::from_ptr(p) }
                .to_string_lossy()
                .into_owned()
        }
    }
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

pub use tetherly_windows::dll::LIBUSB_SIGNER;

/// Next to the exe first (the 1.4.0.2 DLL matching the driver, signed), then System32.
pub fn load() -> Result<&'static Api, String> {
    API.get_or_init(|| {
        use windows::Win32::System::LibraryLoader::*;
        use windows::core::{PCSTR, w};
        let mut dll = None;
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                // only libusb-win32's own signed build; else the driver's System32 copy
                dll = tetherly_windows::dll::load_app_dll(
                    &dir.join("libusb0.dll"),
                    tetherly_windows::dll::Publisher::Signed(LIBUSB_SIGNER),
                )
                .ok();
            }
        }
        if dll.is_none() {
            dll = unsafe { LoadLibraryExW(w!("libusb0.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .ok();
        }
        let Some(m) = dll else {
            return Err("libusb0.dll not found (next to the exe or in System32)".to_string());
        };
        let mut missing = Vec::new();
        let mut sym = |n: &'static str| {
            let z = format!("{n}\0");
            let f = unsafe { GetProcAddress(m, PCSTR(z.as_ptr())) };
            if f.is_none() {
                missing.push(n);
            }
            f.map(|f| f as *const c_void).unwrap_or(std::ptr::null())
        };
        macro_rules! s {
            ($n:literal) => {
                sym($n)
            };
        }
        let ptrs = [
            s!("usb_init"),
            s!("usb_set_debug"),
            s!("usb_find_busses"),
            s!("usb_find_devices"),
            s!("usb_get_busses"),
            s!("usb_open"),
            s!("usb_close"),
            s!("usb_get_string_simple"),
            s!("usb_get_descriptor"),
            s!("usb_control_msg"),
            s!("usb_set_configuration"),
            s!("usb_claim_interface"),
            s!("usb_release_interface"),
            s!("usb_set_altinterface"),
            s!("usb_clear_halt"),
            s!("usb_reset"),
            s!("usb_bulk_write"),
            s!("usb_bulk_read"),
            s!("usb_strerror"),
            s!("usb_bulk_setup_async"),
            s!("usb_submit_async"),
            s!("usb_reap_async"),
            s!("usb_reap_async_nocancel"),
            s!("usb_cancel_async"),
            s!("usb_free_async"),
        ];
        if !missing.is_empty() {
            return Err(format!("libusb0.dll lacks: {}", missing.join(", ")));
        }
        // Same order as the struct fields; every entry is a non-null function pointer.
        let api: Api = unsafe { std::mem::transmute(ptrs) };
        unsafe { (api.usb_init)() };
        Ok(api)
    })
    .as_ref()
    .map_err(|e| e.clone())
}

#[inline]
pub fn api() -> &'static Api {
    match API.get() {
        Some(Ok(a)) => a,
        _ => panic!("libusb0 used before load()"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn packed_layouts() {
        assert_eq!(size_of::<DeviceDescriptor>(), 18);
        assert_eq!(offset_of!(Device, bus), 16 + PATH_MAX);
        assert_eq!(offset_of!(Device, descriptor), 24 + PATH_MAX);
        assert_eq!(offset_of!(Bus, devices), 16 + PATH_MAX);
        assert_eq!(offset_of!(Bus, location), 24 + PATH_MAX);
        assert_eq!(size_of::<Api>(), 25 * 8);
    }
}
