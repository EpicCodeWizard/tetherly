//! CPU-decoded pictures into D3D11 NV12 textures the presenter samples like decoder output
//! (R8 view = luma, R8G8 view = chroma, the same pixel shader and colour constants).
//!
//! Dynamic textures, `Map(WRITE_DISCARD)`: the I420 to NV12 interleave writes straight into
//! the driver's upload memory, so a picture is touched once on its way to the GPU. A small ring
//! keeps a texture the GPU may still be reading from being handed out again too early (DISCARD
//! renames anyway; the ring keeps SRVs stable per slot).
//!
//! Works on any adapter including WARP. Call from the thread that owns the immediate context
//! (or inside the device's multithread lock).

use crate::decode::Planes;
use windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

pub struct Slot {
    pub tex: ID3D11Texture2D,
    /// R8_UNORM view of the luma plane.
    pub luma: ID3D11ShaderResourceView,
    /// R8G8_UNORM view of the chroma plane.
    pub chroma: ID3D11ShaderResourceView,
}

pub struct Nv12Uploader {
    dev: ID3D11Device,
    slots: Vec<Slot>,
    next: usize,
    pub width: u32,
    pub height: u32,
}

fn srv(dev: &ID3D11Device, tex: &ID3D11Texture2D, f: DXGI_FORMAT) -> Result<ID3D11ShaderResourceView, String> {
    let d = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: f,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1 },
        },
    };
    let mut v = None;
    unsafe { dev.CreateShaderResourceView(tex, Some(&d), Some(&mut v)) }
        .map_err(|e| format!("CreateShaderResourceView({f:?}): {e}"))?;
    v.ok_or_else(|| "CreateShaderResourceView returned nothing".into())
}

impl Nv12Uploader {
    /// `count` textures of `width` x `height` (rounded up to even).
    pub fn new(dev: &ID3D11Device, width: u32, height: u32, count: usize) -> Result<Self, String> {
        let (w, h) = ((width + 1) & !1, (height + 1) & !1);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
        };
        let mut slots = Vec::with_capacity(count.max(1));
        for _ in 0..count.max(1) {
            let mut t = None;
            unsafe { dev.CreateTexture2D(&desc, None, Some(&mut t)) }
                .map_err(|e| format!("dynamic NV12 texture {w}x{h}: {e}"))?;
            let tex = t.ok_or("CreateTexture2D returned nothing")?;
            let luma = srv(dev, &tex, DXGI_FORMAT_R8_UNORM)?;
            let chroma = srv(dev, &tex, DXGI_FORMAT_R8G8_UNORM)?;
            slots.push(Slot { tex, luma, chroma });
        }
        Ok(Nv12Uploader { dev: dev.clone(), slots, next: 0, width: w, height: h })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.dev
    }

    /// Writes the picture into the next texture and returns it. The picture must fit (a new
    /// size needs a new uploader); a smaller one leaves the rest of the texture undefined.
    pub fn upload(&mut self, ctx: &ID3D11DeviceContext, p: &Planes) -> Result<&Slot, String> {
        if p.width > self.width || p.height > self.height {
            return Err(format!("{}x{} picture into {}x{} textures", p.width, p.height, self.width, self.height));
        }
        let i = self.next;
        self.next = (i + 1) % self.slots.len();
        let s = &self.slots[i];
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { ctx.Map(&s.tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m)) }
            .map_err(|e| format!("Map NV12: {e}"))?;
        let pitch = m.RowPitch as usize;
        // NV12 subresource 0: luma rows, then chroma rows at pitch * height
        let total = pitch * self.height as usize * 3 / 2;
        let buf = unsafe { std::slice::from_raw_parts_mut(m.pData as *mut u8, total) };
        let (y, uv) = buf.split_at_mut(pitch * self.height as usize);
        crate::color::i420_to_nv12(p, y, pitch, uv, pitch);
        unsafe { ctx.Unmap(&s.tex, 0) };
        Ok(s)
    }
}
