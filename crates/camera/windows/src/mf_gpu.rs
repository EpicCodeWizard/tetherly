//! `--mf-gpu` receiver side: decoded surfaces into the media source's shared NV12 texture.

use camera_ipc::{self as ipc, GpuBlock};
use gpu::hw::{Device, SharedTexture};
use std::sync::atomic::Ordering::*;

/// LUID (low | high << 32) of the device the camera decodes on; None without interop.
pub fn device_luid(ordinal: u32) -> Option<u64> {
    gpu::device_luid(gpu::Job::SharedTexture, gpu::pref(), ordinal)
}

/// Mapper thread only.
#[derive(Default)]
pub struct MfGpu {
    tex: Option<Box<dyn SharedTexture>>,
    generation: u32,
    tried: Option<u32>,
    slots: usize,
    pub stride: u32,
}

impl MfGpu {
    pub fn sync(&mut self, dev: &dyn Device, b: &GpuBlock, out_w: u32, out_h: u32) -> bool {
        let st = b.state.load(Acquire);
        let generation = b.generation.load(Acquire);
        let live = st == ipc::GPU_OFFERED || st == ipc::GPU_ACCEPTED;
        if self.tex.is_some() && (!live || generation != self.generation) {
            self.release();
        }
        if !live {
            return false;
        }
        if self.tex.is_none() {
            if self.tried == Some(generation) {
                return false;
            }
            self.tried = Some(generation);
            let (w, stride, n) = (
                b.width.load(Relaxed),
                b.height.load(Relaxed),
                b.count.load(Relaxed).min(ipc::GPU_MAX_TEXTURES as u32),
            );
            let decline = |reason: u32, why: &str| {
                warn!(
                    "--mf-gpu: cannot use the media source's texture ({why}); its samples stay in system memory"
                );
                b.reason.store(reason, Relaxed);
                let _ = b
                    .state
                    .compare_exchange(st, ipc::GPU_DECLINED, SeqCst, Relaxed);
                false
            };
            // slots start on 64-row boundaries
            if w != out_w || stride < out_h || stride >= out_h + 64 || stride % 2 != 0 || n == 0 {
                return decline(
                    ipc::GPU_REASON_SIZE,
                    &format!("{w}x{stride} slots for {out_w}x{out_h} frames"),
                );
            }
            let t = match dev.shared_texture(&ipc::gpu_texture_name(&b.name_prefix(), 0), w, stride * n)
            {
                Ok(t) => t,
                Err(e) => return decline(ipc::GPU_REASON_IMPORT, &e),
            };
            let taken = b.generation.load(Acquire) == generation
                && (st == ipc::GPU_ACCEPTED
                    || b.state
                        .compare_exchange(st, ipc::GPU_ACCEPTED, SeqCst, Relaxed)
                        .is_ok());
            if !taken {
                return false; // withdrawn meanwhile; `t` is released here
            }
            info!(
                "--mf-gpu: writing frames into the media source's shared NV12 texture ({n} slots of {w}x{out_h}); no readback for it"
            );
            self.tex = Some(t);
            self.generation = generation;
            self.slots = n as usize;
            self.stride = stride;
        }
        true
    }

    pub fn acquire(&self, b: &GpuBlock) -> Option<usize> {
        let n = self.slots;
        let latest = b.latest.load(Acquire) as usize;
        for k in 1..=n {
            let i = (latest.wrapping_add(k)) % n;
            if i == latest && n > 1 {
                continue;
            }
            let s = &b.tex_state[i];
            if s.compare_exchange(ipc::TEX_FREE, ipc::TEX_WRITING, AcqRel, Relaxed)
                .is_ok()
                || s.compare_exchange(ipc::TEX_FILLED, ipc::TEX_WRITING, AcqRel, Relaxed)
                    .is_ok()
            {
                return Some(i);
            }
        }
        None
    }

    pub fn texture(&self) -> &dyn SharedTexture {
        &**self.tex.as_ref().expect("imported")
    }

    pub fn publish(&self, b: &GpuBlock, i: usize, frame_id: u64, published_qpc: u64) {
        b.tex_frame_id[i].store(frame_id, Relaxed);
        b.tex_published_qpc[i].store(published_qpc, Relaxed);
        b.tex_state[i].store(ipc::TEX_FILLED, Release);
        b.latest.store(i as u32, Release);
        b.frames.fetch_add(1, SeqCst);
    }

    pub fn abandon(&self, b: &GpuBlock, i: usize) {
        b.tex_frame_id[i].store(0, Relaxed);
        b.tex_state[i].store(ipc::TEX_FREE, Release);
    }

    pub fn active(&self) -> bool {
        self.tex.is_some()
    }

    pub fn release(&mut self) {
        self.tex = None;
    }

    /// Receiver stop: back to "offered", so the source returns to system memory.
    pub fn withdraw(&mut self, b: &GpuBlock) {
        if self.active() {
            let _ = b
                .state
                .compare_exchange(ipc::GPU_ACCEPTED, ipc::GPU_OFFERED, SeqCst, Relaxed);
        }
        self.release();
        self.tried = None;
    }
}
