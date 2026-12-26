//! Jobs, the user's preference and the [`Backend`] trait every adapter implements.

use std::sync::Arc;
use std::time::Duration;

/// Work a backend may take on. Ask [`Backend::can`] before using one for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Job {
    /// H.264 4:2:0 8-bit decode ([`crate::hw::HwDecoder`]).
    H264Decode,
    /// HEVC 4:2:0 8-bit decode ([`crate::hw::HwDecoder`]).
    HevcDecode,
    /// Decoded pictures copied to host memory ([`crate::hw::HostCopy`]).
    ReadbackToCpu,
    /// Decoded pictures copied into Direct3D 11 textures ([`crate::hw::D3d11Copy`]).
    CopyToD3d11,
    /// Decoded pictures copied into another process's shared NV12 texture
    /// ([`crate::hw::SharedTexture`]).
    SharedTexture,
    /// YUV to RGB and back, range and matrix conversion.
    ColorConvert,
    /// Resampling an image or picture to another size.
    Scale,
    /// JPEG / HEIC / PNG decode and encode, image resize (see [`crate::image`]).
    ImageCodec,
    /// Audio resampling and mixing.
    Audio,
}

impl Job {
    pub fn name(self) -> &'static str {
        match self {
            Job::H264Decode => "H.264 decode",
            Job::HevcDecode => "HEVC decode",
            Job::ReadbackToCpu => "readback to CPU memory",
            Job::CopyToD3d11 => "copy to Direct3D 11",
            Job::SharedTexture => "shared texture copy",
            Job::ColorConvert => "colour conversion",
            Job::Scale => "scaling",
            Job::ImageCodec => "image codec",
            Job::Audio => "audio processing",
        }
    }
}

/// The user's "Hardware acceleration" setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Pref {
    /// The fastest backend that can do the job: GPUs first, then the CPU.
    #[default]
    Auto,
    /// GPUs only; a job no GPU can do fails.
    Gpu,
    /// The CPU backend only.
    Cpu,
}

impl Pref {
    pub const ALL: [Pref; 3] = [Pref::Auto, Pref::Gpu, Pref::Cpu];

    /// The settings value ("auto", "gpu", "cpu").
    pub fn key(self) -> &'static str {
        match self {
            Pref::Auto => "auto",
            Pref::Gpu => "gpu",
            Pref::Cpu => "cpu",
        }
    }

    /// Unknown values are Auto.
    pub fn from_key(s: &str) -> Pref {
        match s.trim().to_ascii_lowercase().as_str() {
            "gpu" => Pref::Gpu,
            "cpu" => Pref::Cpu,
            _ => Pref::Auto,
        }
    }

    pub fn allows(self, k: Kind) -> bool {
        match self {
            Pref::Auto => true,
            Pref::Gpu => k != Kind::Cpu,
            Pref::Cpu => k == Kind::Cpu,
        }
    }
}

/// What a backend runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// One GPU vendor's own API; serves adapters with this PCI vendor id.
    Vendor { pci_id: u32 },
    /// Vendor-neutral GPU API (Direct3D 11 / DXVA): any GPU.
    AnyGpu,
    /// The CPU.
    Cpu,
}

/// Static description of a backend.
#[derive(Debug)]
pub struct BackendInfo {
    /// Stable id ("nvidia", "amd", "intel", "d3d11", "cpu").
    pub id: &'static str,
    /// Shown to the user ("NVIDIA", "Direct3D 11", "CPU").
    pub name: &'static str,
    pub kind: Kind,
}

/// How threads wait on the device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WaitMode {
    /// Waits sleep in the driver.
    #[default]
    BlockingSync,
    /// The driver spins.
    Spin,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeviceOptions {
    /// The backend's own device index (0: the first).
    pub ordinal: u32,
    /// The first user's choice wins when the device is shared.
    pub wait: WaitMode,
}

/// One adapter: everything a feature can get from a backend. Methods a backend does not
/// support keep their defaults ("not supported" / nothing).
pub trait Backend: Sync {
    fn info(&self) -> &'static BackendInfo;

    /// Whether the backend can run on this PC at all (driver present). Cheap; creates nothing.
    fn probe(&self) -> Result<(), String>;

    /// Whether it can do `job` here; `Err` says why not.
    fn can(&self, job: Job) -> Result<(), String>;

    /// A one-line description of the hardware for `job` (name, driver, caps); `Err` if it
    /// cannot do it. `shared`: asks in the process's shared device (created if none);
    /// otherwise in a temporary device of its own.
    fn report(&self, ordinal: u32, job: Job, shared: bool) -> Result<String, String> {
        let _ = (ordinal, shared);
        self.can(job).map(|()| self.info().name.to_string())
    }

    /// The process's shared device on `o.ordinal` (created on first use, counted).
    fn open(&self, o: &DeviceOptions) -> Result<Arc<dyn crate::hw::Device>, String> {
        let _ = o;
        Err(unsupported(self.info().name, "devices"))
    }

    /// DXGI LUID (low | high << 32) of device `ordinal`, without opening it; None if unknown.
    fn luid(&self, ordinal: u32) -> Option<u64> {
        let _ = ordinal;
        None
    }

    /// Leaves no device current on this thread (end of a thread scope).
    fn clear_thread(&self) {}

    /// Creates the shared device ahead of the first feature and holds it ("warm start").
    fn warm(&self) -> Result<String, String> {
        Err(unsupported(self.info().name, "warm start"))
    }

    /// Drops the warm hold; true if one was held.
    fn release_warm(&self) -> bool {
        false
    }

    /// Live shared devices (contexts) of this backend.
    fn live_devices(&self) -> usize {
        0
    }

    /// Devices created since the process started.
    fn devices_created(&self) -> u64 {
        0
    }

    /// Waits until no device of this backend is alive; true if none is.
    fn wait_released(&self, timeout: Duration) -> bool {
        let _ = timeout;
        true
    }

    /// Image and audio jobs (see [`crate::image`]).
    fn image(&self) -> Option<&'static dyn crate::image::ImageOps> {
        None
    }

    /// A simple frame decoder (Annex B in, NV12 frames out) for backends without a full
    /// [`crate::hw::HwDecoder`] (the CPU).
    fn frame_decoder(
        &self,
        codec: crate::hw::Codec,
    ) -> Result<Box<dyn crate::hw::FrameDecoder>, String> {
        let _ = codec;
        Err(unsupported(self.info().name, "frame decoding"))
    }
}

/// "`<backend>`: `<what>` not supported".
pub fn unsupported(backend: &str, what: &str) -> String {
    format!("{backend}: {what} not supported")
}
