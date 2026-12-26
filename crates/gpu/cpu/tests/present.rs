//! The NV12 upload lands bit-exact in the texture (read back through a staging copy), on WARP
//! (always there) and on the hardware adapter.
#![cfg(windows)]

use gpu_cpu::present::Nv12Uploader;
use gpu_cpu::Planes;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

fn roundtrip(dt: D3D_DRIVER_TYPE) {
    let (mut dev, mut ctx) = (None, None);
    if unsafe { D3D11CreateDevice(None, dt, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx)) }.is_err() {
        eprintln!("{dt:?}: no device, skipped");
        return;
    }
    let (dev, ctx) = (dev.unwrap(), ctx.unwrap());
    let (w, h) = (1920usize, 1080usize);
    let y: Vec<u8> = (0..w * h).map(|i| (i * 7 % 253) as u8).collect();
    let u: Vec<u8> = (0..w * h / 4).map(|i| (i * 11 % 251) as u8).collect();
    let v: Vec<u8> = (0..w * h / 4).map(|i| (i * 13 % 241) as u8).collect();
    let p = Planes { y: &y, u: &u, v: &v, stride_y: w, stride_u: w / 2, stride_v: w / 2, width: w as u32, height: h as u32 };
    let mut up = Nv12Uploader::new(&dev, w as u32, h as u32, 2).unwrap();
    let tex = up.upload(&ctx, &p).unwrap().tex.clone();
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut d) };
    d.Usage = D3D11_USAGE_STAGING;
    d.BindFlags = 0;
    d.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    assert_eq!(d.Format, DXGI_FORMAT_NV12);
    let mut st = None;
    unsafe { dev.CreateTexture2D(&d, None, Some(&mut st)) }.unwrap();
    let st = st.unwrap();
    unsafe { ctx.CopyResource(&st, &tex) };
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)) }.unwrap();
    let pitch = m.RowPitch as usize;
    let b = unsafe { std::slice::from_raw_parts(m.pData as *const u8, pitch * h * 3 / 2) };
    for r in 0..h {
        assert_eq!(&b[r * pitch..r * pitch + w], &y[r * w..(r + 1) * w], "{dt:?} luma row {r}");
    }
    for r in 0..h / 2 {
        let row = &b[pitch * h + r * pitch..];
        for x in 0..w / 2 {
            assert_eq!((row[2 * x], row[2 * x + 1]), (u[r * w / 2 + x], v[r * w / 2 + x]), "{dt:?} chroma ({x},{r})");
        }
    }
    unsafe { ctx.Unmap(&st, 0) };
}

#[test]
fn upload_is_exact_on_warp() {
    roundtrip(D3D_DRIVER_TYPE_WARP);
}

#[test]
fn upload_is_exact_on_hardware() {
    roundtrip(D3D_DRIVER_TYPE_HARDWARE);
}
