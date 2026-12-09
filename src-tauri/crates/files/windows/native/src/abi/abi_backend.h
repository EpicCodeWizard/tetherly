#pragma once

#include <string>

#include "backend/fs_backend.h"
#include "tetherfs_volume.h"

namespace tether {

// FsBackend over the host's tfv_backend table.
class AbiBackend : public FsBackend {
public:
    explicit AbiBackend(const tfv_backend& b) : b_(b) {}

    std::vector<Entry> enumerate(const std::wstring& path, FsError& err) override;
    std::optional<Entry> stat(const std::wstring& path, FsError& err) override;
    int readRange(const std::wstring& path, uint64_t offset, uint32_t length, uint8_t* out,
                  FsError& err) override;
    int readRangeStreamed(const std::wstring& path, uint64_t offset, uint32_t length, uint8_t* out,
                          FsError& err, const ReadProgressFn& progress) override;
    FsError enumerateTree(const std::wstring& root, const TreeChunkFn& onChunk) override;
    bool deviceInfo(DeviceInfo& out) override;
    FsError createNode(const std::wstring& path, bool directory) override;
    int writeRange(const std::wstring& path, uint64_t offset, const uint8_t* data, uint32_t length,
                   FsError& err) override;
    FsError truncate(const std::wstring& path, uint64_t size) override;
    FsError removeNode(const std::wstring& path) override;
    FsError renameNode(const std::wstring& fromPath, const std::wstring& toPath) override;
    FsError setAttr(const std::wstring& path, uint64_t modified, uint8_t flags) override;
    void setRequestTimeoutMs(unsigned ms) override;
    std::wstring displayName() const override;
    bool connected() const override;

private:
    tfv_backend b_;
};

} // namespace tether
