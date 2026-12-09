//! The one GPU interface features use. Backends are adapters registered in [`REGISTRY`]
//! (gpu-nvidia, gpu-amd, gpu-intel, gpu-general for any Direct3D 11 GPU, gpu-cpu); [`choose`]
//! picks one per job from the user's [`Pref`] and the GPUs on this PC, [`open`] falls back to the next candidate when one cannot start. Feature crates
//! depend on this crate only, never on a backend crate (`tests/gpu_boundary.rs` checks).
//! The contract is `crates/gpu/docs/API.md`.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub use gpu_core::{
    hw, surfaces, unsupported, video, Backend, BackendInfo, DeviceOptions, Job, Kind, Pref,
    WaitMode,
};

/// Image and audio job types (the dispatch over backends is `gpu::image` when present).
pub use gpu_core::image as image_ops;

pub mod bridge;
mod dxva;

/// Vendor-neutral Direct3D 11: the device on an adapter, DXVA decode, COM helpers.
pub mod d3d11 {
    pub use gpu_general::{d3d, d3d_decoder};
}

/// Every backend, in preference order within its kind. Adding a backend is one line here.
pub static REGISTRY: &[&dyn Backend] = &[
    &gpu_nvidia::BACKEND,
    &gpu_amd::BACKEND,
    &gpu_intel::BACKEND,
    &gpu_general::BACKEND,
    &gpu_cpu::BACKEND,
];

pub fn backends() -> &'static [&'static dyn Backend] {
    REGISTRY
}

/// The backend with this id ("nvidia", "d3d11", "cpu", ...).
pub fn backend(id: &str) -> Option<&'static dyn Backend> {
    REGISTRY.iter().copied().find(|b| b.info().id == id)
}

static PREF: AtomicU8 = AtomicU8::new(0);

/// The process-wide "Hardware acceleration" setting (the host sets it from its settings).
pub fn set_pref(p: Pref) {
    PREF.store(p as u8, Ordering::Relaxed);
}

pub fn pref() -> Pref {
    match PREF.load(Ordering::Relaxed) {
        1 => Pref::Gpu,
        2 => Pref::Cpu,
        _ => Pref::Auto,
    }
}

/// One hardware adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Adapter {
    pub pci_vendor_id: u32,
    pub name: String,
    /// DXGI adapter LUID as (high, low).
    pub luid: (i32, u32),
}

impl Adapter {
    /// The vendor backend registered for this adapter, if any.
    pub fn backend(&self) -> Option<&'static dyn Backend> {
        REGISTRY
            .iter()
            .copied()
            .find(|b| b.info().kind == Kind::Vendor { pci_id: self.pci_vendor_id })
    }
}

/// The hardware adapters on this PC in DXGI order (software adapters left out). Empty if DXGI
/// cannot be created.
pub fn adapters() -> Vec<Adapter> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};
    let mut out = Vec::new();
    let Ok(f) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return out;
    };
    let mut i = 0;
    while let Ok(a) = unsafe { f.EnumAdapters1(i) } {
        i += 1;
        let Ok(d) = (unsafe { a.GetDesc1() }) else { continue };
        if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let len = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
        out.push(Adapter {
            pci_vendor_id: d.VendorId,
            name: String::from_utf16_lossy(&d.Description[..len]),
            luid: (d.AdapterLuid.HighPart, d.AdapterLuid.LowPart),
        });
    }
    out
}

/// Backends in the order they are tried for any job under `pref`: vendor backends of the
/// adapters present (adapter order), the any-GPU backend, then the CPU. Without a DXGI
/// adapter list every vendor backend is a candidate (its own start reports why it cannot).
fn order(pref: Pref, adapters: &[Adapter]) -> Vec<&'static dyn Backend> {
    let mut out: Vec<&'static dyn Backend> = Vec::new();
    let mut push = |b: &'static dyn Backend| {
        if pref.allows(b.info().kind) && !out.iter().any(|x| x.info().id == b.info().id) {
            out.push(b);
        }
    };
    if adapters.is_empty() {
        REGISTRY.iter().filter(|b| matches!(b.info().kind, Kind::Vendor { .. })).for_each(|b| push(*b));
    }
    for a in adapters {
        if let Some(b) = a.backend() {
            push(b);
        }
    }
    for k in [Kind::AnyGpu, Kind::Cpu] {
        REGISTRY.iter().filter(|b| b.info().kind == k).for_each(|b| push(*b));
    }
    out
}

/// The backends that say they can do `job` under `pref`, best first.
pub fn candidates(job: Job, pref: Pref) -> Vec<&'static dyn Backend> {
    order(pref, &adapters()).into_iter().filter(|b| b.can(job).is_ok()).collect()
}

/// The best backend for `job` under `pref`. `Err` lists why each one cannot.
pub fn choose(job: Job, pref: Pref) -> Result<&'static dyn Backend, String> {
    choose_from(job, pref, &adapters())
}

fn choose_from(job: Job, pref: Pref, adapters: &[Adapter]) -> Result<&'static dyn Backend, String> {
    let mut why = Vec::new();
    for b in order(pref, adapters) {
        match b.can(job) {
            Ok(()) => return Ok(b),
            Err(e) => why.push(e),
        }
    }
    let what = match pref {
        Pref::Auto => "no GPU or CPU backend",
        Pref::Gpu => "no GPU backend (hardware acceleration is set to GPU only)",
        Pref::Cpu => "no CPU backend (hardware acceleration is set to CPU only)",
    };
    if why.is_empty() {
        Err(format!("{}: {what}", job.name()))
    } else {
        Err(format!("{}: {what} can do it ({})", job.name(), why.join("; ")))
    }
}

/// The shared device of the first candidate for `job` that opens; the next one is tried when
/// one fails. Backends without devices (Direct3D 11) are skipped: features use their API
/// directly; a CPU backend without one gets a [`bridge`] device over its frame decoder.
/// `Err` lists every failure.
pub fn open(job: Job, pref: Pref, o: &DeviceOptions) -> Result<Arc<dyn hw::Device>, String> {
    let mut why = Vec::new();
    for b in candidates(job, pref) {
        if b.info().kind == Kind::AnyGpu {
            continue;
        }
        match b.open(o) {
            Ok(d) => return Ok(d),
            // host-memory decoders get their device from the bridge
            Err(_) if b.info().kind == Kind::Cpu => return Ok(bridge::device(b, o)),
            Err(e) => why.push(format!("{}: {e}", b.info().name)),
        }
    }
    if why.is_empty() {
        return Err(choose(job, pref).err().unwrap_or_else(|| format!("{}: no backend with a device", job.name())));
    }
    Err(why.join("; "))
}

/// [`open`] for features that read pictures back to host memory (the camera): the Direct3D 11
/// backend gives a DXVA device here (H.264 decoded on the GPU, HEVC on the CPU when `pref`
/// allows), so a GPU without a vendor backend still decodes in hardware. It comes after the CPU:
/// its decode + staging readback measured 6-7.7 ms from last byte to publish against 2.5 ms on
/// the CPU (i7-12650H), so it serves "GPU only" and machines without a usable CPU path. Test
/// and A/B override: `TETHERLY_GPU_BACKEND=<id>` tries only that backend.
pub fn open_host(job: Job, pref: Pref, o: &DeviceOptions) -> Result<Arc<dyn hw::Device>, String> {
    let only = std::env::var("TETHERLY_GPU_BACKEND").ok();
    let mut why = Vec::new();
    let mut list = candidates(job, pref);
    list.sort_by_key(|b| b.info().kind == Kind::AnyGpu); // stable: Direct3D 11 last
    for b in list {
        if only.as_deref().is_some_and(|id| id != b.info().id) {
            continue;
        }
        let r = match b.info().kind {
            Kind::AnyGpu => dxva::device(o),
            Kind::Cpu => return Ok(b.open(o).unwrap_or_else(|_| bridge::device(b, o))),
            _ => b.open(o),
        };
        match r {
            Ok(d) => return Ok(d),
            Err(e) => why.push(format!("{}: {e}", b.info().name)),
        }
    }
    if why.is_empty() {
        return Err(choose(job, pref).err().unwrap_or_else(|| format!("{}: no backend with a device", job.name())));
    }
    Err(why.join("; "))
}

/// The hardware report of the backend [`choose`] picks for `job` (see [`Backend::report`]).
pub fn report(job: Job, pref: Pref, ordinal: u32, shared: bool) -> Result<String, String> {
    choose(job, pref)?.report(ordinal, job, shared)
}

/// DXGI LUID (low | high << 32) of the device `open(job, pref, ordinal)` would give.
pub fn device_luid(job: Job, pref: Pref, ordinal: u32) -> Option<u64> {
    candidates(job, pref).into_iter().find_map(|b| b.luid(ordinal))
}

/// Leaves no backend device current on this thread when dropped. Hold it for the body of any
/// thread that binds a device ([`hw::Device::make_current`]).
pub struct ThreadScope {
    _thread: std::marker::PhantomData<*const ()>,
}

pub fn thread_scope() -> ThreadScope {
    ThreadScope { _thread: std::marker::PhantomData }
}

impl Drop for ThreadScope {
    fn drop(&mut self) {
        for b in REGISTRY {
            b.clear_thread();
        }
    }
}

/// Creates the decode device ahead of the first feature and holds it (host start).
pub fn warm() -> Result<String, String> {
    let b = choose(Job::H264Decode, pref())?;
    b.warm().map_err(|e| format!("{}: {e}", b.info().name))
}

/// Drops every warm hold (host exit).
pub fn release_warm() -> bool {
    REGISTRY.iter().fold(false, |a, b| b.release_warm() | a)
}

/// Live shared devices across backends.
pub fn live_devices() -> usize {
    REGISTRY.iter().map(|b| b.live_devices()).sum()
}

/// Devices created since the process started, across backends.
pub fn devices_created() -> u64 {
    REGISTRY.iter().map(|b| b.devices_created()).sum()
}

/// Waits until no backend device is alive; true if none is.
pub fn wait_released(timeout: Duration) -> bool {
    let end = std::time::Instant::now() + timeout;
    REGISTRY
        .iter()
        .all(|b| b.wait_released(end.saturating_duration_since(std::time::Instant::now())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nv() -> Adapter {
        Adapter { pci_vendor_id: 0x10DE, name: "n".into(), luid: (0, 1) }
    }

    #[test]
    fn ids_are_unique() {
        for (i, a) in REGISTRY.iter().enumerate() {
            for b in &REGISTRY[i + 1..] {
                assert_ne!(a.info().id, b.info().id);
            }
        }
        assert!(backend("nvidia").is_some() && backend("d3d11").is_some());
    }

    #[test]
    fn stubs_report_not_implemented() {
        for id in ["amd", "intel"] {
            let b = backend(id).unwrap();
            assert!(b.probe().unwrap_err().contains("not implemented"));
            assert!(b.can(Job::H264Decode).unwrap_err().contains("not implemented"));
        }
    }

    #[test]
    fn order_follows_pref() {
        let ids = |p, a: &[Adapter]| order(p, a).iter().map(|b| b.info().id).collect::<Vec<_>>();
        assert_eq!(ids(Pref::Gpu, &[nv()]), ["nvidia", "d3d11"]);
        assert_eq!(&ids(Pref::Auto, &[nv()])[..2], ["nvidia", "d3d11"]);
        assert!(ids(Pref::Cpu, &[nv()]).iter().all(|id| *id == "cpu"));
        // an AMD-only PC: the stub first, then any-GPU
        let amd = Adapter { pci_vendor_id: 0x1002, ..nv() };
        assert_eq!(ids(Pref::Gpu, &[amd]), ["amd", "d3d11"]);
    }

    #[test]
    fn choose_falls_back_past_a_backend_that_cannot() {
        let amd = Adapter { pci_vendor_id: 0x1002, ..nv() };
        // the AMD stub cannot: Direct3D 11 (if this PC has an adapter) or an error naming AMD
        match choose_from(Job::H264Decode, Pref::Gpu, &[amd]) {
            Ok(b) => assert_eq!(b.info().id, "d3d11"),
            Err(e) => assert!(e.contains("AMD"), "{e}"),
        }
        // CPU only: the CPU backend, never a GPU
        assert_eq!(choose_from(Job::HevcDecode, Pref::Cpu, &[nv()]).unwrap().info().id, "cpu");
        // a job only GPUs do fails under CPU-only, naming the setting
        assert!(choose_from(Job::SharedTexture, Pref::Cpu, &[nv()]).err().is_some_and(|e| e.contains("CPU only")));
    }

    #[test]
    fn pref_round_trips() {
        for p in Pref::ALL {
            set_pref(p);
            assert_eq!(pref(), p);
            assert_eq!(Pref::from_key(p.key()), p);
        }
        set_pref(Pref::Auto);
    }
}
