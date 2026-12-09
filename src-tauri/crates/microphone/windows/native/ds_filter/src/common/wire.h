#pragma once
// ContinuityMicrophone wire protocol, version 1 (the iOS app's protocol document is the authority).
#include <stdint.h>
#include <string.h>
#include <string>
#include <vector>

namespace cm::wire {

inline constexpr uint16_t kAudioPort = 7101;
inline constexpr uint16_t kSidebandPort = 7102;
inline constexpr uint32_t kProtocolVersion = 1;

inline constexpr uint32_t kPacketMagic = 0x31414D43;  // "CMA1"
inline constexpr uint32_t kHeaderSize = 64;
inline constexpr uint32_t kMaxFrames = 4096;
inline constexpr uint32_t kMaxPayload = 4096u * 8u * 4u;

enum SampleFormat : uint8_t { kS16 = 1, kF32 = 2, kS24 = 3, kS32 = 4 };
enum PacketFlags : uint16_t { kDiscontinuity = 1, kFormatChanged = 2, kMuted = 4 };

inline uint32_t sampleBytes(uint8_t f) {
    switch (f) {
    case kS16: return 2;
    case kF32: return 4;
    case kS24: return 3;
    case kS32: return 4;
    default: return 0;
    }
}

inline const char* formatName(uint8_t f) {
    switch (f) {
    case kS16: return "16-bit";
    case kF32: return "32-bit float";
    case kS24: return "24-bit";
    case kS32: return "32-bit integer";
    default: return "unknown";
    }
}

inline uint16_t get16(const uint8_t* p) { uint16_t v; memcpy(&v, p, 2); return v; }
inline uint32_t get32(const uint8_t* p) { uint32_t v; memcpy(&v, p, 4); return v; }
inline uint64_t get64(const uint8_t* p) { uint64_t v; memcpy(&v, p, 8); return v; }
inline void put16(uint8_t* p, uint16_t v) { memcpy(p, &v, 2); }
inline void put32(uint8_t* p, uint32_t v) { memcpy(p, &v, 4); }
inline void put64(uint8_t* p, uint64_t v) { memcpy(p, &v, 8); }

struct Packet {
    uint16_t flags = 0;
    uint32_t payloadBytes = 0;
    uint32_t seq = 0;
    uint32_t frames = 0;
    uint32_t sampleRate = 0;
    uint8_t channels = 0;
    uint8_t format = 0;
    uint64_t sampleTime = 0;
    uint64_t captureUs = 0;
    uint64_t callbackUs = 0;
    uint64_t sendUs = 0;
};

// packet size, 0 when more bytes are needed, -1 when invalid (cannot resynchronize)
inline int64_t parseHeader(const uint8_t* b, size_t n, Packet& p) {
    if (n < kHeaderSize) return 0;
    if (get32(b) != kPacketMagic || get16(b + 4) != kHeaderSize) return -1;
    p.flags = get16(b + 6);
    p.payloadBytes = get32(b + 8);
    p.seq = get32(b + 12);
    p.frames = get32(b + 16);
    p.sampleRate = get32(b + 20);
    p.channels = b[24];
    p.format = b[25];
    p.sampleTime = get64(b + 32);
    p.captureUs = get64(b + 40);
    p.callbackUs = get64(b + 48);
    p.sendUs = get64(b + 56);
    const uint32_t sb = sampleBytes(p.format);
    if (!sb || p.channels == 0 || p.channels > 8 || p.sampleRate == 0 || p.frames > kMaxFrames) return -1;
    if (p.payloadBytes > kMaxPayload || p.payloadBytes != p.frames * p.channels * sb) return -1;
    return (int64_t)kHeaderSize + p.payloadBytes;
}

inline void writeHeader(uint8_t* b, const Packet& p) {
    put32(b, kPacketMagic);
    put16(b + 4, (uint16_t)kHeaderSize);
    put16(b + 6, p.flags);
    put32(b + 8, p.payloadBytes);
    put32(b + 12, p.seq);
    put32(b + 16, p.frames);
    put32(b + 20, p.sampleRate);
    b[24] = p.channels;
    b[25] = p.format;
    memset(b + 26, 0, 6);
    put64(b + 32, p.sampleTime);
    put64(b + 40, p.captureUs);
    put64(b + 48, p.callbackUs);
    put64(b + 56, p.sendUs);
}

// Packets that arrived whole are passed straight from the receive buffer, without a copy.
class StreamParser {
public:
    StreamParser() { buf_.resize(kHeaderSize + kMaxPayload); }

    // false on a protocol error; the caller closes the connection
    template <typename Fn>
    bool feed(const uint8_t* p, size_t n, Fn&& onPacket) {
        while (n) {
            if (have_ == 0) {
                Packet h;
                const int64_t total = parseHeader(p, n, h);
                if (total < 0) return false;
                if (total > 0 && (size_t)total <= n) {
                    onPacket(h, p + kHeaderSize);
                    p += total;
                    n -= (size_t)total;
                    continue;
                }
            }
            size_t want = have_ < kHeaderSize ? kHeaderSize - have_ : need_ - have_;
            const size_t take = want < n ? want : n;
            memcpy(buf_.data() + have_, p, take);
            have_ += take;
            p += take;
            n -= take;
            if (have_ == kHeaderSize && need_ == 0) {
                const int64_t total = parseHeader(buf_.data(), have_, hdr_);
                if (total < 0) return false;
                need_ = (size_t)total;
            }
            if (need_ && have_ == need_) {
                onPacket(hdr_, buf_.data() + kHeaderSize);
                have_ = need_ = 0;
            }
        }
        return true;
    }

    void reset() { have_ = need_ = 0; }
    size_t pending() const { return have_; }

private:
    std::vector<uint8_t> buf_;
    size_t have_ = 0, need_ = 0;
    Packet hdr_;
};


enum MsgType : uint16_t { kHello = 1, kFormatChange = 2, kClockPing = 3, kClockPong = 4, kStats = 5 };
inline constexpr size_t kHelloFixed = 40, kFormatChangeSize = 32, kPingSize = 24, kPongSize = 40, kStatsSize = 48,
                        kMaxMessage = 4096;

struct StreamInfo {
    uint32_t protocolVersion = 0;
    uint16_t format = 0;
    uint32_t sampleRate = 0;
    uint16_t channels = 0;
    uint16_t flags = 0;  // 1 voice processing, 2 muted
    uint32_t ioBufferFrames = 0;
    uint32_t inputLatencyUs = 0;
};

struct Hello {
    bool valid = false;
    StreamInfo info;
    std::string deviceName;
    std::string inputName;
};

struct Stats {
    uint64_t captured = 0, sent = 0, dropped = 0, renderErrors = 0;
    uint32_t interruptions = 0, routeChanges = 0;
};

// message size, 0 when more bytes are needed, -1 on an impossible length
inline int64_t frame(const uint8_t* b, size_t n, uint16_t& type) {
    if (n < 4) return 0;
    const uint32_t len = get32(b);
    if (len < 4 || (uint64_t)len + 4 > kMaxMessage) return -1;
    if (n < (size_t)len + 4) return 0;
    type = get16(b + 4);
    return (int64_t)len + 4;
}

inline void readInfo(const uint8_t* m, StreamInfo& s) {
    s.protocolVersion = get16(m + 8);
    s.format = get16(m + 10);
    s.sampleRate = get32(m + 12);
    s.channels = get16(m + 16);
    s.flags = get16(m + 18);
    s.ioBufferFrames = get32(m + 20);
    s.inputLatencyUs = get32(m + 24);
}

inline bool parseHello(const uint8_t* m, size_t n, Hello& h) {
    if (n < kHelloFixed || get16(m + 4) != kHello) return false;
    h = {};
    readInfo(m, h.info);
    const uint32_t dl = get32(m + 32), il = get32(m + 36);
    if ((uint64_t)kHelloFixed + dl + il > n) return false;
    h.deviceName.assign((const char*)m + kHelloFixed, dl);
    h.inputName.assign((const char*)m + kHelloFixed + dl, il);
    h.valid = true;
    return true;
}

inline bool parseStats(const uint8_t* m, size_t n, Stats& s) {
    if (n < kStatsSize || get16(m + 4) != kStats) return false;
    s.captured = get64(m + 8);
    s.sent = get64(m + 16);
    s.dropped = get64(m + 24);
    s.renderErrors = get64(m + 32);
    s.interruptions = get32(m + 40);
    s.routeChanges = get32(m + 44);
    return true;
}

inline size_t clockPing(uint8_t m[kPingSize], uint32_t seq, uint64_t t1) {
    memset(m, 0, kPingSize);
    put32(m, (uint32_t)kPingSize - 4);
    put16(m + 4, kClockPing);
    put32(m + 8, seq);
    put64(m + 16, t1);
    return kPingSize;
}

// For tests and the synthetic phone.
inline std::vector<uint8_t> hello(const StreamInfo& s, const std::string& device, const std::string& input) {
    std::vector<uint8_t> m(kHelloFixed + device.size() + input.size());
    put32(m.data(), (uint32_t)m.size() - 4);
    put16(m.data() + 4, kHello);
    put16(m.data() + 8, (uint16_t)kProtocolVersion);
    put16(m.data() + 10, s.format);
    put32(m.data() + 12, s.sampleRate);
    put16(m.data() + 16, s.channels);
    put16(m.data() + 18, s.flags);
    put32(m.data() + 20, s.ioBufferFrames);
    put32(m.data() + 24, s.inputLatencyUs);
    put32(m.data() + 32, (uint32_t)device.size());
    put32(m.data() + 36, (uint32_t)input.size());
    memcpy(m.data() + kHelloFixed, device.data(), device.size());
    memcpy(m.data() + kHelloFixed + device.size(), input.data(), input.size());
    return m;
}

}  // namespace cm::wire
