/* tetherfs_volume.dll: the TetherFS WinFsp volume behind a small C ABI. Strings are
   UTF-16 (pointer + length), times FILETIME ticks, paths POSIX. Backend callbacks run
   concurrently and must be thread safe and must not unwind across the boundary. */
#ifndef TETHERFS_VOLUME_H
#define TETHERFS_VOLUME_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* 3 and 4 add optional calls only; tfv_volume_create takes config versions 2 to 4. */
#define TFV_ABI_VERSION 4u

#if defined(TFV_BUILDING_DLL)
#define TFV_API __declspec(dllexport)
#else
#define TFV_API __declspec(dllimport)
#endif

/* Same values as the wire protocol Status. */
typedef enum tfv_status {
    TFV_OK = 0,
    TFV_NOT_FOUND = 1,
    TFV_ACCESS_DENIED = 2,
    TFV_NOT_CONNECTED = 3,
    TFV_IO = 4
} tfv_status;

/* tfv_entry.flags: bits 0..3 match the wire Entry flags. */
#define TFV_ENTRY_DIR 0x01u
#define TFV_ENTRY_SYMLINK 0x02u
#define TFV_ENTRY_READONLY 0x04u
#define TFV_ENTRY_HIDDEN 0x08u

typedef struct tfv_entry {
    const uint16_t* name;
    uint32_t name_len;
    const uint16_t* symlink_target; /* backend path, empty when not a link */
    uint32_t symlink_target_len;
    uint32_t flags;
    uint64_t size;
    uint64_t created;
    uint64_t modified;
    uint64_t accessed;
    uint64_t changed;
} tfv_entry;

typedef void (*tfv_entry_sink)(void* sink_ctx, const tfv_entry* entry);
/* One directory of a tree walk. Return 0 to stop the walk. */
typedef int32_t (*tfv_chunk_sink)(void* sink_ctx, const uint16_t* dir, uint32_t dir_len,
                                  const tfv_entry* entries, uint32_t count, int32_t partial);
typedef void (*tfv_string_sink)(void* sink_ctx, const uint16_t* s, uint32_t len);
/* Bytes of `out` filled so far, from its start. */
typedef void (*tfv_read_progress)(void* progress_ctx, uint32_t filled);

/* One data source (a role). A NULL function pointer means "not supported":
   AccessDenied for writes, false for device_info, no-op for set_request_timeout. */
typedef struct tfv_backend {
    void* ctx;
    int32_t (*enumerate)(void* ctx, const uint16_t* path, uint32_t path_len, tfv_entry_sink sink,
                         void* sink_ctx);
    /* exactly one sink call on TFV_OK */
    int32_t (*stat)(void* ctx, const uint16_t* path, uint32_t path_len, tfv_entry_sink sink,
                    void* sink_ctx);
    int32_t (*read)(void* ctx, const uint16_t* path, uint32_t path_len, uint64_t offset,
                    uint32_t length, uint8_t* out, uint32_t* done);
    int32_t (*enumerate_tree)(void* ctx, const uint16_t* root, uint32_t root_len,
                              tfv_chunk_sink sink, void* sink_ctx);
    /* returns 1 when filled */
    int32_t (*device_info)(void* ctx, tfv_string_sink name_sink, void* sink_ctx,
                           uint64_t* total, uint64_t* free_bytes);
    int32_t (*create_node)(void* ctx, const uint16_t* path, uint32_t path_len, int32_t directory);
    int32_t (*write)(void* ctx, const uint16_t* path, uint32_t path_len, uint64_t offset,
                     const uint8_t* data, uint32_t length, uint32_t* done);
    int32_t (*truncate)(void* ctx, const uint16_t* path, uint32_t path_len, uint64_t size);
    int32_t (*remove_node)(void* ctx, const uint16_t* path, uint32_t path_len);
    int32_t (*rename_node)(void* ctx, const uint16_t* from, uint32_t from_len, const uint16_t* to,
                           uint32_t to_len);
    int32_t (*set_attr)(void* ctx, const uint16_t* path, uint32_t path_len, uint64_t modified,
                        uint8_t flags);
    void (*set_request_timeout_ms)(void* ctx, uint32_t ms);
    int32_t (*connected)(void* ctx);
    void (*display_name)(void* ctx, tfv_string_sink sink, void* sink_ctx);
    /* ABI 2, optional; NULL: read is used. */
    int32_t (*read_streamed)(void* ctx, const uint16_t* path, uint32_t path_len, uint64_t offset,
                             uint32_t length, uint8_t* out, uint32_t* done,
                             tfv_read_progress progress, void* progress_ctx);
} tfv_backend;

/* Log lines from the DLL (no timestamp, no newline). NULL: stderr only. */
typedef void (*tfv_log_fn)(void* ctx, const uint16_t* line, uint32_t len);
typedef void (*tfv_progress_fn)(void* ctx, uint64_t dirs, uint64_t items);

typedef struct tfv_volume tfv_volume;

typedef struct tfv_volume_config {
    uint32_t abi_version;
    const tfv_backend* interactive; /* required */
    const tfv_backend* sweep;
    const tfv_backend* changes;
    const tfv_backend* slow_read;
    const uint16_t* cache_file;     /* NUL terminated; NULL or "" disables */
    const uint16_t* fallback_name;  /* NUL terminated */
    /* ABI 2: 0 in any field means its default */
    uint32_t read_block;
    uint32_t read_depth;
    uint32_t write_block;
    uint32_t write_depth;
    uint32_t first_read;
    uint32_t flags;                 /* TFV_VOL_* */
    uint32_t file_info_timeout_ms;  /* only without TFV_VOL_KERNEL_CACHE */
    uint32_t reserved;
} tfv_volume_config;

#define TFV_VOL_KERNEL_CACHE 0x01u
#define TFV_VOL_NO_FLUSH_PURGE 0x02u /* keep cached data after the last close */
/* ABI 3 (an ABI 2 DLL ignores these bits): */
#define TFV_VOL_CACHED_WRITES 0x04u
#define TFV_VOL_NO_IDLE_FLUSH 0x08u
/* ABI 4: the host sends name and sizes; the volume does not ask the backend. */
#define TFV_VOL_HOST_DEVICE_INFO 0x10u

typedef struct tfv_stage {
    uint32_t kind;     /* TFV_STAGE_* */
    uint32_t n;
    uint64_t p50_us;
    uint64_t p99_us;
    uint64_t max_us;
    uint64_t bytes;
    uint64_t busy_us;  /* wall time with at least one of them running */
} tfv_stage;

#define TFV_STAGE_FIRST_BYTE 0u
#define TFV_STAGE_READ_WAIT 1u
#define TFV_STAGE_DEVICE_READ 2u
#define TFV_STAGE_DEVICE_WRITE 3u
#define TFV_STAGE_COUNT 4u

TFV_API uint32_t tfv_abi_version(void);
/* Call before anything else. */
TFV_API void tfv_set_logger(tfv_log_fn fn, void* ctx);
/* FspLoad: 1 when the WinFsp runtime is installed and loaded. */
TFV_API int32_t tfv_winfsp_load(void);

/* The tables (not the backends they point at) are copied; backends must outlive the volume. */
TFV_API tfv_volume* tfv_volume_create(const tfv_volume_config* cfg);
/* Returns 1 when the root answered. */
TFV_API int32_t tfv_volume_preload(tfv_volume* v, tfv_progress_fn progress, void* progress_ctx,
                                   uint64_t* dirs, uint64_t* items, int32_t* complete);
/* On failure returns 0 and writes a NUL-terminated message. */
TFV_API int32_t tfv_volume_mount(tfv_volume* v, uint16_t letter, uint16_t* err, uint32_t err_cap);
TFV_API void tfv_volume_unmount(tfv_volume* v);
/* ABI 2: since the last call, then reset. Returns the number filled. */
TFV_API uint32_t tfv_volume_take_stats(tfv_volume* v, tfv_stage* out, uint32_t cap);
/* Unmounts if needed and frees. */
TFV_API void tfv_volume_destroy(tfv_volume* v);

/* ABI 3, optional: crawl and refresh threads on these CPU set IDs (count 0: no
   change), the crawl at lowest priority with TFV_BG_LOW_PRIORITY. Call before
   preload or mount. */
#define TFV_BG_LOW_PRIORITY 0x01u
TFV_API void tfv_volume_set_background(tfv_volume* v, const uint32_t* cpu_sets, uint32_t count, uint32_t flags);

/* ABI 3, optional: the phone reported a change; the folder is re-listed at once. */
#define TFV_CHANGE_DIR 0u
#define TFV_CHANGE_FILE 1u
#define TFV_CHANGE_GONE 2u /* deleted or renamed away */
#define TFV_CHANGE_ALL 3u  /* re-list every watched folder */
TFV_API void tfv_volume_phone_changed(tfv_volume* v, const uint16_t* path, uint32_t path_len, uint32_t kind);

/* ABI 3, optional: one sink call per path to watch. Returns the count. */
TFV_API uint32_t tfv_volume_watch_set(tfv_volume* v, tfv_string_sink sink, void* sink_ctx);

/* ABI 4, optional: the drive goes without joining the threads; tfv_volume_unmount joins. */
TFV_API void tfv_volume_unmount_begin(tfv_volume* v);

/* ABI 4, optional: background threads stop at their next check; the drive stays. */
TFV_API void tfv_volume_stop_background(tfv_volume* v);

/* ABI 4, optional: len 0 or a 0 size keeps the current value. Returns 1 when the
   label or total changed. */
TFV_API int32_t tfv_volume_set_device_info(tfv_volume* v, const uint16_t* name, uint32_t name_len, uint64_t total,
                                           uint64_t free_bytes);

#ifdef __cplusplus
}
#endif

#endif /* TETHERFS_VOLUME_H */
