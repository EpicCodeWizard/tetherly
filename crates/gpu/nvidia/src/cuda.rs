//! The CUDA driver API (nvcuda.dll) and the NVDEC/CUVID API (nvcuvid.dll), loaded from System32
//! at run time; layouts pinned to MSVC x64's offsets for the dynlink headers. The one table every
//! part of this crate calls through.

#![allow(non_camel_case_types, non_snake_case, clippy::upper_case_acronyms)]

use std::ffi::{c_char, c_int, c_uint, c_ulonglong, c_void};
use std::sync::OnceLock;

pub type CUresult = c_int;
pub type CUdevice = c_int;
pub type CUdeviceptr = c_ulonglong;
pub type CUcontext = *mut c_void;
pub type CUstream = *mut c_void;
pub type CUevent = *mut c_void;
pub type CUmodule = *mut c_void;
pub type CUfunction = *mut c_void;
pub type CUarray = *mut c_void;
pub type CUmipmappedArray = *mut c_void;
pub type CUexternalMemory = *mut c_void;
pub type CUexternalSemaphore = *mut c_void;
pub type CUgraphicsResource = *mut c_void;
pub type CUvideodecoder = *mut c_void;
pub type CUvideoctxlock = *mut c_void;
pub type CUvideoparser = *mut c_void;
/// `unsigned long` is 32-bit on Windows.
pub type tcu_ulong = u32;

pub const CUDA_SUCCESS: CUresult = 0;
pub const CUDA_ERROR_NOT_READY: CUresult = 600;
pub const CUDA_ERROR_UNKNOWN: CUresult = 999;

pub const CU_CTX_SCHED_SPIN: c_uint = 1;
pub const CU_CTX_SCHED_BLOCKING_SYNC: c_uint = 4;
pub const CU_STREAM_NON_BLOCKING: c_uint = 1;
pub const CU_EVENT_DEFAULT: c_uint = 0;
pub const CU_EVENT_BLOCKING_SYNC: c_uint = 1;
pub const CU_EVENT_DISABLE_TIMING: c_uint = 2;
pub const CU_MEMHOSTALLOC_PORTABLE: c_uint = 1;
pub const CU_MEMHOSTALLOC_DEVICEMAP: c_uint = 2;
pub const CU_MEMHOSTREGISTER_PORTABLE: c_uint = 1;
pub const CU_MEMORYTYPE_HOST: c_uint = 1;
pub const CU_MEMORYTYPE_DEVICE: c_uint = 2;
pub const CU_MEMORYTYPE_ARRAY: c_uint = 3;
pub const CU_AD_FORMAT_UNSIGNED_INT8: c_uint = 1;
pub const CU_AD_FORMAT_NV12: c_uint = 0xb0;
pub const CU_DEVICE_ATTRIBUTE_MULTIPROCESSOR_COUNT: c_int = 16;
pub const CU_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_RESOURCE: c_uint = 6;
pub const CU_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D11_FENCE: c_uint = 5;
pub const CU_EXTERNAL_SEMAPHORE_HANDLE_TYPE_D3D11_KEYED_MUTEX: c_uint = 7;
pub const CUDA_EXTERNAL_MEMORY_DEDICATED: c_uint = 1;
pub const CU_GRAPHICS_REGISTER_FLAGS_NONE: c_uint = 0;

pub const CUDA_VIDEO_CODEC_H264: c_int = 4;
pub const CUDA_VIDEO_CODEC_HEVC: c_int = 8;
pub const CUDA_VIDEO_CHROMA_420: c_int = 1;
pub const CUDA_VIDEO_SURFACE_NV12: c_int = 0;
pub const CUDA_VIDEO_DEINTERLACE_WEAVE: c_int = 0;
pub const CUDA_VIDEO_CREATE_PREFER_CUVID: tcu_ulong = 4;
pub const CUVID_PKT_ENDOFSTREAM: tcu_ulong = 1;
pub const CUVID_PKT_TIMESTAMP: tcu_ulong = 2;
pub const CUVID_PKT_ENDOFPICTURE: tcu_ulong = 8;
pub const CUVID_DECODE_STATUS_IN_PROGRESS: c_int = 1;
pub const CUVID_DECODE_STATUS_ERROR: c_int = 8;
pub const CUVID_DECODE_STATUS_ERROR_CONCEALED: c_int = 9;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUDA_MEMCPY2D {
    pub srcXInBytes: usize,
    pub srcY: usize,
    pub srcMemoryType: c_uint,
    pub srcHost: *const c_void,
    pub srcDevice: CUdeviceptr,
    pub srcArray: CUarray,
    pub srcPitch: usize,
    pub dstXInBytes: usize,
    pub dstY: usize,
    pub dstMemoryType: c_uint,
    pub dstHost: *mut c_void,
    pub dstDevice: CUdeviceptr,
    pub dstArray: CUarray,
    pub dstPitch: usize,
    pub WidthInBytes: usize,
    pub Height: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Win32Handle {
    pub handle: *mut c_void,
    pub name: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union HandleUnion {
    pub fd: c_int,
    pub win32: Win32Handle,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUDA_EXTERNAL_MEMORY_HANDLE_DESC {
    pub type_: c_uint,
    pub handle: HandleUnion,
    pub size: c_ulonglong,
    pub flags: c_uint,
    pub reserved: [c_uint; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUDA_EXTERNAL_SEMAPHORE_HANDLE_DESC {
    pub type_: c_uint,
    pub handle: HandleUnion,
    pub flags: c_uint,
    pub reserved: [c_uint; 16],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SemFence {
    pub value: c_ulonglong,
}

/// Fence value (D3D11 fence), keyed mutex key and wait timeout (D3D11 keyed mutex).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SemParamsInner {
    pub fence: SemFence,
    pub nvscisync: c_ulonglong,
    pub keyed_mutex_key: c_ulonglong,
    pub keyed_mutex_timeout_ms: c_uint,
    pub reserved: [c_uint; 11],
}

/// Also the WAIT params (same layout).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS {
    pub params: SemParamsInner,
    pub flags: c_uint,
    pub reserved: [c_uint; 16],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CUDA_ARRAY3D_DESCRIPTOR {
    pub Width: usize,
    pub Height: usize,
    pub Depth: usize,
    pub Format: c_uint,
    pub NumChannels: c_uint,
    pub Flags: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CUDA_EXTERNAL_MEMORY_MIPMAPPED_ARRAY_DESC {
    pub offset: c_ulonglong,
    pub arrayDesc: CUDA_ARRAY3D_DESCRIPTOR,
    pub numLevels: c_uint,
    pub reserved: [c_uint; 16],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CUVIDDECODECAPS {
    pub eCodecType: c_int,
    pub eChromaFormat: c_int,
    pub nBitDepthMinus8: c_uint,
    pub reserved1: [c_uint; 3],
    pub bIsSupported: u8,
    pub nNumNVDECs: u8,
    pub nOutputFormatMask: u16,
    pub nMaxWidth: c_uint,
    pub nMaxHeight: c_uint,
    pub nMaxMBCount: c_uint,
    pub nMinWidth: u16,
    pub nMinHeight: u16,
    pub bIsHistogramSupported: u8,
    pub nCounterBitDepth: u8,
    pub nMaxHistogramBins: u16,
    pub reserved3: [c_uint; 10],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rect16 {
    pub left: i16,
    pub top: i16,
    pub right: i16,
    pub bottom: i16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUVIDDECODECREATEINFO {
    pub ulWidth: tcu_ulong,
    pub ulHeight: tcu_ulong,
    pub ulNumDecodeSurfaces: tcu_ulong,
    pub CodecType: c_int,
    pub ChromaFormat: c_int,
    pub ulCreationFlags: tcu_ulong,
    pub bitDepthMinus8: tcu_ulong,
    pub ulIntraDecodeOnly: tcu_ulong,
    pub ulMaxWidth: tcu_ulong,
    pub ulMaxHeight: tcu_ulong,
    pub Reserved1: tcu_ulong,
    pub display_area: Rect16,
    pub OutputFormat: c_int,
    pub DeinterlaceMode: c_int,
    pub ulTargetWidth: tcu_ulong,
    pub ulTargetHeight: tcu_ulong,
    pub ulNumOutputSurfaces: tcu_ulong,
    pub vidLock: CUvideoctxlock,
    pub target_rect: Rect16,
    pub enableHistogram: tcu_ulong,
    pub Reserved2: [tcu_ulong; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CUVIDRECONFIGUREDECODERINFO {
    pub ulWidth: c_uint,
    pub ulHeight: c_uint,
    pub ulTargetWidth: c_uint,
    pub ulTargetHeight: c_uint,
    pub ulNumDecodeSurfaces: c_uint,
    pub reserved1: [c_uint; 12],
    pub display_area: Rect16,
    pub target_rect: Rect16,
    pub reserved2: [c_uint; 11],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FrameRate {
    pub numerator: c_uint,
    pub denominator: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rect32 {
    pub left: c_int,
    pub top: c_int,
    pub right: c_int,
    pub bottom: c_int,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct VideoSignalDescription {
    /// video_format:3, video_full_range_flag:1, reserved_zero_bits:4
    pub bits: u8,
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
}

impl VideoSignalDescription {
    pub fn full_range(&self) -> bool {
        (self.bits >> 3) & 1 != 0
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CUVIDEOFORMAT {
    pub codec: c_int,
    pub frame_rate: FrameRate,
    pub progressive_sequence: u8,
    pub bit_depth_luma_minus8: u8,
    pub bit_depth_chroma_minus8: u8,
    pub min_num_decode_surfaces: u8,
    pub coded_width: c_uint,
    pub coded_height: c_uint,
    pub display_area: Rect32,
    pub chroma_format: c_int,
    pub bitrate: c_uint,
    pub display_aspect_ratio: [c_int; 2],
    pub video_signal_description: VideoSignalDescription,
    pub seqhdr_data_length: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUVIDSOURCEDATAPACKET {
    pub flags: tcu_ulong,
    pub payload_size: tcu_ulong,
    pub payload: *const u8,
    pub timestamp: i64,
}

/// Only the head of CUVIDPICPARAMS is read; the parser (or [`crate::cuvid`]) owns the struct.
#[repr(C)]
pub struct CUVIDPICPARAMS_HEAD {
    pub PicWidthInMbs: c_int,
    pub FrameHeightInMbs: c_int,
    pub CurrPicIdx: c_int,
    pub field_pic_flag: c_int,
    pub bottom_field_flag: c_int,
    pub second_field: c_int,
    pub nBitstreamDataLen: c_uint,
    pub pBitstreamData: *const u8,
    pub nNumSlices: c_uint,
    pub pSliceDataOffsets: *const c_uint,
    pub ref_pic_flag: c_int,
    pub intra_pic_flag: c_int,
}

pub type PFNVIDSEQUENCECALLBACK =
    Option<unsafe extern "system" fn(*mut c_void, *mut CUVIDEOFORMAT) -> c_int>;
pub type PFNVIDDECODECALLBACK =
    Option<unsafe extern "system" fn(*mut c_void, *mut CUVIDPICPARAMS_HEAD) -> c_int>;
pub type PFNVIDDISPLAYCALLBACK =
    Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> c_int>;
pub type PFNOTHERCALLBACK = Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> c_int>;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUVIDPARSERPARAMS {
    pub CodecType: c_int,
    pub ulMaxNumDecodeSurfaces: c_uint,
    pub ulClockRate: c_uint,
    pub ulErrorThreshold: c_uint,
    pub ulMaxDisplayDelay: c_uint,
    /// bAnnexb:1, bMemoryOptimize:1, uReserved:30
    pub bits: c_uint,
    pub uReserved1: [c_uint; 4],
    pub pUserData: *mut c_void,
    pub pfnSequenceCallback: PFNVIDSEQUENCECALLBACK,
    pub pfnDecodePicture: PFNVIDDECODECALLBACK,
    pub pfnDisplayPicture: PFNVIDDISPLAYCALLBACK,
    pub pfnGetOperatingPoint: PFNOTHERCALLBACK,
    pub pfnGetSEIMsg: PFNOTHERCALLBACK,
    pub pvReserved2: [*mut c_void; 5],
    pub pExtVideoInfo: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUVIDPROCPARAMS {
    pub progressive_frame: c_int,
    pub second_field: c_int,
    pub top_field_first: c_int,
    pub unpaired_field: c_int,
    pub reserved_flags: c_uint,
    pub reserved_zero: c_uint,
    pub raw_input_dptr: c_ulonglong,
    pub raw_input_pitch: c_uint,
    pub raw_input_format: c_uint,
    pub raw_output_dptr: c_ulonglong,
    pub raw_output_pitch: c_uint,
    pub Reserved1: c_uint,
    pub output_stream: CUstream,
    pub Reserved: [c_uint; 46],
    pub histogram_dptr: *mut c_ulonglong,
    pub Reserved2: [*mut c_void; 1],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CUVIDGETDECODESTATUS {
    pub decodeStatus: c_int,
    pub reserved: [c_uint; 31],
    pub pReserved: [*mut c_void; 8],
}

/// An all-zero C struct (every type above is valid zeroed).
#[inline]
pub fn zeroed<T: Copy>() -> T {
    unsafe { std::mem::zeroed() }
}

// values MSVC x64 prints for the dynlink headers (screen mirror's tools/layout_check.c)
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<CUDA_MEMCPY2D>() == 128);
    assert!(offset_of!(CUDA_MEMCPY2D, dstMemoryType) == 72);
    assert!(offset_of!(CUDA_MEMCPY2D, dstArray) == 96);
    assert!(offset_of!(CUDA_MEMCPY2D, WidthInBytes) == 112);
    assert!(size_of::<CUDA_EXTERNAL_MEMORY_HANDLE_DESC>() == 104);
    assert!(offset_of!(CUDA_EXTERNAL_MEMORY_HANDLE_DESC, size) == 24);
    assert!(size_of::<CUDA_EXTERNAL_SEMAPHORE_HANDLE_DESC>() == 96);
    assert!(size_of::<CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS>() == 144);
    assert!(offset_of!(CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS, flags) == 72);
    assert!(offset_of!(SemParamsInner, keyed_mutex_key) == 16);
    assert!(offset_of!(SemParamsInner, keyed_mutex_timeout_ms) == 24);
    assert!(size_of::<CUDA_EXTERNAL_MEMORY_MIPMAPPED_ARRAY_DESC>() == 120);
    assert!(size_of::<CUVIDDECODECAPS>() == 88);
    assert!(offset_of!(CUVIDDECODECAPS, bIsSupported) == 24);
    assert!(offset_of!(CUVIDDECODECAPS, nMaxWidth) == 28);
    assert!(offset_of!(CUVIDDECODECAPS, nMaxMBCount) == 36);
    assert!(size_of::<CUVIDDECODECREATEINFO>() == 112);
    assert!(offset_of!(CUVIDDECODECREATEINFO, CodecType) == 12);
    assert!(offset_of!(CUVIDDECODECREATEINFO, ulCreationFlags) == 20);
    assert!(offset_of!(CUVIDDECODECREATEINFO, Reserved1) == 40);
    assert!(offset_of!(CUVIDDECODECREATEINFO, display_area) == 44);
    assert!(offset_of!(CUVIDDECODECREATEINFO, OutputFormat) == 52);
    assert!(offset_of!(CUVIDDECODECREATEINFO, ulTargetWidth) == 60);
    assert!(offset_of!(CUVIDDECODECREATEINFO, vidLock) == 72);
    assert!(offset_of!(CUVIDDECODECREATEINFO, target_rect) == 80);
    assert!(offset_of!(CUVIDDECODECREATEINFO, Reserved2) == 92);
    assert!(size_of::<CUVIDRECONFIGUREDECODERINFO>() == 128);
    assert!(offset_of!(CUVIDRECONFIGUREDECODERINFO, display_area) == 68);
    assert!(offset_of!(CUVIDRECONFIGUREDECODERINFO, target_rect) == 76);
    assert!(size_of::<CUVIDEOFORMAT>() == 64);
    assert!(offset_of!(CUVIDEOFORMAT, min_num_decode_surfaces) == 15);
    assert!(offset_of!(CUVIDEOFORMAT, coded_width) == 16);
    assert!(offset_of!(CUVIDEOFORMAT, display_area) == 24);
    assert!(offset_of!(CUVIDEOFORMAT, chroma_format) == 40);
    assert!(offset_of!(CUVIDEOFORMAT, video_signal_description) == 56);
    assert!(offset_of!(CUVIDEOFORMAT, seqhdr_data_length) == 60);
    assert!(size_of::<CUVIDSOURCEDATAPACKET>() == 24);
    assert!(offset_of!(CUVIDSOURCEDATAPACKET, payload) == 8);
    assert!(offset_of!(CUVIDSOURCEDATAPACKET, timestamp) == 16);
    assert!(size_of::<CUVIDPARSERPARAMS>() == 136);
    assert!(offset_of!(CUVIDPARSERPARAMS, ulMaxDisplayDelay) == 16);
    assert!(offset_of!(CUVIDPARSERPARAMS, pUserData) == 40);
    assert!(offset_of!(CUVIDPARSERPARAMS, pfnSequenceCallback) == 48);
    assert!(offset_of!(CUVIDPARSERPARAMS, pExtVideoInfo) == 128);
    assert!(size_of::<CUVIDPROCPARAMS>() == 264);
    assert!(offset_of!(CUVIDPROCPARAMS, output_stream) == 56);
    assert!(offset_of!(CUVIDPROCPARAMS, histogram_dptr) == 248);
    assert!(size_of::<CUVIDGETDECODESTATUS>() == 192);
    assert!(offset_of!(CUVIDPICPARAMS_HEAD, CurrPicIdx) == 8);
    assert!(offset_of!(CUVIDPICPARAMS_HEAD, intra_pic_flag) == 60);
};

macro_rules! table {
    ($ty:ident, $dll:literal, $( $name:ident = $sym:literal : fn($($a:ty),*) -> $r:ty; )*) => {
        pub struct $ty {
            $( pub $name: unsafe extern "system" fn($($a),*) -> $r, )*
        }
        impl $ty {
            fn load_all(m: windows::Win32::Foundation::HMODULE) -> Result<$ty, String> {
                use windows::Win32::System::LibraryLoader::GetProcAddress;
                let mut missing = Vec::new();
                $(
                    let $name = unsafe { GetProcAddress(m, windows::core::PCSTR(concat!($sym, "\0").as_ptr())) };
                    if $name.is_none() { missing.push($sym); }
                )*
                if !missing.is_empty() {
                    return Err(format!(concat!($dll, " lacks: {}"), missing.join(", ")));
                }
                Ok($ty { $( $name: unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "system" fn($($a),*) -> $r>($name.unwrap()) }, )* })
            }
        }
    };
}

table! { Api, "nvcuda.dll",
    cuInit = "cuInit": fn(c_uint) -> CUresult;
    cuDriverGetVersion = "cuDriverGetVersion": fn(*mut c_int) -> CUresult;
    cuDeviceGetCount = "cuDeviceGetCount": fn(*mut c_int) -> CUresult;
    cuDeviceGet = "cuDeviceGet": fn(*mut CUdevice, c_int) -> CUresult;
    cuDeviceGetName = "cuDeviceGetName": fn(*mut c_char, c_int, CUdevice) -> CUresult;
    cuDeviceGetAttribute = "cuDeviceGetAttribute": fn(*mut c_int, c_int, CUdevice) -> CUresult;
    cuDeviceGetLuid = "cuDeviceGetLuid": fn(*mut c_char, *mut c_uint, CUdevice) -> CUresult;
    cuCtxCreate = "cuCtxCreate_v2": fn(*mut CUcontext, c_uint, CUdevice) -> CUresult;
    cuCtxDestroy = "cuCtxDestroy_v2": fn(CUcontext) -> CUresult;
    cuCtxPushCurrent = "cuCtxPushCurrent_v2": fn(CUcontext) -> CUresult;
    cuCtxPopCurrent = "cuCtxPopCurrent_v2": fn(*mut CUcontext) -> CUresult;
    cuCtxSetCurrent = "cuCtxSetCurrent": fn(CUcontext) -> CUresult;
    cuCtxGetCurrent = "cuCtxGetCurrent": fn(*mut CUcontext) -> CUresult;
    cuCtxGetStreamPriorityRange = "cuCtxGetStreamPriorityRange": fn(*mut c_int, *mut c_int) -> CUresult;
    cuStreamCreate = "cuStreamCreate": fn(*mut CUstream, c_uint) -> CUresult;
    cuStreamCreateWithPriority = "cuStreamCreateWithPriority": fn(*mut CUstream, c_uint, c_int) -> CUresult;
    cuStreamDestroy = "cuStreamDestroy_v2": fn(CUstream) -> CUresult;
    cuStreamSynchronize = "cuStreamSynchronize": fn(CUstream) -> CUresult;
    cuStreamQuery = "cuStreamQuery": fn(CUstream) -> CUresult;
    cuStreamWaitEvent = "cuStreamWaitEvent": fn(CUstream, CUevent, c_uint) -> CUresult;
    cuEventCreate = "cuEventCreate": fn(*mut CUevent, c_uint) -> CUresult;
    cuEventDestroy = "cuEventDestroy_v2": fn(CUevent) -> CUresult;
    cuEventRecord = "cuEventRecord": fn(CUevent, CUstream) -> CUresult;
    cuEventSynchronize = "cuEventSynchronize": fn(CUevent) -> CUresult;
    cuEventQuery = "cuEventQuery": fn(CUevent) -> CUresult;
    cuEventElapsedTime = "cuEventElapsedTime": fn(*mut f32, CUevent, CUevent) -> CUresult;
    cuModuleLoadData = "cuModuleLoadData": fn(*mut CUmodule, *const c_void) -> CUresult;
    cuModuleUnload = "cuModuleUnload": fn(CUmodule) -> CUresult;
    cuModuleGetFunction = "cuModuleGetFunction": fn(*mut CUfunction, CUmodule, *const c_char) -> CUresult;
    cuLaunchKernel = "cuLaunchKernel": fn(CUfunction, c_uint, c_uint, c_uint, c_uint, c_uint, c_uint, c_uint, CUstream, *mut *mut c_void, *mut *mut c_void) -> CUresult;
    cuMemHostAlloc = "cuMemHostAlloc": fn(*mut *mut c_void, usize, c_uint) -> CUresult;
    cuMemFreeHost = "cuMemFreeHost": fn(*mut c_void) -> CUresult;
    cuMemHostGetDevicePointer = "cuMemHostGetDevicePointer_v2": fn(*mut CUdeviceptr, *mut c_void, c_uint) -> CUresult;
    cuMemHostRegister = "cuMemHostRegister_v2": fn(*mut c_void, usize, c_uint) -> CUresult;
    cuMemHostUnregister = "cuMemHostUnregister": fn(*mut c_void) -> CUresult;
    cuMemAlloc = "cuMemAlloc_v2": fn(*mut CUdeviceptr, usize) -> CUresult;
    cuMemFree = "cuMemFree_v2": fn(CUdeviceptr) -> CUresult;
    cuMemsetD8Async = "cuMemsetD8Async": fn(CUdeviceptr, u8, usize, CUstream) -> CUresult;
    cuMemcpyDtoDAsync = "cuMemcpyDtoDAsync_v2": fn(CUdeviceptr, CUdeviceptr, usize, CUstream) -> CUresult;
    cuMemcpyDtoHAsync = "cuMemcpyDtoHAsync_v2": fn(*mut c_void, CUdeviceptr, usize, CUstream) -> CUresult;
    cuMemcpyHtoDAsync = "cuMemcpyHtoDAsync_v2": fn(CUdeviceptr, *const c_void, usize, CUstream) -> CUresult;
    cuMemcpy2DAsync = "cuMemcpy2DAsync_v2": fn(*const CUDA_MEMCPY2D, CUstream) -> CUresult;
    cuImportExternalMemory = "cuImportExternalMemory": fn(*mut CUexternalMemory, *const CUDA_EXTERNAL_MEMORY_HANDLE_DESC) -> CUresult;
    cuDestroyExternalMemory = "cuDestroyExternalMemory": fn(CUexternalMemory) -> CUresult;
    cuExternalMemoryGetMappedMipmappedArray = "cuExternalMemoryGetMappedMipmappedArray": fn(*mut CUmipmappedArray, CUexternalMemory, *const CUDA_EXTERNAL_MEMORY_MIPMAPPED_ARRAY_DESC) -> CUresult;
    cuMipmappedArrayGetLevel = "cuMipmappedArrayGetLevel": fn(*mut CUarray, CUmipmappedArray, c_uint) -> CUresult;
    cuMipmappedArrayDestroy = "cuMipmappedArrayDestroy": fn(CUmipmappedArray) -> CUresult;
    cuImportExternalSemaphore = "cuImportExternalSemaphore": fn(*mut CUexternalSemaphore, *const CUDA_EXTERNAL_SEMAPHORE_HANDLE_DESC) -> CUresult;
    cuDestroyExternalSemaphore = "cuDestroyExternalSemaphore": fn(CUexternalSemaphore) -> CUresult;
    cuSignalExternalSemaphoresAsync = "cuSignalExternalSemaphoresAsync": fn(*const CUexternalSemaphore, *const CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS, c_uint, CUstream) -> CUresult;
    cuWaitExternalSemaphoresAsync = "cuWaitExternalSemaphoresAsync": fn(*const CUexternalSemaphore, *const CUDA_EXTERNAL_SEMAPHORE_SIGNAL_PARAMS, c_uint, CUstream) -> CUresult;
    cuGraphicsD3D11RegisterResource = "cuGraphicsD3D11RegisterResource": fn(*mut CUgraphicsResource, *mut c_void, c_uint) -> CUresult;
    cuGraphicsUnregisterResource = "cuGraphicsUnregisterResource": fn(CUgraphicsResource) -> CUresult;
    cuGraphicsMapResources = "cuGraphicsMapResources": fn(c_uint, *mut CUgraphicsResource, CUstream) -> CUresult;
    cuGraphicsUnmapResources = "cuGraphicsUnmapResources": fn(c_uint, *mut CUgraphicsResource, CUstream) -> CUresult;
    cuGraphicsSubResourceGetMappedArray = "cuGraphicsSubResourceGetMappedArray": fn(*mut CUarray, CUgraphicsResource, c_uint, c_uint) -> CUresult;
    cuGetErrorName = "cuGetErrorName": fn(CUresult, *mut *const c_char) -> CUresult;
    cuGetErrorString = "cuGetErrorString": fn(CUresult, *mut *const c_char) -> CUresult;
}

table! { Cuvid, "nvcuvid.dll",
    cuvidGetDecoderCaps = "cuvidGetDecoderCaps": fn(*mut CUVIDDECODECAPS) -> CUresult;
    cuvidCreateDecoder = "cuvidCreateDecoder": fn(*mut CUvideodecoder, *mut CUVIDDECODECREATEINFO) -> CUresult;
    cuvidDestroyDecoder = "cuvidDestroyDecoder": fn(CUvideodecoder) -> CUresult;
    cuvidDecodePicture = "cuvidDecodePicture": fn(CUvideodecoder, *mut CUVIDPICPARAMS_HEAD) -> CUresult;
    cuvidGetDecodeStatus = "cuvidGetDecodeStatus": fn(CUvideodecoder, c_int, *mut CUVIDGETDECODESTATUS) -> CUresult;
    cuvidReconfigureDecoder = "cuvidReconfigureDecoder": fn(CUvideodecoder, *mut CUVIDRECONFIGUREDECODERINFO) -> CUresult;
    cuvidMapVideoFrame64 = "cuvidMapVideoFrame64": fn(CUvideodecoder, c_int, *mut c_ulonglong, *mut c_uint, *mut CUVIDPROCPARAMS) -> CUresult;
    cuvidUnmapVideoFrame64 = "cuvidUnmapVideoFrame64": fn(CUvideodecoder, c_ulonglong) -> CUresult;
    cuvidCtxLockCreate = "cuvidCtxLockCreate": fn(*mut CUvideoctxlock, CUcontext) -> CUresult;
    cuvidCtxLockDestroy = "cuvidCtxLockDestroy": fn(CUvideoctxlock) -> CUresult;
    cuvidCreateVideoParser = "cuvidCreateVideoParser": fn(*mut CUvideoparser, *mut CUVIDPARSERPARAMS) -> CUresult;
    cuvidParseVideoData = "cuvidParseVideoData": fn(CUvideoparser, *mut CUVIDSOURCEDATAPACKET) -> CUresult;
    cuvidDestroyVideoParser = "cuvidDestroyVideoParser": fn(CUvideoparser) -> CUresult;
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();
static CUVID: OnceLock<Result<Cuvid, String>> = OnceLock::new();
static NVCUDA: OnceLock<usize> = OnceLock::new();

/// NVIDIA's Authenticode signer on the driver's user-mode DLLs.
pub const NVIDIA_SIGNER: &str = "NVIDIA Corporation";

/// A driver DLL from System32 only, after its embedded signature names NVIDIA (a planted or
/// tampered copy is refused before any of its code runs).
fn system32_signed(name: &str) -> Result<windows::Win32::Foundation::HMODULE, String> {
    tetherly_windows::dll::load_signed_system_dll(name, NVIDIA_SIGNER)
}

/// nvcuda.dll from System32, signature checked, loaded once for the process and never unloaded.
pub fn load() -> Result<&'static Api, String> {
    API.get_or_init(|| {
        let m = system32_signed("nvcuda.dll")
            .map_err(|e| format!("no usable NVIDIA driver: {e}"))?;
        let _ = NVCUDA.set(m.0 as usize);
        Api::load_all(m)
    })
    .as_ref()
    .map_err(|e| e.clone())
}

/// nvcuvid.dll from System32, signature checked, loaded once for the process and never unloaded.
pub fn load_nvcuvid() -> Result<&'static Cuvid, String> {
    CUVID
        .get_or_init(|| {
            let m = system32_signed("nvcuvid.dll")
                .map_err(|e| format!("the NVIDIA driver lacks usable NVDEC support: {e}"))?;
            Cuvid::load_all(m)
        })
        .as_ref()
        .map_err(|e| e.clone())
}

/// An nvcuda.dll entry point newer drivers have and the table does not require; None before
/// [`load`] or when the driver lacks it. `sym` ends with a NUL.
pub(crate) fn optional(sym: &'static [u8]) -> Option<unsafe extern "system" fn() -> isize> {
    let m = windows::Win32::Foundation::HMODULE(*NVCUDA.get()? as *mut c_void);
    unsafe {
        windows::Win32::System::LibraryLoader::GetProcAddress(m, windows::core::PCSTR(sym.as_ptr()))
    }
}

/// Both DLLs, nvcuda.dll first: what NVDEC decoding needs.
pub fn load_nvdec() -> Result<(), String> {
    load()?;
    load_nvcuvid()?;
    Ok(())
}

/// Panics before a successful [`load`].
#[inline]
pub fn api() -> &'static Api {
    match API.get() {
        Some(Ok(a)) => a,
        _ => panic!("CUDA API used before load()"),
    }
}

/// Panics before a successful [`load_nvcuvid`].
#[inline]
pub fn cuvid() -> &'static Cuvid {
    match CUVID.get() {
        Some(Ok(a)) => a,
        _ => panic!("CUVID API used before load()"),
    }
}

/// `NAME (code)`: the context's error lines.
pub fn error_name(r: CUresult) -> String {
    let mut p: *const c_char = std::ptr::null();
    if let Some(Ok(a)) = API.get() {
        unsafe { (a.cuGetErrorName)(r, &mut p) };
    }
    if p.is_null() {
        format!("CUDA error {r}")
    } else {
        format!(
            "{} ({r})",
            unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy()
        )
    }
}

/// `NAME (code: description)`: the decoders' error lines.
pub fn error_text(r: CUresult) -> String {
    let (mut name, mut desc): (*const c_char, *const c_char) = (std::ptr::null(), std::ptr::null());
    if let Some(Ok(a)) = API.get() {
        unsafe {
            (a.cuGetErrorName)(r, &mut name);
            (a.cuGetErrorString)(r, &mut desc);
        }
    }
    let s = |p: *const c_char, d: &str| {
        if p.is_null() {
            d.to_string()
        } else {
            unsafe { std::ffi::CStr::from_ptr(p) }
                .to_string_lossy()
                .into_owned()
        }
    };
    format!(
        "{} ({}: {})",
        s(name, "CUDA_ERROR_?"),
        r,
        s(desc, "no description")
    )
}

/// `what: NAME (code: description)` on failure.
pub fn ok(r: CUresult, what: &str) -> Result<(), String> {
    if r == CUDA_SUCCESS {
        Ok(())
    } else {
        Err(format!("{what}: {}", error_text(r)))
    }
}

/// `what: NAME (code)` on failure (the context's wording).
pub(crate) fn ok_name(r: CUresult, what: &str) -> Result<(), String> {
    if r == CUDA_SUCCESS {
        Ok(())
    } else {
        Err(format!("{what}: {}", error_name(r)))
    }
}
