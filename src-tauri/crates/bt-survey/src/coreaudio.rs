//! Core Audio reads for the A2DP test: endpoints in every state with their property values,
//! peak meters, audio sessions on an endpoint, and a short shared-mode capture. WAVEFORMATEX
//! decoding is pure and tested.

use crate::util::{le16, le32, Fail, R};
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, EDataFlow, IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE,
    DEVICE_STATEMASK_ALL,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

pub fn state_name(s: u32) -> &'static str {
    match s {
        1 => "ACTIVE",
        2 => "DISABLED",
        4 => "NOTPRESENT",
        8 => "UNPLUGGED",
        _ => "unknown",
    }
}

/// WAVEFORMATEX or WAVEFORMATEXTENSIBLE bytes as text.
pub fn waveformat_text(b: &[u8]) -> String {
    if b.len() < 16 {
        return format!("short format blob ({} B)", b.len());
    }
    let tag = le16(b, 0).unwrap();
    let ch = le16(b, 2).unwrap();
    let rate = le32(b, 4).unwrap();
    let avg = le32(b, 8).unwrap();
    let align = le16(b, 12).unwrap();
    let bits = le16(b, 14).unwrap();
    let mut s = format!(
        "tag 0x{tag:04X} ({}) {ch} ch {rate} Hz {bits} bit, {avg} B/s, align {align}",
        match tag {
            1 => "PCM",
            3 => "IEEE float",
            0xFFFE => "EXTENSIBLE",
            _ => "other",
        }
    );
    if tag == 0xFFFE && b.len() >= 40 {
        let valid = le16(b, 18).unwrap();
        let mask = le32(b, 20).unwrap();
        let sub = GUID::from_values(le32(b, 24).unwrap(), le16(b, 28).unwrap(), le16(b, 30).unwrap(), b[32..40].try_into().unwrap());
        let subname = match sub.data1 {
            1 => "PCM",
            3 => "IEEE float",
            _ => "other",
        };
        s.push_str(&format!(", valid bits {valid}, channel mask 0x{mask:X}, subformat {subname} {{{sub:?}}}"));
    }
    s
}

pub fn is_float(b: &[u8]) -> bool {
    match le16(b, 0) {
        Some(3) => true,
        Some(0xFFFE) => le32(b, 24) == Some(3),
        _ => false,
    }
}

pub fn key(fmtid: u128, pid: u32) -> PROPERTYKEY {
    PROPERTYKEY { fmtid: GUID::from_u128(fmtid), pid }
}

pub const FRIENDLY: (u128, u32) = (0xa45c254e_df1c_4efd_8020_67d146a850e0, 14);
pub const IF_FRIENDLY: (u128, u32) = (0xb3f8fa53_0004_438e_9003_51a46e139bfc, 6);
pub const IF_PATH: (u128, u32) = (0xb3f8fa53_0004_438e_9003_51a46e139bfc, 2);
pub const DEVICE_FORMAT: (u128, u32) = (0xf19f064d_082c_4e27_bc73_6882a1bb8e4c, 0);
pub const OEM_FORMAT: (u128, u32) = (0xe4870e26_3cc5_4cd2_ba46_ca0a9a70ed04, 0);
pub const OEM_PERIOD: (u128, u32) = (0xe4870e26_3cc5_4cd2_ba46_ca0a9a70ed04, 1);
pub const HIDE_FLAG: (u128, u32) = (0x9c119480_ddc2_4954_a150_5bd240d454ad, 6);
pub const KS_PATH: (u128, u32) = (0x233164c8_1b2c_4c7d_bc68_b671687a2567, 1);

pub enum Val {
    Empty,
    Text(String),
    Blob(Vec<u8>),
    Bool(bool),
    U32(u32),
    Other(u16),
}

impl Val {
    pub fn text(&self) -> String {
        match self {
            Val::Empty => "absent".into(),
            Val::Text(s) => format!("{s:?}"),
            Val::Blob(b) => format!("blob {}", crate::util::hex(b)),
            Val::Bool(b) => format!("bool {b}"),
            Val::U32(v) => format!("uint32 {v}"),
            Val::Other(vt) => format!("VARTYPE {vt}"),
        }
    }
}

pub fn prop(store: &IPropertyStore, k: (u128, u32)) -> Val {
    unsafe {
        let pk = key(k.0, k.1);
        let Ok(mut pv): windows_core::Result<PROPVARIANT> = store.GetValue(&pk) else { return Val::Empty };
        let inner = &pv.Anonymous.Anonymous;
        let vt = inner.vt.0;
        let v = match vt {
            0 => Val::Empty,
            31 => Val::Text(inner.Anonymous.pwszVal.to_string().unwrap_or_default()),
            65 => {
                let bl = inner.Anonymous.blob;
                if bl.pBlobData.is_null() {
                    Val::Blob(vec![])
                } else {
                    Val::Blob(std::slice::from_raw_parts(bl.pBlobData, bl.cbSize as usize).to_vec())
                }
            }
            11 => Val::Bool(inner.Anonymous.boolVal.0 != 0),
            19 => Val::U32(inner.Anonymous.ulVal),
            x => Val::Other(x),
        };
        let _ = PropVariantClear(&mut pv);
        v
    }
}

pub struct Endpoint {
    pub dev: IMMDevice,
    pub id: String,
    pub state: u32,
    pub name: String,
    pub store: Option<IPropertyStore>,
}

pub fn enumerator() -> R<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| Fail::hr_ctx("CoCreateInstance(MMDeviceEnumerator)", &e))
}

fn endpoint(dev: IMMDevice) -> Endpoint {
    unsafe {
        let id = dev
            .GetId()
            .map(|p| {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            })
            .unwrap_or_default();
        let state = dev.GetState().map(|s| s.0).unwrap_or(0);
        let store = dev.OpenPropertyStore(STGM_READ).ok();
        let name = store.as_ref().map(|s| match prop(s, FRIENDLY) {
            Val::Text(t) => t,
            _ => String::new(),
        });
        Endpoint { dev, id, state, name: name.unwrap_or_default(), store }
    }
}

pub fn endpoints(capture: bool) -> R<Vec<Endpoint>> {
    let e = enumerator()?;
    let flow: EDataFlow = if capture { eCapture } else { eRender };
    unsafe {
        let coll = e.EnumAudioEndpoints(flow, DEVICE_STATE(DEVICE_STATEMASK_ALL)).map_err(|e| Fail::hr_ctx("EnumAudioEndpoints", &e))?;
        let n = coll.GetCount().map_err(|e| Fail::hr_ctx("GetCount", &e))?;
        Ok((0..n).filter_map(|i| coll.Item(i).ok()).map(endpoint).collect())
    }
}

pub fn by_id(id: &str) -> R<Endpoint> {
    let e = enumerator()?;
    let w: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe { e.GetDevice(windows::core::PCWSTR(w.as_ptr())) }.map(endpoint).map_err(|e| Fail::hr_ctx("IMMDeviceEnumerator::GetDevice", &e))
}

pub fn default_render() -> R<Endpoint> {
    let e = enumerator()?;
    unsafe { e.GetDefaultAudioEndpoint(eRender, eConsole) }.map(endpoint).map_err(|e| Fail::hr_ctx("GetDefaultAudioEndpoint(eRender, eConsole)", &e))
}

pub fn meter(dev: &IMMDevice) -> R<IAudioMeterInformation> {
    unsafe { dev.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None) }.map_err(|e| Fail::hr_ctx("Activate(IAudioMeterInformation)", &e))
}

/// Overall peak and per-channel peaks.
pub fn peaks(m: &IAudioMeterInformation) -> R<(f32, Vec<f32>)> {
    unsafe {
        let p = m.GetPeakValue().map_err(|e| Fail::hr_ctx("GetPeakValue", &e))?;
        let n = m.GetMeteringChannelCount().unwrap_or(0) as usize;
        let mut v = vec![0f32; n];
        if n > 0 {
            let _ = m.GetChannelsPeakValues(&mut v);
        }
        Ok((p, v))
    }
}

pub fn dbfs(p: f32) -> f32 {
    if p <= 0.0 {
        -120.0
    } else {
        20.0 * p.log10()
    }
}

pub struct Session {
    pub pid: u32,
    pub ident: String,
    pub instance: String,
    pub name: String,
    pub icon: String,
    pub state: i32,
    pub system: bool,
    pub meter: Option<IAudioMeterInformation>,
}

fn pw(p: windows_core::Result<windows_core::PWSTR>) -> String {
    match p {
        Ok(p) if !p.is_null() => unsafe {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        },
        _ => String::new(),
    }
}

pub fn sessions(dev: &IMMDevice) -> R<Vec<Session>> {
    unsafe {
        let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None).map_err(|e| Fail::hr_ctx("Activate(IAudioSessionManager2)", &e))?;
        let en = mgr.GetSessionEnumerator().map_err(|e| Fail::hr_ctx("GetSessionEnumerator", &e))?;
        let n = en.GetCount().unwrap_or(0);
        let mut out = Vec::new();
        for i in 0..n {
            let Ok(c) = en.GetSession(i) else { continue };
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
            out.push(Session {
                pid: c2.GetProcessId().unwrap_or(0),
                ident: pw(c2.GetSessionIdentifier()),
                instance: pw(c2.GetSessionInstanceIdentifier()),
                name: pw(c2.GetDisplayName()),
                icon: pw(c2.GetIconPath()),
                state: c2.GetState().map(|s| s.0).unwrap_or(-1),
                system: c2.IsSystemSoundsSession().0 == 0,
                meter: c.cast::<IAudioMeterInformation>().ok(),
            });
        }
        Ok(out)
    }
}

pub fn session_state_name(s: i32) -> &'static str {
    match s {
        0 => "Inactive",
        1 => "Active",
        2 => "Expired",
        _ => "unknown",
    }
}

/// Per-second capture statistics.
#[derive(Default, Debug, Clone)]
pub struct CapStats {
    pub frames: u64,
    pub peak: f32,
    pub sum_sq: f64,
    pub samples: u64,
    pub discontinuities: u32,
    pub silent: u32,
}

/// Shared-mode capture on the endpoint for `secs`, calling `each_second` with the stats.
pub fn capture(id: &str, secs: u64, mut each_second: impl FnMut(&str, &CapStats)) -> R<String> {
    use windows::Win32::Media::Audio::{IAudioCaptureClient, IAudioClient, AUDCLNT_SHAREMODE_SHARED};
    let ep = by_id(id)?;
    unsafe {
        let client: IAudioClient = ep.dev.Activate(CLSCTX_ALL, None).map_err(|e| Fail::hr_ctx("Activate(IAudioClient)", &e))?;
        let fmt = client.GetMixFormat().map_err(|e| Fail::hr_ctx("GetMixFormat", &e))?;
        let fsize = std::mem::size_of::<windows::Win32::Media::Audio::WAVEFORMATEX>() + (*fmt).cbSize as usize;
        let fbytes = std::slice::from_raw_parts(fmt as *const u8, fsize).to_vec();
        let ch = (*fmt).nChannels as usize;
        let bits = (*fmt).wBitsPerSample;
        let float = is_float(&fbytes);
        let r = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 2_000_000, 0, fmt, None);
        CoTaskMemFree(Some(fmt as *const _));
        r.map_err(|e| Fail::hr_ctx("IAudioClient::Initialize(shared, 200 ms)", &e))?;
        let cap: IAudioCaptureClient = client.GetService().map_err(|e| Fail::hr_ctx("GetService(IAudioCaptureClient)", &e))?;
        client.Start().map_err(|e| Fail::hr_ctx("IAudioClient::Start", &e))?;
        let t0 = std::time::Instant::now();
        let mut st = CapStats::default();
        let mut last_s = 0u64;
        while t0.elapsed().as_secs() < secs {
            std::thread::sleep(std::time::Duration::from_millis(10));
            loop {
                let n = cap.GetNextPacketSize().unwrap_or(0);
                if n == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                if let Err(e) = cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None) {
                    let _ = client.Stop();
                    return Err(Fail::hr_ctx("IAudioCaptureClient::GetBuffer", &e));
                }
                st.frames += frames as u64;
                if flags & 1 != 0 {
                    st.discontinuities += 1;
                }
                if flags & 2 != 0 {
                    st.silent += 1;
                } else if !data.is_null() {
                    let n = frames as usize * ch;
                    if float && bits == 32 {
                        for &x in std::slice::from_raw_parts(data as *const f32, n) {
                            st.peak = st.peak.max(x.abs());
                            st.sum_sq += (x as f64) * (x as f64);
                        }
                    } else if bits == 16 {
                        for &x in std::slice::from_raw_parts(data as *const i16, n) {
                            let f = x as f32 / 32768.0;
                            st.peak = st.peak.max(f.abs());
                            st.sum_sq += (f as f64) * (f as f64);
                        }
                    }
                    st.samples += n as u64;
                }
                let _ = cap.ReleaseBuffer(frames);
            }
            let s = t0.elapsed().as_secs();
            if s != last_s {
                last_s = s;
                each_second(&waveformat_text(&fbytes), &st);
                st = CapStats::default();
            }
        }
        let _ = client.Stop();
        Ok(waveformat_text(&fbytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensible_pcm_from_the_note() {
        // FE FF 02 00 44 AC 00 00 10 B1 02 00 04 00 10 00 16 00 10 00 03 00 00 00 + KSDATAFORMAT_SUBTYPE_PCM
        let mut b = crate::util::parse_hex("FE FF 02 00 44 AC 00 00 10 B1 02 00 04 00 10 00 16 00 10 00 03 00 00 00").unwrap();
        b.extend([0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
        let s = waveformat_text(&b);
        assert!(s.contains("2 ch 44100 Hz 16 bit") && s.contains("channel mask 0x3") && s.contains("subformat PCM"), "{s}");
        assert!(!is_float(&b));
        let mut f = b.clone();
        f[24] = 3;
        assert!(is_float(&f));
        assert_eq!(state_name(4), "NOTPRESENT");
        assert!((dbfs(1.0)).abs() < 0.001);
        assert_eq!(dbfs(0.0), -120.0);
    }
}
