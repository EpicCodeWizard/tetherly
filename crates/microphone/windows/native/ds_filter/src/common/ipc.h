#pragma once
// Shared-memory audio ring: one writer (the receiver), one reader slot per app. Same layout in x86
// and x64 and in src/ipc.rs; any change bumps kVersion (the section name carries it).
#include <windows.h>
#include <atomic>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

namespace cm::ipc {

inline constexpr uint32_t kMagic = 0x43494D43;  // "CMIC"
inline constexpr uint32_t kVersion = 1;
inline constexpr wchar_t kSectionName[] = L"Local\\ContinuityMicrophone.DS.v1";
inline constexpr wchar_t kEventFmt[] = L"Local\\ContinuityMicrophone.DS.v1.evt.%u";
inline constexpr uint32_t kMaxReaders = 8;
inline constexpr uint32_t kMaxChannels = 8;
inline constexpr uint32_t kRingFrames = 1u << 16;  // 1.36 s at 48 kHz
inline constexpr uint32_t kPacketLogSize = 1024;   // power of two
inline constexpr uint32_t kConsumeLogSize = 1024;  // power of two
inline constexpr uint64_t kReaderTimeoutMs = 2000; // a reader with no heartbeat for this long is gone

struct PacketEntry {
    uint64_t endFrame;      // writeFrame after this packet
    uint64_t publishedQpc;
    uint64_t recvQpc;       // recv() returned the packet's last byte
    int64_t captureQpc;     // phone capture time on this PC's QPC clock (clock-corrected), 0 if unknown
    uint32_t frames;
    uint32_t seq;
};
static_assert(sizeof(PacketEntry) == 40);

// the newest packet whose samples went out, and when
struct ConsumeEntry {
    uint64_t publishedQpc;
    uint64_t consumedQpc;
    int64_t captureQpc;
    uint32_t frames;        // frames delivered in this sample
    uint32_t backlogFrames; // frames still waiting in the ring after this delivery
};
static_assert(sizeof(ConsumeEntry) == 32);

struct alignas(64) ReaderSlot {
    std::atomic<uint32_t> claimed;   // 0 free, else the claiming process id
    std::atomic<uint32_t> sleeping;  // 1 while blocked on its event
    std::atomic<uint64_t> heartbeatQpc;
    std::atomic<uint64_t> overruns;  // reader fell more than the ring behind
    std::atomic<uint64_t> catchUps;  // reader skipped old audio to stay near real time
    std::atomic<uint64_t> delivered; // samples (DirectShow media samples) delivered
    uint8_t pad[24];
};
static_assert(sizeof(ReaderSlot) == 64);

struct alignas(64) ConsumeLog {
    std::atomic<uint32_t> head;
    uint32_t pad[15];
    ConsumeEntry e[kConsumeLogSize];
};

struct alignas(64) RegionHeader {
    uint32_t magic;
    uint32_t version;
    uint32_t headerBytes;
    uint32_t ringFrames;
    // the ring always holds float32 interleaved
    std::atomic<uint32_t> formatSeq;  // bumped on every format change; 0 = no format yet
    uint32_t sampleRate;
    uint32_t channels;
    uint32_t catchUpFrames;   // readers skip ahead when more than this is waiting (0 = never)
    uint32_t deliverFrames;   // readers wait for at least this many frames per sample (1 = deliver at once)
    std::atomic<uint32_t> streaming;  // 1 while phone audio is arriving
    std::atomic<uint32_t> writerPid;
    uint32_t pad0;
    std::atomic<uint64_t> writeFrame;  // total frames written (monotonic)
    std::atomic<uint64_t> writerHeartbeatQpc;
    std::atomic<uint64_t> formatStartFrame;  // writeFrame when formatSeq last changed
    std::atomic<uint32_t> packetHead;
    uint32_t pad1;
    char deviceName[256];  // UTF-8
    alignas(64) PacketEntry packets[kPacketLogSize];
    ReaderSlot readers[kMaxReaders];
    ConsumeLog consume[kMaxReaders];
};

inline constexpr size_t kHeaderBytes = (sizeof(RegionHeader) + 4095) & ~size_t(4095);
inline constexpr size_t kRingBytes = (size_t)kRingFrames * kMaxChannels * sizeof(float);
inline constexpr size_t kSectionBytes = kHeaderBytes + kRingBytes;

inline float* ring(void* base) { return (float*)((uint8_t*)base + kHeaderBytes); }
inline const float* ring(const void* base) { return (const float*)((const uint8_t*)base + kHeaderBytes); }

inline bool validRegion(const void* base) {
    auto* h = (const RegionHeader*)base;
    return h->magic == kMagic && h->version == kVersion && h->headerBytes == kHeaderBytes && h->ringFrames == kRingFrames;
}

inline uint64_t nowQpc() {
    LARGE_INTEGER t;
    QueryPerformanceCounter(&t);
    return (uint64_t)t.QuadPart;
}

inline uint64_t qpcPerMs() {
    LARGE_INTEGER f;
    QueryPerformanceFrequency(&f);
    return (uint64_t)f.QuadPart / 1000;
}


// a free slot or one whose owner stopped heart-beating; -1 when full
inline int claimReader(RegionHeader* h) {
    const uint32_t pid = GetCurrentProcessId();
    const uint64_t now = nowQpc(), stale = kReaderTimeoutMs * qpcPerMs();
    for (uint32_t i = 0; i < kMaxReaders; ++i) {
        auto& r = h->readers[i];
        uint32_t expect = 0;
        bool got = r.claimed.compare_exchange_strong(expect, pid);
        if (!got && now - r.heartbeatQpc.load(std::memory_order_acquire) > stale) {
            got = r.claimed.compare_exchange_strong(expect, pid);  // expect holds the stale owner's pid
        }
        if (got) {
            r.sleeping.store(0);
            r.heartbeatQpc.store(now, std::memory_order_release);
            return (int)i;
        }
    }
    return -1;
}

inline void releaseReader(RegionHeader* h, int idx) {
    if (idx < 0 || idx >= (int)kMaxReaders) return;
    h->readers[idx].sleeping.store(0);
    h->readers[idx].heartbeatQpc.store(0);
    h->readers[idx].claimed.store(0, std::memory_order_release);
}

inline void heartbeat(RegionHeader* h, int idx) { h->readers[idx].heartbeatQpc.store(nowQpc(), std::memory_order_release); }

// the sleeping flag plus re-check close the race with a writer publishing before the wait
inline bool waitForData(RegionHeader* h, int idx, uint64_t seenFrame, HANDLE ev, DWORD timeoutMs) {
    auto& r = h->readers[idx];
    if (h->writeFrame.load(std::memory_order_acquire) > seenFrame) return true;
    r.sleeping.store(1, std::memory_order_seq_cst);
    if (h->writeFrame.load(std::memory_order_seq_cst) > seenFrame) {
        r.sleeping.store(0);
        return true;
    }
    WaitForSingleObject(ev, timeoutMs);
    r.sleeping.store(0, std::memory_order_seq_cst);
    return h->writeFrame.load(std::memory_order_acquire) > seenFrame;
}

// newest packet ending at or before `frame`
inline bool packetAt(const RegionHeader* h, uint64_t frame, PacketEntry& out) {
    const uint32_t head = const_cast<RegionHeader*>(h)->packetHead.load(std::memory_order_acquire);
    for (uint32_t k = 0; k < 64 && k < head; ++k) {
        const PacketEntry& e = h->packets[(head - 1 - k) & (kPacketLogSize - 1)];
        if (e.endFrame <= frame) {
            out = e;
            return true;
        }
    }
    return false;
}

inline void recordConsumed(RegionHeader* h, int idx, const ConsumeEntry& e) {
    auto& log = h->consume[idx];
    const uint32_t head = log.head.load(std::memory_order_relaxed);
    log.e[head & (kConsumeLogSize - 1)] = e;
    log.head.store(head + 1, std::memory_order_release);
}

}  // namespace cm::ipc
