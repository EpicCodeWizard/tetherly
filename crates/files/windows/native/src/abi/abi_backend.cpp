#include "abi/abi_backend.h"

#include "common/ft_util.h"

namespace tether {
namespace {

static_assert(sizeof(wchar_t) == sizeof(uint16_t), "UTF-16 wchar_t expected");

const uint16_t* u16(const std::wstring& s) {
    return reinterpret_cast<const uint16_t*>(s.data());
}
uint32_t len32(const std::wstring& s) {
    return static_cast<uint32_t>(s.size());
}

FsError toError(int32_t s) {
    switch (s) {
        case TFV_OK: return FsError::Ok;
        case TFV_NOT_FOUND: return FsError::NotFound;
        case TFV_ACCESS_DENIED: return FsError::AccessDenied;
        case TFV_NOT_CONNECTED: return FsError::NotConnected;
        default: return FsError::Io;
    }
}

Entry fromAbi(const tfv_entry& a) {
    Entry e;
    e.name.assign(reinterpret_cast<const wchar_t*>(a.name), a.name_len);
    e.symlinkTarget.assign(reinterpret_cast<const wchar_t*>(a.symlink_target), a.symlink_target_len);
    e.isDir = (a.flags & TFV_ENTRY_DIR) != 0;
    e.isSymlink = (a.flags & TFV_ENTRY_SYMLINK) != 0;
    e.readOnly = (a.flags & TFV_ENTRY_READONLY) != 0;
    e.hidden = (a.flags & TFV_ENTRY_HIDDEN) != 0;
    e.size = a.size;
    e.created = ticksToFileTime(a.created);
    e.modified = ticksToFileTime(a.modified);
    e.accessed = ticksToFileTime(a.accessed);
    e.changed = ticksToFileTime(a.changed);
    return e;
}

void pushEntry(void* ctx, const tfv_entry* e) {
    static_cast<std::vector<Entry>*>(ctx)->push_back(fromAbi(*e));
}

void setString(void* ctx, const uint16_t* s, uint32_t len) {
    static_cast<std::wstring*>(ctx)->assign(reinterpret_cast<const wchar_t*>(s), len);
}

int32_t onChunk(void* ctx, const uint16_t* dir, uint32_t dirLen, const tfv_entry* entries,
                uint32_t count, int32_t partial) {
    const auto& fn = *static_cast<const TreeChunkFn*>(ctx);
    std::vector<Entry> list;
    list.reserve(count);
    for (uint32_t i = 0; i < count; ++i) {
        list.push_back(fromAbi(entries[i]));
    }
    std::wstring d(reinterpret_cast<const wchar_t*>(dir), dirLen);
    return fn(d, list, partial != 0) ? 1 : 0;
}

} // namespace

std::vector<Entry> AbiBackend::enumerate(const std::wstring& path, FsError& err) {
    std::vector<Entry> out;
    err = toError(b_.enumerate(b_.ctx, u16(path), len32(path), &pushEntry, &out));
    if (err != FsError::Ok) out.clear();
    return out;
}

std::optional<Entry> AbiBackend::stat(const std::wstring& path, FsError& err) {
    std::vector<Entry> out;
    err = toError(b_.stat(b_.ctx, u16(path), len32(path), &pushEntry, &out));
    if (err != FsError::Ok || out.empty()) {
        if (err == FsError::Ok) err = FsError::Io;
        return std::nullopt;
    }
    return std::move(out.front());
}

int AbiBackend::readRange(const std::wstring& path, uint64_t offset, uint32_t length, uint8_t* out,
                          FsError& err) {
    uint32_t done = 0;
    err = toError(b_.read(b_.ctx, u16(path), len32(path), offset, length, out, &done));
    return err == FsError::Ok ? static_cast<int>(done) : -1;
}

namespace {
void onReadProgress(void* ctx, uint32_t filled) {
    (*static_cast<const FsBackend::ReadProgressFn*>(ctx))(filled);
}
} // namespace

int AbiBackend::readRangeStreamed(const std::wstring& path, uint64_t offset, uint32_t length,
                                  uint8_t* out, FsError& err, const ReadProgressFn& progress) {
    if (!b_.read_streamed || !progress) {
        return FsBackend::readRangeStreamed(path, offset, length, out, err, progress);
    }
    uint32_t done = 0;
    err = toError(b_.read_streamed(b_.ctx, u16(path), len32(path), offset, length, out, &done,
                                   &onReadProgress, const_cast<ReadProgressFn*>(&progress)));
    return err == FsError::Ok ? static_cast<int>(done) : -1;
}

FsError AbiBackend::enumerateTree(const std::wstring& root, const TreeChunkFn& fn) {
    if (!b_.enumerate_tree) {
        return FsBackend::enumerateTree(root, fn); // breadth-first default
    }
    return toError(b_.enumerate_tree(b_.ctx, u16(root), len32(root), &onChunk,
                                     const_cast<TreeChunkFn*>(&fn)));
}

bool AbiBackend::deviceInfo(DeviceInfo& out) {
    if (!b_.device_info) return false;
    uint64_t total = 0, free = 0;
    std::wstring name = out.name;
    if (b_.device_info(b_.ctx, &setString, &name, &total, &free) == 0) return false;
    out.name = std::move(name);
    out.totalCapacity = total;
    out.freeCapacity = free;
    return true;
}

FsError AbiBackend::createNode(const std::wstring& path, bool directory) {
    if (!b_.create_node) return FsError::AccessDenied;
    return toError(b_.create_node(b_.ctx, u16(path), len32(path), directory ? 1 : 0));
}

int AbiBackend::writeRange(const std::wstring& path, uint64_t offset, const uint8_t* data,
                           uint32_t length, FsError& err) {
    if (!b_.write) {
        err = FsError::AccessDenied;
        return -1;
    }
    uint32_t done = 0;
    err = toError(b_.write(b_.ctx, u16(path), len32(path), offset, data, length, &done));
    return err == FsError::Ok ? static_cast<int>(done) : -1;
}

FsError AbiBackend::truncate(const std::wstring& path, uint64_t size) {
    if (!b_.truncate) return FsError::AccessDenied;
    return toError(b_.truncate(b_.ctx, u16(path), len32(path), size));
}

FsError AbiBackend::removeNode(const std::wstring& path) {
    if (!b_.remove_node) return FsError::AccessDenied;
    return toError(b_.remove_node(b_.ctx, u16(path), len32(path)));
}

FsError AbiBackend::renameNode(const std::wstring& fromPath, const std::wstring& toPath) {
    if (!b_.rename_node) return FsError::AccessDenied;
    return toError(b_.rename_node(b_.ctx, u16(fromPath), len32(fromPath), u16(toPath), len32(toPath)));
}

FsError AbiBackend::setAttr(const std::wstring& path, uint64_t modified, uint8_t flags) {
    if (!b_.set_attr) return FsError::AccessDenied;
    return toError(b_.set_attr(b_.ctx, u16(path), len32(path), modified, flags));
}

void AbiBackend::setRequestTimeoutMs(unsigned ms) {
    if (b_.set_request_timeout_ms) b_.set_request_timeout_ms(b_.ctx, ms);
}

std::wstring AbiBackend::displayName() const {
    std::wstring s;
    if (b_.display_name) b_.display_name(b_.ctx, &setString, &s);
    return s;
}

bool AbiBackend::connected() const {
    return b_.connected ? b_.connected(b_.ctx) != 0 : true;
}

} // namespace tether
