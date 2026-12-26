#include <cstddef>
#include <memory>
#include <string>
#include <vector>

#include <windows.h>
#include <winfsp/winfsp.h>

#include "abi/abi_backend.h"
#include "common/log.h"
#include "tetherfs_volume.h"
#include "winfsp/tether_volume.h"

using namespace tether;

// src/volume.rs asserts the same layout
static_assert(sizeof(tfv_entry) == 72 && offsetof(tfv_entry, flags) == 28 && offsetof(tfv_entry, size) == 32 &&
              offsetof(tfv_entry, changed) == 64, "tfv_entry layout");
static_assert(sizeof(tfv_backend) == 16 * sizeof(void*) && offsetof(tfv_backend, read_streamed) == 15 * 8,
              "tfv_backend layout");
static_assert(sizeof(tfv_volume_config) == 88 && offsetof(tfv_volume_config, fallback_name) == 48 &&
                  offsetof(tfv_volume_config, read_block) == 56 && offsetof(tfv_volume_config, flags) == 76,
              "tfv_volume_config layout");
static_assert(sizeof(tfv_stage) == 48 && offsetof(tfv_stage, p50_us) == 8 && offsetof(tfv_stage, busy_us) == 40,
              "tfv_stage layout");

struct tfv_volume {
    std::unique_ptr<AbiBackend> interactive, sweep, changes, slowRead;
    std::unique_ptr<TetherVolume> volume;
};

namespace {
std::wstring fromZ(const uint16_t* s) {
    return s ? std::wstring(reinterpret_cast<const wchar_t*>(s)) : std::wstring();
}
std::unique_ptr<AbiBackend> wrap(const tfv_backend* b) {
    return b ? std::make_unique<AbiBackend>(*b) : nullptr;
}
} // namespace

extern "C" {

TFV_API uint32_t tfv_abi_version(void) {
    return TFV_ABI_VERSION;
}

TFV_API void tfv_set_logger(tfv_log_fn fn, void* ctx) {
    setLogSink(reinterpret_cast<LogSink>(fn), ctx);
}

TFV_API int32_t tfv_winfsp_load(void) {
    return NT_SUCCESS(FspLoad(nullptr)) ? 1 : 0;
}

TFV_API tfv_volume* tfv_volume_create(const tfv_volume_config* cfg) {
    // 2 to 4 share the config layout; 3 and 4 add optional calls and flags.
    if (!cfg || cfg->abi_version < 2 || cfg->abi_version > TFV_ABI_VERSION || !cfg->interactive) {
        return nullptr;
    }
    try {
        auto v = std::make_unique<tfv_volume>();
        v->interactive = wrap(cfg->interactive);
        v->sweep = wrap(cfg->sweep);
        v->changes = wrap(cfg->changes);
        v->slowRead = wrap(cfg->slow_read);
        v->volume = std::make_unique<TetherVolume>(*v->interactive, v->sweep.get(), fromZ(cfg->cache_file),
                                                   fromZ(cfg->fallback_name));
        IoOptions io;
        if (cfg->read_block) io.readBlock = cfg->read_block;
        if (cfg->read_depth) io.readDepth = cfg->read_depth;
        if (cfg->write_block) io.writeBlock = cfg->write_block;
        if (cfg->write_depth) io.writeDepth = cfg->write_depth;
        if (cfg->first_read) io.firstRead = cfg->first_read;
        io.kernelCache = (cfg->flags & TFV_VOL_KERNEL_CACHE) != 0;
        io.flushPurgeOnCleanup = (cfg->flags & TFV_VOL_NO_FLUSH_PURGE) == 0;
        io.cachedWrites = (cfg->flags & TFV_VOL_CACHED_WRITES) != 0;
        if (cfg->flags & TFV_VOL_NO_IDLE_FLUSH) io.writeIdleMs = 0;
        if (cfg->file_info_timeout_ms) io.fileInfoTimeoutMs = cfg->file_info_timeout_ms;
        v->volume->setIoOptions(io);
        if (cfg->abi_version >= 4 && (cfg->flags & TFV_VOL_HOST_DEVICE_INFO)) v->volume->setHostDeviceInfo(true);
        if (v->changes) v->volume->setChangeBackend(v->changes.get());
        if (v->slowRead) v->volume->setSlowReadBackend(v->slowRead.get());
        return v.release();
    } catch (...) {
        return nullptr;
    }
}

TFV_API int32_t tfv_volume_preload(tfv_volume* v, tfv_progress_fn progress, void* progressCtx,
                                   uint64_t* dirs, uint64_t* items, int32_t* complete) {
    if (!v) return 0;
    size_t d = 0, i = 0;
    bool c = false;
    bool ok = false;
    try {
        ok = v->volume->preload(
            [&](size_t pd, size_t pi) {
                if (progress) progress(progressCtx, pd, pi);
            },
            d, i, c);
    } catch (...) {
        ok = false;
    }
    if (dirs) *dirs = d;
    if (items) *items = i;
    if (complete) *complete = c ? 1 : 0;
    return ok ? 1 : 0;
}

TFV_API int32_t tfv_volume_mount(tfv_volume* v, uint16_t letter, uint16_t* err, uint32_t errCap) {
    std::wstring e;
    bool ok = false;
    if (v) {
        try {
            ok = v->volume->mount(static_cast<wchar_t>(letter), e);
        } catch (...) {
            e = L"mount failed";
        }
    } else {
        e = L"no volume";
    }
    if (!ok && err && errCap) {
        wcsncpy_s(reinterpret_cast<wchar_t*>(err), errCap, e.c_str(), _TRUNCATE);
    }
    return ok ? 1 : 0;
}

TFV_API void tfv_volume_unmount(tfv_volume* v) {
    if (v) v->volume->unmount();
}

TFV_API uint32_t tfv_volume_take_stats(tfv_volume* v, tfv_stage* out, uint32_t cap) {
    if (!v || !out) return 0;
    uint32_t n = 0;
    try {
        for (const auto& s : v->volume->takeStats()) {
            if (n >= cap) break;
            out[n].kind = s.kind;
            out[n].n = s.n;
            out[n].p50_us = s.p50Us;
            out[n].p99_us = s.p99Us;
            out[n].max_us = s.maxUs;
            out[n].bytes = s.bytes;
            out[n].busy_us = s.busyUs;
            ++n;
        }
    } catch (...) {
    }
    return n;
}

TFV_API void tfv_volume_destroy(tfv_volume* v) {
    delete v; // unmounts
}

TFV_API void tfv_volume_set_background(tfv_volume* v, const uint32_t* cpuSets, uint32_t count, uint32_t flags) {
    if (!v) return;
    try {
        std::vector<ULONG> ids;
        if (cpuSets) ids.assign(cpuSets, cpuSets + count);
        v->volume->setBackgroundPolicy(std::move(ids), (flags & TFV_BG_LOW_PRIORITY) != 0);
    } catch (...) {
    }
}

TFV_API void tfv_volume_phone_changed(tfv_volume* v, const uint16_t* path, uint32_t pathLen, uint32_t kind) {
    if (!v || (!path && pathLen)) return;
    try {
        v->volume->phoneChanged(std::wstring(reinterpret_cast<const wchar_t*>(path), pathLen), kind);
    } catch (...) {
    }
}

TFV_API uint32_t tfv_volume_watch_set(tfv_volume* v, tfv_string_sink sink, void* sinkCtx) {
    if (!v || !sink) return 0;
    uint32_t n = 0;
    try {
        for (const auto& p : v->volume->watchSet()) {
            sink(sinkCtx, reinterpret_cast<const uint16_t*>(p.data()), static_cast<uint32_t>(p.size()));
            ++n;
        }
    } catch (...) {
    }
    return n;
}

TFV_API void tfv_volume_stop_background(tfv_volume* v) {
    if (!v) return;
    try {
        v->volume->stopBackground();
    } catch (...) {
    }
}

TFV_API void tfv_volume_unmount_begin(tfv_volume* v) {
    if (!v) return;
    try {
        v->volume->unmountBegin();
    } catch (...) {
    }
}

TFV_API int32_t tfv_volume_set_device_info(tfv_volume* v, const uint16_t* name, uint32_t nameLen, uint64_t total,
                                           uint64_t freeBytes) {
    if (!v || (!name && nameLen)) return 0;
    try {
        std::wstring n = name ? std::wstring(reinterpret_cast<const wchar_t*>(name), nameLen) : std::wstring();
        return v->volume->setDeviceInfo(n, total, freeBytes) ? 1 : 0;
    } catch (...) {
        return 0;
    }
}

} // extern "C"
