// COM plumbing and registration. DllRegisterServer registers only the class; the receiver adds the
// device entry with the phone's name through CmRegisterDevice at run time.
#include "ds_filter.h"
#include "ids.h"
#include "diag.h"
#include <olectl.h>

using namespace cm;

CFactoryTemplate g_Templates[] = {
    {L"ContinuityMicrophone DirectShow source", &ids::kDsFilterClsid, MicSource::CreateInstance, nullptr, nullptr},
};
int g_cTemplates = sizeof(g_Templates) / sizeof(g_Templates[0]);

extern "C" BOOL WINAPI DllEntryPoint(HINSTANCE, ULONG, LPVOID);

BOOL APIENTRY DllMain(HINSTANCE h, DWORD reason, LPVOID reserved) {
    return DllEntryPoint(h, reason, reserved);
}

namespace {

constexpr wchar_t kInstanceKeyFmt[] = L"Software\\Classes\\CLSID\\%s\\Instance\\%s";

HRESULT registerCategoryEntry(const wchar_t* friendlyName) {
    IFilterMapper2* fm = nullptr;
    HRESULT hr = CoCreateInstance(CLSID_FilterMapper2, nullptr, CLSCTX_INPROC_SERVER, IID_IFilterMapper2, (void**)&fm);
    if (FAILED(hr)) return hr;
    REGPINTYPES types[] = {{&MEDIATYPE_Audio, &MEDIASUBTYPE_PCM}, {&MEDIATYPE_Audio, &MEDIASUBTYPE_IEEE_FLOAT}};
    REGFILTERPINS2 pin{};
    pin.dwFlags = REG_PINFLAG_B_OUTPUT;
    pin.cInstances = 1;
    pin.nMediaTypes = 2;
    pin.lpMediaType = types;
    pin.clsPinCategory = &PIN_CATEGORY_CAPTURE;
    REGFILTER2 rf2{};
    rf2.dwVersion = 2;
    rf2.dwMerit = MERIT_DO_NOT_USE;
    rf2.cPins2 = 1;
    rf2.rgPins2 = &pin;
    hr = fm->RegisterFilter(ids::kDsFilterClsid, friendlyName, nullptr, &CLSID_AudioInputDeviceCategory,
                            ids::kDsFilterClsidStr, &rf2);
    fm->Release();
    return hr;
}

HRESULT unregisterCategoryEntry() {
    IFilterMapper2* fm = nullptr;
    HRESULT hr = CoCreateInstance(CLSID_FilterMapper2, nullptr, CLSCTX_INPROC_SERVER, IID_IFilterMapper2, (void**)&fm);
    if (FAILED(hr)) return hr;
    hr = fm->UnregisterFilter(&CLSID_AudioInputDeviceCategory, ids::kDsFilterClsidStr, ids::kDsFilterClsid);
    fm->Release();
    return hr;
}

LSTATUS copyValues(HKEY src, HKEY dst) {
    DWORD idx = 0;
    wchar_t name[256];
    BYTE data[4096];
    while (true) {
        DWORD nameLen = 256, dataLen = sizeof(data), type = 0;
        LSTATUS s = RegEnumValueW(src, idx++, name, &nameLen, nullptr, &type, data, &dataLen);
        if (s == ERROR_NO_MORE_ITEMS) return ERROR_SUCCESS;
        if (s != ERROR_SUCCESS) return s;
        s = RegSetValueExW(dst, name, 0, type, data, dataLen);
        if (s != ERROR_SUCCESS) return s;
    }
}

}  // namespace

STDAPI DllRegisterServer() {
    return AMovieDllRegisterServer2(TRUE);
}

STDAPI DllUnregisterServer() {
    // best effort: drop a machine-wide entry left by /i:machine
    if (SUCCEEDED(CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED))) {
        unregisterCategoryEntry();
        CoUninitialize();
    }
    return AMovieDllRegisterServer2(FALSE);
}

STDAPI DllInstall(BOOL install, LPCWSTR cmdLine) {
    if (!cmdLine || _wcsicmp(cmdLine, L"machine") != 0) return E_INVALIDARG;
    HRESULT hr = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
    const bool uninit = SUCCEEDED(hr);
    hr = install ? registerCategoryEntry(ids::kDsDefaultFriendlyName) : unregisterCategoryEntry();
    if (uninit) CoUninitialize();
    return hr;
}

// Per user: HKCR is redirected to HKCU so IFilterMapper2 writes FilterData as it would machine-wide,
// then the entry is copied to the 32-bit view for 32-bit apps.
extern "C" HRESULT __stdcall CmRegisterDevice(const wchar_t* friendlyName, BOOL perUser) {
    if (!friendlyName || !*friendlyName) return E_INVALIDARG;
    HRESULT hrInit = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
    const bool uninit = SUCCEEDED(hrInit);
    HRESULT hr = S_OK;
    if (!perUser) {
        hr = registerCategoryEntry(friendlyName);
    } else {
        HKEY classes = nullptr;
        LSTATUS s = RegCreateKeyExW(HKEY_CURRENT_USER, L"Software\\Classes", 0, nullptr, 0,
                                    KEY_ALL_ACCESS | KEY_WOW64_64KEY, nullptr, &classes, nullptr);
        if (s != ERROR_SUCCESS) {
            hr = HRESULT_FROM_WIN32(s);
        } else {
            s = RegOverridePredefKey(HKEY_CLASSES_ROOT, classes);
            if (s != ERROR_SUCCESS) {
                hr = HRESULT_FROM_WIN32(s);
            } else {
                hr = registerCategoryEntry(friendlyName);
                RegOverridePredefKey(HKEY_CLASSES_ROOT, nullptr);
            }
            RegCloseKey(classes);
        }
        if (SUCCEEDED(hr)) {
            wchar_t path[256];
            swprintf(path, 256, kInstanceKeyFmt, ids::kAudioInputCategoryStr, ids::kDsFilterClsidStr);
            HKEY src = nullptr, dst = nullptr;
            if (RegOpenKeyExW(HKEY_CURRENT_USER, path, 0, KEY_READ | KEY_WOW64_64KEY, &src) == ERROR_SUCCESS) {
                if (RegCreateKeyExW(HKEY_CURRENT_USER, path, 0, nullptr, 0, KEY_ALL_ACCESS | KEY_WOW64_32KEY, nullptr,
                                    &dst, nullptr) == ERROR_SUCCESS) {
                    copyValues(src, dst);
                    RegCloseKey(dst);
                }
                RegCloseKey(src);
            } else {
                hr = HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND);  // the override did not take effect
            }
        }
    }
    if (uninit) CoUninitialize();
    return hr;
}

extern "C" HRESULT __stdcall CmUnregisterDevice(BOOL perUser) {
    if (!perUser) {
        HRESULT hrInit = CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);
        HRESULT hr = unregisterCategoryEntry();
        if (SUCCEEDED(hrInit)) CoUninitialize();
        return hr;
    }
    wchar_t path[256];
    swprintf(path, 256, kInstanceKeyFmt, ids::kAudioInputCategoryStr, ids::kDsFilterClsidStr);
    LSTATUS a = RegDeleteKeyExW(HKEY_CURRENT_USER, path, KEY_WOW64_64KEY, 0);
    LSTATUS b = RegDeleteKeyExW(HKEY_CURRENT_USER, path, KEY_WOW64_32KEY, 0);
    if (a != ERROR_SUCCESS && a != ERROR_FILE_NOT_FOUND) return HRESULT_FROM_WIN32(a);
    if (b != ERROR_SUCCESS && b != ERROR_FILE_NOT_FOUND) return HRESULT_FROM_WIN32(b);
    return S_OK;
}
