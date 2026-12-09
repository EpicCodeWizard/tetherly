//! `--mf-gpu` building block: a slotted NV12 texture written from CUDA, read through D3D11.

use gpu_nvidia::interop::{DeviceBuffer, Imported};
use gpu_nvidia::nvdec::{self, CUDA_SUCCESS};
use windows_mic as windows;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCWSTR};

const SLOTS: u32 = 3;

fn frame_bytes(w: usize, h: usize, seed: usize) -> Vec<u8> {
    (0..w * h * 3 / 2)
        .map(|i| ((i ^ seed.wrapping_mul(0x9E37)).wrapping_mul(2654435761) >> 13) as u8)
        .collect()
}

unsafe fn slots_round_trip(
    gpu: &gpu_nvidia::Gpu,
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    w: u32,
    h: u32,
    tag: &str,
) -> Result<(), String> {
    unsafe {
        let stride = (h + 63) & !63;
        let td = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: stride * SLOTS,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0
                | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
        };
        let mut t = None;
        dev.CreateTexture2D(&td, None, Some(&mut t))
            .map_err(|e| e.to_string())?;
        let t = t.unwrap();
        let km: IDXGIKeyedMutex = t.cast().map_err(|e| e.to_string())?;
        let name = format!(r"Local\CamGpuImportTest.{}.{tag}", std::process::id());
        let wn = camera_windows::ipc::names::wide(&name);
        let nt = t
            .cast::<IDXGIResource1>()
            .and_then(|r| {
                r.CreateSharedHandle(
                    None,
                    DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                    PCWSTR(wn.as_ptr()),
                )
            })
            .map_err(|e| e.to_string())?;
        let imp = Imported::open(&name, w, stride * SLOTS)?;
        let (wu, hu) = (w as usize, h as usize);
        let pu = (wu + 511) & !511;
        let buf = DeviceBuffer::new(pu * hu * 3 / 2)?;
        let d = buf.ptr();
        let stream = gpu.stream(gpu_nvidia::StreamPriority::Default)?;
        let s = stream.raw();
        let sd = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            Height: h,
            ..td
        };
        let mut st = None;
        dev.CreateTexture2D(&sd, None, Some(&mut st))
            .map_err(|e| e.to_string())?;
        let st = st.unwrap();
        let mut errs = String::new();
        for round in 0..2 * SLOTS as usize {
            let slot = round as u32 % SLOTS;
            let frame = frame_bytes(wu, hu, round);
            let mut pitched = vec![0u8; pu * hu * 3 / 2];
            for y in 0..hu * 3 / 2 {
                pitched[y * pu..y * pu + wu].copy_from_slice(&frame[y * wu..y * wu + wu]);
            }
            buf.upload(&pitched, &stream);
            let mut r = imp.lock(s);
            if r == CUDA_SUCCESS {
                r = imp.copy_from(d, pu as u32, w, h, slot * stride, s);
            }
            if r == CUDA_SUCCESS {
                r = imp.unlock(s);
            }
            stream.synchronize();
            if r != CUDA_SUCCESS {
                return Err(format!("copy into the texture: {}", nvdec::error_text(r)));
            }
            if (Interface::vtable(&km).AcquireSync)(Interface::as_raw(&km), 0, 1000).0 != 0 {
                return Err("AcquireSync(0) timed out".into());
            }
            let top = slot * stride;
            let bx = D3D11_BOX {
                left: 0,
                top,
                front: 0,
                right: w,
                bottom: top + h,
                back: 1,
            };
            ctx.CopySubresourceRegion(&st, 0, 0, 0, 0, &t, 0, Some(&bx));
            let _ = km.ReleaseSync(0);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))
                .map_err(|e| e.to_string())?;
            let p = m.pData as *const u8;
            let pitch = m.RowPitch as usize;
            let (mut bad_y, mut bad_uv) = (0, 0);
            for y in 0..hu * 3 / 2 {
                let row = std::slice::from_raw_parts(p.add(y * pitch), wu);
                let n = row
                    .iter()
                    .zip(&frame[y * wu..y * wu + wu])
                    .filter(|(a, b)| a != b)
                    .count();
                if y < hu { bad_y += n } else { bad_uv += n }
            }
            ctx.Unmap(&st, 0);
            if bad_y + bad_uv != 0 {
                errs += &format!(
                    "{tag} round {round} slot {slot}: Y {bad_y} bytes differ, UV {bad_uv}; "
                );
            }
        }
        drop(buf);
        drop(stream);
        drop(imp);
        let _ = windows::Win32::Foundation::CloseHandle(nt);
        if errs.is_empty() { Ok(()) } else { Err(errs) }
    }
}

#[test]
fn cuda_writes_slots_of_a_shared_nv12_texture() {
    let Some(luid) = camera_windows::mf_gpu::device_luid(0) else {
        eprintln!("no CUDA interop: skipped");
        return;
    };
    unsafe {
        let f: IDXGIFactory1 = CreateDXGIFactory1().unwrap();
        let mut adapter = None;
        let mut i = 0;
        while let Ok(a) = f.EnumAdapters1(i) {
            i += 1;
            let d = a.GetDesc1().unwrap();
            if (d.AdapterLuid.LowPart as u64 | ((d.AdapterLuid.HighPart as u32 as u64) << 32))
                == luid
            {
                adapter = Some(a);
            }
        }
        let adapter = adapter.expect("DXGI adapter with the CUDA LUID");
        // the shared context, blocking sync, current on this thread for the test
        let gpu = gpu_nvidia::Gpu::acquire(&Default::default()).expect("CUDA context");
        let _cur = gpu.push();
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .unwrap();
        let (dev, ctx) = (dev.unwrap(), ctx.unwrap());
        let mut errs = Vec::new();
        for (w, h, tag) in [(1920, 1080, "1080"), (1280, 720, "720")] {
            if let Err(e) = slots_round_trip(&gpu, &dev, &ctx, w, h, tag) {
                errs.push(e);
            }
        }
        assert!(errs.is_empty(), "{errs:#?}");
    }
}
