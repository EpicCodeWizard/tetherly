//! The phone on libusb0: finding it, its configurations and their interfaces.

use crate::libusb0::{self, Device, Handle};
use crate::usbmux::flat_serial;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::*;
use windows::core::PCWSTR;

#[derive(Clone, Copy, Debug, Default)]
pub struct QtLayout {
    pub found: bool,
    pub config_value: u8,
    pub iface: u8,
    pub alt: u8,
    pub ep_in: u8,
    pub ep_out: u8,
    pub mps_in: u16,
    /// usbmux interface in the same configuration (0xFF = none).
    pub mux_iface: u8,
    pub mux_in: u8,
    pub mux_out: u8,
}

pub fn find_qt(c: &[u8]) -> QtLayout {
    let mut q = QtLayout {
        mps_in: 512,
        mux_iface: 0xFF,
        ..Default::default()
    };
    if c.len() < 9 {
        return q;
    }
    let (mut in_qt, mut in_mux) = (false, false);
    let mut o = 0usize;
    while o + 2 <= c.len() && c[o] >= 2 {
        let (len, ty) = (c[o] as usize, c[o + 1]);
        if o + len > c.len() {
            break;
        }
        if ty == 5 && len >= 7 && in_mux {
            if c[o + 2] & 0x80 != 0 {
                q.mux_in = c[o + 2];
            } else {
                q.mux_out = c[o + 2];
            }
        }
        if ty == 4 && len >= 9 {
            in_mux = c[o + 5] == 0xFF && c[o + 6] == 0xFE;
            if in_mux {
                q.mux_iface = c[o + 2];
            }
            in_qt = c[o + 5] == 0xFF && c[o + 6] == 0x2A && !q.found;
            if in_qt {
                q.config_value = c[5];
                q.iface = c[o + 2];
                q.alt = c[o + 3];
            }
        } else if ty == 5 && len >= 7 && in_qt && (c[o + 3] & 3) == 2 {
            let ep = c[o + 2];
            if ep & 0x80 != 0 {
                if q.ep_in == 0 {
                    q.ep_in = ep;
                    q.mps_in = (c[o + 4] as u16 | ((c[o + 5] as u16) << 8)) & 0x7FF;
                }
            } else if q.ep_out == 0 {
                q.ep_out = ep;
            }
            if q.ep_in != 0 && q.ep_out != 0 {
                q.found = true;
            }
        }
        o += len;
    }
    q
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MuxLayout {
    pub found: bool,
    pub config_value: u8,
    pub iface: u8,
    pub ep_in: u8,
    pub ep_out: u8,
    pub has_qt: bool,
}

pub fn find_mux(c: &[u8]) -> MuxLayout {
    let mut m = MuxLayout::default();
    if c.len() < 9 {
        return m;
    }
    let mut in_mux = false;
    let mut o = 0usize;
    while o + 2 <= c.len() && c[o] >= 2 {
        let (len, ty) = (c[o] as usize, c[o + 1]);
        if o + len > c.len() {
            break;
        }
        if ty == 4 && len >= 9 {
            if c[o + 5] == 0xFF && c[o + 6] == 0x2A {
                m.has_qt = true;
            }
            in_mux = c[o + 5] == 0xFF
                && c[o + 6] == 0xFE
                && c[o + 7] == 0x02
                && !m.found
                && c[o + 3] == 0;
            if in_mux {
                m.config_value = c[5];
                m.iface = c[o + 2];
            }
        } else if ty == 5 && len >= 7 && in_mux && (c[o + 3] & 3) == 2 {
            if c[o + 2] & 0x80 != 0 {
                m.ep_in = c[o + 2];
            } else {
                m.ep_out = c[o + 2];
            }
            if m.ep_in != 0 && m.ep_out != 0 {
                m.found = true;
            }
        }
        o += len;
    }
    m
}

pub struct OpenDev {
    pub dev: *mut Device,
    pub h: Handle,
    pub serial: String,
    pub num_configs: u8,
    pub configs: Vec<Vec<u8>>,
}

impl Default for OpenDev {
    fn default() -> Self {
        OpenDev {
            dev: std::ptr::null_mut(),
            h: std::ptr::null_mut(),
            serial: String::new(),
            num_configs: 0,
            configs: Vec::new(),
        }
    }
}

impl OpenDev {
    pub fn product_id(&self) -> u16 {
        if self.dev.is_null() {
            return 0;
        }
        unsafe { (*self.dev).descriptor.idProduct }
    }
    pub fn bus_location(&self) -> u32 {
        unsafe {
            if self.dev.is_null() || (*self.dev).bus.is_null() {
                return 0;
            }
            (*(*self.dev).bus).location
        }
    }
}

pub fn read_configs(d: &mut OpenDev) -> bool {
    let a = libusb0::api();
    d.configs.clear();
    // libusb0 caches the device descriptor across re-enumerations: read the live one
    let mut dd = [0u8; 18];
    let mut count = unsafe { (*d.dev).descriptor.bNumConfigurations } as usize;
    if unsafe { (a.usb_get_descriptor)(d.h, 1, 0, dd.as_mut_ptr() as *mut _, 18) } >= 18 {
        count = dd[17] as usize;
    }
    d.num_configs = count as u8;
    for i in 0..count {
        let mut b = vec![0u8; 4096];
        let n = unsafe {
            (a.usb_get_descriptor)(d.h, 2, i as u8, b.as_mut_ptr() as *mut _, b.len() as i32)
        };
        if n < 9 {
            return !d.configs.is_empty();
        }
        b.truncate(n as usize);
        d.configs.push(b);
    }
    true
}

pub fn open_apple(serial: &str) -> Result<OpenDev, String> {
    let a = libusb0::api();
    unsafe {
        (a.usb_find_busses)();
        (a.usb_find_devices)();
        let mut b = (a.usb_get_busses)();
        while !b.is_null() {
            let mut d = (*b).devices;
            while !d.is_null() {
                let next = (*d).next;
                if (*d).descriptor.idVendor != 0x05AC {
                    d = next;
                    continue;
                }
                let h = (a.usb_open)(d);
                if h.is_null() {
                    d = next;
                    continue;
                }
                let mut s = [0 as std::ffi::c_char; 256];
                let isn = (*d).descriptor.iSerialNumber;
                if isn != 0 {
                    (a.usb_get_string_simple)(h, isn as i32, s.as_mut_ptr(), s.len());
                }
                let sn = std::ffi::CStr::from_ptr(s.as_ptr())
                    .to_string_lossy()
                    .into_owned();
                // USB serial strings may contain '-' that Windows instance IDs drop.
                let flat = flat_serial(&sn);
                if !serial.is_empty()
                    && !flat.eq_ignore_ascii_case(serial)
                    && !sn.eq_ignore_ascii_case(serial)
                {
                    (a.usb_close)(h);
                    d = next;
                    continue;
                }
                let mut out = OpenDev {
                    dev: d,
                    h,
                    serial: flat,
                    ..Default::default()
                };
                if !read_configs(&mut out) {
                    let e = format!(
                        "reading configuration descriptors failed: {}",
                        a.last_error()
                    );
                    (a.usb_close)(h);
                    return Err(e);
                }
                return Ok(out);
            }
            b = (*b).next;
        }
    }
    Err(if serial.is_empty() {
        "no Apple device on libusb0 (run Set up on the screen mirror row)".into()
    } else {
        format!("Apple device {serial} not found on libusb0")
    })
}

pub fn qt_of(d: &OpenDev) -> QtLayout {
    d.configs
        .iter()
        .map(|c| find_qt(c))
        .find(|q| q.found)
        .unwrap_or(QtLayout {
            mps_in: 512,
            mux_iface: 0xFF,
            ..Default::default()
        })
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
/// GET_CONFIGURATION from the device itself (0 = unconfigured, -1 = failed).
pub fn active_configuration(h: Handle) -> i32 {
    let mut v = 0u8;
    let r = unsafe {
        (libusb0::api().usb_control_msg)(h, 0x80, 0x08, 0, 0, &mut v as *mut u8 as *mut _, 1, 1000)
    };
    if r == 1 { v as i32 } else { -1 }
}

/// Base names; `tetherly_windows::instance::wide` gives the one to open (a test copy's id appended).
pub const USB_CONFIG_MUTEX: &str = "Local\\ContinuityScreen.UsbConfig";
pub const MUXD_MUTEX: &str = "Local\\ContinuityScreen.Muxd";

/// Serializes every configuration change on the phone between the mirror and csmuxd.
pub struct UsbConfigLock {
    m: Option<HANDLE>,
    held: bool,
}

impl UsbConfigLock {
    pub fn new(timeout_ms: u32) -> Self {
        let Ok(m) = (unsafe { CreateMutexW(None, false, PCWSTR(tetherly_windows::instance::wide(USB_CONFIG_MUTEX).as_ptr())) }) else {
            return UsbConfigLock {
                m: None,
                held: false,
            };
        };
        let w = unsafe { WaitForSingleObject(m, timeout_ms) };
        // Abandoned: the holder crashed; the state is ours now.
        UsbConfigLock {
            m: Some(m),
            held: w == WAIT_OBJECT_0 || w == WAIT_ABANDONED,
        }
    }
    pub fn held(&self) -> bool {
        self.held
    }
    pub fn release(&mut self) {
        if let Some(m) = self.m.take() {
            unsafe {
                if self.held {
                    let _ = ReleaseMutex(m);
                }
                let _ = CloseHandle(m);
            }
        }
        self.held = false;
    }
}

impl Default for UsbConfigLock {
    fn default() -> Self {
        Self::new(30000)
    }
}

impl Drop for UsbConfigLock {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn muxd_running() -> bool {
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(tetherly_windows::instance::wide(MUXD_MUTEX).as_ptr())) } {
        Ok(h) => {
            unsafe {
                let _ = CloseHandle(h);
            }
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// iPhone 14 Plus (iOS 26) descriptors: normal configuration 3, screen-capture configuration 5.
    pub fn cfg(value: u8, qt: bool) -> Vec<u8> {
        let mut c = vec![9u8, 2, 0, 0, if qt { 3 } else { 2 }, value, 0, 0xC0, 250];
        let iface = |c: &mut Vec<u8>, n: u8, cls: u8, sub: u8, proto: u8| {
            c.extend_from_slice(&[9, 4, n, 0, 2, cls, sub, proto, 0])
        };
        let ep = |c: &mut Vec<u8>, a: u8| c.extend_from_slice(&[7, 5, a, 2, 0, 2, 0]);
        iface(&mut c, 0, 6, 1, 1);
        ep(&mut c, 0x81);
        ep(&mut c, 0x02);
        iface(&mut c, 1, 0xFF, 0xFE, 0x02);
        ep(&mut c, 0x85);
        ep(&mut c, 0x04);
        if qt {
            iface(&mut c, 2, 0xFF, 0x2A, 0xFF);
            ep(&mut c, 0x86);
            ep(&mut c, 0x05);
        }
        c[2] = c.len() as u8;
        c
    }

    #[test]
    fn usb_layouts() {
        let n = find_mux(&cfg(3, false));
        assert!(
            n.found
                && n.config_value == 3
                && n.iface == 1
                && n.ep_in == 0x85
                && n.ep_out == 0x04
                && !n.has_qt
        );
        let q = find_mux(&cfg(5, true));
        assert!(q.found && q.config_value == 5 && q.has_qt);
        let a = find_qt(&cfg(5, true));
        assert!(a.found && a.iface == 2 && a.ep_in == 0x86 && a.ep_out == 0x05 && a.mux_iface == 1);
        assert!(!find_qt(&cfg(3, false)).found);
    }
}
