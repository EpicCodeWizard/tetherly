#include "provider/tree_cache.h"

#include <algorithm>
#include <chrono>
#include <fstream>

#include <windows.h>

#include "backend/entry_convert.h"
#include "common/str_util.h"
#include "protocol/tetherfs_proto.h"

namespace tether {

bool TreeCache::exists() const {
    return GetFileAttributesW(path_.c_str()) != INVALID_FILE_ATTRIBUTES;
}

bool TreeCache::save(const TreeModel& model) const {
    std::vector<uint8_t> bytes;
    for (const auto& [dir, listing] : model) {
        std::vector<proto::Entry> pes;
        pes.reserve(listing.entries.size());
        for (const auto& e : listing.entries) {
            pes.push_back(toProtoEntry(e));
        }
        uint8_t flags = listing.partial ? proto::kChunkFlagPartial : 0;
        auto frame = proto::encodeTreeChunk(toUtf8(dir), pes, flags);
        bytes.insert(bytes.end(), frame.begin(), frame.end());
    }
    auto end = proto::encodeTreeEnd(proto::Status::Ok, 0);
    bytes.insert(bytes.end(), end.begin(), end.end());

    // temp file then rename, so a crash never leaves a half file
    std::wstring tmp = path_ + L".tmp";
    {
        std::ofstream out(tmp, std::ios::binary | std::ios::trunc);
        if (!out) {
            return false;
        }
        if (!bytes.empty()) {
            out.write(reinterpret_cast<const char*>(bytes.data()),
                      static_cast<std::streamsize>(bytes.size()));
        }
        if (!out) {
            return false;
        }
    }
    MoveFileExW(tmp.c_str(), path_.c_str(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH);
    return true;
}

bool TreeCache::load(TreeModel& out, const std::atomic<bool>* cancel, LoadTimes* times) const {
    using Clock = std::chrono::steady_clock;
    auto ms = [](Clock::time_point a) {
        return std::chrono::duration_cast<std::chrono::milliseconds>(Clock::now() - a).count();
    };
    auto t0 = Clock::now();
    // one ReadFile: an istreambuf_iterator copy went byte by byte
    HANDLE f = CreateFileW(path_.c_str(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_DELETE, nullptr, OPEN_EXISTING,
                           FILE_FLAG_SEQUENTIAL_SCAN, nullptr);
    if (f == INVALID_HANDLE_VALUE) {
        return false;
    }
    LARGE_INTEGER size{};
    if (!GetFileSizeEx(f, &size) || size.QuadPart < 0 || size.QuadPart > (1ll << 31)) {
        CloseHandle(f);
        return false;
    }
    std::vector<uint8_t> bytes(static_cast<size_t>(size.QuadPart));
    size_t got = 0;
    while (got < bytes.size()) {
        DWORD n = 0;
        DWORD want = static_cast<DWORD>(std::min<size_t>(bytes.size() - got, 16u << 20));
        if (!ReadFile(f, bytes.data() + got, want, &n, nullptr) || n == 0) {
            break;
        }
        got += n;
    }
    CloseHandle(f);
    bytes.resize(got);
    if (times) {
        times->bytes = got;
        times->readMs = ms(t0);
    }
    auto t1 = Clock::now();
    out.clear();

    size_t offset = 0;
    size_t frames = 0;
    while (offset < bytes.size()) {
        if (cancel && (++frames & 1023) == 0 && cancel->load()) {
            return false;
        }
        proto::MsgType type;
        const uint8_t* payload = nullptr;
        uint32_t len = 0;
        if (!proto::parseHeader(bytes.data() + offset, bytes.size() - offset, type, payload, len)) {
            return false;
        }
        size_t frameSize = proto::kHeaderSize + len;
        if (type == proto::MsgType::RespTreeChunk) {
            std::string dirPath;
            uint8_t chunkFlags = 0;
            std::vector<proto::Entry> pes;
            if (!proto::decodeTreeChunk(payload, len, dirPath, chunkFlags, pes)) {
                return false;
            }
            DirListing listing;
            listing.partial = (chunkFlags & proto::kChunkFlagPartial) != 0;
            listing.entries.reserve(pes.size());
            for (const auto& pe : pes) {
                listing.entries.push_back(fromProtoEntry(pe));
            }
            // saved from a std::map, so sorted: append, no search
            out.emplace_hint(out.end(), fromUtf8(dirPath), std::move(listing));
        } else if (type == proto::MsgType::RespTreeEnd) {
            break;
        } else {
            return false;
        }
        offset += frameSize;
    }
    if (times) {
        times->parseMs = ms(t1);
    }
    return true;
}

} // namespace tether
