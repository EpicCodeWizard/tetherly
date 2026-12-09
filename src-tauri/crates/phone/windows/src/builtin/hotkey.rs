//! Global Alt+Q hotkey (Win32 `RegisterHotKey`). `WM_HOTKEY` goes to the calling
//! thread's queue, so no window is needed, only a message loop.

use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_NOREPEAT,
};
use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY};

const VK_Q: u32 = 0x51;
const HOTKEY_ID: i32 = 1;

/// Blocks in a message loop until the process ends (Ctrl+C).
pub fn run_alt_q<F: FnMut()>(mut on_press: F) -> Result<(), String> {
    unsafe {
        RegisterHotKey(None, HOTKEY_ID, MOD_ALT | MOD_NOREPEAT, VK_Q).map_err(|e| {
            format!("RegisterHotKey(Alt+Q) failed: {e}; another app may already own Alt+Q")
        })?;
    }

    let mut msg = MSG::default();
    loop {
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 <= 0 {
            break; // 0 = WM_QUIT, -1 = error
        }
        if msg.message == WM_HOTKEY {
            on_press();
        }
    }

    unsafe {
        let _ = UnregisterHotKey(None, HOTKEY_ID);
    }
    Ok(())
}
