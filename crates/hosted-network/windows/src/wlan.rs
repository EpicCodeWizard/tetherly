//! The WLAN service's view of the legacy (netsh) hosted network: whether a driver can host one,
//! whether one runs, and its passphrase. All of it locale-independent, unlike netsh's output.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::WiFi::{
    WLAN_HOSTED_NETWORK_REASON, WLAN_HOSTED_NETWORK_STATUS, WLAN_INTERFACE_INFO_LIST, WLAN_OPCODE_VALUE_TYPE,
    WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory, WlanHostedNetworkQueryStatus,
    WlanHostedNetworkSetSecondaryKey, WlanOpenHandle, WlanQueryInterface, wlan_hosted_network_active,
    wlan_intf_opcode_hosted_network_capable,
};

/// RAII wrapper for a WLAN client handle, so every early return closes it.
struct WlanHandle(HANDLE);

impl WlanHandle {
    fn open() -> Option<Self> {
        let mut negotiated = 0u32;
        let mut handle = HANDLE::default();
        // client version 2 is Vista and later
        // SAFETY: out-pointers to locals.
        let rc = unsafe { WlanOpenHandle(2, None, &mut negotiated, &mut handle) };
        (rc == 0).then_some(Self(handle))
    }
}

impl Drop for WlanHandle {
    fn drop(&mut self) {
        // SAFETY: the handle WlanOpenHandle gave, closed once.
        unsafe { WlanCloseHandle(self.0, None) };
    }
}

/// Ask the WLAN service, per interface, whether its driver can host a network: the `BOOL` that
/// `netsh wlan show drivers` prints as "Hosted network supported", read without the localized
/// string. `None` means the question could not be asked (no WLAN service, no interfaces, an
/// opcode this Windows does not know), not a definite "no": the `netsh` fallback is for that.
pub fn hosted_network_capable() -> Option<bool> {
    let handle = WlanHandle::open()?;
    let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
    // SAFETY: an out-pointer the service fills; freed below.
    if unsafe { WlanEnumInterfaces(handle.0, None, &mut list) } != 0 || list.is_null() {
        return None;
    }
    // no early return past here: everything must reach the free
    let mut answer: Option<bool> = None;
    // SAFETY: `list` is the service's allocation, `dwNumberOfItems` entries long.
    unsafe {
        let count = (*list).dwNumberOfItems as usize;
        for i in 0..count {
            let info = (*list).InterfaceInfo.as_ptr().add(i);
            let mut size = 0u32;
            let mut data: *mut std::ffi::c_void = std::ptr::null_mut();
            let mut value_type = WLAN_OPCODE_VALUE_TYPE::default();
            let rc = WlanQueryInterface(
                handle.0,
                &(*info).InterfaceGuid,
                wlan_intf_opcode_hosted_network_capable,
                None,
                &mut size,
                &mut data,
                Some(&mut value_type),
            );
            // on success the service allocated `data`: free it whatever its size
            if rc != 0 || data.is_null() {
                continue;
            }
            let value = (size >= 4).then(|| *(data as *const i32));
            WlanFreeMemory(data);
            let Some(value) = value else {
                continue;
            };
            let capable = value != 0;
            // one interface that can host is enough
            answer = Some(answer.unwrap_or(false) || capable);
            if capable {
                break;
            }
        }
        WlanFreeMemory(list as *const std::ffi::c_void);
    }
    answer
}

/// Whether the legacy hosted network is running right now, read from the WLAN service
/// (`WLAN_HOSTED_NETWORK_STATE`), not from a `netsh` status line, which is localized.
pub fn hosted_network_active() -> Option<bool> {
    let handle = WlanHandle::open()?;
    let mut status: *mut WLAN_HOSTED_NETWORK_STATUS = std::ptr::null_mut();
    // SAFETY: an out-pointer the service fills; freed below.
    let rc = unsafe { WlanHostedNetworkQueryStatus(handle.0, &mut status, None) };
    if rc != 0 || status.is_null() {
        return None;
    }
    // SAFETY: the service's allocation, read once, then freed.
    let active = unsafe { (*status).HostedNetworkState } == wlan_hosted_network_active;
    unsafe { WlanFreeMemory(status as *const std::ffi::c_void) };
    Some(active)
}

/// Set the legacy hosted network's passphrase through the WLAN service, which takes it in
/// memory: `netsh wlan set hostednetwork key=` would put it on netsh's command line.
pub fn set_legacy_passphrase(passphrase: &str) -> Result<(), String> {
    let key = passphrase_key_bytes(passphrase)?;
    let handle = WlanHandle::open().ok_or("could not open the WLAN service")?;
    let mut reason = WLAN_HOSTED_NETWORK_REASON::default();
    // SAFETY: `handle` is an open WLAN client handle and `key` outlives the call.
    let rc = unsafe { WlanHostedNetworkSetSecondaryKey(handle.0, &key, true, true, Some(&mut reason), None) };
    if rc != 0 {
        return Err(format!(
            "the WLAN service refused the hosted network passphrase (error {rc}, reason {})",
            reason.0
        ));
    }
    Ok(())
}

/// What the WLAN service takes for a passphrase: 8 to 63 printable ASCII characters, followed by
/// the terminating NUL its length counts.
pub fn passphrase_key_bytes(passphrase: &str) -> Result<Vec<u8>, String> {
    crate::validate_passphrase(passphrase).map_err(|e| e.to_string())?;
    let mut key = passphrase.as_bytes().to_vec();
    key.push(0);
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parent and child refuse the same passphrases, so the child never finds out late.
    #[test]
    fn parent_and_child_agree_on_what_a_passphrase_is() {
        for p in ["12345678", "correct horse battery", "tab\there!!", "short", "naive-pass\u{7f}"] {
            assert_eq!(crate::validate_passphrase(p).is_ok(), passphrase_key_bytes(p).is_ok(), "{p:?}");
        }
        assert!(crate::validate_passphrase("tab\there!!").is_err());
    }

    #[test]
    fn only_a_passphrase_the_wlan_service_takes_is_passed_to_it() {
        assert_eq!(passphrase_key_bytes("12345678"), Ok(b"12345678\0".to_vec()));
        assert!(passphrase_key_bytes("1234567").is_err());
        assert!(passphrase_key_bytes(&"a".repeat(64)).is_err());
        assert!(passphrase_key_bytes("naïve-pass").is_err());
    }

    /// The locale-independent legacy probes; needs no elevation.
    #[test]
    #[ignore = "read-only report of the legacy WLAN hosted-network capability; run with --ignored --nocapture"]
    fn report_wlan_hosted_network_capability() {
        println!("WlanQueryInterface(hosted_network_capable) => {:?}", hosted_network_capable());
        println!("WlanHostedNetworkQueryStatus(active) => {:?}", hosted_network_active());
    }
}
