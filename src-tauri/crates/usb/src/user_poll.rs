//! `--usb-poll user`: bulk-IN reads issued with our own `DeviceIoControl` on libusb0's device
//! handle, completion tested in user mode, so an empty poll makes no kernel call. libusb0's
//! private handle layout is checked at run time; on a mismatch libusb0's reap is kept.

use std::ffi::c_void;
use std::sync::atomic::{Ordering, fence};
use windows::Win32::Foundation::{ERROR_IO_PENDING, GetLastError, HANDLE, NTSTATUS, WAIT_OBJECT_0};
use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, OVERLAPPED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

pub const STATUS_PENDING: i32 = 0x103;
/// CTL_CODE(FILE_DEVICE_UNKNOWN, 0x80B, METHOD_OUT_DIRECT, FILE_ANY_ACCESS), driver_api.h.
pub const IOCTL_BULK_READ: u32 = (0x22 << 16) | (0x80B << 2) | 2;
/// `libusb_request` is 24 bytes in the 1.2 to 1.4 drivers, which only check the minimum length.
pub const REQUEST_LEN: usize = 64;

pub trait IoctlPort {
    /// Issues the ioctl. Ok when it completed or is pending; Err(win32 error) otherwise.
    ///
    /// # Safety
    /// `ol`, `input` and `out` must stay valid until the request completes.
    unsafe fn submit(
        &self,
        input: &[u8; REQUEST_LEN],
        out: *mut u8,
        len: u32,
        ol: *mut OVERLAPPED,
    ) -> Result<(), u32>;
    /// Asks the driver to cancel the request (it still completes, with STATUS_CANCELLED).
    ///
    /// # Safety
    /// `ol` must be a request submitted on this port.
    unsafe fn cancel(&self, ol: *mut OVERLAPPED);
}

pub struct Win32Port(pub HANDLE);

impl IoctlPort for Win32Port {
    unsafe fn submit(
        &self,
        input: &[u8; REQUEST_LEN],
        out: *mut u8,
        len: u32,
        ol: *mut OVERLAPPED,
    ) -> Result<(), u32> {
        let r = unsafe {
            DeviceIoControl(
                self.0,
                IOCTL_BULK_READ,
                Some(input.as_ptr() as *const c_void),
                REQUEST_LEN as u32,
                Some(out as *mut c_void),
                len,
                None,
                Some(ol),
            )
        };
        match r {
            Ok(()) => Ok(()),
            Err(_) => {
                let e = unsafe { GetLastError() };
                if e == ERROR_IO_PENDING {
                    Ok(())
                } else {
                    Err(e.0)
                }
            }
        }
    }
    unsafe fn cancel(&self, ol: *mut OVERLAPPED) {
        let _ = unsafe { CancelIoEx(self.0, Some(ol)) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Poll {
    Pending,
    Done(u32),
    Failed(i32),
}

/// One outstanding bulk read. Boxed so the OVERLAPPED never moves while the driver owns it.
pub struct UserRead {
    ol: Box<OVERLAPPED>,
    req: Box<[u8; REQUEST_LEN]>,
    in_flight: bool,
}

unsafe impl Send for UserRead {}

impl UserRead {
    pub fn new(ep_in: u8, packet_size: u32, with_event: bool) -> Result<UserRead, String> {
        let mut ol: Box<OVERLAPPED> = Box::default();
        if with_event {
            ol.hEvent = unsafe { CreateEventW(None, true, false, None) }
                .map_err(|e| format!("CreateEvent: {e}"))?;
        }
        Ok(UserRead {
            ol,
            req: Box::new(request_bytes(ep_in, packet_size)),
            in_flight: false,
        })
    }

    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// # Safety
    /// `buf..buf+len` must stay valid and unread until the request completes.
    pub unsafe fn submit(
        &mut self,
        port: &dyn IoctlPort,
        buf: *mut u8,
        len: u32,
    ) -> Result<(), u32> {
        let ol = &mut *self.ol;
        ol.Internal = STATUS_PENDING as usize;
        ol.InternalHigh = 0;
        ol.Anonymous = Default::default();
        let r = unsafe { port.submit(&self.req, buf, len, ol) };
        self.in_flight = r.is_ok();
        r
    }

    #[inline]
    pub fn poll(&mut self) -> Poll {
        if !self.in_flight {
            return Poll::Failed(STATUS_PENDING);
        }
        let status = unsafe { std::ptr::read_volatile(&self.ol.Internal) } as u32 as i32;
        if status == STATUS_PENDING {
            return Poll::Pending;
        }
        // The I/O manager writes Information before Status (what GetOverlappedResult relies on).
        fence(Ordering::Acquire);
        self.in_flight = false;
        if NTSTATUS(status).is_ok() {
            Poll::Done(unsafe { std::ptr::read_volatile(&self.ol.InternalHigh) } as u32)
        } else {
            Poll::Failed(status)
        }
    }

    pub fn wait(&mut self, ms: u32) -> Poll {
        if self.in_flight && !self.ol.hEvent.is_invalid() && !self.ol.hEvent.0.is_null() {
            let _ = unsafe { WaitForSingleObject(self.ol.hEvent, ms) } == WAIT_OBJECT_0;
        }
        self.poll()
    }

    /// False if still in flight after `ms`: the caller must then leak the request.
    pub fn cancel_and_wait(&mut self, port: &dyn IoctlPort, ms: u32) -> bool {
        if !self.in_flight {
            return true;
        }
        unsafe { port.cancel(&mut *self.ol) };
        let end = logging::qpc::qpc() + ms as u64 * logging::qpc::freq() / 1000;
        loop {
            if self.wait(10) != Poll::Pending {
                return true;
            }
            if logging::qpc::qpc() > end {
                return false;
            }
        }
    }
}

impl Drop for UserRead {
    fn drop(&mut self) {
        if self.in_flight {
            let ol = std::mem::take(&mut self.ol);
            std::mem::forget(ol);
            return;
        }
        if !self.ol.hEvent.is_invalid() && !self.ol.hEvent.0.is_null() {
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.ol.hEvent) };
        }
    }
}

/// libusb_request for a bulk read, filled as libusb0's `_usb_setup_async` does.
pub fn request_bytes(ep_in: u8, packet_size: u32) -> [u8; REQUEST_LEN] {
    let mut r = [0u8; REQUEST_LEN];
    r[4..8].copy_from_slice(&(ep_in as u32).to_le_bytes());
    r[8..12].copy_from_slice(&packet_size.to_le_bytes());
    r
}

/// libusb0's Win32 handle in a `usb_dev_handle`, only where its `device` is `dev`.
///
/// # Safety
/// `h` must be a live `usb_dev_handle` (at least 48 readable bytes).
pub unsafe fn device_handle(h: *const c_void, dev: *const c_void) -> Option<HANDLE> {
    if h.is_null() || dev.is_null() {
        return None;
    }
    for (dev_off, handle_off) in [(16usize, 40usize), (12, 28)] {
        let d = unsafe {
            std::ptr::read_unaligned((h as *const u8).add(dev_off) as *const *const c_void)
        };
        if d == dev {
            let raw = unsafe {
                std::ptr::read_unaligned((h as *const u8).add(handle_off) as *const *mut c_void)
            };
            if raw.is_null() || raw as isize == -1 {
                return None;
            }
            return Some(HANDLE(raw));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct FakePort {
        submitted: RefCell<Vec<(usize, u32, Vec<u8>)>>,
        cancelled: RefCell<Vec<usize>>,
        fail_with: Option<u32>,
    }

    impl IoctlPort for FakePort {
        unsafe fn submit(
            &self,
            input: &[u8; REQUEST_LEN],
            _out: *mut u8,
            len: u32,
            ol: *mut OVERLAPPED,
        ) -> Result<(), u32> {
            if let Some(e) = self.fail_with {
                return Err(e);
            }
            self.submitted
                .borrow_mut()
                .push((ol as usize, len, input.to_vec()));
            Ok(())
        }
        unsafe fn cancel(&self, ol: *mut OVERLAPPED) {
            self.cancelled.borrow_mut().push(ol as usize);
            unsafe {
                (*ol).InternalHigh = 0;
                std::ptr::write_volatile(&mut (*ol).Internal, 0xC000_0120u32 as usize); // STATUS_CANCELLED
            }
        }
    }

    fn complete(ol: usize, status: u32, bytes: usize) {
        let ol = ol as *mut OVERLAPPED;
        unsafe {
            (*ol).InternalHigh = bytes;
            fence(Ordering::Release);
            std::ptr::write_volatile(&mut (*ol).Internal, status as usize);
        }
    }

    #[test]
    fn ioctl_code_and_request_layout() {
        assert_eq!(IOCTL_BULK_READ, 0x0022_202E);
        let r = request_bytes(0x85, 0);
        assert_eq!(&r[0..4], &[0, 0, 0, 0]);
        assert_eq!(&r[4..8], &[0x85, 0, 0, 0]);
        assert!(r[8..].iter().all(|&b| b == 0));
    }

    #[test]
    fn pending_then_done_without_waiting() {
        let port = FakePort::default();
        let mut buf = vec![0u8; 65536];
        let mut rd = UserRead::new(0x86, 0, false).unwrap();
        assert_eq!(rd.poll(), Poll::Failed(STATUS_PENDING)); // nothing queued
        unsafe { rd.submit(&port, buf.as_mut_ptr(), 65536) }.unwrap();
        let (ol, len, req) = port.submitted.borrow()[0].clone();
        assert_eq!(len, 65536);
        assert_eq!(req[4], 0x86);
        for _ in 0..1000 {
            assert_eq!(rd.poll(), Poll::Pending);
        }
        complete(ol, 0, 1234);
        assert_eq!(rd.poll(), Poll::Done(1234));
        assert!(!rd.in_flight());
        unsafe { rd.submit(&port, buf.as_mut_ptr(), 512) }.unwrap();
        assert_eq!(port.submitted.borrow()[1].0, ol);
        assert_eq!(rd.poll(), Poll::Pending);
        complete(ol, 0, 0); // a zero-length packet ends a transfer
        assert_eq!(rd.poll(), Poll::Done(0));
    }

    #[test]
    fn completion_from_another_thread() {
        let port = FakePort::default();
        let mut buf = vec![0u8; 4096];
        let mut rd = UserRead::new(0x86, 0, false).unwrap();
        unsafe { rd.submit(&port, buf.as_mut_ptr(), 4096) }.unwrap();
        let ol = port.submitted.borrow()[0].0;
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            complete(ol, 0, 4096);
        });
        let mut spins = 0u64;
        let r = loop {
            match rd.poll() {
                Poll::Pending => spins += 1,
                r => break r,
            }
        };
        t.join().unwrap();
        assert_eq!(r, Poll::Done(4096));
        assert!(spins > 0);
    }

    #[test]
    fn errors_and_cancel() {
        let port = FakePort::default();
        let mut buf = vec![0u8; 512];
        let mut rd = UserRead::new(0x86, 0, true).unwrap();
        unsafe { rd.submit(&port, buf.as_mut_ptr(), 512) }.unwrap();
        let ol = port.submitted.borrow()[0].0;
        complete(ol, 0xC000_000E, 0); // STATUS_NO_SUCH_DEVICE: unplugged
        assert_eq!(rd.poll(), Poll::Failed(0xC000_000Eu32 as i32));
        unsafe { rd.submit(&port, buf.as_mut_ptr(), 512) }.unwrap();
        assert!(rd.cancel_and_wait(&port, 100));
        assert_eq!(port.cancelled.borrow().len(), 1);
        assert!(!rd.in_flight());
        let bad = FakePort {
            fail_with: Some(31),
            ..Default::default()
        };
        assert_eq!(unsafe { rd.submit(&bad, buf.as_mut_ptr(), 512) }, Err(31));
        assert!(!rd.in_flight());
        assert!(rd.cancel_and_wait(&bad, 10));
    }

    #[test]
    fn handle_found_only_where_the_device_matches() {
        let dev = 0x1234_5678usize as *const c_void;
        let mut natural = [0u8; 48];
        natural[16..24].copy_from_slice(&(dev as usize).to_le_bytes());
        natural[40..48].copy_from_slice(&0xABCusize.to_le_bytes());
        assert_eq!(
            unsafe { device_handle(natural.as_ptr() as *const c_void, dev) },
            Some(HANDLE(0xABC as *mut c_void))
        );
        let mut packed = [0u8; 48];
        packed[12..20].copy_from_slice(&(dev as usize).to_le_bytes());
        packed[28..36].copy_from_slice(&0xDEFusize.to_le_bytes());
        assert_eq!(
            unsafe { device_handle(packed.as_ptr() as *const c_void, dev) },
            Some(HANDLE(0xDEF as *mut c_void))
        );
        assert_eq!(
            unsafe { device_handle([0u8; 48].as_ptr() as *const c_void, dev) },
            None
        );
        natural[40..48].copy_from_slice(&usize::MAX.to_le_bytes()); // INVALID_HANDLE_VALUE
        assert_eq!(
            unsafe { device_handle(natural.as_ptr() as *const c_void, dev) },
            None
        );
    }
}
