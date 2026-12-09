#pragma once
// COM identities shared by the receiver, the installer and the filter.
#include <windows.h>

namespace cm::ids {

// {6B9F3C1E-2D47-4A58-9E31-7C0D5A2F8B64}
inline constexpr GUID kDsFilterClsid = {0x6b9f3c1e, 0x2d47, 0x4a58, {0x9e, 0x31, 0x7c, 0x0d, 0x5a, 0x2f, 0x8b, 0x64}};
inline constexpr wchar_t kDsFilterClsidStr[] = L"{6B9F3C1E-2D47-4A58-9E31-7C0D5A2F8B64}";

// CLSID_AudioInputDeviceCategory
inline constexpr wchar_t kAudioInputCategoryStr[] = L"{33D9A762-90C8-11D0-BD43-00A0C911CE86}";

inline constexpr wchar_t kDsSuffix[] = L" Microphone (Tether fast)";
// only for DllInstall; the receiver registers the phone's real name at run time
inline constexpr wchar_t kDsDefaultFriendlyName[] = L"iPhone Microphone";

}  // namespace cm::ids
