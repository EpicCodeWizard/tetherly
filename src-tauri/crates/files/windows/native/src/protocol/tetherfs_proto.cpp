#include "protocol/tetherfs_proto.h"

#include <cstring>

namespace tether::proto {
namespace {

class Writer {
public:
    void u8(uint8_t v) { buf_.push_back(v); }
    void u16(uint16_t v) {
        buf_.push_back(static_cast<uint8_t>(v & 0xFF));
        buf_.push_back(static_cast<uint8_t>((v >> 8) & 0xFF));
    }
    void u32(uint32_t v) {
        for (int i = 0; i < 4; ++i) {
            buf_.push_back(static_cast<uint8_t>((v >> (8 * i)) & 0xFF));
        }
    }
    void u64(uint64_t v) {
        for (int i = 0; i < 8; ++i) {
            buf_.push_back(static_cast<uint8_t>((v >> (8 * i)) & 0xFF));
        }
    }
    void str(const std::string& s) {
        u32(static_cast<uint32_t>(s.size()));
        buf_.insert(buf_.end(), s.begin(), s.end());
    }
    void bytes(const uint8_t* p, uint32_t len) {
        if (p && len) {
            buf_.insert(buf_.end(), p, p + len);
        }
    }
    std::vector<uint8_t> take() { return std::move(buf_); }

private:
    std::vector<uint8_t> buf_;
};

class Reader {
public:
    Reader(const uint8_t* p, uint32_t len) : p_(p), end_(p + len) {}

    bool u8(uint8_t& v) {
        if (p_ + 1 > end_) return false;
        v = *p_++;
        return true;
    }
    bool u16(uint16_t& v) {
        if (p_ + 2 > end_) return false;
        v = static_cast<uint16_t>(p_[0] | (p_[1] << 8));
        p_ += 2;
        return true;
    }
    bool u32(uint32_t& v) {
        if (p_ + 4 > end_) return false;
        v = static_cast<uint32_t>(p_[0]) | (static_cast<uint32_t>(p_[1]) << 8) |
            (static_cast<uint32_t>(p_[2]) << 16) | (static_cast<uint32_t>(p_[3]) << 24);
        p_ += 4;
        return true;
    }
    bool u64(uint64_t& v) {
        if (p_ + 8 > end_) return false;
        v = 0;
        for (int i = 0; i < 8; ++i) {
            v |= static_cast<uint64_t>(p_[i]) << (8 * i);
        }
        p_ += 8;
        return true;
    }
    bool str(std::string& s) {
        uint32_t len;
        if (!u32(len)) return false;
        // no pointer arithmetic with an untrusted length
        if (len > remaining()) return false;
        s.assign(reinterpret_cast<const char*>(p_), len);
        p_ += len;
        return true;
    }
    bool rest(std::vector<uint8_t>& out) {
        out.assign(p_, end_);
        p_ = end_;
        return true;
    }
    uint32_t remaining() const { return static_cast<uint32_t>(end_ - p_); }

private:
    const uint8_t* p_;
    const uint8_t* end_;
};

// caps against hostile frames; a Windows name is <= 255 chars
constexpr uint32_t kMaxNameBytes = 1024;
constexpr uint32_t kMaxTargetBytes = 8192;
// smallest serialized entry: 4 + 1 + 4 + 5 * 8; caps a reserve by the bytes present
constexpr uint32_t kMinEntryBytes = 49;
constexpr uint32_t kMaxReserveEntries = 65536;

uint32_t boundedEntryReserve(uint32_t count, uint32_t remainingBytes) {
    uint32_t maxByBytes = remainingBytes / kMinEntryBytes;
    uint32_t n = count < maxByBytes ? count : maxByBytes;
    return n < kMaxReserveEntries ? n : kMaxReserveEntries;
}

std::vector<uint8_t> frame(MsgType type, const std::vector<uint8_t>& payload) {
    Writer w;
    w.bytes(kMagic, 4);
    w.u16(kVersion);
    w.u16(static_cast<uint16_t>(type));
    w.u32(0); // flags
    w.u32(static_cast<uint32_t>(payload.size()));
    w.bytes(payload.data(), static_cast<uint32_t>(payload.size()));
    return w.take();
}

void writeEntry(Writer& w, const Entry& e) {
    w.str(e.name);
    uint8_t flags = 0;
    flags |= e.isDir ? 0x01 : 0;
    flags |= e.isSymlink ? 0x02 : 0;
    flags |= e.readOnly ? 0x04 : 0;
    flags |= e.hidden ? 0x08 : 0;
    w.u8(flags);
    w.str(e.symlinkTarget);
    w.u64(e.size);
    w.u64(e.created);
    w.u64(e.modified);
    w.u64(e.accessed);
    w.u64(e.changed);
}

bool readEntry(Reader& r, Entry& e) {
    uint8_t flags = 0;
    if (!r.str(e.name)) return false;
    // defends the fixed directory-fill buffer
    if (e.name.size() > kMaxNameBytes) return false;
    if (!r.u8(flags)) return false;
    e.isDir = (flags & 0x01) != 0;
    e.isSymlink = (flags & 0x02) != 0;
    e.readOnly = (flags & 0x04) != 0;
    e.hidden = (flags & 0x08) != 0;
    if (!r.str(e.symlinkTarget)) return false;
    if (e.symlinkTarget.size() > kMaxTargetBytes) return false;
    if (!r.u64(e.size)) return false;
    if (!r.u64(e.created)) return false;
    if (!r.u64(e.modified)) return false;
    if (!r.u64(e.accessed)) return false;
    if (!r.u64(e.changed)) return false;
    return true;
}

} // namespace

std::vector<uint8_t> encodeEnumerateRequest(const std::string& path) {
    Writer w;
    w.str(path);
    return frame(MsgType::ReqEnumerate, w.take());
}

std::vector<uint8_t> encodeStatRequest(const std::string& path) {
    Writer w;
    w.str(path);
    return frame(MsgType::ReqStat, w.take());
}

std::vector<uint8_t> encodeReadRequest(const std::string& path, uint64_t offset, uint32_t length) {
    Writer w;
    w.str(path);
    w.u64(offset);
    w.u32(length);
    return frame(MsgType::ReqRead, w.take());
}

std::vector<uint8_t> encodeEnumerateResponse(Status status, const std::vector<Entry>& entries) {
    Writer w;
    w.u32(static_cast<uint32_t>(status));
    w.u32(static_cast<uint32_t>(entries.size()));
    for (const auto& e : entries) {
        writeEntry(w, e);
    }
    return frame(MsgType::RespEnumerate, w.take());
}

std::vector<uint8_t> encodeStatResponse(Status status, const Entry& entry) {
    Writer w;
    w.u32(static_cast<uint32_t>(status));
    writeEntry(w, entry);
    return frame(MsgType::RespStat, w.take());
}

std::vector<uint8_t> encodeReadResponse(Status status, const uint8_t* data, uint32_t length) {
    Writer w;
    w.u32(static_cast<uint32_t>(status));
    w.u32(length);
    w.bytes(data, length);
    return frame(MsgType::RespRead, w.take());
}

std::vector<uint8_t> encodeEnumerateTreeRequest(const std::string& rootPath) {
    Writer w;
    w.str(rootPath);
    return frame(MsgType::ReqEnumerateTree, w.take());
}

std::vector<uint8_t> encodeTreeChunk(const std::string& dirPath, const std::vector<Entry>& entries,
                                     uint8_t chunkFlags) {
    Writer w;
    w.str(dirPath);
    w.u8(chunkFlags);
    w.u32(static_cast<uint32_t>(entries.size()));
    for (const auto& e : entries) {
        writeEntry(w, e);
    }
    return frame(MsgType::RespTreeChunk, w.take());
}

std::vector<uint8_t> encodeTreeEnd(Status status, uint8_t endFlags) {
    Writer w;
    w.u32(static_cast<uint32_t>(status));
    w.u8(endFlags);
    return frame(MsgType::RespTreeEnd, w.take());
}

std::vector<uint8_t> encodeDeviceInfoRequest() {
    return frame(MsgType::ReqDeviceInfo, {});
}

std::vector<uint8_t> encodeLinkInfoRequest() {
    return frame(MsgType::ReqLinkInfo, {});
}

bool decodeLinkInfoResponse(const uint8_t* p, uint32_t len, Status& status, uint8_t& flags, uint16_t& port,
                            std::vector<uint8_t>& secret, std::vector<std::string>& addresses) {
    Reader r(p, len);
    uint32_t s = 0, n = 0, count = 0;
    if (!r.u32(s) || !r.u8(flags) || !r.u16(port) || !r.u32(n) || n > 64 || n > r.remaining()) return false;
    secret.resize(n);
    for (uint32_t i = 0; i < n; ++i) {
        if (!r.u8(secret[i])) return false;
    }
    if (!r.u32(count) || count > 64) return false;
    addresses.clear();
    for (uint32_t i = 0; i < count; ++i) {
        std::string a;
        if (!r.str(a) || a.size() > 64) return false;
        addresses.push_back(std::move(a));
    }
    status = static_cast<Status>(s);
    return true;
}

std::vector<uint8_t> encodeDeviceInfoResponse(Status status, const std::string& deviceName,
                                              uint64_t totalCapacity, uint64_t freeCapacity) {
    Writer w;
    w.u32(static_cast<uint32_t>(status));
    w.str(deviceName);
    w.u64(totalCapacity);
    w.u64(freeCapacity);
    return frame(MsgType::RespDeviceInfo, w.take());
}

std::vector<uint8_t> encodeCreateRequest(const std::string& path, bool directory) {
    Writer w;
    w.str(path);
    w.u8(directory ? kCreateFlagDirectory : 0);
    return frame(MsgType::ReqCreate, w.take());
}

std::vector<uint8_t> encodeWriteRequestPrefix(const std::string& path, uint64_t offset,
                                              uint32_t length) {
    Writer w;
    w.str(path);
    w.u64(offset);
    w.u32(length);
    std::vector<uint8_t> fields = w.take();
    Writer f;
    f.bytes(kMagic, 4);
    f.u16(kVersion);
    f.u16(static_cast<uint16_t>(MsgType::ReqWrite));
    f.u32(0); // flags
    f.u32(static_cast<uint32_t>(fields.size()) + length);
    f.bytes(fields.data(), static_cast<uint32_t>(fields.size()));
    return f.take();
}

std::vector<uint8_t> encodeWriteRequest(const std::string& path, uint64_t offset,
                                        const uint8_t* data, uint32_t length) {
    Writer w;
    w.str(path);
    w.u64(offset);
    w.u32(length);
    w.bytes(data, length);
    return frame(MsgType::ReqWrite, w.take());
}

std::vector<uint8_t> encodeTruncateRequest(const std::string& path, uint64_t size) {
    Writer w;
    w.str(path);
    w.u64(size);
    return frame(MsgType::ReqTruncate, w.take());
}

std::vector<uint8_t> encodeDeleteRequest(const std::string& path) {
    Writer w;
    w.str(path);
    return frame(MsgType::ReqDelete, w.take());
}

std::vector<uint8_t> encodeRenameRequest(const std::string& fromPath, const std::string& toPath) {
    Writer w;
    w.str(fromPath);
    w.str(toPath);
    return frame(MsgType::ReqRename, w.take());
}

std::vector<uint8_t> encodeSetAttrRequest(const std::string& path, uint64_t modified,
                                          uint8_t flags) {
    Writer w;
    w.str(path);
    w.u64(modified);
    w.u8(flags);
    return frame(MsgType::ReqSetAttr, w.take());
}

std::vector<uint8_t> encodeIconRequest(const std::string& path) {
    Writer w;
    w.str(path);
    return frame(MsgType::ReqIcon, w.take());
}

std::vector<uint8_t> encodeWriteResponse(Status status, uint64_t value) {
    Writer w;
    w.u32(static_cast<uint32_t>(status));
    w.u64(value);
    return frame(MsgType::RespWrite, w.take());
}

std::vector<uint8_t> encodeIconResponse(Status status, uint32_t iconClass, const uint8_t* png,
                                        uint32_t pngLength) {
    Writer w;
    w.u32(static_cast<uint32_t>(status));
    w.u32(iconClass);
    w.u32(pngLength);
    w.bytes(png, pngLength);
    return frame(MsgType::RespIcon, w.take());
}

std::vector<uint8_t> encodeErrorResponse(Status status) {
    Writer w;
    w.u32(static_cast<uint32_t>(status));
    return frame(MsgType::RespError, w.take());
}

bool parseHeader(const uint8_t* buf, size_t size, MsgType& type,
                 const uint8_t*& payload, uint32_t& payloadLen) {
    if (size < kHeaderSize) return false;
    if (std::memcmp(buf, kMagic, 4) != 0) return false;
    uint16_t version = static_cast<uint16_t>(buf[4] | (buf[5] << 8));
    if (version != kVersion) return false;
    type = static_cast<MsgType>(buf[6] | (buf[7] << 8));
    uint32_t len = static_cast<uint32_t>(buf[12]) | (static_cast<uint32_t>(buf[13]) << 8) |
                   (static_cast<uint32_t>(buf[14]) << 16) | (static_cast<uint32_t>(buf[15]) << 24);
    if (kHeaderSize + len > size) return false;
    payload = buf + kHeaderSize;
    payloadLen = len;
    return true;
}

bool decodeEnumerateRequest(const uint8_t* p, uint32_t len, std::string& path) {
    Reader r(p, len);
    return r.str(path);
}

bool decodeStatRequest(const uint8_t* p, uint32_t len, std::string& path) {
    Reader r(p, len);
    return r.str(path);
}

bool decodeReadRequest(const uint8_t* p, uint32_t len, std::string& path,
                       uint64_t& offset, uint32_t& length) {
    Reader r(p, len);
    return r.str(path) && r.u64(offset) && r.u32(length);
}

bool decodeEnumerateResponse(const uint8_t* p, uint32_t len, Status& status,
                             std::vector<Entry>& entries) {
    Reader r(p, len);
    uint32_t s = 0, count = 0;
    if (!r.u32(s) || !r.u32(count)) return false;
    status = static_cast<Status>(s);
    entries.clear();
    entries.reserve(boundedEntryReserve(count, r.remaining()));
    for (uint32_t i = 0; i < count; ++i) {
        Entry e;
        if (!readEntry(r, e)) return false;
        entries.push_back(std::move(e));
    }
    return true;
}

bool decodeStatResponse(const uint8_t* p, uint32_t len, Status& status, Entry& entry) {
    Reader r(p, len);
    uint32_t s = 0;
    if (!r.u32(s)) return false;
    status = static_cast<Status>(s);
    return readEntry(r, entry);
}

bool decodeReadResponse(const uint8_t* p, uint32_t len, Status& status,
                        std::vector<uint8_t>& data) {
    Reader r(p, len);
    uint32_t s = 0, n = 0;
    if (!r.u32(s) || !r.u32(n)) return false;
    status = static_cast<Status>(s);
    if (!r.rest(data)) return false;
    return data.size() == n;
}

bool decodeErrorResponse(const uint8_t* p, uint32_t len, Status& status) {
    Reader r(p, len);
    uint32_t s = 0;
    if (!r.u32(s)) return false;
    status = static_cast<Status>(s);
    return true;
}

bool decodeEnumerateTreeRequest(const uint8_t* p, uint32_t len, std::string& rootPath) {
    Reader r(p, len);
    return r.str(rootPath);
}

bool decodeTreeChunk(const uint8_t* p, uint32_t len, std::string& dirPath, uint8_t& chunkFlags,
                     std::vector<Entry>& entries) {
    Reader r(p, len);
    uint32_t count = 0;
    if (!r.str(dirPath) || !r.u8(chunkFlags) || !r.u32(count)) return false;
    entries.clear();
    entries.reserve(boundedEntryReserve(count, r.remaining()));
    for (uint32_t i = 0; i < count; ++i) {
        Entry e;
        if (!readEntry(r, e)) return false;
        entries.push_back(std::move(e));
    }
    return true;
}

bool decodeTreeEnd(const uint8_t* p, uint32_t len, Status& status, uint8_t& endFlags) {
    Reader r(p, len);
    uint32_t s = 0;
    if (!r.u32(s) || !r.u8(endFlags)) return false;
    status = static_cast<Status>(s);
    return true;
}

bool decodeDeviceInfoResponse(const uint8_t* p, uint32_t len, Status& status,
                              std::string& deviceName, uint64_t& totalCapacity,
                              uint64_t& freeCapacity) {
    Reader r(p, len);
    uint32_t s = 0;
    if (!r.u32(s) || !r.str(deviceName) || !r.u64(totalCapacity) || !r.u64(freeCapacity)) {
        return false;
    }
    status = static_cast<Status>(s);
    return true;
}

bool decodeCreateRequest(const uint8_t* p, uint32_t len, std::string& path, bool& directory) {
    Reader r(p, len);
    uint8_t flags = 0;
    if (!r.str(path) || !r.u8(flags)) return false;
    directory = (flags & kCreateFlagDirectory) != 0;
    return true;
}

bool decodeWriteRequest(const uint8_t* p, uint32_t len, std::string& path, uint64_t& offset,
                        std::vector<uint8_t>& data) {
    Reader r(p, len);
    uint32_t n = 0;
    if (!r.str(path) || !r.u64(offset) || !r.u32(n)) return false;
    if (!r.rest(data)) return false;
    return data.size() == n;
}

bool decodeTruncateRequest(const uint8_t* p, uint32_t len, std::string& path, uint64_t& size) {
    Reader r(p, len);
    return r.str(path) && r.u64(size);
}

bool decodeDeleteRequest(const uint8_t* p, uint32_t len, std::string& path) {
    Reader r(p, len);
    return r.str(path);
}

bool decodeRenameRequest(const uint8_t* p, uint32_t len, std::string& fromPath,
                         std::string& toPath) {
    Reader r(p, len);
    return r.str(fromPath) && r.str(toPath);
}

bool decodeSetAttrRequest(const uint8_t* p, uint32_t len, std::string& path, uint64_t& modified,
                          uint8_t& flags) {
    Reader r(p, len);
    return r.str(path) && r.u64(modified) && r.u8(flags);
}

bool decodeIconRequest(const uint8_t* p, uint32_t len, std::string& path) {
    Reader r(p, len);
    return r.str(path);
}

bool decodeWriteResponse(const uint8_t* p, uint32_t len, Status& status, uint64_t& value) {
    Reader r(p, len);
    uint32_t s = 0;
    if (!r.u32(s) || !r.u64(value)) return false;
    status = static_cast<Status>(s);
    return true;
}

bool decodeIconResponse(const uint8_t* p, uint32_t len, Status& status, uint32_t& iconClass,
                        std::vector<uint8_t>& png) {
    Reader r(p, len);
    uint32_t s = 0, n = 0;
    if (!r.u32(s) || !r.u32(iconClass) || !r.u32(n)) return false;
    status = static_cast<Status>(s);
    if (!r.rest(png)) return false;
    return png.size() == n;
}

} // namespace tether::proto
