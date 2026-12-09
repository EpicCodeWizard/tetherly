//! gpu-general as a `gpu_core` backend: Direct3D 11 (DXVA video decode, shader colour
//! conversion and scaling) on any GPU. Its decoder is used directly ([`crate::d3d_decoder`]);
//! there is no shared device to open (`gpu::open_host` builds a readback device over it).

use gpu_core::{Backend, BackendInfo, Job, Kind};
use std::sync::OnceLock;

pub static BACKEND: D3d11Backend = D3d11Backend;

static INFO: BackendInfo = BackendInfo { id: "d3d11", name: "Direct3D 11", kind: Kind::AnyGpu };

pub struct D3d11Backend;

/// What the hardware adapters can decode through DXVA (the first adapter that can).
struct Caps {
    device: Result<(), String>,
    h264: Result<(), String>,
    hevc: Result<(), String>,
}

/// A real D3D11 device per hardware adapter, its DXVA profiles and NV12 output; probed once.
fn caps() -> &'static Caps {
    static CAPS: OnceLock<Caps> = OnceLock::new();
    CAPS.get_or_init(probe_caps)
}

fn probe_caps() -> Caps {
    use windows::core::{Interface, GUID};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
    use windows::Win32::Graphics::Dxgi::*;

    let none = |e: &str| Caps { device: Err(e.into()), h264: Err(e.into()), hevc: Err(e.into()) };
    let Ok(f) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else { return none("DXGI unavailable") };
    let mut c = none("no hardware Direct3D 11 adapter");
    let profile = |v: &ID3D11VideoDevice, g: &GUID, name: &str| -> Result<(), String> {
        let n = unsafe { v.GetVideoDecoderProfileCount() };
        if !(0..n).any(|i| unsafe { v.GetVideoDecoderProfile(i) }.is_ok_and(|p| p == *g)) {
            return Err(format!("no DXVA {name} decoder"));
        }
        if !unsafe { v.CheckVideoDecoderFormat(g, DXGI_FORMAT_NV12) }.is_ok_and(|b| b.as_bool()) {
            return Err(format!("the DXVA {name} decoder cannot output NV12"));
        }
        Ok(())
    };
    let mut i = 0;
    while let Ok(a) = unsafe { f.EnumAdapters1(i) } {
        i += 1;
        let Ok(d) = (unsafe { a.GetDesc1() }) else { continue };
        if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut dev: Option<ID3D11Device> = None;
        let r = unsafe {
            D3D11CreateDevice(
                &a,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            )
        };
        let Some(dev) = dev.filter(|_| r.is_ok()) else {
            if c.device.is_err() {
                c.device = Err(format!("no D3D11 device: {}", r.err().map(|e| e.message()).unwrap_or_default()));
            }
            continue;
        };
        c.device = Ok(());
        let Ok(v) = dev.cast::<ID3D11VideoDevice>() else {
            c.h264 = c.h264.and(Err("the D3D11 device has no video decode interface".into()));
            continue;
        };
        if c.h264.is_err() {
            c.h264 = profile(&v, &D3D11_DECODER_PROFILE_H264_VLD_NOFGT, "H.264");
        }
        if c.hevc.is_err() {
            c.hevc = profile(&v, &D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, "HEVC");
        }
    }
    if let Err(e) = &c.device {
        c.h264 = Err(e.clone());
        c.hevc = Err(e.clone());
    }
    c
}

impl Backend for D3d11Backend {
    fn info(&self) -> &'static BackendInfo {
        &INFO
    }

    fn probe(&self) -> Result<(), String> {
        caps().device.clone()
    }

    fn can(&self, job: Job) -> Result<(), String> {
        let c = caps();
        match job {
            // H.264 through DXVA with h264-config's parser
            Job::H264Decode => c.h264.clone(),
            // the profile alone is not a path: there is no HEVC parser for DXVA here yet
            Job::HevcDecode => Err(match &c.hevc {
                Ok(()) => "Direct3D 11: HEVC decode is not wired (the GPU has the DXVA profile)".into(),
                Err(e) => format!("Direct3D 11: {e}"),
            }),
            Job::ColorConvert | Job::Scale => c.device.clone(),
            _ => Err(gpu_core::unsupported(INFO.name, job.name())),
        }
    }
}
