//! COM identities shared with the DirectShow filter and the installers.

use windows_core::GUID;

pub const DS_FILTER_CLSID: GUID = GUID::from_u128(0x6b9f3c1e_2d47_4a58_9e31_7c0d5a2f8b64);
pub const DS_FILTER_CLSID_STR: &str = "{6B9F3C1E-2D47-4A58-9E31-7C0D5A2F8B64}";

/// CLSID_AudioInputDeviceCategory.
pub const AUDIO_INPUT_CATEGORY_STR: &str = "{33D9A762-90C8-11D0-BD43-00A0C911CE86}";

pub const DS_SUFFIX: &str = " Microphone (Tether fast)";
pub const DS_DLL_NAME: &str = "continuitymicrophone_ds.dll";
