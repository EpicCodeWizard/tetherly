//! Direct3D 11 video decode into an NV12 texture array on the presenter's device. Decode and
//! draw of a slice share the device's multithread lock, so a draw precedes any reuse.

use logging::hr::short as hr_text;
use logging::qpc::{qpc, ticks_to_us};
use h264_config::params::{DxvaPicParamsH264, DxvaQmatrixH264, DxvaSliceH264Short, MAX_SLICES, Picture};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::core::Interface;

/// Most decode surfaces (texture array slices); DXVA picture indices are 7 bits.
pub const MAX_SURFACES: usize = 64;

const E_PENDING: windows::core::HRESULT = windows::core::HRESULT(0x8000000A_u32 as i32);

/// DXVA ConfigBitstreamRaw: 2 = short slice format (no slice header parsing on the host).
const BITSTREAM_SHORT: u32 = 2;

pub struct D3dDecoder {
    ctx: ID3D11DeviceContext4,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    mt: ID3D11Multithread,
    dev: ID3D11Device5,
    dec: Option<ID3D11VideoDecoder>,
    tex: Option<ID3D11Texture2D>,
    views: Vec<ID3D11VideoDecoderOutputView>,
    fence: ID3D11Fence,
    fence_value: u64,
    feedback: u32,
    pub coded_w: u32,
    pub coded_h: u32,
    pub surfaces: u32,
    flush: bool,
    pp: Box<DxvaPicParamsH264>,
    qm: DxvaQmatrixH264,
    slices: [DxvaSliceH264Short; MAX_SLICES],
    /// The filled picture: (slices, macroblocks, bitstream, surface).
    filled: Option<(usize, u32, *const u8, usize, i32)>,
}

// Used by the ingest thread only; the device is multithread protected.
unsafe impl Send for D3dDecoder {}

/// The lock both threads take around "decode into slice k" and "draw slice k".
pub struct MtGuard<'a>(&'a ID3D11Multithread);

impl<'a> MtGuard<'a> {
    pub fn new(mt: &'a ID3D11Multithread) -> Self {
        unsafe { mt.Enter() };
        MtGuard(mt)
    }
}

impl Drop for MtGuard<'_> {
    fn drop(&mut self) {
        unsafe { self.0.Leave() };
    }
}

fn h264_desc(w: u32, h: u32) -> D3D11_VIDEO_DECODER_DESC {
    D3D11_VIDEO_DECODER_DESC {
        Guid: D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
        SampleWidth: w,
        SampleHeight: h,
        OutputFormat: DXGI_FORMAT_NV12,
    }
}

fn pick_config(
    vdev: &ID3D11VideoDevice,
    w: u32,
    h: u32,
) -> Result<D3D11_VIDEO_DECODER_CONFIG, String> {
    let desc = h264_desc(w, h);
    let n = unsafe { vdev.GetVideoDecoderConfigCount(&desc) }
        .map_err(|e| format!("GetVideoDecoderConfigCount: {}", hr_text(e.code())))?;
    for i in 0..n {
        let mut c = D3D11_VIDEO_DECODER_CONFIG::default();
        if unsafe { vdev.GetVideoDecoderConfig(&desc, i, &mut c) }.is_ok()
            && c.ConfigBitstreamRaw == BITSTREAM_SHORT
        {
            return Ok(c);
        }
    }
    Err(format!(
        "no H.264 short-slice decoder configuration among {n}"
    ))
}

impl D3dDecoder {
    pub fn new(dev: &ID3D11Device5, ctx: &ID3D11DeviceContext4) -> Result<D3dDecoder, String> {
        unsafe {
            let vdev: ID3D11VideoDevice = dev
                .cast()
                .map_err(|_| "the device has no video decode interface".to_string())?;
            let vctx: ID3D11VideoContext = ctx
                .cast()
                .map_err(|_| "the context has no video interface".to_string())?;
            let mut found = false;
            for i in 0..vdev.GetVideoDecoderProfileCount() {
                if let Ok(g) = vdev.GetVideoDecoderProfile(i) {
                    if g == D3D11_DECODER_PROFILE_H264_VLD_NOFGT {
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                return Err("the GPU offers no D3D11 H.264 VLD decoder".into());
            }
            if !vdev
                .CheckVideoDecoderFormat(&D3D11_DECODER_PROFILE_H264_VLD_NOFGT, DXGI_FORMAT_NV12)
                .map(|b| b.as_bool())
                .unwrap_or(false)
            {
                return Err("the D3D11 H.264 decoder cannot output NV12".into());
            }
            pick_config(&vdev, 1920, 1088)?;
            let mt: ID3D11Multithread =
                ctx.cast().map_err(|_| "no ID3D11Multithread".to_string())?;
            let _ = mt.SetMultithreadProtected(true);
            let mut fence: Option<ID3D11Fence> = None;
            dev.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence)
                .map_err(|e| format!("CreateFence: {}", hr_text(e.code())))?;
            Ok(D3dDecoder {
                ctx: ctx.clone(),
                vdev,
                vctx,
                mt,
                dev: dev.clone(),
                dec: None,
                tex: None,
                views: Vec::new(),
                fence: fence.ok_or("CreateFence returned nothing")?,
                fence_value: 0,
                feedback: 0,
                coded_w: 0,
                coded_h: 0,
                surfaces: 0,
                // A/B knob: leave the decode in the driver's queue until the next flush
                flush: std::env::var_os("VS_D3D_DECODE_NO_FLUSH").is_none(),
                pp: Box::default(),
                qm: DxvaQmatrixH264::default(),
                slices: [DxvaSliceH264Short::default(); MAX_SLICES],
                filled: None,
            })
        }
    }

    pub fn multithread(&self) -> &ID3D11Multithread {
        &self.mt
    }

    pub fn fence(&self) -> &ID3D11Fence {
        &self.fence
    }

    pub fn configured(&self) -> bool {
        self.dec.is_some()
    }

    /// The decode surfaces (one NV12 array), once configured.
    pub fn texture(&self) -> Option<&ID3D11Texture2D> {
        self.tex.as_ref()
    }

    pub fn configure(
        &mut self,
        coded_w: u32,
        coded_h: u32,
        surfaces: u32,
    ) -> Result<ID3D11Texture2D, String> {
        let t0 = qpc();
        self.dec = None;
        self.views.clear();
        self.tex = None;
        self.coded_w = 0;
        self.coded_h = 0;
        self.surfaces = 0;
        let surfaces = surfaces.clamp(1, MAX_SURFACES as u32);
        let cfg = pick_config(&self.vdev, coded_w, coded_h)?;
        unsafe {
            let td = D3D11_TEXTURE2D_DESC {
                Width: coded_w,
                Height: coded_h,
                MipLevels: 1,
                ArraySize: surfaces,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_DECODER.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            self.dev
                .CreateTexture2D(&td, None, Some(&mut tex))
                .map_err(|e| {
                    format!(
                        "decoder texture array {coded_w}x{coded_h}x{surfaces}: {}",
                        hr_text(e.code())
                    )
                })?;
            let tex = tex.ok_or("CreateTexture2D returned nothing")?;
            let mut views = Vec::with_capacity(surfaces as usize);
            for k in 0..surfaces {
                let vd = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
                    DecodeProfile: D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
                    ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VDOV { ArraySlice: k },
                    },
                };
                let mut v: Option<ID3D11VideoDecoderOutputView> = None;
                self.vdev
                    .CreateVideoDecoderOutputView(&tex, &vd, Some(&mut v))
                    .map_err(|e| format!("decoder output view {k}: {}", hr_text(e.code())))?;
                views.push(v.ok_or("CreateVideoDecoderOutputView returned nothing")?);
            }
            let desc = h264_desc(coded_w, coded_h);
            let dec = self.vdev.CreateVideoDecoder(&desc, &cfg).map_err(|e| {
                format!(
                    "CreateVideoDecoder({coded_w}x{coded_h}): {}",
                    hr_text(e.code())
                )
            })?;
            self.dec = Some(dec);
            self.views = views;
            self.tex = Some(tex.clone());
            self.coded_w = coded_w;
            self.coded_h = coded_h;
            self.surfaces = surfaces;
            logging::info!(logging::console::mirror();
                "D3D11 decoder: H.264 VLD, short slices, coded {coded_w}x{coded_h}, {surfaces} surfaces in one NV12 array ({:.1} ms)",
                ticks_to_us((qpc() - t0) as i64) / 1000.0
            );
            Ok(tex)
        }
    }

    /// Decodes into slice `curr_pic_idx`; the fence reaches the tag set in `tags` when done.
    pub fn decode(&mut self, pic: &Picture<'_>, tags: &[AtomicU64]) -> Result<u64, String> {
        self.fill(pic)?;
        self.submit(tags)
    }

    /// The DXVA buffers of `pic`, for [`submit`](Self::submit); `pic.bitstream` must stay
    /// valid until then.
    pub fn fill(&mut self, pic: &Picture<'_>) -> Result<(), String> {
        self.filled = None;
        self.feedback = self.feedback.wrapping_add(1).max(1);
        let n = pic
            .fill_dxva(self.feedback, &mut self.pp, &mut self.qm, &mut self.slices)
            .ok_or("too many slices")?;
        if n == 0 {
            return Err("picture without slices".into());
        }
        let mbs = pic.params.width_in_mbs * pic.params.frame_height_in_mbs;
        self.filled = Some((n, mbs, pic.bitstream.as_ptr(), pic.bitstream.len(), pic.info.curr_pic_idx));
        Ok(())
    }

    /// Submits the filled picture.
    pub fn submit(&mut self, tags: &[AtomicU64]) -> Result<u64, String> {
        let dec = self.dec.as_ref().ok_or("D3D11 decoder not configured")?;
        let (n, mbs, bp, bl, idx) = self.filled.take().ok_or("no picture filled")?;
        if idx < 0 || idx as usize >= self.views.len() || idx as usize >= tags.len() {
            return Err(format!(
                "picture index {idx} outside {} surfaces",
                self.views.len()
            ));
        }
        let bits = unsafe { std::slice::from_raw_parts(bp, bl) };
        let pad = (128 - bits.len() % 128) % 128;
        let last = n - 1;
        // The zero padding counts as part of the last slice, as FFmpeg's DXVA path does.
        let lb = self.slices[last].SliceBytesInBuffer;
        self.slices[last].SliceBytesInBuffer = lb + pad as u32;
        let tag = self.fence_value + 1;
        self.fence_value = tag;
        let _lock = MtGuard::new(&self.mt);
        tags[idx as usize].store(tag, Ordering::Release);
        unsafe {
            let view = &self.views[idx as usize];
            let end = qpc() + logging::qpc::us_to_ticks(50_000.0) as u64;
            loop {
                match self.vctx.DecoderBeginFrame(dec, view, 0, None) {
                    Ok(()) => break,
                    Err(e)
                        if (e.code() == E_PENDING || e.code() == DXGI_ERROR_WAS_STILL_DRAWING)
                            && qpc() < end =>
                    {
                        std::hint::spin_loop()
                    }
                    Err(e) => return Err(format!("DecoderBeginFrame: {}", hr_text(e.code()))),
                }
            }
            let pp = std::slice::from_raw_parts(
                &*self.pp as *const DxvaPicParamsH264 as *const u8,
                size_of::<DxvaPicParamsH264>(),
            );
            let qm = std::slice::from_raw_parts(
                &self.qm as *const DxvaQmatrixH264 as *const u8,
                size_of::<DxvaQmatrixH264>(),
            );
            let sl = std::slice::from_raw_parts(
                self.slices.as_ptr() as *const u8,
                n * size_of::<DxvaSliceH264Short>(),
            );
            let r = self
                .put(dec, D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, pp, 0)
                .and_then(|_| {
                    self.put(
                        dec,
                        D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
                        qm,
                        0,
                    )
                })
                .and_then(|_| self.put(dec, D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, sl, 0))
                .and_then(|_| self.put(dec, D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, bits, pad));
            if let Err(e) = r {
                let _ = self.vctx.DecoderEndFrame(dec);
                return Err(e);
            }
            let desc = |t: D3D11_VIDEO_DECODER_BUFFER_TYPE, size: usize, mbs: u32| {
                D3D11_VIDEO_DECODER_BUFFER_DESC {
                    BufferType: t,
                    DataSize: size as u32,
                    NumMBsInBuffer: mbs,
                    ..Default::default()
                }
            };
            let descs = [
                desc(D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, pp.len(), 0),
                desc(
                    D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX,
                    qm.len(),
                    0,
                ),
                desc(D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, sl.len(), mbs),
                desc(D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, bits.len() + pad, mbs),
            ];
            let sub = self.vctx.SubmitDecoderBuffers(dec, &descs);
            let end = self.vctx.DecoderEndFrame(dec);
            if let Err(e) = sub.and(end) {
                return Err(format!("decode submit: {}", hr_text(e.code())));
            }
            let _ = self.ctx.Signal(&self.fence, tag);
            if self.flush {
                self.ctx.Flush();
            }
        }
        Ok(tag)
    }

    unsafe fn put(
        &self,
        dec: &ID3D11VideoDecoder,
        t: D3D11_VIDEO_DECODER_BUFFER_TYPE,
        data: &[u8],
        pad: usize,
    ) -> Result<(), String> {
        let mut size = 0u32;
        let mut p: *mut c_void = std::ptr::null_mut();
        unsafe {
            self.vctx
                .GetDecoderBuffer(dec, t, &mut size, &mut p)
                .map_err(|e| format!("GetDecoderBuffer({}): {}", t.0, hr_text(e.code())))?;
            let need = data.len() + pad;
            let ok = !p.is_null() && size as usize >= need;
            if ok {
                std::ptr::copy_nonoverlapping(data.as_ptr(), p as *mut u8, data.len());
                std::ptr::write_bytes((p as *mut u8).add(data.len()), 0, pad);
            }
            let _ = self.vctx.ReleaseDecoderBuffer(dec, t);
            if ok {
                Ok(())
            } else {
                Err(format!(
                    "decoder buffer {} holds {size} bytes, {need} needed",
                    t.0
                ))
            }
        }
    }
}
