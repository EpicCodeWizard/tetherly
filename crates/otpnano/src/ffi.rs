//! C interface; see include/otpnano.h.

use crate::{extract, Message};
use std::ffi::{c_char, CStr};
use std::panic::{catch_unwind, AssertUnwindSafe};

unsafe fn arg(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// Returns the code's length, 0 if there is none, -1 on a bad argument or a too-small buffer.
///
/// # Safety
/// `title`, `text` and `html` must be null or NUL-terminated; `out` must hold `out_len` bytes; `confidence` may be null.
#[no_mangle]
pub unsafe extern "C" fn otpnano_extract(
    title: *const c_char,
    text: *const c_char,
    html: *const c_char,
    out: *mut c_char,
    out_len: usize,
    confidence: *mut f32,
) -> i32 {
    if out.is_null() || out_len == 0 {
        return -1;
    }
    let (title, text, html) = unsafe { (arg(title), arg(text), arg(html)) };
    let found = catch_unwind(AssertUnwindSafe(|| extract(&Message { title: &title, text: &text, html: &html })));
    unsafe { *out = 0 };
    let Ok(found) = found else { return -1 };
    let Some(otp) = found else { return 0 };
    let code = otp.code.as_bytes();
    if code.len() + 1 > out_len {
        return -1;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), out.cast::<u8>(), code.len());
        *out.add(code.len()) = 0;
        if !confidence.is_null() {
            *confidence = otp.confidence;
        }
    }
    code.len() as i32
}
