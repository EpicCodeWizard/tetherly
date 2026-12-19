//! The Windows file picker for uploads (the page cannot see paths of files it picks itself).

/// Photos and videos the user picked; empty when cancelled. `owner` is the window's HWND (0 for
/// none). Blocks: call it off the UI thread.
#[cfg(windows)]
pub fn pick_media(owner: isize) -> Result<Vec<String>, String> {
    use windows::core::w;
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, SIGDN_FILESYSPATH};

    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let out = (|| -> windows::core::Result<Vec<String>> {
            let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            d.SetOptions(FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM)?;
            d.SetTitle(&windows::core::HSTRING::from(i18n::t("photos.backend.pickerTitle")))?;
            let media = windows::core::HSTRING::from(i18n::t("photos.backend.pickerMedia"));
            let all = windows::core::HSTRING::from(i18n::t("photos.backend.pickerAll"));
            let types = [
                COMDLG_FILTERSPEC {
                    pszName: windows::core::PCWSTR(media.as_ptr()),
                    pszSpec: w!("*.heic;*.heif;*.jpg;*.jpeg;*.png;*.dng;*.tif;*.tiff;*.gif;*.webp;*.avif;*.mov;*.mp4;*.m4v"),
                },
                COMDLG_FILTERSPEC { pszName: windows::core::PCWSTR(all.as_ptr()), pszSpec: w!("*.*") },
            ];
            d.SetFileTypes(&types)?;
            let parent = (owner != 0).then_some(HWND(owner as *mut _));
            if let Err(e) = d.Show(parent) {
                if e.code() == ERROR_CANCELLED.to_hresult() {
                    return Ok(Vec::new());
                }
                return Err(e);
            }
            let items = d.GetResults()?;
            let mut paths = Vec::new();
            for i in 0..items.GetCount()? {
                let p = items.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
                if let Ok(s) = p.to_string() {
                    paths.push(s);
                }
                CoTaskMemFree(Some(p.0 as *const _));
            }
            Ok(paths)
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        out.map_err(|e| i18n::tf("photos.backend.pickerError", &[("error", &e)]))
    }
}

#[cfg(not(windows))]
pub fn pick_media(_owner: isize) -> Result<Vec<String>, String> {
    Err(i18n::t("photos.backend.pickerNeedsWindows").into())
}
