//! Removes a stale cfapi sync root left by an earlier design, through
//! StorageProviderSyncRootManager::Unregister("TetherFS!<user SID>!<name>").

use windows::Storage::Provider::StorageProviderSyncRootManager;
use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_USER, TokenUser};
use windows::core::{HSTRING, PWSTR};

pub const PROVIDER_ID: &str = "TetherFS";

fn current_user_sid() -> String {
    unsafe {
        // GetCurrentThreadEffectiveToken() is the pseudo handle -6 (an SDK inline)
        let token = HANDLE(-6isize as *mut _);
        let mut size = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
        if size == 0 {
            return String::new();
        }
        let mut buf = vec![0u8; size as usize];
        if GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr() as *mut _), size, &mut size).is_err() {
            return String::new();
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s = PWSTR::null();
        if ConvertSidToStringSidW(user.User.Sid, &mut s).is_err() {
            return String::new();
        }
        let out = s.to_string().unwrap_or_default();
        let _ = LocalFree(Some(HLOCAL(s.0 as *mut _)));
        out
    }
}

pub fn sync_root_id(provider_id: &str, account_id: &str) -> String {
    format!("{provider_id}!{}!{account_id}", current_user_sid())
}

/// Err carries the HRESULT; "nothing registered" is an error too and the mount ignores it.
pub fn unregister_sync_root(account_id: &str) -> Result<(), i32> {
    StorageProviderSyncRootManager::Unregister(&HSTRING::from(sync_root_id(PROVIDER_ID, account_id))).map_err(|e| e.code().0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn id_shape() {
        let id = super::sync_root_id("TetherFS", "iPhone");
        assert!(id.starts_with("TetherFS!S-1-5-"), "{id}");
        assert!(id.ends_with("!iPhone"));
    }
}
