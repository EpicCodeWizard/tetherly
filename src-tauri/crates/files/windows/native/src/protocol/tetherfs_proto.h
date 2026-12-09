#pragma once

#include <cstdint>
#include <string>
#include <vector>

// TetherFS wire protocol (TFS1): a 16-byte header (magic, version, type, flags,
// payloadLen) and a little-endian payload. Used here only for tree.bin.

namespace tether::proto {

inline constexpr uint8_t kMagic[4] = {'T', 'F', 'S', '1'};
inline constexpr uint16_t kVersion = 1;
inline constexpr size_t kHeaderSize = 16;

enum class MsgType : uint16_t {
    ReqEnumerate = 1,
    ReqStat = 2,
    ReqRead = 3,
    ReqEnumerateTree = 4,
    ReqDeviceInfo = 5,
    ReqCreate = 6,
    ReqWrite = 7,
    ReqTruncate = 8,
    ReqDelete = 9,
    ReqRename = 0x0A,
    ReqSetAttr = 0x0B,
    ReqIcon = 0x0C,
    ReqLinkInfo = 0x0D, // cable only
    RespEnumerate = 0x81,
    RespStat = 0x82,
    RespRead = 0x83,
    RespTreeChunk = 0x84,
    RespTreeEnd = 0x85,
    RespDeviceInfo = 0x86,
    RespWrite = 0x87,
    RespIcon = 0x88,
    RespLinkInfo = 0x89,
    RespError = 0xFF,
};

inline constexpr uint8_t kCreateFlagDirectory = 0x01;
inline constexpr uint8_t kSetAttrFlagReadOnly = 0x01;
inline constexpr uint8_t kSetAttrFlagWritable = 0x02;

// the directory's children were capped; keep it on demand
inline constexpr uint8_t kChunkFlagPartial = 0x01;

inline constexpr uint8_t kTreeEndFlagPartial = 0x01;

enum class Status : uint32_t {
    Ok = 0,
    NotFound = 1,
    AccessDenied = 2,
    NotConnected = 3,
    Io = 4,
};

struct Entry {
    std::string name;
    bool isDir = false;
    bool isSymlink = false;
    bool readOnly = false;
    bool hidden = false;
    std::string symlinkTarget; // empty when not a link
    uint64_t size = 0;
    uint64_t created = 0;
    uint64_t modified = 0;
    uint64_t accessed = 0;
    uint64_t changed = 0;
};

std::vector<uint8_t> encodeEnumerateRequest(const std::string& path);
std::vector<uint8_t> encodeStatRequest(const std::string& path);
std::vector<uint8_t> encodeReadRequest(const std::string& path, uint64_t offset, uint32_t length);

// answered by RespTreeChunk frames (parents first) and one RespTreeEnd
std::vector<uint8_t> encodeEnumerateTreeRequest(const std::string& rootPath);

std::vector<uint8_t> encodeDeviceInfoRequest();

inline constexpr uint8_t kLinkPreferWireless = 0x01;
inline constexpr uint8_t kLinkWirelessOn = 0x02;
std::vector<uint8_t> encodeLinkInfoRequest();
bool decodeLinkInfoResponse(const uint8_t* p, uint32_t len, Status& status, uint8_t& flags, uint16_t& port,
                            std::vector<uint8_t>& secret, std::vector<std::string>& addresses);

std::vector<uint8_t> encodeCreateRequest(const std::string& path, bool directory);
// without the data, so the caller's bytes go out uncopied after it
std::vector<uint8_t> encodeWriteRequestPrefix(const std::string& path, uint64_t offset,
                                              uint32_t length);
std::vector<uint8_t> encodeWriteRequest(const std::string& path, uint64_t offset,
                                        const uint8_t* data, uint32_t length);
std::vector<uint8_t> encodeTruncateRequest(const std::string& path, uint64_t size);
std::vector<uint8_t> encodeDeleteRequest(const std::string& path);
std::vector<uint8_t> encodeRenameRequest(const std::string& fromPath, const std::string& toPath);
std::vector<uint8_t> encodeSetAttrRequest(const std::string& path, uint64_t modified, uint8_t flags);
std::vector<uint8_t> encodeIconRequest(const std::string& path);

std::vector<uint8_t> encodeEnumerateResponse(Status status, const std::vector<Entry>& entries);
std::vector<uint8_t> encodeStatResponse(Status status, const Entry& entry);
std::vector<uint8_t> encodeReadResponse(Status status, const uint8_t* data, uint32_t length);
std::vector<uint8_t> encodeTreeChunk(const std::string& dirPath, const std::vector<Entry>& entries,
                                     uint8_t chunkFlags);
std::vector<uint8_t> encodeTreeEnd(Status status, uint8_t endFlags);
std::vector<uint8_t> encodeDeviceInfoResponse(Status status, const std::string& deviceName,
                                              uint64_t totalCapacity, uint64_t freeCapacity);
std::vector<uint8_t> encodeWriteResponse(Status status, uint64_t value);
std::vector<uint8_t> encodeIconResponse(Status status, uint32_t iconClass, const uint8_t* png,
                                        uint32_t pngLength);
std::vector<uint8_t> encodeErrorResponse(Status status);

// on success payload points into the caller's buffer
bool parseHeader(const uint8_t* buf, size_t size, MsgType& type,
                 const uint8_t*& payload, uint32_t& payloadLen);

bool decodeEnumerateRequest(const uint8_t* p, uint32_t len, std::string& path);
bool decodeStatRequest(const uint8_t* p, uint32_t len, std::string& path);
bool decodeReadRequest(const uint8_t* p, uint32_t len, std::string& path,
                       uint64_t& offset, uint32_t& length);
bool decodeEnumerateResponse(const uint8_t* p, uint32_t len, Status& status,
                             std::vector<Entry>& entries);
bool decodeStatResponse(const uint8_t* p, uint32_t len, Status& status, Entry& entry);
bool decodeReadResponse(const uint8_t* p, uint32_t len, Status& status,
                        std::vector<uint8_t>& data);
bool decodeErrorResponse(const uint8_t* p, uint32_t len, Status& status);
bool decodeEnumerateTreeRequest(const uint8_t* p, uint32_t len, std::string& rootPath);
bool decodeTreeChunk(const uint8_t* p, uint32_t len, std::string& dirPath, uint8_t& chunkFlags,
                     std::vector<Entry>& entries);
bool decodeTreeEnd(const uint8_t* p, uint32_t len, Status& status, uint8_t& endFlags);
bool decodeDeviceInfoResponse(const uint8_t* p, uint32_t len, Status& status, std::string& deviceName,
                              uint64_t& totalCapacity, uint64_t& freeCapacity);
bool decodeCreateRequest(const uint8_t* p, uint32_t len, std::string& path, bool& directory);
bool decodeWriteRequest(const uint8_t* p, uint32_t len, std::string& path, uint64_t& offset,
                        std::vector<uint8_t>& data);
bool decodeTruncateRequest(const uint8_t* p, uint32_t len, std::string& path, uint64_t& size);
bool decodeDeleteRequest(const uint8_t* p, uint32_t len, std::string& path);
bool decodeRenameRequest(const uint8_t* p, uint32_t len, std::string& fromPath, std::string& toPath);
bool decodeSetAttrRequest(const uint8_t* p, uint32_t len, std::string& path, uint64_t& modified,
                          uint8_t& flags);
bool decodeIconRequest(const uint8_t* p, uint32_t len, std::string& path);
bool decodeWriteResponse(const uint8_t* p, uint32_t len, Status& status, uint64_t& value);
bool decodeIconResponse(const uint8_t* p, uint32_t len, Status& status, uint32_t& iconClass,
                        std::vector<uint8_t>& png);

} // namespace tether::proto
