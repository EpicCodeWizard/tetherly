//! Direct3D 11 helpers for the presenter: the device on a given adapter, COM borrowing, hashing.

use logging::hr::short as hr_text;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

/// Borrow a COM pointer as `Option<T>` without AddRef/Release (no refcount traffic per frame).
#[inline]
pub fn borrowed<T: Interface>(t: &T) -> ManuallyDrop<Option<T>> {
    unsafe { std::mem::transmute_copy(t) }
}

/// Fast 64-bit hash for the decoder parity check (not cryptographic).
pub fn hash_bytes(b: &[u8]) -> u64 {
    let mut h = 0x9E37_79B9_7F4A_7C15u64 ^ b.len() as u64;
    let mut it = b.chunks_exact(8);
    for c in &mut it {
        let v = u64::from_le_bytes(c.try_into().unwrap());
        h = (h ^ v).wrapping_mul(0xFF51_AFD7_ED55_8CCD).rotate_left(29);
    }
    for &x in it.remainder() {
        h = (h ^ x as u64).wrapping_mul(0xC4CE_B9FE_1A85_EC53);
    }
    h ^ (h >> 33)
}

/// A BGRA device for window chrome drawn with Direct2D: the default hardware adapter, else WARP
/// (the CPU). True when it is WARP.
pub fn create_ui_device() -> Result<(ID3D11Device, bool), String> {
    let mut last = String::new();
    for (driver, warp) in [(D3D_DRIVER_TYPE_HARDWARE, false), (D3D_DRIVER_TYPE_WARP, true)] {
        let mut d: Option<ID3D11Device> = None;
        let r = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d),
                None,
                None,
            )
        };
        match (r, d) {
            (Ok(()), Some(d)) => return Ok((d, warp)),
            (Err(e), _) => last = hr_text(e.code()),
            _ => last = "no device".into(),
        }
    }
    Err(format!("D3D11CreateDevice for the window failed: {last}"))
}

/// factory, device, context, tearing supported, description, flush after each present.
/// Needs Windows 10 1703 (ID3D11Device5 / ID3D11DeviceContext4: shared fences); the factory
/// and adapter calls work from 1507.
pub type DeviceParts = (
    IDXGIFactory2,
    ID3D11Device5,
    ID3D11DeviceContext4,
    bool,
    String,
    bool,
);

/// The DXGI factory and a D3D11 device on the adapter with `luid` (the decoding GPU's).
pub fn create_device(luid: LUID) -> Result<DeviceParts, String> {
    unsafe {
        let f1: IDXGIFactory1 = CreateDXGIFactory1().map_err(|_| "CreateDXGIFactory1 failed".to_string())?;
        let factory: IDXGIFactory2 = f1.cast().map_err(|_| "IDXGIFactory2 unavailable".to_string())?;
        // EnumAdapterByLuid needs IDXGIFactory4: walk the list instead
        let mut found = None;
        let mut i = 0;
        while let Ok(a) = f1.EnumAdapters1(i) {
            i += 1;
            if a.GetDesc1().is_ok_and(|d| d.AdapterLuid.LowPart == luid.LowPart && d.AdapterLuid.HighPart == luid.HighPart) {
                found = Some(a);
                break;
            }
        }
        let adapter: IDXGIAdapter1 = found.ok_or_else(|| "no DXGI adapter matches the decoding device's LUID".to_string())?;
        let ad = adapter.GetDesc1().unwrap_or_default();
        let fl = [
            D3D_FEATURE_LEVEL_12_1,
            D3D_FEATURE_LEVEL_12_0,
            D3D_FEATURE_LEVEL_11_1,
        ];
        let mut flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        // A/B knob: submit command buffers on our thread instead of the driver's worker
        if std::env::var_os("VS_D3D_NO_THREAD_OPT").is_some() {
            flags |= D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS;
        }
        let flush = std::env::var_os("VS_D3D_FLUSH").is_some_and(|v| !v.is_empty());
        let mut d0: Option<ID3D11Device> = None;
        let mut c0: Option<ID3D11DeviceContext> = None;
        let r = D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            flags,
            Some(&fl),
            D3D11_SDK_VERSION,
            Some(&mut d0),
            None,
            Some(&mut c0),
        );
        let fail = |hr: windows::core::HRESULT| {
            format!(
                "D3D11CreateDevice on the CUDA adapter failed: {}",
                hr_text(hr)
            )
        };
        r.map_err(|e| fail(e.code()))?;
        let d0 = d0.ok_or_else(|| fail(E_FAIL))?;
        let old = "ID3D11Device5 / ID3D11DeviceContext4 unavailable: the presenter needs Windows 10 1703 or later";
        let dev: ID3D11Device5 = d0.cast().map_err(|_| old.to_string())?;
        let ctx: ID3D11DeviceContext4 = c0
            .ok_or_else(|| fail(E_FAIL))?
            .cast()
            .map_err(|_| old.to_string())?;
        let dxgi_dev: IDXGIDevice1 = d0.cast().map_err(|e| fail(e.code()))?;
        let _ = dxgi_dev.SetMaximumFrameLatency(1);
        let gp = dxgi_dev.SetGPUThreadPriority(7);
        // IDXGIFactory5 (1607 with a WDDM 2.1 driver): tearing; without it, none
        let mut tear = windows::core::BOOL(0);
        if let Ok(f5) = f1.cast::<IDXGIFactory5>() {
            let _ = f5.CheckFeatureSupport(
                DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                &mut tear as *mut _ as *mut c_void,
                std::mem::size_of::<windows::core::BOOL>() as u32,
            );
        }
        let tearing = tear.as_bool();
        // on hybrid laptops the panel is often on the iGPU, making every present a cross-adapter copy
        let mut outputs = String::new();
        let mut i = 0;
        while let Ok(out) = adapter.EnumOutputs(i) {
            if let Ok(od) = out.GetDesc() {
                if !outputs.is_empty() {
                    outputs += ", ";
                }
                outputs += String::from_utf16_lossy(&od.DeviceName).trim_end_matches('\0');
            }
            i += 1;
        }
        let name = String::from_utf16_lossy(&ad.Description)
            .trim_end_matches('\0')
            .to_string();
        let desc = format!(
            "D3D11 on {} (LUID match), FL {:x}, GPU thread priority {}, tearing {}, outputs on this adapter: {}",
            name,
            dev.GetFeatureLevel().0,
            if gp.is_ok() { "7" } else { "unchanged" },
            if tearing { "supported" } else { "UNSUPPORTED" },
            if outputs.is_empty() {
                "NONE (display is on another GPU: cross-adapter present)"
            } else {
                &outputs
            }
        );
        Ok((factory, dev, ctx, tearing, desc, flush))
    }
}
