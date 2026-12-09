//! Paired Hands-Free phones from `Windows.ApplicationModel.Calls`. The PhoneLine call engine
//! (which put call audio on the PC) is gone: call control is RFCOMM-AT ([`super::bthf`]).

use windows::ApplicationModel::Calls::PhoneLineTransportDevice;
use windows::Devices::Enumeration::DeviceInformation;

use super::winrt::{block_op, ensure_mta, fmt_err};

type S<T> = Result<T, String>;

fn e<T>(ctx: &str, r: windows_core::Result<T>) -> S<T> {
    r.map_err(|err| fmt_err(ctx, &err))
}

/// Paired Hands-Free phones as (device id, name).
pub fn list_transport_devices() -> S<Vec<(String, String)>> {
    ensure_mta();
    let selector = e(
        "GetDeviceSelector",
        PhoneLineTransportDevice::GetDeviceSelector(),
    )?;
    let collection = e(
        "FindAllAsync",
        block_op(e(
            "FindAllAsyncAqsFilter",
            DeviceInformation::FindAllAsyncAqsFilter(&selector),
        )?),
    )?;
    let mut out = Vec::new();
    let n = e("Size", collection.Size())?;
    for i in 0..n {
        let d = e("GetAt", collection.GetAt(i))?;
        let id = e("Id", d.Id())?.to_string();
        let name = e("Name", d.Name())?.to_string();
        out.push((id, name));
    }
    Ok(out)
}
