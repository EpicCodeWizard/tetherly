// The shared-memory layout, checked by MSVC when the DLL builds (x64 and x86). The numbers are
// what src/ipc.rs asserts; the Rust test microphone_layout reads these lines and compares.
#include "ipc.h"
#include <stddef.h>

using namespace cm::ipc;

static_assert(sizeof(PacketEntry) == 40);
static_assert(alignof(PacketEntry) == 8);
static_assert(offsetof(PacketEntry, endFrame) == 0);
static_assert(offsetof(PacketEntry, publishedQpc) == 8);
static_assert(offsetof(PacketEntry, recvQpc) == 16);
static_assert(offsetof(PacketEntry, captureQpc) == 24);
static_assert(offsetof(PacketEntry, frames) == 32);
static_assert(offsetof(PacketEntry, seq) == 36);
static_assert(sizeof(ConsumeEntry) == 32);
static_assert(alignof(ConsumeEntry) == 8);
static_assert(offsetof(ConsumeEntry, publishedQpc) == 0);
static_assert(offsetof(ConsumeEntry, consumedQpc) == 8);
static_assert(offsetof(ConsumeEntry, captureQpc) == 16);
static_assert(offsetof(ConsumeEntry, frames) == 24);
static_assert(offsetof(ConsumeEntry, backlogFrames) == 28);
static_assert(sizeof(ReaderSlot) == 64);
static_assert(alignof(ReaderSlot) == 64);
static_assert(offsetof(ReaderSlot, claimed) == 0);
static_assert(offsetof(ReaderSlot, sleeping) == 4);
static_assert(offsetof(ReaderSlot, heartbeatQpc) == 8);
static_assert(offsetof(ReaderSlot, overruns) == 16);
static_assert(offsetof(ReaderSlot, catchUps) == 24);
static_assert(offsetof(ReaderSlot, delivered) == 32);
static_assert(sizeof(ConsumeLog) == 32832);
static_assert(alignof(ConsumeLog) == 64);
static_assert(offsetof(ConsumeLog, head) == 0);
static_assert(offsetof(ConsumeLog, e) == 64);
static_assert(sizeof(RegionHeader) == 304512);
static_assert(alignof(RegionHeader) == 64);
static_assert(offsetof(RegionHeader, magic) == 0);
static_assert(offsetof(RegionHeader, version) == 4);
static_assert(offsetof(RegionHeader, headerBytes) == 8);
static_assert(offsetof(RegionHeader, ringFrames) == 12);
static_assert(offsetof(RegionHeader, formatSeq) == 16);
static_assert(offsetof(RegionHeader, sampleRate) == 20);
static_assert(offsetof(RegionHeader, channels) == 24);
static_assert(offsetof(RegionHeader, catchUpFrames) == 28);
static_assert(offsetof(RegionHeader, deliverFrames) == 32);
static_assert(offsetof(RegionHeader, streaming) == 36);
static_assert(offsetof(RegionHeader, writerPid) == 40);
static_assert(offsetof(RegionHeader, writeFrame) == 48);
static_assert(offsetof(RegionHeader, writerHeartbeatQpc) == 56);
static_assert(offsetof(RegionHeader, formatStartFrame) == 64);
static_assert(offsetof(RegionHeader, packetHead) == 72);
static_assert(offsetof(RegionHeader, deviceName) == 80);
static_assert(offsetof(RegionHeader, packets) == 384);
static_assert(offsetof(RegionHeader, readers) == 41344);
static_assert(offsetof(RegionHeader, consume) == 41856);
static_assert(kHeaderBytes == 307200);
static_assert(kRingBytes == 2097152);
static_assert(kSectionBytes == 2404352);
