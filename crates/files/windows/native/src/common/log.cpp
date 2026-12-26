#include "common/log.h"

#include <cstdarg>
#include <cstdio>
#include <mutex>
#include <windows.h>

namespace tether {
namespace {
std::mutex g_mutex;
std::wstring g_logPath;
LogSink g_sink = nullptr;
void* g_sinkCtx = nullptr;
}

void setLogSink(LogSink sink, void* ctx) {
    std::lock_guard<std::mutex> lock(g_mutex);
    g_sink = sink;
    g_sinkCtx = ctx;
}

void setLogFile(const std::wstring& path) {
    std::lock_guard<std::mutex> lock(g_mutex);
    g_logPath = path;
}

void logLine(const std::wstring& line) {
    std::lock_guard<std::mutex> lock(g_mutex);
    if (g_sink) {
        // the host timestamps and writes it
        g_sink(g_sinkCtx, reinterpret_cast<const uint16_t*>(line.data()), static_cast<uint32_t>(line.size()));
        return;
    }
    SYSTEMTIME t;
    GetLocalTime(&t);
    wchar_t stamp[32];
    swprintf_s(stamp, L"%02u:%02u:%02u.%03u", t.wHour, t.wMinute, t.wSecond, t.wMilliseconds);
    fwprintf(stderr, L"%s %s\n", stamp, line.c_str());
    fflush(stderr);
    if (!g_logPath.empty()) {
        if (FILE* f = _wfopen(g_logPath.c_str(), L"a, ccs=UTF-8")) {
            fwprintf(f, L"%s %s\n", stamp, line.c_str());
            fclose(f);
        }
    }
}

void logf(const wchar_t* fmt, ...) {
    wchar_t buf[1024];
    va_list args;
    va_start(args, fmt);
    _vsnwprintf_s(buf, _TRUNCATE, fmt, args);
    va_end(args);
    logLine(buf);
}

} // namespace tether
