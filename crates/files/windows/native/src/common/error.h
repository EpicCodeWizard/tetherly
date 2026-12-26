#pragma once

namespace tether {

// Same values as the wire Status.
enum class FsError {
    Ok = 0,
    NotFound,
    AccessDenied,
    NotConnected,
    Io,
};

inline const wchar_t* toString(FsError e) {
    switch (e) {
        case FsError::Ok:           return L"ok";
        case FsError::NotFound:     return L"not found";
        case FsError::AccessDenied: return L"access denied";
        case FsError::NotConnected: return L"not connected";
        case FsError::Io:           return L"io error";
    }
    return L"unknown";
}

} // namespace tether
