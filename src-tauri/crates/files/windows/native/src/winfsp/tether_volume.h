#pragma once

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <deque>
#include <functional>
#include <future>
#include <map>
#include <mutex>
#include <set>
#include <shared_mutex>
#include <string>
#include <thread>
#include <vector>

#include <windows.h>
#include <winfsp/winfsp.h>

#include "backend/fs_backend.h"
#include "provider/tree_cache.h"

namespace tether {

// Defaults are the best cells measured on the cable (reads 1 MB x 6 at 29.7 MB/s,
// writes 256 KB x 6 at 19.2 MB/s); 2 MB on 2 to 3 connections read at 8.9 MB/s.
struct IoOptions {
    uint32_t readBlock = 1u << 20;
    uint32_t readDepth = 6;
    uint32_t writeBlock = 256u << 10;
    uint32_t writeDepth = 6;
    uint32_t firstRead = 128u << 10; // a read that misses fetches at least this, from its offset
    bool kernelCache = true;         // FileInfoTimeout infinite: Windows caches file data
    bool flushPurgeOnCleanup = true;
    // false: writer handles bypass the kernel cache, so dirty pages cannot pile up
    // unbounded and be lost after the app was told they were written
    bool cachedWrites = false;
    uint32_t writeIdleMs = 1000; // 0 = a partial buffer waits for more data, a flush or the close
    uint32_t fileInfoTimeoutMs = 10000; // metadata cache time when kernelCache is off
};

struct StageStats {
    uint32_t kind = 0;
    uint32_t n = 0;
    uint64_t p50Us = 0, p99Us = 0, maxUs = 0;
    uint64_t bytes = 0;
    uint64_t busyUs = 0;
};

class IoStats {
public:
    enum Kind : uint32_t { FirstByte = 0, ReadWait = 1, DeviceRead = 2, DeviceWrite = 3, Count = 4 };
    void sample(Kind k, uint64_t us, uint64_t bytes = 0);
    void begin(Kind k);
    void end(Kind k, uint64_t us, uint64_t bytes);
    std::vector<StageStats> take();

private:
    struct Slot {
        std::vector<uint32_t> us;
        uint64_t bytes = 0;
        int active = 0;
        std::chrono::steady_clock::time_point since{};
        uint64_t busyUs = 0;
    };
    std::mutex m_;
    Slot slots_[Count];
};

// Not std::async: on MSVC it uses the shared thread pool, which delayed a first
// read's fetch by 68 ms while its threads sat in blocking calls.
class WorkerPool {
public:
    ~WorkerPool() { stop(); }
    void post(std::function<void()> fn);
    void warm(size_t n); // off the first request's path
    void stop();

private:
    void loop();
    std::mutex m_;
    std::condition_variable cv_;
    std::deque<std::function<void()>> queue_;
    std::vector<std::thread> threads_;
    size_t idle_ = 0;
    bool stopping_ = false;
};

class TetherVolume {
public:
    TetherVolume(FsBackend& interactive, FsBackend* sweep, std::wstring cacheFilePath,
                 std::wstring fallbackName);
    ~TetherVolume();

    using ProgressFn = std::function<void(size_t dirs, size_t items)>;

    // Waits up to 4 s for the top-level folders; `complete` says whether all made it.
    bool preload(const ProgressFn& progress, size_t& dirs, size_t& items, bool& complete);

    // Never waits on the phone.
    bool mount(wchar_t letter, std::wstring& err);
    // Safe to call more than once.
    void unmount();
    // The drive goes at once; threads are told to stop but not joined.
    void unmountBegin();
    // The drive stays; a crawl failing after this does not save a partial tree.
    void stopBackground();

    // setDeviceInfo returns true when the label or the total changed.
    void setHostDeviceInfo(bool on) { hostDeviceInfo_ = on; }
    bool setDeviceInfo(const std::wstring& name, uint64_t total, uint64_t freeBytes);

    void refreshOnce();

    // the same connections at another priority; slow reads may need iCloud
    void setChangeBackend(FsBackend* b) { changes_ = b; }
    void setSlowReadBackend(FsBackend* b) { slowRead_ = b; }
    void setIoOptions(const IoOptions& o);
    const IoOptions& ioOptions() const { return io_; }
    std::vector<StageStats> takeStats() { return stats_.take(); }

    // Call before preload or mount.
    void setBackgroundPolicy(std::vector<ULONG> cpuSets, bool lowPriority);

    void phoneChanged(const std::wstring& path, uint32_t kind);
    std::vector<std::wstring> watchSet();

private:
    struct FileContext {
        std::wstring backendPath;
        Entry entry;
        PVOID dirBuffer = nullptr;
        std::vector<uint8_t> synthetic; // desktop.ini bytes
        bool isSynthetic = false;
        bool countedDir = false;
        bool countedFile = false;
        bool firstReadDone = false;
        bool registeredWriter = false;  // guarded by writersMutex_
        std::chrono::steady_clock::time_point lastWrite{}; // guarded by io

        // everything below is guarded by io
        std::mutex io;
        std::vector<uint8_t> wbuf;
        uint64_t wbufOffset = 0;
        FsError writeError = FsError::Ok;
        uint64_t lastReadEnd = UINT64_MAX;
        struct Chunk {
            uint64_t offset = 0;
            uint32_t len = 0;
            std::vector<uint8_t> data;
            std::mutex m;
            std::condition_variable cv;
            uint32_t filled = 0; // guarded by m
            bool done = false;
            int got = 0;         // -1 on failure
            FsError err = FsError::Ok;
        };
        struct ChunkSlot {
            std::shared_ptr<Chunk> c;
            std::shared_future<void> f;
        };
        std::deque<ChunkSlot> chunks;                // by offset, non-overlapping
        std::vector<std::shared_future<void>> retired; // dropped while still fetching
        std::atomic<uint64_t> changeEpoch{0};
        struct Pending {
            std::shared_ptr<std::vector<uint8_t>> buf;
            std::shared_future<FsError> done;
            uint64_t at = 0;
        };
        std::deque<Pending> pending;
        // deferred until the writes land: a grow of the end of file, and attributes
        // (a later write would reset the copied timestamp)
        uint64_t phoneSize = 0;
        uint64_t deferredSize = UINT64_MAX;
        uint64_t deferredMtime = 0;
        uint8_t deferredFlags = 0;
        uint64_t appWrites = 0, appWriteBytes = 0, appReads = 0, appReadBytes = 0;
        uint64_t devRequests = 0, devMicros = 0, waitMicros = 0;
        std::chrono::steady_clock::time_point firstIo{};
    };
    FsError awaitPendingWriteLocked(FileContext* ctx);
    FsError awaitWritesLocked(FileContext* ctx, size_t keep);
    FsError handOffLocked(FileContext* ctx);
    FsError awaitOverlapLocked(FileContext* ctx, uint64_t at, uint64_t len);
    FsError flushWritesLocked(FileContext* ctx);
    FsError applyDeferredLocked(FileContext* ctx); // after a full flush
    void onDeviceNotFound(const std::wstring& backendPath);
    void moveCachedEntry(const std::wstring& from, const std::wstring& to);
    void dropReadCacheLocked(FileContext* ctx);
    void waitRetiredLocked(FileContext* ctx, bool all);
    std::shared_ptr<FileContext::Chunk> issueChunkLocked(FileContext* ctx, uint64_t offset, uint32_t len);
    void readAheadLocked(FileContext* ctx, uint64_t pos, uint64_t size);
    void checkPhoneChangeLocked(FileContext* ctx);
    void notePhoneChanged(const std::wstring& path);

    static NTSTATUS getVolumeInfo(FSP_FILE_SYSTEM*, FSP_FSCTL_VOLUME_INFO*);
    static NTSTATUS getSecurityByName(FSP_FILE_SYSTEM*, PWSTR, PUINT32, PSECURITY_DESCRIPTOR,
                                      SIZE_T*);
    static NTSTATUS open(FSP_FILE_SYSTEM*, PWSTR, UINT32, UINT32, PVOID*, FSP_FSCTL_FILE_INFO*);
    static VOID close(FSP_FILE_SYSTEM*, PVOID);
    static NTSTATUS read(FSP_FILE_SYSTEM*, PVOID, PVOID, UINT64, ULONG, PULONG);
    static NTSTATUS getFileInfo(FSP_FILE_SYSTEM*, PVOID, FSP_FSCTL_FILE_INFO*);
    static NTSTATUS readDirectory(FSP_FILE_SYSTEM*, PVOID, PWSTR, PWSTR, PVOID, ULONG, PULONG);
    static NTSTATUS resolveReparsePoints(FSP_FILE_SYSTEM*, PWSTR, UINT32, BOOLEAN,
                                         PIO_STATUS_BLOCK, PVOID, PSIZE_T);
    static NTSTATUS getReparsePoint(FSP_FILE_SYSTEM*, PVOID, PWSTR, PVOID, PSIZE_T);
    static NTSTATUS getReparsePointByName(FSP_FILE_SYSTEM*, PVOID, PWSTR, BOOLEAN, PVOID, PSIZE_T);
    static NTSTATUS getDirInfoByName(FSP_FILE_SYSTEM*, PVOID, PWSTR, FSP_FSCTL_DIR_INFO*);
    static NTSTATUS create(FSP_FILE_SYSTEM*, PWSTR, UINT32, UINT32, UINT32, PSECURITY_DESCRIPTOR,
                           UINT64, PVOID*, FSP_FSCTL_FILE_INFO*);
    static NTSTATUS overwrite(FSP_FILE_SYSTEM*, PVOID, UINT32, BOOLEAN, UINT64,
                              FSP_FSCTL_FILE_INFO*);
    static NTSTATUS write(FSP_FILE_SYSTEM*, PVOID, PVOID, UINT64, ULONG, BOOLEAN, BOOLEAN, PULONG,
                          FSP_FSCTL_FILE_INFO*);
    static NTSTATUS setFileSize(FSP_FILE_SYSTEM*, PVOID, UINT64, BOOLEAN, FSP_FSCTL_FILE_INFO*);
    static NTSTATUS setBasicInfo(FSP_FILE_SYSTEM*, PVOID, UINT32, UINT64, UINT64, UINT64, UINT64,
                                 FSP_FSCTL_FILE_INFO*);
    static NTSTATUS canDelete(FSP_FILE_SYSTEM*, PVOID, PWSTR);
    static VOID cleanup(FSP_FILE_SYSTEM*, PVOID, PWSTR, ULONG);
    static NTSTATUS rename(FSP_FILE_SYSTEM*, PVOID, PWSTR, PWSTR, BOOLEAN);
    static NTSTATUS flush(FSP_FILE_SYSTEM*, PVOID, FSP_FSCTL_FILE_INFO*);

    std::wstring toBackendPath(PWSTR winPath);
    std::wstring canonicalCase(const std::wstring& nd);
    bool lookup(const std::wstring& backendPath, Entry& out);
    bool listChildren(const std::wstring& backendDir, std::vector<Entry>& out);
    bool passesThroughLinkLocked(const std::wstring& nd, bool includeSelf) const;
    std::wstring resolveThroughLinks(const std::wstring& path);
    void invalidateDir(const std::wstring& backendDir);
    void putCachedEntry(const std::wstring& path, const Entry& e, bool mutation = true);
    void dropCachedEntry(const std::wstring& path);
    // also every descendant key, so no ghost listing survives until the crawl
    void invalidateTree(const std::wstring& backendPath);
    void fillFileInfo(const Entry& e, FSP_FSCTL_FILE_INFO* info) const;
    UINT32 winAttributes(const Entry& e) const;
    bool entryWritable(const std::wstring& backendPath);
    size_t buildSymlinkReparse(const std::wstring& linkBackend, const Entry& e, PVOID buffer,
                               size_t bufferSize) const;

    // special folders get a synthesized desktop.ini pointing at a bundled .ico
    const wchar_t* specialIconFile(const std::wstring& leaf) const;
    bool isSyntheticDesktopIni(const std::wstring& backendPath);
    std::string desktopIniBytes(const std::wstring& specialDirBackend) const;
    Entry syntheticDesktopIniEntry(const std::wstring& backendPath) const;

    void refreshLoop();
    void refreshPushed(FsBackend& src);
    void flushIdleWrites();
    void disableCacheForWriter(UINT32 grantedAccess, bool isDir);
    void applyBackgroundPolicy(bool lowPriority);
    // own thread, once; listings fetched before it lands are kept
    void loadCacheOnce();
    void restoreCache();
    void waitRestore();
    void startCrawl();
    void crawlLoop();
    // depth 1: also fetch its subfolders next; depth 0: just this folder.
    void requestPrefetch(const std::wstring& backendDir, int depth, bool front);
    void beginPassLocked(); // holds crawlMutex_
    void saveCacheSnapshot();
    void refreshDeviceInfo(FsBackend& src);
    std::wstring deviceInfoPath() const;
    void saveDeviceInfoLocked(); // holds infoMutex_
    void loadDeviceInfo();
    void refreshViewed(FsBackend& src);
    void noteViewed(const std::wstring& backendDir);
    // a partial listing never replaces a complete one
    void applyListing(const std::wstring& dir, std::vector<Entry> entries, bool partial,
                      std::chrono::steady_clock::time_point fetchStarted);
    void noteMutationLocked(const std::wstring& nd);
    bool staleSnapshotLocked(const std::wstring& nd,
                             std::chrono::steady_clock::time_point fetchStarted) const;
    void notifyDirChanges(const std::wstring& dir, const std::vector<Entry>& before,
                          const std::vector<Entry>& after);
    void queueNotify(const std::wstring& dir, const Entry& before, const Entry& after);
    void flushNotifies();
    struct PendingNotify {
        std::wstring dir;
        Entry before;
        Entry after;
    };
    std::mutex notifyMutex_;
    std::vector<PendingNotify> pendingNotify_;

    FsBackend& backend_;
    FsBackend* sweep_;
    FsBackend* changes_ = nullptr;
    FsBackend* slowRead_ = nullptr;
    TreeCache cache_;
    bool cacheEnabled_;
    std::wstring fallbackName_;
    std::wstring iconsDir_;

    FSP_FILE_SYSTEM* fs_ = nullptr;
    // shared to notify through fs_, exclusive to delete it
    std::shared_mutex fsMutex_;
    std::mutex unmountMutex_;
    bool unmountBegun_ = false;   // guarded by unmountMutex_
    bool threadsStopped_ = false; // guarded by unmountMutex_
    bool hostDeviceInfo_ = false;
    std::thread restoreThread_;
    std::atomic<bool> restoreDone_{true};

    std::mutex modelMutex_;
    TreeModel model_;
    // on screen, guarded by modelMutex_ like the maps below
    std::map<std::wstring, std::chrono::steady_clock::time_point> viewed_;
    std::map<std::wstring, int> openDirs_;
    std::map<std::wstring, int> openFileDirs_;
    std::map<std::wstring, int> openFiles_;
    std::map<std::wstring, uint64_t> phoneChanged_; // file -> changeEpoch_
    std::atomic<uint64_t> changeEpoch_{0};
    IoOptions io_;
    IoStats stats_;
    WorkerPool pool_; // after stats_: joined before what its tasks use goes away
    std::map<std::wstring, std::chrono::steady_clock::time_point> mutatedAt_;
    std::map<std::wstring, std::chrono::steady_clock::time_point> missCache_;
    std::map<std::wstring, std::chrono::steady_clock::time_point> refreshBackoff_;
    bool cacheLoaded_ = false;
    std::chrono::steady_clock::time_point lastDeviceInfo_{};

    // guarded by crawlMutex_
    struct CrawlItem {
        std::wstring dir;
        int depth; // >0: queue its subfolders as urgent too
    };
    std::mutex crawlMutex_;
    std::condition_variable crawlCv_;
    std::deque<CrawlItem> urgent_;
    std::deque<std::wstring> bfs_;
    std::set<std::wstring> queuedBfs_;
    std::set<std::wstring> crawled_;
    size_t crawlBusy_ = 0;
    bool passActive_ = false;
    std::chrono::steady_clock::time_point passStart_{};
    std::chrono::steady_clock::time_point lastPassEnd_{};
    size_t passFolders_ = 0;
    size_t passItems_ = 0;
    size_t sinceSave_ = 0;
    std::chrono::steady_clock::time_point lastSave_{};
    std::vector<std::thread> crawlThreads_;

    std::mutex infoMutex_;
    std::wstring volumeLabel_;
    uint64_t totalCapacity_ = 0;
    uint64_t freeCapacity_ = 0;

    PSECURITY_DESCRIPTOR readOnlySd_ = nullptr;
    DWORD readOnlySdLen_ = 0;
    PSECURITY_DESCRIPTOR readWriteSd_ = nullptr;
    DWORD readWriteSdLen_ = 0;

    std::thread refreshThread_;
    std::atomic<bool> stop_{false};
    std::mutex waitMutex_;
    std::condition_variable waitCv_;
    // guarded by waitMutex_
    std::set<std::wstring> pushed_;
    bool pushAll_ = false;

    // taken before a handle's io lock only with try_lock
    std::mutex writersMutex_;
    std::set<FileContext*> writers_;

    std::vector<ULONG> bgCpus_;
    bool bgLow_ = false;
};

} // namespace tether
