#pragma once

#include <cstdint>
#include <windows.h>

namespace tether {

// FILETIME <-> the wire's single 64-bit tick count, keeping the high bits

inline uint64_t fileTimeToTicks(const FILETIME& ft) {
    ULARGE_INTEGER u;
    u.LowPart = ft.dwLowDateTime;
    u.HighPart = ft.dwHighDateTime;
    return u.QuadPart;
}

inline FILETIME ticksToFileTime(uint64_t ticks) {
    ULARGE_INTEGER u;
    u.QuadPart = ticks;
    FILETIME ft;
    ft.dwLowDateTime = u.LowPart;
    ft.dwHighDateTime = u.HighPart;
    return ft;
}

inline LARGE_INTEGER fileTimeToLargeInteger(const FILETIME& ft) {
    LARGE_INTEGER li;
    li.LowPart = ft.dwLowDateTime;
    li.HighPart = static_cast<LONG>(ft.dwHighDateTime);
    return li;
}

} // namespace tether
