//! The shape every vendor crate exposes to the `gpu` crate (gpu-amd and gpu-intel have the same).

/// PCI vendor id of the adapters this crate drives.
pub const VENDOR_ID: u32 = 0x10DE;
pub const VENDOR_NAME: &str = "NVIDIA";

/// Whether this crate can run on this PC: loads nvcuda.dll from System32 (once, as the features
/// do). `Err` says why not. Creates no context.
pub fn probe() -> Result<(), String> {
    crate::cuda::load().map(|_| ())
}

/// H.264 decoding on this vendor's hardware (NVDEC through CUVID).
pub fn h264_decode() -> Result<(), String> {
    probe()
}

/// HEVC (H.265) 4:2:0 8-bit decoding on this vendor's hardware (NVDEC through CUVID).
pub fn hevc_decode() -> Result<(), String> {
    probe()
}
