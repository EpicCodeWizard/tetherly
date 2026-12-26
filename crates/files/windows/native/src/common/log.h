#pragma once

#include <cstdint>
#include <string>

namespace tether {

// With a sink set (the host's logger) every line goes there; else stderr and the log file.
using LogSink = void (*)(void* ctx, const uint16_t* line, uint32_t len);
void setLogSink(LogSink sink, void* ctx);
void setLogFile(const std::wstring& path);
void logLine(const std::wstring& line);
void logf(const wchar_t* fmt, ...);

} // namespace tether
