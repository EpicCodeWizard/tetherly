#pragma once

#include <cstdint>
#include <functional>
#include <optional>
#include <string>
#include <vector>
#include <windows.h>

#include "common/error.h"

namespace tether {

// Times are FILETIME; backend paths are POSIX ('/' is the device root).
struct Entry {
    std::wstring name;
    bool isDir = false;
    bool isSymlink = false;
    std::wstring symlinkTarget; // backend path
    uint64_t size = 0;
    FILETIME created{};
    FILETIME modified{};
    FILETIME accessed{};
    FILETIME changed{};
    bool readOnly = false;
    bool hidden = false;
    // reading it makes the phone export a whole asset (Photos, Music)
    bool remoteContent = false;
};

struct DeviceInfo {
    std::wstring name;
    uint64_t totalCapacity = 0;
    uint64_t freeCapacity = 0;
};

// Once per directory, parents before children; symlinks are leaves. Return false to stop.
using TreeChunkFn =
    std::function<bool(const std::wstring& dirPath, const std::vector<Entry>& entries, bool partial)>;

class FsBackend {
public:
    virtual ~FsBackend() = default;

    virtual std::vector<Entry> enumerate(const std::wstring& path, FsError& err) = 0;
    virtual std::optional<Entry> stat(const std::wstring& path, FsError& err) = 0;

    // -1 on failure, err carries the reason
    virtual int readRange(const std::wstring& path, uint64_t offset, uint32_t length,
                          uint8_t* out, FsError& err) = 0;

    // calls progress(filled) as bytes land in out
    using ReadProgressFn = std::function<void(uint32_t filled)>;
    virtual int readRangeStreamed(const std::wstring& path, uint64_t offset, uint32_t length,
                                  uint8_t* out, FsError& err, const ReadProgressFn& progress) {
        int n = readRange(path, offset, length, out, err);
        if (n > 0 && progress) progress(static_cast<uint32_t>(n));
        return n;
    }

    // default: breadth-first on enumerate()
    virtual FsError enumerateTree(const std::wstring& root, const TreeChunkFn& onChunk);

    virtual bool deviceInfo(DeviceInfo& out) {
        (void)out;
        return false;
    }

    // default: AccessDenied
    virtual FsError createNode(const std::wstring& path, bool directory) {
        (void)path;
        (void)directory;
        return FsError::AccessDenied;
    }
    virtual int writeRange(const std::wstring& path, uint64_t offset, const uint8_t* data,
                           uint32_t length, FsError& err) {
        (void)path;
        (void)offset;
        (void)data;
        (void)length;
        err = FsError::AccessDenied;
        return -1;
    }
    virtual FsError truncate(const std::wstring& path, uint64_t size) {
        (void)path;
        (void)size;
        return FsError::AccessDenied;
    }
    virtual FsError removeNode(const std::wstring& path) {
        (void)path;
        return FsError::AccessDenied;
    }
    virtual FsError renameNode(const std::wstring& fromPath, const std::wstring& toPath) {
        (void)fromPath;
        (void)toPath;
        return FsError::AccessDenied;
    }
    virtual FsError setAttr(const std::wstring& path, uint64_t modified, uint8_t flags) {
        (void)path;
        (void)modified;
        (void)flags;
        return FsError::AccessDenied;
    }

    virtual void setRequestTimeoutMs(unsigned ms) { (void)ms; }

    virtual std::wstring displayName() const = 0;
    virtual bool connected() const = 0;
};

} // namespace tether
