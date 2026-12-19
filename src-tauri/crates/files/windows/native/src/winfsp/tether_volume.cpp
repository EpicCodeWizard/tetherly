#include "winfsp/tether_volume.h"

#include <algorithm>
#include <chrono>
#include <cwchar>
#include <map>
#include <sddl.h>
#include <set>
#include <vector>

#include "common/ft_util.h"
#include "common/log.h"
#include "common/path_util.h"
#include "common/str_util.h"
#include "protocol/tetherfs_proto.h"

namespace tether {

namespace {
// TETHERFS_TRACE=1: log every file callback's entry and exit (debugging only).
bool traceOn() {
    static const bool on = [] {
        char b[4] = {0};
        size_t n = 0;
        getenv_s(&n, b, sizeof(b), "TETHERFS_TRACE");
        return n > 0 && b[0] == '1';
    }();
    return on;
}
struct Trace {
    const wchar_t* what;
    std::wstring path;
    Trace(const wchar_t* w, const std::wstring& p) : what(w), path(p) {
        if (traceOn()) logf(L"> %s %s", what, path.c_str());
    }
    ~Trace() {
        if (traceOn()) logf(L"< %s %s", what, path.c_str());
    }
};
} // namespace

namespace {

long long microsSince(std::chrono::steady_clock::time_point t) {
    return std::chrono::duration_cast<std::chrono::microseconds>(std::chrono::steady_clock::now() - t).count();
}

#ifndef STATUS_SUCCESS
#define STATUS_SUCCESS ((NTSTATUS)0x00000000L)
#endif
#ifndef STATUS_REPARSE
#define STATUS_REPARSE ((NTSTATUS)0x00000104L)
#endif
#ifndef STATUS_BUFFER_OVERFLOW
#define STATUS_BUFFER_OVERFLOW ((NTSTATUS)0x80000005L)
#endif
#ifndef STATUS_OBJECT_NAME_NOT_FOUND
#define STATUS_OBJECT_NAME_NOT_FOUND ((NTSTATUS)0xC0000034L)
#endif
#ifndef STATUS_OBJECT_NAME_INVALID
#define STATUS_OBJECT_NAME_INVALID ((NTSTATUS)0xC0000033L)
#endif
#ifndef STATUS_INVALID_DEVICE_REQUEST
#define STATUS_INVALID_DEVICE_REQUEST ((NTSTATUS)0xC0000010L)
#endif
#ifndef STATUS_INSUFFICIENT_RESOURCES
#define STATUS_INSUFFICIENT_RESOURCES ((NTSTATUS)0xC000009AL)
#endif
#ifndef STATUS_NOT_A_REPARSE_POINT
#define STATUS_NOT_A_REPARSE_POINT ((NTSTATUS)0xC0000275L)
#endif
#ifndef STATUS_INVALID_PARAMETER
#define STATUS_INVALID_PARAMETER ((NTSTATUS)0xC000000DL)
#endif
#ifndef STATUS_BUFFER_TOO_SMALL
#define STATUS_BUFFER_TOO_SMALL ((NTSTATUS)0xC0000023L)
#endif
#ifndef STATUS_END_OF_FILE
#define STATUS_END_OF_FILE ((NTSTATUS)0xC0000011L)
#endif
#ifndef STATUS_ACCESS_DENIED
#define STATUS_ACCESS_DENIED ((NTSTATUS)0xC0000022L)
#endif
#ifndef STATUS_CANNOT_DELETE
#define STATUS_CANNOT_DELETE ((NTSTATUS)0xC0000121L)
#endif
#ifndef STATUS_DEVICE_NOT_CONNECTED
#define STATUS_DEVICE_NOT_CONNECTED ((NTSTATUS)0xC000009DL)
#endif
#ifndef STATUS_IO_DEVICE_ERROR
#define STATUS_IO_DEVICE_ERROR ((NTSTATUS)0xC0000185L)
#endif
#ifndef STATUS_OBJECT_NAME_COLLISION
#define STATUS_OBJECT_NAME_COLLISION ((NTSTATUS)0xC0000035L)
#endif
#ifndef STATUS_DIRECTORY_NOT_EMPTY
#define STATUS_DIRECTORY_NOT_EMPTY ((NTSTATUS)0xC0000101L)
#endif
#ifndef SYMLINK_FLAG_RELATIVE
#define SYMLINK_FLAG_RELATIVE 0x00000001
#endif

constexpr uint64_t kAllocationUnit = 4096;
constexpr uint64_t kFallbackTicks = 0x01D02B5E00000000ULL;

uint64_t clampTicks(const FILETIME& ft) {
    uint64_t t = fileTimeToTicks(ft);
    return t ? t : kFallbackTicks;
}

NTSTATUS ntFromFsError(FsError e) {
    switch (e) {
        case FsError::Ok:           return STATUS_SUCCESS;
        case FsError::NotFound:     return STATUS_OBJECT_NAME_NOT_FOUND;
        case FsError::AccessDenied: return STATUS_ACCESS_DENIED;
        case FsError::NotConnected: return STATUS_DEVICE_NOT_CONNECTED;
        case FsError::Io:           return STATUS_IO_DEVICE_ERROR;
    }
    return STATUS_IO_DEVICE_ERROR;
}

FILETIME nowFileTime() {
    FILETIME ft;
    GetSystemTimeAsFileTime(&ft);
    return ft;
}

// layout fixed by the kernel (symlink form)
struct SymlinkReparse {
    ULONG ReparseTag;
    USHORT ReparseDataLength;
    USHORT Reserved;
    USHORT SubstituteNameOffset;
    USHORT SubstituteNameLength;
    USHORT PrintNameOffset;
    USHORT PrintNameLength;
    ULONG Flags;
    WCHAR PathBuffer[1];
};

// Windows relative path from fromDir to target, both backend-absolute.
std::wstring relativeWindowsPath(const std::wstring& fromDir, const std::wstring& target) {
    auto split = [](const std::wstring& p) {
        std::vector<std::wstring> segs;
        size_t i = 0;
        while (i < p.size()) {
            if (p[i] == L'/') { ++i; continue; }
            size_t j = p.find(L'/', i);
            if (j == std::wstring::npos) j = p.size();
            segs.push_back(p.substr(i, j - i));
            i = j;
        }
        return segs;
    };
    std::vector<std::wstring> from = split(fromDir);
    std::vector<std::wstring> to = split(target);
    size_t common = 0;
    while (common < from.size() && common < to.size() && from[common] == to[common]) {
        ++common;
    }
    std::wstring out;
    for (size_t i = common; i < from.size(); ++i) {
        out += L"..\\";
    }
    for (size_t i = common; i < to.size(); ++i) {
        out += to[i];
        if (i + 1 < to.size()) out += L'\\';
    }
    if (out.empty()) {
        out = L".";
    }
    if (out.size() > 1 && out.back() == L'\\') {
        out.pop_back();
    }
    return out;
}

} // namespace

TetherVolume::TetherVolume(FsBackend& interactive, FsBackend* sweep, std::wstring cacheFilePath,
                           std::wstring fallbackName)
    : backend_(interactive),
      sweep_(sweep),
      cache_(cacheFilePath),
      cacheEnabled_(!cacheFilePath.empty()),
      fallbackName_(std::move(fallbackName)),
      volumeLabel_(fallbackName_) {
    ConvertStringSecurityDescriptorToSecurityDescriptorW(
        L"O:BAG:BAD:P(A;;FRFX;;;WD)", SDDL_REVISION_1, &readOnlySd_, &readOnlySdLen_);
    ConvertStringSecurityDescriptorToSecurityDescriptorW(
        L"O:BAG:BAD:P(A;;FA;;;WD)", SDDL_REVISION_1, &readWriteSd_, &readWriteSdLen_);

    // bundled .ico set: resources\icons next to the exe
    wchar_t exe[MAX_PATH];
    DWORD n = GetModuleFileNameW(nullptr, exe, MAX_PATH);
    std::wstring dir(exe, n);
    auto slash = dir.find_last_of(L'\\');
    if (slash != std::wstring::npos) {
        dir.resize(slash);
    }
    iconsDir_ = windowsJoin(dir, L"resources\\icons");
}

TetherVolume::~TetherVolume() {
    unmount();
    if (readOnlySd_) {
        LocalFree(readOnlySd_);
        readOnlySd_ = nullptr;
    }
    if (readWriteSd_) {
        LocalFree(readWriteSd_);
        readWriteSd_ = nullptr;
    }
}

std::wstring TetherVolume::toBackendPath(PWSTR winPath) {
    if (!winPath || !winPath[0]) {
        return L"/";
    }
    std::wstring p(winPath);
    for (auto& c : p) {
        if (c == L'\\') c = L'/';
    }
    return canonicalCase(normalizeBackend(p));
}


namespace {
std::wstring foldCase(const std::wstring& n) {
    std::wstring out(n.size(), L'\0');
    int got = LCMapStringEx(LOCALE_NAME_INVARIANT, LCMAP_UPPERCASE, n.c_str(),
                            static_cast<int>(n.size()), out.data(), static_cast<int>(out.size()),
                            nullptr, nullptr, 0);
    return got > 0 ? out.substr(0, static_cast<size_t>(got)) : n;
}

// exact name first, then case-insensitive (Windows expects it)
const Entry* findChild(const DirListing& l, const std::wstring& leaf) {
    if (!l.indexed) {
        l.byName.clear();
        l.byName.reserve(l.entries.size());
        for (size_t i = 0; i < l.entries.size(); ++i) {
            l.byName.emplace(foldCase(l.entries[i].name), i); // first wins on a fold clash
        }
        l.indexed = true;
    }
    auto it = l.byName.find(foldCase(leaf));
    if (it == l.byName.end()) {
        return nullptr;
    }
    const Entry& hit = l.entries[it->second];
    if (hit.name != leaf) {
        for (const auto& e : l.entries) { // a rare exact-case sibling beats the folded hit
            if (e.name == leaf) {
                return &e;
            }
        }
    }
    return &hit;
}

// shell probe names: a cached listing that lacks them is trusted outright
bool isShellProbeName(const std::wstring& leaf) {
    std::wstring u = foldCase(leaf);
    static const wchar_t* const kProbes[] = {L"DESKTOP.INI", L"THUMBS.DB", L"EHTHUMBS.DB",
                                            L"FOLDER.JPG", L"FOLDER.GIF", L"FOLDER.PNG",
                                            L"AUTORUN.INF", L".DS_STORE"};
    for (const wchar_t* p : kProbes) {
        if (u == p) {
            return true;
        }
    }
    return u.rfind(L"ALBUMART", 0) == 0;
}

// exported from the library on read: a thumbnail read would pull the whole asset
bool isRemoteContentDir(const std::wstring& dir) {
    return dir.rfind(L"/Tether-Libraries/Photos", 0) == 0 ||
           dir.rfind(L"/Tether-Libraries/Music", 0) == 0;
}

constexpr auto kTrustListingFor = std::chrono::seconds(5);  // misses in a listing this fresh are final
constexpr auto kMissCacheFor = std::chrono::seconds(5);     // a checked miss is remembered this long

void markRemoteOne(const std::wstring& dir, Entry& e) {
    if (isRemoteContentDir(dir)) {
        e.remoteContent = !e.isDir;
    }
}

void markRemote(const std::wstring& dir, std::vector<Entry>& entries) {
    if (!isRemoteContentDir(dir)) {
        return;
    }
    for (auto& e : entries) {
        e.remoteContent = !e.isDir;
    }
}
} // namespace

// WinFsp hands some callbacks upper-cased directories and the phone is
// case-sensitive, so map each component back to the case the cache knows
std::wstring TetherVolume::canonicalCase(const std::wstring& nd) {
    if (nd.empty() || nd == L"/") {
        return nd.empty() ? L"/" : nd;
    }
    std::lock_guard<std::mutex> lock(modelMutex_);
    std::wstring out;
    out.reserve(nd.size());
    size_t pos = 1;
    while (true) {
        size_t slash = nd.find(L'/', pos);
        std::wstring comp = nd.substr(pos, slash == std::wstring::npos ? std::wstring::npos : slash - pos);
        auto it = model_.find(out.empty() ? std::wstring(L"/") : out);
        if (it != model_.end()) {
            if (const Entry* e = findChild(it->second, comp)) {
                comp = e->name;
            }
        }
        out += L"/";
        out += comp;
        if (slash == std::wstring::npos) {
            break;
        }
        pos = slash + 1;
    }
    return out;
}

// Windows follows a link only when the lookup fails, so serving a path through
// one would make the link a separate real folder. Caller holds modelMutex_.
bool TetherVolume::passesThroughLinkLocked(const std::wstring& nd, bool includeSelf) const {
    if (nd.empty() || nd == L"/") {
        return false;
    }
    size_t pos = 1;
    while (true) {
        size_t slash = nd.find(L'/', pos);
        bool last = slash == std::wstring::npos;
        if (last && !includeSelf) {
            return false;
        }
        std::wstring prefix = last ? nd : nd.substr(0, slash);
        auto it = model_.find(backendParent(prefix));
        if (it != model_.end()) {
            const Entry* e = findChild(it->second, backendLeaf(prefix));
            if (e && e->isSymlink) {
                return true;
            }
        }
        if (last) {
            return false;
        }
        pos = slash + 1;
    }
}

// Windows does not resolve links in a rename's destination name
std::wstring TetherVolume::resolveThroughLinks(const std::wstring& path) {
    std::wstring cur = normalizeBackend(path);
    for (int hops = 0; hops < 32; ++hops) {
        bool rewrote = false;
        std::lock_guard<std::mutex> lock(modelMutex_);
        size_t pos = 1;
        while (true) {
            size_t slash = cur.find(L'/', pos);
            if (slash == std::wstring::npos) {
                break; // only ancestors matter; the leaf is the new name itself
            }
            std::wstring prefix = cur.substr(0, slash);
            auto it = model_.find(backendParent(prefix));
            if (it != model_.end()) {
                const Entry* e = findChild(it->second, backendLeaf(prefix));
                if (e && e->isSymlink && !e->symlinkTarget.empty()) {
                    std::wstring target = resolveBackendTarget(backendParent(prefix), e->symlinkTarget);
                    cur = normalizeBackend(target + cur.substr(slash));
                    rewrote = true;
                    break;
                }
            }
            pos = slash + 1;
        }
        if (!rewrote) {
            break;
        }
    }
    return cur;
}

bool TetherVolume::listChildren(const std::wstring& backendDir, std::vector<Entry>& out) {
    std::wstring nd = normalizeBackend(backendDir);
    {
        std::lock_guard<std::mutex> lock(modelMutex_);
        if (passesThroughLinkLocked(nd, true)) {
            out.clear();
            return false; // a link has no children; Windows resolves it
        }
        auto it = model_.find(nd);
        // capped: fetch the full listing rather than serve a truncated folder
        if (it != model_.end() && !it->second.partial) {
            out = it->second.entries;
            return true;
        }
    }
    FsError err = FsError::Ok;
    std::vector<Entry> fresh;
    auto fetchStarted = std::chrono::steady_clock::now();
    try {
        fresh = backend_.enumerate(nd, err);
    } catch (...) {
        err = FsError::Io;
    }
    if (err != FsError::Ok) {
        // unreachable: a stale or partial listing beats an empty folder
        std::lock_guard<std::mutex> lock(modelMutex_);
        auto it = model_.find(nd);
        if (it != model_.end()) {
            out = it->second.entries;
            return true;
        }
        return false;
    }
    markRemote(nd, fresh);
    out = fresh;
    std::lock_guard<std::mutex> lock(modelMutex_);
    if (!staleSnapshotLocked(nd, fetchStarted)) {
        model_[nd] = DirListing{std::move(fresh), false, std::chrono::steady_clock::now()};
    }
    return true;
}

// a listing that started before this is a stale snapshot and must not land.
// Caller holds modelMutex_.
void TetherVolume::noteMutationLocked(const std::wstring& nd) {
    mutatedAt_[nd] = std::chrono::steady_clock::now();
    if (mutatedAt_.size() > 4096) {
        auto cutoff = std::chrono::steady_clock::now() - std::chrono::minutes(5);
        for (auto it = mutatedAt_.begin(); it != mutatedAt_.end();) {
            it = it->second < cutoff ? mutatedAt_.erase(it) : std::next(it);
        }
    }
}

bool TetherVolume::staleSnapshotLocked(const std::wstring& nd,
                                       std::chrono::steady_clock::time_point fetchStarted) const {
    auto it = mutatedAt_.find(nd);
    return it != mutatedAt_.end() && it->second >= fetchStarted;
}

void TetherVolume::putCachedEntry(const std::wstring& path, const Entry& e, bool mutation) {
    std::wstring nd = normalizeBackend(path);
    std::wstring leaf = backendLeaf(nd);
    std::lock_guard<std::mutex> lock(modelMutex_);
    if (mutation) {
        noteMutationLocked(backendParent(nd));
    }
    auto it = model_.find(backendParent(nd));
    if (it == model_.end()) {
        return;
    }
    Entry copy = e;
    copy.name = leaf;
    auto& entries = it->second.entries;
    for (auto& x : entries) {
        if (x.name == leaf) {
            x = copy;
            return;
        }
    }
    entries.push_back(std::move(copy));
    it->second.indexed = false;
}

void TetherVolume::dropCachedEntry(const std::wstring& path) {
    std::wstring nd = normalizeBackend(path);
    std::wstring leaf = backendLeaf(nd);
    std::lock_guard<std::mutex> lock(modelMutex_);
    noteMutationLocked(backendParent(nd));
    auto it = model_.find(backendParent(nd));
    if (it == model_.end()) {
        return;
    }
    auto& entries = it->second.entries;
    for (auto x = entries.begin(); x != entries.end(); ++x) {
        if (x->name == leaf) {
            entries.erase(x);
            it->second.indexed = false;
            return;
        }
    }
}

void TetherVolume::invalidateDir(const std::wstring& backendDir) {
    std::lock_guard<std::mutex> lock(modelMutex_);
    std::wstring nd = normalizeBackend(backendDir);
    noteMutationLocked(nd);
    model_.erase(nd);
}

void TetherVolume::invalidateTree(const std::wstring& backendPath) {
    std::wstring nd = normalizeBackend(backendPath);
    if (nd == L"/") {
        return; // never wipe the whole model
    }
    std::wstring prefix = nd + L"/";
    std::lock_guard<std::mutex> lock(modelMutex_);
    model_.erase(nd);
    for (auto it = model_.lower_bound(prefix); it != model_.end() && it->first.rfind(prefix, 0) == 0;) {
        it = model_.erase(it);
    }
}

// the entry and the folder's own listings are re-keyed, so nothing is re-listed
void TetherVolume::moveCachedEntry(const std::wstring& fromPath, const std::wstring& toPath) {
    std::wstring from = normalizeBackend(fromPath);
    std::wstring to = normalizeBackend(toPath);
    std::lock_guard<std::mutex> lock(modelMutex_);
    noteMutationLocked(backendParent(from));
    noteMutationLocked(backendParent(to));
    missCache_.erase(to);
    Entry moved;
    bool have = false;
    auto src = model_.find(backendParent(from));
    if (src != model_.end()) {
        auto& es = src->second.entries;
        for (auto x = es.begin(); x != es.end(); ++x) {
            if (x->name == backendLeaf(from)) {
                moved = *x;
                es.erase(x);
                src->second.indexed = false;
                have = true;
                break;
            }
        }
    }
    auto dst = model_.find(backendParent(to));
    if (dst != model_.end()) {
        if (!have) {
            model_.erase(dst); // unknown entry: re-list the destination
        } else {
            moved.name = backendLeaf(to);
            auto& es = dst->second.entries;
            es.erase(std::remove_if(es.begin(), es.end(),
                                    [&](const Entry& e) { return e.name == moved.name; }),
                     es.end());
            es.push_back(moved);
            dst->second.indexed = false;
        }
    }
    std::vector<std::pair<std::wstring, DirListing>> rekeyed;
    std::wstring prefix = from + L"/";
    if (auto self = model_.find(from); self != model_.end()) {
        rekeyed.emplace_back(to, std::move(self->second));
        model_.erase(self);
    }
    for (auto it = model_.lower_bound(prefix); it != model_.end() && it->first.rfind(prefix, 0) == 0;) {
        rekeyed.emplace_back(to + it->first.substr(from.size()), std::move(it->second));
        it = model_.erase(it);
    }
    std::wstring toPrefix = to + L"/";
    model_.erase(to);
    for (auto it = model_.lower_bound(toPrefix); it != model_.end() && it->first.rfind(toPrefix, 0) == 0;) {
        it = model_.erase(it);
    }
    for (auto& [k, v] : rekeyed) {
        v.indexed = false;
        model_[k] = std::move(v);
    }
}

// deleted outside the drive: drop it and re-list its folder, no ghost
void TetherVolume::onDeviceNotFound(const std::wstring& backendPath) {
    std::wstring nd = normalizeBackend(backendPath);
    Entry before;
    bool had = false;
    {
        std::lock_guard<std::mutex> lock(modelMutex_);
        auto it = model_.find(backendParent(nd));
        if (it != model_.end()) {
            if (const Entry* e = findChild(it->second, backendLeaf(nd))) {
                before = *e;
                had = true;
            }
        }
    }
    dropCachedEntry(nd);
    invalidateTree(nd);
    if (had) {
        logf(L"%s is gone on the phone; dropped it", nd.c_str());
        queueNotify(backendParent(nd), before, Entry{});
    }
    requestPrefetch(backendParent(nd), 0, true);
}

bool TetherVolume::entryWritable(const std::wstring& backendPath) {
    Entry e;
    if (lookup(backendPath, e)) {
        return !e.readOnly;
    }
    Entry parent;
    if (lookup(backendParent(backendPath), parent)) {
        return !parent.readOnly;
    }
    return false;
}

bool TetherVolume::lookup(const std::wstring& backendPath, Entry& out) {
    std::wstring nd = normalizeBackend(backendPath);
    if (nd == L"/") {
        out = Entry{};
        out.isDir = true;
        return true;
    }
    {
        std::lock_guard<std::mutex> lock(modelMutex_);
        if (passesThroughLinkLocked(nd, false)) {
            return false; // inside a link: fail so WinFsp reparses through it
        }
    }
    std::wstring parent = backendParent(nd);
    std::wstring leaf = backendLeaf(nd);
    // a complete listing that lacks the name is a definite no for shell probes
    bool listed = false;
    bool trustMiss = false;
    for (int attempt = 0; attempt < 2; ++attempt) {
        {
            std::lock_guard<std::mutex> lock(modelMutex_);
            auto it = model_.find(parent);
            if (it != model_.end() && !it->second.partial) {
                if (const Entry* e = findChild(it->second, leaf)) {
                    out = *e;
                    return true;
                }
                listed = true;
                // anything else is checked with the phone once, the miss remembered briefly
                trustMiss = isShellProbeName(leaf) ||
                            std::chrono::steady_clock::now() - it->second.fetched < kTrustListingFor;
                auto neg = missCache_.find(nd);
                if (neg != missCache_.end()) {
                    if (std::chrono::steady_clock::now() < neg->second) {
                        trustMiss = true;
                    } else {
                        missCache_.erase(neg);
                    }
                }
            }
        }
        if (listed || attempt == 1) {
            break;
        }
        std::vector<Entry> fetched;
        if (!listChildren(parent, fetched)) {
            break;
        }
    }
    if (listed && trustMiss) {
        if (isSyntheticDesktopIni(nd)) {
            out = syntheticDesktopIniEntry(nd);
            return true;
        }
        return false;
    }
    FsError err = FsError::Ok;
    auto st = backend_.stat(nd, err);
    if (st && err == FsError::Ok) {
        out = *st;
        out.name = leaf;
        markRemoteOne(parent, out);
        putCachedEntry(nd, out, false); // a read, not a mutation
        return true;
    }
    if (listed) {
        std::lock_guard<std::mutex> lock(modelMutex_);
        missCache_[nd] = std::chrono::steady_clock::now() + kMissCacheFor;
        if (missCache_.size() > 4096) {
            missCache_.clear();
        }
    }
    // real files, if any, take precedence above
    if (isSyntheticDesktopIni(nd)) {
        out = syntheticDesktopIniEntry(nd);
        return true;
    }
    return false;
}

UINT32 TetherVolume::winAttributes(const Entry& e) const {
    UINT32 attr = 0;
    if (e.isDir) attr |= FILE_ATTRIBUTE_DIRECTORY;
    if (e.readOnly) attr |= FILE_ATTRIBUTE_READONLY;
    if (e.hidden) attr |= FILE_ATTRIBUTE_HIDDEN;
    if (e.isSymlink && !e.symlinkTarget.empty()) attr |= FILE_ATTRIBUTE_REPARSE_POINT;
    // the cloud-file signal: Explorer skips thumbnail and property extraction
    if (!e.isDir && e.remoteContent) attr |= FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    // system on a special folder makes Explorer read its desktop.ini
    if (e.isDir && specialIconFile(e.name)) attr |= FILE_ATTRIBUTE_SYSTEM;
    if (!e.isDir && _wcsicmp(e.name.c_str(), L"desktop.ini") == 0) {
        attr |= FILE_ATTRIBUTE_SYSTEM;
    }
    if (attr == 0) attr = FILE_ATTRIBUTE_NORMAL;
    return attr;
}

void TetherVolume::fillFileInfo(const Entry& e, FSP_FSCTL_FILE_INFO* info) const {
    memset(info, 0, sizeof(*info));
    info->FileAttributes = winAttributes(e);
    info->ReparseTag =
        (e.isSymlink && !e.symlinkTarget.empty()) ? IO_REPARSE_TAG_SYMLINK : 0;
    info->FileSize = e.isDir ? 0 : e.size;
    info->AllocationSize = (info->FileSize + kAllocationUnit - 1) / kAllocationUnit * kAllocationUnit;
    info->CreationTime = clampTicks(e.created);
    info->LastAccessTime = clampTicks(e.accessed);
    info->LastWriteTime = clampTicks(e.modified);
    info->ChangeTime = clampTicks(e.changed);
    info->IndexNumber = 0;
    info->HardLinks = 0;
}

size_t TetherVolume::buildSymlinkReparse(const std::wstring& linkBackend, const Entry& e,
                                         PVOID buffer, size_t bufferSize) const {
    std::wstring parent = backendParent(linkBackend);
    std::wstring target = resolveBackendTarget(parent, e.symlinkTarget);
    std::wstring rel = relativeWindowsPath(parent, target);

    size_t nameBytes = rel.size() * sizeof(WCHAR);
    size_t pathBufBytes = nameBytes * 2; // substitute + print, no terminators
    size_t total = offsetof(SymlinkReparse, PathBuffer) + pathBufBytes;
    if (!buffer) {
        return total;
    }
    if (bufferSize < total) {
        return 0;
    }
    auto* rp = static_cast<SymlinkReparse*>(buffer);
    memset(rp, 0, offsetof(SymlinkReparse, PathBuffer));
    rp->ReparseTag = IO_REPARSE_TAG_SYMLINK;
    rp->ReparseDataLength = static_cast<USHORT>(
        (offsetof(SymlinkReparse, PathBuffer) - offsetof(SymlinkReparse, SubstituteNameOffset)) +
        pathBufBytes);
    rp->SubstituteNameOffset = 0;
    rp->SubstituteNameLength = static_cast<USHORT>(nameBytes);
    rp->PrintNameOffset = static_cast<USHORT>(nameBytes);
    rp->PrintNameLength = static_cast<USHORT>(nameBytes);
    rp->Flags = SYMLINK_FLAG_RELATIVE;
    memcpy(rp->PathBuffer, rel.data(), nameBytes);
    memcpy(reinterpret_cast<uint8_t*>(rp->PathBuffer) + nameBytes, rel.data(), nameBytes);
    return total;
}


const wchar_t* TetherVolume::specialIconFile(const std::wstring& leaf) const {
    struct Special { const wchar_t* name; const wchar_t* ico; };
    static const Special kSpecial[] = {
        {L"Tether-Libraries", L"libraries.ico"},
        {L"Tether-Locations", L"locations.ico"},
        {L"Photos", L"photos.ico"},
        {L"Music", L"music.ico"},
        {L"Contacts", L"contacts.ico"},
        {L"Calendars", L"calendars.ico"},
        {L"Reminders", L"reminders.ico"},
        {L"Clipboard", L"clipboard.ico"},
    };
    for (const auto& s : kSpecial) {
        if (_wcsicmp(leaf.c_str(), s.name) == 0) {
            return s.ico;
        }
    }
    return nullptr;
}

std::string TetherVolume::desktopIniBytes(const std::wstring& specialDirBackend) const {
    const wchar_t* ico = specialIconFile(backendLeaf(specialDirBackend));
    std::wstring icoPath = ico ? windowsJoin(iconsDir_, ico) : L"";
    // Explorer reads IconResource as a plain path
    std::string s = "[.ShellClassInfo]\r\nIconResource=";
    s += toUtf8(icoPath);
    s += ",0\r\nConfirmFileOp=0\r\n";
    return s;
}

Entry TetherVolume::syntheticDesktopIniEntry(const std::wstring& backendPath) const {
    Entry e{};
    e.name = L"desktop.ini";
    e.isDir = false;
    e.hidden = true;
    e.readOnly = true;
    e.size = desktopIniBytes(backendParent(backendPath)).size();
    return e;
}

bool TetherVolume::isSyntheticDesktopIni(const std::wstring& backendPath) {
    if (_wcsicmp(backendLeaf(backendPath).c_str(), L"desktop.ini") != 0) {
        return false;
    }
    std::wstring parent = backendParent(backendPath);
    if (!specialIconFile(backendLeaf(parent))) {
        return false;
    }
    // no recursion: the parent's leaf is not desktop.ini
    Entry pe;
    return lookup(parent, pe) && pe.isDir;
}


NTSTATUS TetherVolume::getVolumeInfo(FSP_FILE_SYSTEM* fs, FSP_FSCTL_VOLUME_INFO* info) {
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    std::lock_guard<std::mutex> lock(self->infoMutex_);
    memset(info, 0, sizeof(*info));
    info->TotalSize = self->totalCapacity_;
    info->FreeSize = self->freeCapacity_;
    std::wstring label = self->volumeLabel_;
    if (label.size() > 31) label.resize(31);
    info->VolumeLabelLength = static_cast<UINT16>(label.size() * sizeof(WCHAR));
    memcpy(info->VolumeLabel, label.c_str(), info->VolumeLabelLength);
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::getSecurityByName(FSP_FILE_SYSTEM* fs, PWSTR fileName,
                                         PUINT32 pFileAttributes,
                                         PSECURITY_DESCRIPTOR securityDescriptor,
                                         SIZE_T* pSecurityDescriptorSize) {
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    std::wstring backendPath = self->toBackendPath(fileName);

    Entry e;
    if (!self->lookup(backendPath, e)) {
        UINT32 index = 0;
        if (FspFileSystemFindReparsePoint(fs, &TetherVolume::getReparsePointByName, nullptr,
                                          fileName, &index)) {
            if (pFileAttributes) {
                *pFileAttributes = index;
            }
            return STATUS_REPARSE;
        }
        return STATUS_OBJECT_NAME_NOT_FOUND;
    }

    if (pFileAttributes) {
        *pFileAttributes = self->winAttributes(e);
    }
    if (pSecurityDescriptorSize) {
        // the read/execute-only descriptor is how read-only is enforced
        PSECURITY_DESCRIPTOR sd = e.readOnly ? self->readOnlySd_ : self->readWriteSd_;
        DWORD sdLen = e.readOnly ? self->readOnlySdLen_ : self->readWriteSdLen_;
        if (securityDescriptor) {
            if (*pSecurityDescriptorSize < sdLen) {
                *pSecurityDescriptorSize = sdLen;
                return STATUS_BUFFER_OVERFLOW;
            }
            memcpy(securityDescriptor, sd, sdLen);
        }
        *pSecurityDescriptorSize = sdLen;
    }
    return STATUS_SUCCESS;
}

void TetherVolume::disableCacheForWriter(UINT32 grantedAccess, bool isDir) {
    if (!io_.kernelCache || io_.cachedWrites || isDir || !(grantedAccess & (FILE_WRITE_DATA | FILE_APPEND_DATA))) {
        return;
    }
    // the user-mode API has no field for it, so set it on the raw response
    if (FSP_FILE_SYSTEM_OPERATION_CONTEXT* oc = FspFileSystemGetOperationContext(); oc && oc->Response) {
        oc->Response->Rsp.Create.Opened.DisableCache = 1;
    }
}

NTSTATUS TetherVolume::open(FSP_FILE_SYSTEM* fs, PWSTR fileName, UINT32 createOptions,
                            UINT32 grantedAccess, PVOID* pFileContext,
                            FSP_FSCTL_FILE_INFO* fileInfo) {
    (void)createOptions;
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    std::wstring backendPath = self->toBackendPath(fileName);

    Entry e;
    if (!self->lookup(backendPath, e)) {
        return STATUS_OBJECT_NAME_NOT_FOUND;
    }
    // a library file of unknown size: stat it first on the long-timeout lanes
    // (may fetch the original from iCloud), or an empty file is served
    if (!e.isDir && e.size == 0 && e.remoteContent) {
        FsBackend& slow = self->slowRead_ ? *self->slowRead_
                                          : (self->sweep_ ? *self->sweep_ : self->backend_);
        FsError serr = FsError::Ok;
        std::optional<Entry> st;
        try {
            st = slow.stat(backendPath, serr);
        } catch (...) {
        }
        if (st && serr == FsError::Ok && st->size > 0) {
            Entry before = e;
            e.size = st->size;
            self->putCachedEntry(backendPath, e);
            self->queueNotify(backendParent(backendPath), before, e);
        }
    }
    auto* ctx = new (std::nothrow) FileContext();
    if (!ctx) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    ctx->backendPath = backendPath;
    ctx->entry = e;
    if (self->isSyntheticDesktopIni(backendPath)) {
        std::string bytes = self->desktopIniBytes(backendParent(backendPath));
        ctx->synthetic.assign(bytes.begin(), bytes.end());
        ctx->isSynthetic = true;
    }
    if (e.isDir) {
        // Explorer holds a handle on each folder window it shows
        {
            std::lock_guard<std::mutex> lock(self->modelMutex_);
            ++self->openDirs_[normalizeBackend(backendPath)];
        }
        ctx->countedDir = true;
        if (!e.isSymlink) {
            self->requestPrefetch(backendPath, 1, true);
        }
    }
    if (!e.isDir && !ctx->isSynthetic) {
        // kept fresh so a phone-side change reaches this handle and the kernel cache
        std::lock_guard<std::mutex> lock(self->modelMutex_);
        std::wstring parent = normalizeBackend(backendParent(backendPath));
        ++self->openFileDirs_[parent];
        ++self->openFiles_[normalizeBackend(backendPath)];
        self->viewed_[parent] = std::chrono::steady_clock::now();
        ctx->countedFile = true;
    }
    ctx->changeEpoch = self->changeEpoch_.load(std::memory_order_acquire);
    ctx->phoneSize = ctx->entry.size;
    *pFileContext = ctx;
    self->fillFileInfo(e, fileInfo);
    self->disableCacheForWriter(grantedAccess, e.isDir);
    return STATUS_SUCCESS;
}

VOID TetherVolume::close(FSP_FILE_SYSTEM* fs, PVOID fileContext) {
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    Trace trace_(L"close", ctx ? ctx->backendPath : std::wstring());
    if (ctx && self) {
        // first: the idle flush must never touch a handle being freed
        std::lock_guard<std::mutex> lock(self->writersMutex_);
        self->writers_.erase(ctx);
    }
    if (ctx && ctx->countedDir && self) {
        std::wstring nd = normalizeBackend(ctx->backendPath);
        std::lock_guard<std::mutex> lock(self->modelMutex_);
        auto it = self->openDirs_.find(nd);
        if (it != self->openDirs_.end() && --it->second <= 0) {
            self->openDirs_.erase(it);
            // stays refresh-eligible a little after its window closes
            auto v = self->viewed_.find(nd);
            if (v != self->viewed_.end()) {
                v->second = std::chrono::steady_clock::now();
            }
        }
    }
    if (ctx && ctx->countedFile && self) {
        std::lock_guard<std::mutex> lock(self->modelMutex_);
        auto it = self->openFileDirs_.find(normalizeBackend(backendParent(ctx->backendPath)));
        if (it != self->openFileDirs_.end() && --it->second <= 0) {
            self->openFileDirs_.erase(it);
        }
        auto f = self->openFiles_.find(normalizeBackend(ctx->backendPath));
        if (f != self->openFiles_.end() && --f->second <= 0) {
            self->openFiles_.erase(f);
        }
    }
    if (ctx) {
        {
            std::lock_guard<std::mutex> lock(ctx->io);
            if (self) {
                if (self->flushWritesLocked(ctx) == FsError::Ok) {
                    self->applyDeferredLocked(ctx);
                }
            }
            uint64_t moved = ctx->appWriteBytes + ctx->appReadBytes;
            if (moved >= (1u << 20)) {
                long long wall = microsSince(ctx->firstIo);
                logf(L"io %s: %llu writes (%llu KB avg), %llu reads (%llu KB avg), %llu device requests, "
                     L"device %lld ms, waiting %lld ms, wall %lld ms = %.1f MB/s",
                     ctx->backendPath.c_str(), ctx->appWrites,
                     ctx->appWrites ? ctx->appWriteBytes / ctx->appWrites / 1024 : 0, ctx->appReads,
                     ctx->appReads ? ctx->appReadBytes / ctx->appReads / 1024 : 0, ctx->devRequests,
                     static_cast<long long>(ctx->devMicros / 1000), static_cast<long long>(ctx->waitMicros / 1000),
                     wall / 1000, wall > 0 ? static_cast<double>(moved) / static_cast<double>(wall) : 0.0);
            }
            if (self) {
                self->dropReadCacheLocked(ctx);
                self->waitRetiredLocked(ctx, true);
            }
        }
        if (ctx->dirBuffer) {
            FspFileSystemDeleteDirectoryBuffer(&ctx->dirBuffer);
        }
        delete ctx;
    }
}


void WorkerPool::post(std::function<void()> fn) {
    std::lock_guard<std::mutex> lock(m_);
    queue_.push_back(std::move(fn));
    if (queue_.size() > idle_ && threads_.size() < 256) {
        threads_.emplace_back([this] { loop(); });
    }
    cv_.notify_one();
}

void WorkerPool::warm(size_t n) {
    std::lock_guard<std::mutex> lock(m_);
    while (threads_.size() < n) {
        threads_.emplace_back([this] { loop(); });
    }
}

void WorkerPool::loop() {
    std::unique_lock<std::mutex> lock(m_);
    for (;;) {
        while (queue_.empty() && !stopping_) {
            ++idle_;
            cv_.wait(lock);
            --idle_;
        }
        if (queue_.empty()) {
            return;
        }
        auto fn = std::move(queue_.front());
        queue_.pop_front();
        lock.unlock();
        try {
            fn();
        } catch (...) {
        }
        lock.lock();
    }
}

void WorkerPool::stop() {
    std::vector<std::thread> threads;
    {
        std::lock_guard<std::mutex> lock(m_);
        stopping_ = true;
        threads.swap(threads_);
    }
    cv_.notify_all();
    for (auto& t : threads) {
        if (t.joinable()) {
            t.join();
        }
    }
}


void IoStats::sample(Kind k, uint64_t us, uint64_t bytes) {
    std::lock_guard<std::mutex> lock(m_);
    auto& s = slots_[k];
    s.us.push_back(static_cast<uint32_t>(std::min<uint64_t>(us, UINT32_MAX)));
    s.bytes += bytes;
}

void IoStats::begin(Kind k) {
    std::lock_guard<std::mutex> lock(m_);
    auto& s = slots_[k];
    if (s.active++ == 0) {
        s.since = std::chrono::steady_clock::now();
    }
}

void IoStats::end(Kind k, uint64_t us, uint64_t bytes) {
    std::lock_guard<std::mutex> lock(m_);
    auto& s = slots_[k];
    s.us.push_back(static_cast<uint32_t>(std::min<uint64_t>(us, UINT32_MAX)));
    s.bytes += bytes;
    if (s.active > 0 && --s.active == 0) {
        s.busyUs += static_cast<uint64_t>(microsSince(s.since));
    }
}

std::vector<StageStats> IoStats::take() {
    std::vector<StageStats> out;
    std::lock_guard<std::mutex> lock(m_);
    auto now = std::chrono::steady_clock::now();
    for (uint32_t k = 0; k < Count; ++k) {
        auto& s = slots_[k];
        uint64_t busy = s.busyUs;
        if (s.active > 0) {
            busy += static_cast<uint64_t>(
                std::chrono::duration_cast<std::chrono::microseconds>(now - s.since).count());
            s.since = now;
        }
        if (!s.us.empty()) {
            std::sort(s.us.begin(), s.us.end());
            StageStats st;
            st.kind = k;
            st.n = static_cast<uint32_t>(s.us.size());
            st.p50Us = s.us[s.us.size() / 2];
            st.p99Us = s.us[std::min(s.us.size() - 1, s.us.size() * 99 / 100)];
            st.maxUs = s.us.back();
            st.bytes = s.bytes;
            st.busyUs = busy;
            out.push_back(st);
        }
        s.us.clear();
        s.bytes = 0;
        s.busyUs = 0;
    }
    return out;
}

void TetherVolume::setIoOptions(const IoOptions& o) {
    io_ = o;
    io_.readBlock = std::clamp<uint32_t>(io_.readBlock, 64u << 10, 16u << 20);
    io_.readDepth = std::clamp<uint32_t>(io_.readDepth, 1, 16);
    io_.writeBlock = std::clamp<uint32_t>(io_.writeBlock, 64u << 10, 16u << 20);
    io_.writeDepth = std::clamp<uint32_t>(io_.writeDepth, 1, 16);
    io_.firstRead = std::clamp<uint32_t>(io_.firstRead, 4u << 10, io_.readBlock);
}

// retired chunks still hold a lane until the phone answers; collect them first
void TetherVolume::waitRetiredLocked(FileContext* ctx, bool all) {
    auto& r = ctx->retired;
    for (auto it = r.begin(); it != r.end();) {
        if (all || it->wait_for(std::chrono::seconds(0)) == std::future_status::ready) {
            try {
                it->get();
            } catch (...) {
            }
            it = r.erase(it);
        } else {
            ++it;
        }
    }
}

void TetherVolume::dropReadCacheLocked(FileContext* ctx) {
    for (auto& s : ctx->chunks) {
        ctx->retired.push_back(s.f);
    }
    ctx->chunks.clear();
    waitRetiredLocked(ctx, false);
}

std::shared_ptr<TetherVolume::FileContext::Chunk> TetherVolume::issueChunkLocked(FileContext* ctx,
                                                                                 uint64_t offset,
                                                                                 uint32_t len) {
    auto c = std::make_shared<FileContext::Chunk>();
    c->offset = offset;
    c->len = len;
    c->data.resize(len);
    FsBackend* b = &backend_;
    std::wstring path = ctx->backendPath;
    IoStats* stats = &stats_;
    auto done = std::make_shared<std::promise<void>>();
    std::shared_future<void> f = done->get_future().share();
    pool_.post([b, path, c, stats, done] {
        auto t0 = std::chrono::steady_clock::now();
        stats->begin(IoStats::DeviceRead);
        FsError err = FsError::Ok;
        int n = -1;
        long long firstUs = -1;
        try {
            n = b->readRangeStreamed(path, c->offset, c->len, c->data.data(), err, [&](uint32_t filled) {
                if (firstUs < 0) {
                    firstUs = microsSince(t0);
                }
                {
                    std::lock_guard<std::mutex> lk(c->m);
                    if (filled > c->filled) {
                        c->filled = std::min(filled, c->len);
                    }
                }
                c->cv.notify_all();
            });
        } catch (...) {
            n = -1;
            err = FsError::Io;
        }
        stats->end(IoStats::DeviceRead, static_cast<uint64_t>(microsSince(t0)),
                   n > 0 ? static_cast<uint64_t>(n) : 0);
        if (traceOn()) {
            logf(L"fetch %s at %llu len %u: %d bytes in %lld us, first bytes after %lld us", path.c_str(),
                 static_cast<unsigned long long>(c->offset), c->len, n, microsSince(t0), firstUs);
        }
        {
            std::lock_guard<std::mutex> lk(c->m);
            c->done = true;
            c->got = n < 0 ? -1 : std::min(n, static_cast<int>(c->len));
            c->err = n < 0 ? (err == FsError::Ok ? FsError::Io : err) : FsError::Ok;
            c->filled = c->got < 0 ? 0 : static_cast<uint32_t>(c->got);
        }
        c->cv.notify_all();
        done->set_value();
    });
    // a random read can land before the others
    auto it = std::find_if(ctx->chunks.begin(), ctx->chunks.end(),
                           [offset](const FileContext::ChunkSlot& s) { return s.c->offset > offset; });
    ctx->chunks.insert(it, FileContext::ChunkSlot{c, f});
    ctx->devRequests++;
    return c;
}

void TetherVolume::readAheadLocked(FileContext* ctx, uint64_t pos, uint64_t size) {
    uint64_t next = pos;
    size_t ahead = 0;
    for (const auto& s : ctx->chunks) {
        uint64_t end = s.c->offset + s.c->len;
        if (end <= pos) {
            continue;
        }
        if (s.c->offset > next) {
            break; // a gap: fill it first
        }
        next = std::max(next, end);
        if (s.c->offset >= pos) {
            ++ahead;
        }
    }
    while (ahead < io_.readDepth && next < size) {
        uint64_t len = std::min<uint64_t>(io_.readBlock, size - next);
        // never overlap a chunk further on
        for (const auto& s : ctx->chunks) {
            if (s.c->offset > next) {
                len = std::min<uint64_t>(len, s.c->offset - next);
                break;
            }
        }
        if (len == 0) {
            break;
        }
        issueChunkLocked(ctx, next, static_cast<uint32_t>(len));
        next += len;
        ++ahead;
    }
    // keep one chunk behind for a small re-read
    while (ctx->chunks.size() > 1 && ctx->chunks[1].c->offset + ctx->chunks[1].c->len <= pos) {
        ctx->retired.push_back(ctx->chunks.front().f);
        ctx->chunks.pop_front();
    }
    waitRetiredLocked(ctx, false);
}

// the kernel's copy is purged by the change notification
void TetherVolume::checkPhoneChangeLocked(FileContext* ctx) {
    uint64_t now = changeEpoch_.load(std::memory_order_acquire);
    if (now == ctx->changeEpoch) {
        return;
    }
    uint64_t seen = ctx->changeEpoch;
    ctx->changeEpoch = now;
    bool changed = false;
    Entry fresh;
    bool haveFresh = false;
    {
        std::lock_guard<std::mutex> lock(modelMutex_);
        auto it = phoneChanged_.find(normalizeBackend(ctx->backendPath));
        changed = it != phoneChanged_.end() && it->second > seen;
        if (changed) {
            auto m = model_.find(normalizeBackend(backendParent(ctx->backendPath)));
            if (m != model_.end()) {
                if (const Entry* e = findChild(m->second, backendLeaf(ctx->backendPath))) {
                    fresh = *e;
                    haveFresh = true;
                }
            }
        }
    }
    if (!changed) {
        return;
    }
    dropReadCacheLocked(ctx);
    if (haveFresh && ctx->appWrites == 0 && ctx->wbuf.empty() && ctx->pending.empty()) {
        ctx->entry.size = fresh.size;
        ctx->entry.modified = fresh.modified;
        ctx->phoneSize = fresh.size;
    }
}

void TetherVolume::notePhoneChanged(const std::wstring& path) {
    std::lock_guard<std::mutex> lock(modelMutex_);
    uint64_t e = changeEpoch_.fetch_add(1, std::memory_order_acq_rel) + 1;
    if (phoneChanged_.size() >= 4096) {
        // handles compare against the epoch they saw; this can only miss very old changes
        phoneChanged_.clear();
    }
    phoneChanged_[normalizeBackend(path)] = e;
}

// until at most keep remain in flight
FsError TetherVolume::awaitWritesLocked(FileContext* ctx, size_t keep) {
    while (ctx->pending.size() > keep) {
        FsError e = FsError::Io;
        auto t0 = std::chrono::steady_clock::now();
        try {
            e = ctx->pending.front().done.get();
        } catch (...) {
        }
        ctx->waitMicros += static_cast<uint64_t>(microsSince(t0));
        ctx->devRequests++;
        if (e != FsError::Ok && ctx->writeError == FsError::Ok) {
            ctx->writeError = e;
            logf(L"write-behind of %s (%zu bytes) failed: %s", ctx->backendPath.c_str(),
                 ctx->pending.front().buf->size(), toString(e));
        }
        ctx->pending.pop_front();
    }
    return ctx->writeError;
}

FsError TetherVolume::awaitPendingWriteLocked(FileContext* ctx) { return awaitWritesLocked(ctx, 0); }

FsError TetherVolume::handOffLocked(FileContext* ctx) {
    if (ctx->wbuf.empty()) {
        return ctx->writeError;
    }
    std::vector<uint8_t> all = std::move(ctx->wbuf);
    ctx->wbuf.clear();
    ctx->wbuf.reserve(io_.writeBlock + (1u << 20));
    uint64_t at = ctx->wbufOffset;
    ctx->wbufOffset = at + all.size();
    for (size_t from = 0; from < all.size(); from += io_.writeBlock) {
        if (FsError e = awaitWritesLocked(ctx, io_.writeDepth - 1); e != FsError::Ok) {
            return e;
        }
        size_t n = std::min<size_t>(io_.writeBlock, all.size() - from);
        auto data = std::make_shared<std::vector<uint8_t>>(all.begin() + static_cast<ptrdiff_t>(from),
                                                           all.begin() + static_cast<ptrdiff_t>(from + n));
        FsBackend* b = &backend_;
        IoStats* stats = &stats_;
        std::wstring path = ctx->backendPath;
        uint64_t off = at + from;
        ctx->phoneSize = std::max<uint64_t>(ctx->phoneSize, off + n);
        auto result = std::make_shared<std::promise<FsError>>();
        std::shared_future<FsError> done = result->get_future().share();
        pool_.post([b, stats, path, off, data, result] {
            auto t0 = std::chrono::steady_clock::now();
            stats->begin(IoStats::DeviceWrite);
            FsError err = FsError::Ok;
            int w = -1;
            try {
                w = b->writeRange(path, off, data->data(), static_cast<uint32_t>(data->size()), err);
            } catch (...) {
                err = FsError::Io;
            }
            stats->end(IoStats::DeviceWrite, static_cast<uint64_t>(microsSince(t0)),
                       w > 0 ? static_cast<uint64_t>(w) : 0);
            if (w < 0 || static_cast<size_t>(w) != data->size()) {
                result->set_value(err == FsError::Ok ? FsError::Io : err);
            } else {
                result->set_value(FsError::Ok);
            }
        });
        ctx->pending.push_back({data, std::move(done), off});
    }
    return FsError::Ok;
}

FsError TetherVolume::awaitOverlapLocked(FileContext* ctx, uint64_t at, uint64_t len) {
    // pending writes complete in order
    size_t last = 0;
    bool any = false;
    for (size_t i = 0; i < ctx->pending.size(); ++i) {
        const auto& p = ctx->pending[i];
        uint64_t pEnd = p.at + p.buf->size();
        if (at < pEnd && p.at < at + len) {
            last = i;
            any = true;
        }
    }
    if (!any) {
        return ctx->writeError;
    }
    return awaitWritesLocked(ctx, ctx->pending.size() - (last + 1));
}

FsError TetherVolume::flushWritesLocked(FileContext* ctx) {
    awaitPendingWriteLocked(ctx);
    if (ctx->wbuf.empty()) {
        return ctx->writeError;
    }
    FsError err = FsError::Ok;
    auto t0 = std::chrono::steady_clock::now();
    stats_.begin(IoStats::DeviceWrite);
    int n = backend_.writeRange(ctx->backendPath, ctx->wbufOffset, ctx->wbuf.data(),
                                static_cast<uint32_t>(ctx->wbuf.size()), err);
    stats_.end(IoStats::DeviceWrite, static_cast<uint64_t>(microsSince(t0)),
               n > 0 ? static_cast<uint64_t>(n) : 0);
    ctx->devRequests++;
    ctx->devMicros += static_cast<uint64_t>(microsSince(t0));
    ctx->phoneSize = std::max<uint64_t>(ctx->phoneSize, ctx->wbufOffset + ctx->wbuf.size());
    if (n < 0 || static_cast<size_t>(n) != ctx->wbuf.size()) {
        if (err == FsError::Ok) {
            err = FsError::Io;
        }
        // the caller already got success: fail the next write instead
        ctx->writeError = err;
        logf(L"write of %s at %llu (%zu bytes) failed: %s", ctx->backendPath.c_str(),
             static_cast<unsigned long long>(ctx->wbufOffset), ctx->wbuf.size(), toString(err));
    }
    ctx->wbufOffset += ctx->wbuf.size();
    ctx->wbuf.clear();
    dropReadCacheLocked(ctx);
    putCachedEntry(ctx->backendPath, ctx->entry);
    if (ctx->writeError == FsError::NotFound) {
        onDeviceNotFound(ctx->backendPath);
    }
    return ctx->writeError;
}

// a grow the writes did not reach, then the copier's timestamps and read-only flag
FsError TetherVolume::applyDeferredLocked(FileContext* ctx) {
    FsError result = FsError::Ok;
    if (ctx->deferredSize != UINT64_MAX) {
        uint64_t want = ctx->deferredSize;
        ctx->deferredSize = UINT64_MAX;
        if (want > ctx->phoneSize && want == ctx->entry.size) {
            if (FsError e = backend_.truncate(ctx->backendPath, want); e != FsError::Ok) {
                result = e;
            } else {
                ctx->phoneSize = want;
            }
        }
    }
    if (ctx->deferredMtime != 0 || ctx->deferredFlags != 0) {
        uint64_t mtime = ctx->deferredMtime;
        uint8_t flags = ctx->deferredFlags;
        ctx->deferredMtime = 0;
        ctx->deferredFlags = 0;
        if (FsError e = backend_.setAttr(ctx->backendPath, mtime, flags); e != FsError::Ok && result == FsError::Ok) {
            result = e;
        }
    }
    return result;
}

// a miss fetches its own range first (at least firstRead, or the rest of the file
// if it fits one block); sequential readers keep readDepth chunks in flight
NTSTATUS TetherVolume::read(FSP_FILE_SYSTEM* fs, PVOID fileContext, PVOID buffer, UINT64 offset,
                            ULONG length, PULONG pBytesTransferred) {
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    Trace trace_(L"read", ctx ? ctx->backendPath : std::wstring());
    auto t0 = std::chrono::steady_clock::now();

    if (ctx->isSynthetic) {
        uint64_t total = ctx->synthetic.size();
        if (offset >= total) {
            *pBytesTransferred = 0;
            return STATUS_END_OF_FILE;
        }
        uint32_t n = length;
        if (n > total - offset) {
            n = static_cast<uint32_t>(total - offset);
        }
        memcpy(buffer, ctx->synthetic.data() + offset, n);
        *pBytesTransferred = n;
        return STATUS_SUCCESS;
    }

    std::unique_lock<std::mutex> lock(ctx->io);
    if (!ctx->wbuf.empty() || !ctx->pending.empty()) {
        self->flushWritesLocked(ctx); // read your own writes, including ones in flight
    }
    self->checkPhoneChangeLocked(ctx);
    uint64_t size = ctx->entry.isDir ? 0 : ctx->entry.size;
    if (offset >= size) {
        *pBytesTransferred = 0;
        return STATUS_END_OF_FILE;
    }
    // a backend over-read must not corrupt a read
    uint64_t avail = size - offset;
    uint32_t want = length;
    if (want > avail) {
        want = static_cast<uint32_t>(avail);
    }
    auto* out = static_cast<uint8_t*>(buffer);
    if (ctx->appReads++ == 0 && ctx->appWrites == 0) {
        ctx->firstIo = t0;
    }
    ctx->appReadBytes += want;
    bool sequential = offset == ctx->lastReadEnd || (offset == 0 && ctx->lastReadEnd == UINT64_MAX);
    const IoOptions& io = self->io_;

    uint64_t pos = offset;
    const uint64_t end = offset + want;
    bool waited = false;
    while (pos < end) {
        std::shared_ptr<FileContext::Chunk> c;
        for (const auto& s : ctx->chunks) {
            if (s.c->offset <= pos && pos < s.c->offset + s.c->len) {
                c = s.c;
                break;
            }
        }
        if (!c) {
            uint64_t rest = size - pos;
            uint64_t len;
            if (rest <= io.readBlock) {
                len = rest;
            } else if (sequential && ctx->appReads > 1) {
                len = std::max<uint64_t>(end - pos, io.readBlock);
            } else {
                len = std::max<uint64_t>(end - pos, io.firstRead);
            }
            for (const auto& s : ctx->chunks) {
                if (s.c->offset > pos) {
                    len = std::min<uint64_t>(len, s.c->offset - pos);
                    break;
                }
            }
            // split: one 2 MB request per connection is the slowest cell measured (8.9 MB/s)
            len = std::min<uint64_t>({len, rest, static_cast<uint64_t>(io.readBlock)});
            c =self->issueChunkLocked(ctx, pos, static_cast<uint32_t>(len));
            uint64_t next = pos + len;
            while (next < end) {
                bool covered = false;
                uint64_t gap = std::min<uint64_t>(io.readBlock, size - next);
                for (const auto& s : ctx->chunks) {
                    if (s.c->offset <= next && next < s.c->offset + s.c->len) {
                        covered = true;
                        next = s.c->offset + s.c->len;
                        break;
                    }
                    if (s.c->offset > next) {
                        gap = std::min<uint64_t>(gap, s.c->offset - next);
                        break;
                    }
                }
                if (!covered) {
                    self->issueChunkLocked(ctx, next, static_cast<uint32_t>(gap));
                    next += gap;
                }
            }
        }
        uint64_t needEnd = std::min<uint64_t>(end, c->offset + c->len);
        uint32_t need = static_cast<uint32_t>(needEnd - c->offset);
        uint32_t have = 0;
        bool failed = false;
        FsError err = FsError::Ok;
        {
            std::unique_lock<std::mutex> lk(c->m);
            if (c->filled < need && !c->done) {
                // the chunk stays alive through c whatever happens to the deque
                lk.unlock();
                lock.unlock();
                auto w0 = std::chrono::steady_clock::now();
                lk.lock();
                c->cv.wait(lk, [&] { return c->filled >= need || c->done; });
                lk.unlock();
                lock.lock();
                ctx->waitMicros += static_cast<uint64_t>(microsSince(w0));
                waited = true;
                lk.lock();
            }
            have = c->filled;
            failed = c->done && c->got < 0;
            err = c->err;
        }
        if (failed) {
            for (auto it = ctx->chunks.begin(); it != ctx->chunks.end(); ++it) {
                if (it->c == c) {
                    ctx->retired.push_back(it->f);
                    ctx->chunks.erase(it);
                    break;
                }
            }
            if (pos > offset) {
                break;
            }
            if (err == FsError::NotFound) {
                self->onDeviceNotFound(ctx->backendPath);
                return STATUS_OBJECT_NAME_NOT_FOUND;
            }
            return FspNtStatusFromWin32(ERROR_READ_FAULT);
        }
        uint64_t haveEnd = c->offset + have;
        if (haveEnd <= pos) {
            break; // end of the phone's data
        }
        uint64_t n = std::min(needEnd, haveEnd) - pos;
        memcpy(out + (pos - offset), c->data.data() + (pos - c->offset), static_cast<size_t>(n));
        pos += n;
        if (haveEnd < needEnd) {
            break;
        }
    }
    uint32_t got = static_cast<uint32_t>(pos - offset);
    if (got < want && offset + got >= ctx->phoneSize) {
        // an end of file grown but not yet sent reads as zeros
        memset(out + got, 0, want - got);
        got = want;
    }
    ctx->lastReadEnd = offset + got;
    if (sequential && ctx->appReads > 1) {
        self->readAheadLocked(ctx, offset + got, size);
    }
    // bounded memory for a reader that jumps around
    const size_t keep = static_cast<size_t>(io.readDepth) * 2 + 4;
    while (ctx->chunks.size() > keep) {
        uint64_t here = offset + got;
        auto distance = [here](const FileContext::ChunkSlot& s) {
            return s.c->offset > here ? s.c->offset - here : here - s.c->offset;
        };
        auto victim = distance(ctx->chunks.front()) >= distance(ctx->chunks.back()) ? ctx->chunks.begin()
                                                                             : std::prev(ctx->chunks.end());
        ctx->retired.push_back(victim->f);
        ctx->chunks.erase(victim);
    }
    self->waitRetiredLocked(ctx, false);
    uint64_t us = static_cast<uint64_t>(microsSince(t0));
    if (traceOn()) {
        logf(L"read %s at %llu len %lu: %lu in %llu us%s", ctx->backendPath.c_str(),
             static_cast<unsigned long long>(offset), static_cast<unsigned long>(length),
             static_cast<unsigned long>(got), static_cast<unsigned long long>(us), waited ? L" (waited)" : L"");
    }
    if (!ctx->firstReadDone) {
        ctx->firstReadDone = true;
        self->stats_.sample(IoStats::FirstByte, us, got);
    }
    if (waited) {
        self->stats_.sample(IoStats::ReadWait, us, got);
    }
    *pBytesTransferred = got;
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::getFileInfo(FSP_FILE_SYSTEM* fs, PVOID fileContext,
                                   FSP_FSCTL_FILE_INFO* fileInfo) {
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    Trace trace_(L"getFileInfo", ctx ? ctx->backendPath : std::wstring());
    if (!ctx->entry.isDir && !ctx->isSynthetic &&
        ctx->changeEpoch != self->changeEpoch_.load(std::memory_order_acquire)) {
        // never wait behind this handle's own I/O; the next read applies the change
        std::unique_lock<std::mutex> lock(ctx->io, std::try_to_lock);
        if (lock.owns_lock()) {
            self->checkPhoneChangeLocked(ctx);
            self->fillFileInfo(ctx->entry, fileInfo);
            return STATUS_SUCCESS;
        }
    }
    self->fillFileInfo(ctx->entry, fileInfo);
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::getDirInfoByName(FSP_FILE_SYSTEM* fs, PVOID fileContext, PWSTR fileName,
                                        FSP_FSCTL_DIR_INFO* dirInfo) {
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    std::wstring child = joinBackend(ctx->backendPath, fileName);
    Entry e;
    if (!self->lookup(child, e)) {
        return STATUS_OBJECT_NAME_NOT_FOUND;
    }
    std::wstring leaf = backendLeaf(child);
    memset(dirInfo, 0, sizeof(*dirInfo));
    dirInfo->Size = static_cast<UINT16>(sizeof(FSP_FSCTL_DIR_INFO) + leaf.size() * sizeof(WCHAR));
    self->fillFileInfo(e, &dirInfo->FileInfo);
    memcpy(dirInfo->FileNameBuf, leaf.data(), leaf.size() * sizeof(WCHAR));
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::readDirectory(FSP_FILE_SYSTEM* fs, PVOID fileContext, PWSTR pattern,
                                     PWSTR marker, PVOID buffer, ULONG length,
                                     PULONG pBytesTransferred) {
    (void)pattern;
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);

    NTSTATUS dirResult = STATUS_SUCCESS;
    if (FspFileSystemAcquireDirectoryBuffer(&ctx->dirBuffer, nullptr == marker, &dirResult)) {
        self->noteViewed(ctx->backendPath);
        std::vector<Entry> children;
        self->listChildren(ctx->backendPath, children);
        for (const auto& c : children) {
            if (c.isDir && !c.isSymlink) {
                self->requestPrefetch(joinBackend(ctx->backendPath, c.name), 0, false);
            }
        }

        std::vector<uint8_t> scratch(sizeof(FSP_FSCTL_DIR_INFO) + MAX_PATH * sizeof(WCHAR));
        auto addOne = [&](const std::wstring& name, const Entry& e) -> bool {
            // untrusted wire name: skip one that would overflow the MAX_PATH scratch buffer
            if (name.empty() || name.size() > MAX_PATH - 1) {
                return true;
            }
            auto* di = reinterpret_cast<FSP_FSCTL_DIR_INFO*>(scratch.data());
            memset(di, 0, sizeof(FSP_FSCTL_DIR_INFO));
            di->Size =
                static_cast<UINT16>(sizeof(FSP_FSCTL_DIR_INFO) + name.size() * sizeof(WCHAR));
            self->fillFileInfo(e, &di->FileInfo);
            memcpy(di->FileNameBuf, name.data(), name.size() * sizeof(WCHAR));
            return FspFileSystemFillDirectoryBuffer(&ctx->dirBuffer, di, &dirResult);
        };

        bool ok = true;
        if (normalizeBackend(ctx->backendPath) != L"/") {
            ok = addOne(L".", ctx->entry);
            if (ok) {
                Entry parent;
                self->lookup(backendParent(ctx->backendPath), parent);
                parent.isDir = true;
                ok = addOne(L"..", parent);
            }
        }
        for (size_t i = 0; ok && i < children.size(); ++i) {
            ok = addOne(children[i].name, children[i]);
        }
        if (ok && self->specialIconFile(backendLeaf(ctx->backendPath))) {
            bool realIni = false;
            for (const auto& c : children) {
                if (_wcsicmp(c.name.c_str(), L"desktop.ini") == 0) {
                    realIni = true;
                    break;
                }
            }
            if (!realIni) {
                Entry ini =
                    self->syntheticDesktopIniEntry(joinBackend(ctx->backendPath, L"desktop.ini"));
                ok = addOne(L"desktop.ini", ini);
            }
        }
        FspFileSystemReleaseDirectoryBuffer(&ctx->dirBuffer);
    }
    if (!NT_SUCCESS(dirResult)) {
        return dirResult;
    }
    FspFileSystemReadDirectoryBuffer(&ctx->dirBuffer, marker, buffer, length, pBytesTransferred);
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::getReparsePointByName(FSP_FILE_SYSTEM* fs, PVOID context, PWSTR fileName,
                                             BOOLEAN isDirectory, PVOID buffer, PSIZE_T pSize) {
    (void)context;
    (void)isDirectory;
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    std::wstring backendPath = self->toBackendPath(fileName);
    Entry e;
    if (!self->lookup(backendPath, e)) {
        return STATUS_OBJECT_NAME_NOT_FOUND;
    }
    if (!(e.isSymlink && !e.symlinkTarget.empty())) {
        return STATUS_NOT_A_REPARSE_POINT;
    }
    // FspFileSystemFindReparsePoint probes with Buffer and PSize NULL; never write then
    if (!buffer || !pSize) {
        return STATUS_SUCCESS;
    }
    size_t needed = self->buildSymlinkReparse(backendPath, e, nullptr, 0);
    if (*pSize < needed) {
        *pSize = needed;
        return STATUS_BUFFER_TOO_SMALL;
    }
    self->buildSymlinkReparse(backendPath, e, buffer, *pSize);
    *pSize = needed;
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::getReparsePoint(FSP_FILE_SYSTEM* fs, PVOID fileContext, PWSTR fileName,
                                       PVOID buffer, PSIZE_T pSize) {
    (void)fileName;
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    if (!(ctx->entry.isSymlink && !ctx->entry.symlinkTarget.empty())) {
        return STATUS_NOT_A_REPARSE_POINT;
    }
    if (!buffer || !pSize) {
        return STATUS_INVALID_PARAMETER;
    }
    size_t needed = self->buildSymlinkReparse(ctx->backendPath, ctx->entry, nullptr, 0);
    if (*pSize < needed) {
        *pSize = needed;
        return STATUS_BUFFER_TOO_SMALL;
    }
    self->buildSymlinkReparse(ctx->backendPath, ctx->entry, buffer, *pSize);
    *pSize = needed;
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::resolveReparsePoints(FSP_FILE_SYSTEM* fs, PWSTR fileName,
                                            UINT32 reparsePointIndex,
                                            BOOLEAN resolveLastPathComponent,
                                            PIO_STATUS_BLOCK pIoStatus, PVOID buffer,
                                            PSIZE_T pSize) {
    return FspFileSystemResolveReparsePoints(fs, &TetherVolume::getReparsePointByName, nullptr,
                                             fileName, reparsePointIndex, resolveLastPathComponent,
                                             pIoStatus, buffer, pSize);
}


NTSTATUS TetherVolume::create(FSP_FILE_SYSTEM* fs, PWSTR fileName, UINT32 createOptions,
                              UINT32 grantedAccess, UINT32 fileAttributes,
                              PSECURITY_DESCRIPTOR securityDescriptor, UINT64 allocationSize,
                              PVOID* pFileContext, FSP_FSCTL_FILE_INFO* fileInfo) {
    (void)securityDescriptor;
    (void)allocationSize;
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    std::wstring backendPath = self->toBackendPath(fileName);

    if (!self->entryWritable(backendPath)) {
        return STATUS_ACCESS_DENIED;
    }
    bool directory = (createOptions & FILE_DIRECTORY_FILE) != 0;
    if (FsError e = self->backend_.createNode(backendPath, directory); e != FsError::Ok) {
        return ntFromFsError(e);
    }

    auto* ctx = new (std::nothrow) FileContext();
    if (!ctx) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }
    Entry e{};
    e.name = backendLeaf(backendPath);
    e.isDir = directory;
    e.hidden = (fileAttributes & FILE_ATTRIBUTE_HIDDEN) != 0;
    e.readOnly = (fileAttributes & FILE_ATTRIBUTE_READONLY) != 0;
    FILETIME now = nowFileTime();
    e.created = e.modified = e.accessed = e.changed = now;
    self->putCachedEntry(backendPath, e);
    if (directory) {
        std::lock_guard<std::mutex> lock(self->modelMutex_);
        self->model_[normalizeBackend(backendPath)] = DirListing{{}, false, std::chrono::steady_clock::now()};
    }
    ctx->backendPath = backendPath;
    ctx->entry = e;
    ctx->phoneSize = ctx->entry.size;
    *pFileContext = ctx;
    self->fillFileInfo(e, fileInfo);
    self->disableCacheForWriter(grantedAccess, directory);
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::overwrite(FSP_FILE_SYSTEM* fs, PVOID fileContext, UINT32 fileAttributes,
                                 BOOLEAN replaceFileAttributes, UINT64 allocationSize,
                                 FSP_FSCTL_FILE_INFO* fileInfo) {
    (void)fileAttributes;
    (void)replaceFileAttributes;
    (void)allocationSize;
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    Trace trace_(L"overwrite", ctx ? ctx->backendPath : std::wstring());
    if (ctx->entry.readOnly) {
        return STATUS_ACCESS_DENIED;
    }
    std::lock_guard<std::mutex> lock(ctx->io);
    self->awaitPendingWriteLocked(ctx);
    ctx->wbuf.clear();
    ctx->writeError = FsError::Ok;
    self->dropReadCacheLocked(ctx);
    if (FsError e = self->backend_.truncate(ctx->backendPath, 0); e != FsError::Ok) {
        return ntFromFsError(e);
    }
    ctx->phoneSize = 0;
    ctx->deferredSize = UINT64_MAX;
    ctx->entry.size = 0;
    ctx->entry.modified = ctx->entry.changed = nowFileTime();
    self->putCachedEntry(ctx->backendPath, ctx->entry);
    self->fillFileInfo(ctx->entry, fileInfo);
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::write(FSP_FILE_SYSTEM* fs, PVOID fileContext, PVOID buffer, UINT64 offset,
                             ULONG length, BOOLEAN writeToEndOfFile, BOOLEAN constrainedIo,
                             PULONG pBytesTransferred, FSP_FSCTL_FILE_INFO* fileInfo) {
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    Trace trace_(L"write", ctx ? ctx->backendPath : std::wstring());
    if (ctx->entry.readOnly) {
        return STATUS_ACCESS_DENIED;
    }
    std::lock_guard<std::mutex> lock(ctx->io);
    if (ctx->writeError != FsError::Ok) {
        return ntFromFsError(ctx->writeError); // an earlier buffered write failed
    }
    uint64_t writeOffset = writeToEndOfFile ? ctx->entry.size : offset;
    uint32_t writeLen = length;
    if (constrainedIo) {
        if (writeOffset >= ctx->entry.size) {
            *pBytesTransferred = 0;
            self->fillFileInfo(ctx->entry, fileInfo);
            return STATUS_SUCCESS;
        }
        uint64_t room = ctx->entry.size - writeOffset;
        if (writeLen > room) {
            writeLen = static_cast<uint32_t>(room);
        }
    }
    // flushed when full, on a jump, and before any read, resize, flush, cleanup or close
    if (!ctx->wbuf.empty() && writeOffset != ctx->wbufOffset + ctx->wbuf.size()) {
        // a copier's parallel writes often arrive slightly out of order
        if (FsError e = self->handOffLocked(ctx); e != FsError::Ok) {
            return ntFromFsError(e);
        }
    }
    if (ctx->wbuf.empty()) {
        ctx->wbufOffset = writeOffset;
    }
    // else older bytes could land later on another connection and win
    if (FsError e = self->awaitOverlapLocked(ctx, writeOffset, writeLen); e != FsError::Ok) {
        return ntFromFsError(e);
    }
    if (!ctx->chunks.empty()) {
        self->dropReadCacheLocked(ctx);
    }
    const auto* src = static_cast<const uint8_t*>(buffer);
    if (ctx->appWrites++ == 0 && ctx->appReads == 0) {
        ctx->firstIo = std::chrono::steady_clock::now();
    }
    ctx->appWriteBytes += writeLen;
    ctx->wbuf.insert(ctx->wbuf.end(), src, src + writeLen);
    ctx->lastWrite = std::chrono::steady_clock::now();
    if (!ctx->registeredWriter && self->io_.writeIdleMs) {
        std::lock_guard<std::mutex> wl(self->writersMutex_);
        self->writers_.insert(ctx);
        ctx->registeredWriter = true;
    }
    uint64_t end = writeOffset + writeLen;
    if (end > ctx->entry.size) {
        ctx->entry.size = end;
    }
    ctx->entry.modified = ctx->entry.changed = nowFileTime();
    if (ctx->wbuf.size() >= self->io_.writeBlock) {
        if (FsError e = self->handOffLocked(ctx); e != FsError::Ok) {
            return ntFromFsError(e);
        }
        self->putCachedEntry(ctx->backendPath, ctx->entry, false);
    }
    *pBytesTransferred = writeLen;
    self->fillFileInfo(ctx->entry, fileInfo);
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::setFileSize(FSP_FILE_SYSTEM* fs, PVOID fileContext, UINT64 newSize,
                                   BOOLEAN setAllocationSize, FSP_FSCTL_FILE_INFO* fileInfo) {
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    Trace trace_(L"setFileSize", ctx ? ctx->backendPath : std::wstring());
    if (ctx->entry.readOnly) {
        return STATUS_ACCESS_DENIED;
    }
    std::lock_guard<std::mutex> lock(ctx->io);
    if (FsError e = self->flushWritesLocked(ctx); e != FsError::Ok) {
        return ntFromFsError(e);
    }
    self->dropReadCacheLocked(ctx);
    // an allocation-size request only matters when it shrinks below the end
    if (!setAllocationSize && newSize > ctx->entry.size && newSize > ctx->phoneSize) {
        // a copy preallocating: no round trip; extended after the writes land if needed
        ctx->deferredSize = newSize;
        ctx->entry.size = newSize;
        ctx->entry.modified = ctx->entry.changed = nowFileTime();
        self->putCachedEntry(ctx->backendPath, ctx->entry);
    } else if (!setAllocationSize) {
        if (FsError e = self->backend_.truncate(ctx->backendPath, newSize); e != FsError::Ok) {
            return ntFromFsError(e);
        }
        ctx->phoneSize = newSize;
        ctx->deferredSize = UINT64_MAX;
        ctx->entry.size = newSize;
        ctx->entry.modified = ctx->entry.changed = nowFileTime();
        self->putCachedEntry(ctx->backendPath, ctx->entry);
    } else if (newSize < ctx->entry.size) {
        if (FsError e = self->backend_.truncate(ctx->backendPath, newSize); e != FsError::Ok) {
            return ntFromFsError(e);
        }
        ctx->phoneSize = newSize;
        ctx->deferredSize = UINT64_MAX;
        ctx->entry.size = newSize;
        self->putCachedEntry(ctx->backendPath, ctx->entry);
    }
    self->fillFileInfo(ctx->entry, fileInfo);
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::setBasicInfo(FSP_FILE_SYSTEM* fs, PVOID fileContext, UINT32 fileAttributes,
                                    UINT64 creationTime, UINT64 lastAccessTime,
                                    UINT64 lastWriteTime, UINT64 changeTime,
                                    FSP_FSCTL_FILE_INFO* fileInfo) {
    (void)creationTime;
    (void)lastAccessTime;
    (void)changeTime;
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    Trace trace_(L"setBasicInfo", ctx ? ctx->backendPath : std::wstring());

    uint8_t flags = 0;
    if (fileAttributes != INVALID_FILE_ATTRIBUTES) {
        bool ro = (fileAttributes & FILE_ATTRIBUTE_READONLY) != 0;
        if (ro != ctx->entry.readOnly) {
            flags = ro ? proto::kSetAttrFlagReadOnly : proto::kSetAttrFlagWritable;
        }
    }
    if (flags != 0 || lastWriteTime != 0) {
        std::lock_guard<std::mutex> lock(ctx->io);
        bool wrote = ctx->appWrites != 0 || !ctx->wbuf.empty() || !ctx->pending.empty() ||
                     ctx->deferredSize != UINT64_MAX;
        if (wrote && !ctx->entry.isDir) {
            // sent after the last write lands, or that write would reset the copied timestamp
            if (lastWriteTime != 0) {
                ctx->deferredMtime = lastWriteTime;
            }
            if (flags != 0) {
                ctx->deferredFlags = flags;
            }
        } else if (FsError e = self->backend_.setAttr(ctx->backendPath, lastWriteTime, flags);
                   e != FsError::Ok) {
            if (e == FsError::NotFound) {
                self->onDeviceNotFound(ctx->backendPath);
            }
            return ntFromFsError(e);
        }
    }
    if (fileAttributes != INVALID_FILE_ATTRIBUTES) {
        ctx->entry.readOnly = (fileAttributes & FILE_ATTRIBUTE_READONLY) != 0;
        ctx->entry.hidden = (fileAttributes & FILE_ATTRIBUTE_HIDDEN) != 0;
    }
    if (lastWriteTime != 0) {
        ctx->entry.modified = ticksToFileTime(lastWriteTime);
    }
    self->putCachedEntry(ctx->backendPath, ctx->entry);
    self->fillFileInfo(ctx->entry, fileInfo);
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::canDelete(FSP_FILE_SYSTEM* fs, PVOID fileContext, PWSTR fileName) {
    (void)fileName;
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    if (ctx->entry.readOnly) {
        return STATUS_CANNOT_DELETE;
    }
    // or Explorer reports a delete that cleanup then silently fails
    if (ctx->entry.isDir) {
        std::vector<Entry> children;
        if (self->listChildren(ctx->backendPath, children) && !children.empty()) {
            return STATUS_DIRECTORY_NOT_EMPTY;
        }
    }
    return STATUS_SUCCESS;
}

VOID TetherVolume::cleanup(FSP_FILE_SYSTEM* fs, PVOID fileContext, PWSTR fileName, ULONG flags) {
    (void)fileName;
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    Trace trace_(L"cleanup", ctx ? ctx->backendPath : std::wstring());
    if (!ctx) {
        return;
    }
    {
        std::lock_guard<std::mutex> lock(ctx->io);
        if (flags & FspCleanupDelete) {
            self->awaitPendingWriteLocked(ctx);
            ctx->wbuf.clear();
        } else {
            if (self->flushWritesLocked(ctx) == FsError::Ok) {
                if (FsError e = self->applyDeferredLocked(ctx); e != FsError::Ok) {
                    logf(L"finishing %s failed (%s)", ctx->backendPath.c_str(), toString(e));
                }
            } else {
                // the copy got success for data that did not land: show the real size
                self->invalidateDir(backendParent(ctx->backendPath));
            }
        }
        self->dropReadCacheLocked(ctx);
    }
    if (flags & FspCleanupDelete) {
        FsError e = self->backend_.removeNode(ctx->backendPath);
        if (e == FsError::NotFound) {
            e = FsError::Ok;
        }
        if (e == FsError::Ok) {
            self->dropCachedEntry(ctx->backendPath);
            self->invalidateTree(ctx->backendPath);
        } else {
            // cleanup cannot report failure (Windows); keep the entry visible
            logf(L"delete of %s failed (%s)", ctx->backendPath.c_str(), toString(e));
        }
    }
}

NTSTATUS TetherVolume::rename(FSP_FILE_SYSTEM* fs, PVOID fileContext, PWSTR fileName,
                              PWSTR newFileName, BOOLEAN replaceIfExists) {
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    Trace trace_(L"rename", ctx ? ctx->backendPath : std::wstring());
    if (ctx->entry.readOnly) {
        return STATUS_ACCESS_DENIED;
    }
    std::wstring from = self->toBackendPath(fileName);
    // only the folder part takes the cached case; a case-only rename must stay one
    std::wstring rawTo = newFileName ? std::wstring(newFileName) : std::wstring();
    for (auto& c : rawTo) {
        if (c == L'\\') c = L'/';
    }
    rawTo = self->resolveThroughLinks(normalizeBackend(rawTo));
    std::wstring to = joinBackend(self->canonicalCase(backendParent(rawTo)), backendLeaf(rawTo));
    bool caseOnly = from != to && foldCase(from) == foldCase(to);

    // Win32 semantics: no clobber without replace, never a read-only destination
    Entry destEntry;
    if (!caseOnly && self->lookup(to, destEntry)) {
        if (!replaceIfExists) {
            return STATUS_OBJECT_NAME_COLLISION;
        }
        if (destEntry.readOnly) {
            return STATUS_ACCESS_DENIED;
        }
    }

    std::lock_guard<std::mutex> io(ctx->io);
    if (FsError e = self->flushWritesLocked(ctx); e != FsError::Ok) {
        return ntFromFsError(e); // writes in flight must land under the old name
    }
    self->dropReadCacheLocked(ctx);
    if (FsError e = self->backend_.renameNode(from, to); e != FsError::Ok) {
        if (e == FsError::NotFound) {
            self->onDeviceNotFound(from);
        }
        return ntFromFsError(e);
    }
    self->moveCachedEntry(from, to);
    if (ctx->countedFile) {
        std::lock_guard<std::mutex> lock(self->modelMutex_);
        auto it = self->openFileDirs_.find(normalizeBackend(backendParent(from)));
        if (it != self->openFileDirs_.end() && --it->second <= 0) {
            self->openFileDirs_.erase(it);
        }
        ++self->openFileDirs_[normalizeBackend(backendParent(to))];
        auto f = self->openFiles_.find(normalizeBackend(from));
        if (f != self->openFiles_.end() && --f->second <= 0) {
            self->openFiles_.erase(f);
        }
        ++self->openFiles_[normalizeBackend(to)];
    }
    ctx->backendPath = to;
    ctx->entry.name = backendLeaf(to);
    return STATUS_SUCCESS;
}

NTSTATUS TetherVolume::flush(FSP_FILE_SYSTEM* fs, PVOID fileContext, FSP_FSCTL_FILE_INFO* fileInfo) {
    auto* self = static_cast<TetherVolume*>(fs->UserContext);
    auto* ctx = static_cast<FileContext*>(fileContext);
    Trace trace_(L"flush", ctx ? ctx->backendPath : std::wstring());
    if (!ctx) {
        return STATUS_SUCCESS;
    }
    std::lock_guard<std::mutex> lock(ctx->io);
    FsError e = self->flushWritesLocked(ctx);
    if (e == FsError::Ok) {
        e = self->applyDeferredLocked(ctx);
    }
    if (fileInfo) {
        self->fillFileInfo(ctx->entry, fileInfo);
    }
    return e == FsError::Ok ? STATUS_SUCCESS : ntFromFsError(e);
}


namespace {
using Clock = std::chrono::steady_clock;
constexpr auto kTick = std::chrono::seconds(2);
constexpr auto kViewedRefresh = std::chrono::seconds(10);
constexpr auto kViewedGrace = std::chrono::seconds(30);      // ...this long after it closes
constexpr auto kDeviceInfoEvery = std::chrono::seconds(30);
constexpr auto kRecrawlEvery = std::chrono::minutes(30);
constexpr int kCrawlWorkers = 2;
constexpr auto kTopLevelWait = std::chrono::seconds(4);
constexpr size_t kSaveEveryFolders = 1000;                  // cache checkpoint during a pass,
constexpr auto kSaveEveryTime = std::chrono::minutes(5);     // ...but at most this often
constexpr auto kLargeFolderRefresh = std::chrono::seconds(60); // folders with many entries
constexpr size_t kLargeFolderEntries = 5000;
constexpr auto kFailedRefreshBackoff = std::chrono::seconds(60);
constexpr int kHeartbeatTicks = 30;

long long msSince(Clock::time_point t) {
    return std::chrono::duration_cast<std::chrono::milliseconds>(Clock::now() - t).count();
}
} // namespace

// restored on a thread: a large cache (185k folders) held the mount 1.4 s. A folder
// listed before this lands is fresher and wins over the saved one
void TetherVolume::loadCacheOnce() {
    if (cacheLoaded_) {
        return;
    }
    cacheLoaded_ = true;
    if (!cacheEnabled_ || !cache_.exists()) {
        return;
    }
    restoreDone_ = false;
    restoreThread_ = std::thread([this] {
        applyBackgroundPolicy(false);
        try {
            restoreCache();
        } catch (...) {
        }
        restoreDone_ = true;
    });
}

void TetherVolume::waitRestore() {
    if (restoreThread_.joinable()) {
        restoreThread_.join();
    }
}

namespace {
// listings at or under a link were stored by an older build and must go
std::set<std::wstring> linkPaths(const TreeModel& m) {
    std::set<std::wstring> out;
    for (const auto& [dir, listing] : m) {
        for (const auto& e : listing.entries) {
            if (e.isSymlink) {
                out.insert(joinBackend(dir, e.name));
            }
        }
    }
    return out;
}

bool underLink(const std::wstring& nd, const std::set<std::wstring>& links) {
    if (links.empty() || nd == L"/") {
        return false;
    }
    for (size_t pos = 1;;) {
        size_t slash = nd.find(L'/', pos);
        if (links.count(slash == std::wstring::npos ? nd : nd.substr(0, slash))) {
            return true;
        }
        if (slash == std::wstring::npos) {
            return false;
        }
        pos = slash + 1;
    }
}
} // namespace

void TetherVolume::restoreCache() {
    auto started = Clock::now();
    TreeModel m;
    TreeCache::LoadTimes lt;
    if (!cache_.load(m, &stop_, &lt) || stop_.load()) {
        return;
    }
    auto prepStarted = Clock::now();
    // restored listings count as never fetched, so the crawl refreshes them
    size_t pruned = 0;
    std::set<std::wstring> links = linkPaths(m);
    for (auto it = m.begin(); it != m.end();) {
        if (underLink(it->first, links)) {
            it = m.erase(it);
            ++pruned;
        } else {
            markRemote(it->first, it->second.entries);
            ++it;
        }
    }
    long long prepMs = msSince(prepStarted);
    auto mergeStarted = Clock::now();
    size_t kept = 0, total = 0;
    {
        std::lock_guard<std::mutex> lock(modelMutex_);
        // the swap makes this cost the fresh folders only
        model_.swap(m);
        for (const auto& [dir, at] : mutatedAt_) {
            if (at >= started && !m.count(dir)) {
                model_.erase(dir);
            }
        }
        for (auto& [dir, listing] : m) {
            if (underLink(dir, links)) {
                model_.erase(dir);
                continue;
            }
            model_[dir] = std::move(listing);
            ++kept;
        }
        total = model_.size();
    }
    logf(L"start: restored %zu folders from the saved tree in %lld ms (read %zu MB %lld ms, parse %lld ms, "
         L"links %lld ms, merge %lld ms, %zu listed since the mount kept, %zu stale link paths dropped)",
         total, msSince(started), lt.bytes >> 20, lt.readMs, lt.parseMs, prepMs, msSince(mergeStarted), kept, pruned);
}

bool TetherVolume::preload(const ProgressFn& progress, size_t& dirs, size_t& items, bool& complete) {
    auto started = Clock::now();
    loadCacheOnce();
    waitRestore(); // --preload keeps the old order

    FsError err = FsError::Io;
    std::vector<Entry> root;
    auto rootStarted = Clock::now();
    try {
        root = backend_.enumerate(L"/", err);
    } catch (...) {
        err = FsError::Io;
    }
    if (err == FsError::Ok) {
        applyListing(L"/", root, false, rootStarted);
    }
    startCrawl();

    // bounded: a slow folder never holds the drive back
    std::vector<std::wstring> top;
    for (const auto& e : root) {
        if (e.isDir && !e.isSymlink) {
            top.push_back(joinBackend(L"/", e.name));
        }
    }
    size_t ready = 0;
    while (Clock::now() - started < kTopLevelWait) {
        ready = 0;
        size_t topItems = root.size();
        {
            std::lock_guard<std::mutex> lock(modelMutex_);
            for (const auto& d : top) {
                auto m = model_.find(d);
                if (m != model_.end() && m->second.fetched >= started) {
                    ++ready;
                    topItems += m->second.entries.size();
                }
            }
        }
        if (progress) {
            progress(1 + ready, topItems);
        }
        if (ready == top.size()) {
            break;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(100));
    }
    {
        std::lock_guard<std::mutex> lock(crawlMutex_);
        dirs = passFolders_;
        items = passItems_;
    }
    complete = err == FsError::Ok && ready == top.size();
    logf(L"start: root %s, %zu of %zu top folders ready in %lld ms", err == FsError::Ok ? L"ok" : L"failed",
         ready, top.size(), msSince(started));
    return err == FsError::Ok;
}

// encode outside the lock so a checkpoint never freezes browsing
void TetherVolume::saveCacheSnapshot() {
    if (!cacheEnabled_ || !restoreDone_.load()) {
        return; // never overwrite the saved tree with a partial one
    }
    auto started = Clock::now();
    TreeModel copy;
    {
        std::lock_guard<std::mutex> lock(modelMutex_);
        copy = model_;
    }
    long long copyMs = msSince(started);
    try {
        cache_.save(copy);
    } catch (...) {
    }
    lastSave_ = Clock::now();
    logf(L"cache: saved %zu folders (copy %lld ms, total %lld ms)", copy.size(), copyMs,
         msSince(started));
}

void TetherVolume::beginPassLocked() {
    crawled_.clear();
    bfs_.clear();
    queuedBfs_.clear();
    bfs_.push_back(L"/");
    queuedBfs_.insert(L"/");
    passActive_ = true;
    passStart_ = Clock::now();
    passFolders_ = 0;
    passItems_ = 0;
    sinceSave_ = 0;
}

void TetherVolume::startCrawl() {
    std::lock_guard<std::mutex> lock(crawlMutex_);
    if (!crawlThreads_.empty()) {
        return;
    }
    beginPassLocked();
    passStart_ = Clock::now() - std::chrono::seconds(5);
    for (int i = 0; i < kCrawlWorkers; ++i) {
        crawlThreads_.emplace_back([this] { crawlLoop(); });
    }
}

void TetherVolume::requestPrefetch(const std::wstring& backendDir, int depth, bool front) {
    std::wstring nd = normalizeBackend(backendDir);
    Clock::time_point pass;
    {
        std::lock_guard<std::mutex> lock(crawlMutex_);
        pass = passStart_;
    }
    {
        std::lock_guard<std::mutex> lock(modelMutex_);
        auto m = model_.find(nd);
        if (depth == 0 && m != model_.end() && !m->second.partial && m->second.fetched >= pass) {
            return;
        }
    }
    {
        std::lock_guard<std::mutex> lock(crawlMutex_);
        if (depth == 0 && crawled_.count(nd)) {
            return;
        }
        if (front) {
            urgent_.push_front({nd, depth});
        } else {
            urgent_.push_back({nd, depth});
        }
    }
    crawlCv_.notify_one();
}

void TetherVolume::crawlLoop() {
    applyBackgroundPolicy(true);
    FsBackend& src = sweep_ ? *sweep_ : backend_;
    while (!stop_.load()) {
        CrawlItem item{L"", 0};
        Clock::time_point pass{};
        bool urgent = false;
        bool saveNow = false;
        {
            std::unique_lock<std::mutex> lock(crawlMutex_);
            crawlCv_.wait_for(lock, std::chrono::seconds(1), [&] {
                return stop_.load() || !urgent_.empty() || !bfs_.empty();
            });
            if (stop_.load()) {
                break;
            }
            if (urgent_.empty() && bfs_.empty()) {
                if (passActive_ && crawlBusy_ == 0) {
                    passActive_ = false;
                    lastPassEnd_ = Clock::now();
                    logf(L"crawl: pass done, %zu folders, %zu items in %lld ms", passFolders_, passItems_,
                         std::chrono::duration_cast<std::chrono::milliseconds>(lastPassEnd_ - passStart_)
                             .count());
                    saveNow = true;
                } else if (!passActive_ && Clock::now() - lastPassEnd_ >= kRecrawlEvery) {
                    beginPassLocked();
                    logf(L"crawl: starting a fresh pass");
                    continue;
                }
            } else if (!urgent_.empty()) {
                item = urgent_.front();
                urgent_.pop_front();
                urgent = true;
            } else {
                item.dir = bfs_.front();
                bfs_.pop_front();
                queuedBfs_.erase(item.dir);
            }
            if (!item.dir.empty()) {
                // an urgent request for a done folder still wants its subfolders
                if (crawled_.count(item.dir) && !(urgent && item.depth > 0)) {
                    continue;
                }
                crawled_.insert(item.dir);
                ++crawlBusy_;
            }
            pass = passStart_;
        }
        if (saveNow) {
            saveCacheSnapshot();
        }
        if (item.dir.empty()) {
            continue;
        }

        std::vector<Entry> entries;
        bool have = false;
        {
            std::lock_guard<std::mutex> lock(modelMutex_);
            auto m = model_.find(item.dir);
            if (m != model_.end() && !m->second.partial && m->second.fetched >= pass) {
                entries = m->second.entries;
                have = true;
            }
        }
        if (!have) {
            try {
                FsError err = FsError::Ok;
                auto fetchStarted = Clock::now();
                FsBackend& via = (urgent && slowRead_) ? *slowRead_ : src;
                std::vector<Entry> fresh = via.enumerate(item.dir, err);
                if (err == FsError::Ok) {
                    entries = fresh;
                    applyListing(item.dir, std::move(fresh), false, fetchStarted);
                    have = true;
                }
            } catch (...) {
            }
        }

        bool checkpoint = false;
        {
            std::lock_guard<std::mutex> lock(crawlMutex_);
            --crawlBusy_;
            if (have) {
                ++passFolders_;
                passItems_ += entries.size();
                for (const auto& e : entries) {
                    if (!e.isDir || e.isSymlink) {
                        continue; // links are leaves; their targets are crawled where they live
                    }
                    std::wstring child = joinBackend(item.dir, e.name);
                    if (urgent && item.depth > 0) {
                        if (!crawled_.count(child)) {
                            urgent_.push_back({child, item.depth - 1});
                        }
                    } else if (!crawled_.count(child) && !queuedBfs_.count(child)) {
                        bfs_.push_back(child);
                        queuedBfs_.insert(child);
                    }
                }
                if (++sinceSave_ >= kSaveEveryFolders &&
                    Clock::now() - lastSave_ >= kSaveEveryTime) {
                    sinceSave_ = 0;
                    checkpoint = true;
                }
            }
        }
        crawlCv_.notify_all();
        if (checkpoint) {
            saveCacheSnapshot();
        }
    }
}

void TetherVolume::refreshDeviceInfo(FsBackend& src) {
    lastDeviceInfo_ = Clock::now();
    try {
        DeviceInfo di;
        if (!src.deviceInfo(di)) {
            return;
        }
        std::lock_guard<std::mutex> lock(infoMutex_);
        if (!di.name.empty() && di.name != volumeLabel_) {
            logf(L"device: name \"%s\"", di.name.c_str());
            volumeLabel_ = di.name;
        }
        // a zero means unavailable this time
        if (di.totalCapacity) {
            totalCapacity_ = di.totalCapacity;
        }
        if (di.freeCapacity) {
            freeCapacity_ = di.freeCapacity;
        }
        saveDeviceInfoLocked();
    } catch (...) {
    }
}

bool TetherVolume::setDeviceInfo(const std::wstring& name, uint64_t total, uint64_t freeBytes) {
    std::lock_guard<std::mutex> lock(infoMutex_);
    bool changed = false;
    if (!name.empty() && name != volumeLabel_) {
        volumeLabel_ = name;
        changed = true;
    }
    if (total && total != totalCapacity_) {
        totalCapacity_ = total;
        changed = true;
    }
    bool freeMoved = freeBytes && freeBytes != freeCapacity_;
    if (freeMoved) {
        freeCapacity_ = freeBytes;
    }
    if (changed) {
        logf(L"device: \"%s\", %.2f GB, %.2f GB free", volumeLabel_.c_str(), static_cast<double>(totalCapacity_) / 1e9,
             static_cast<double>(freeCapacity_) / 1e9);
    }
    if (changed || freeMoved) {
        saveDeviceInfoLocked();
    }
    return changed;
}

std::wstring TetherVolume::deviceInfoPath() const {
    return cacheEnabled_ ? cache_.path() + L".device" : std::wstring();
}

void TetherVolume::saveDeviceInfoLocked() {
    std::wstring path = deviceInfoPath();
    if (path.empty() || !totalCapacity_) {
        return;
    }
    if (FILE* f = _wfopen(path.c_str(), L"w, ccs=UTF-8")) {
        fwprintf(f, L"%llu %llu %s\n", static_cast<unsigned long long>(totalCapacity_),
                 static_cast<unsigned long long>(freeCapacity_), volumeLabel_.c_str());
        fclose(f);
    }
}

void TetherVolume::loadDeviceInfo() {
    std::wstring path = deviceInfoPath();
    if (path.empty()) {
        return;
    }
    FILE* f = _wfopen(path.c_str(), L"r, ccs=UTF-8");
    if (!f) {
        return;
    }
    unsigned long long total = 0, freeBytes = 0;
    wchar_t label[64] = {0};
    int got = fwscanf(f, L"%llu %llu %63[^\n]", &total, &freeBytes, label);
    fclose(f);
    std::lock_guard<std::mutex> lock(infoMutex_);
    if (got >= 2 && total) {
        totalCapacity_ = total;
        freeCapacity_ = freeBytes;
    }
    if (got == 3 && label[0]) {
        volumeLabel_ = label;
    }
}

void TetherVolume::noteViewed(const std::wstring& backendDir) {
    std::lock_guard<std::mutex> lock(modelMutex_);
    viewed_[normalizeBackend(backendDir)] = Clock::now();
}

void TetherVolume::applyListing(const std::wstring& dir, std::vector<Entry> entries, bool partial,
                                Clock::time_point fetchStarted) {
    std::wstring nd = normalizeBackend(dir);
    std::vector<Entry> before;
    bool onScreen = false;
    {
        std::lock_guard<std::mutex> lock(modelMutex_);
        if (staleSnapshotLocked(nd, fetchStarted)) {
            return;
        }
        if (passesThroughLinkLocked(nd, true)) {
            model_.erase(nd);
            return;
        }
        markRemote(nd, entries);
        auto it = model_.find(nd);
        if (it != model_.end()) {
            if (partial && !it->second.partial) {
                return;
            }
            onScreen = viewed_.count(nd) != 0 || openDirs_.count(nd) != 0;
            if (onScreen) {
                before = std::move(it->second.entries);
            }
        }
        if (onScreen) {
            model_[nd] = DirListing{entries, partial, Clock::now()};
        } else {
            model_[nd] = DirListing{std::move(entries), partial, Clock::now()};
        }
    }
    if (onScreen) {
        notifyDirChanges(nd, before, entries);
    }
}

void TetherVolume::notifyDirChanges(const std::wstring& dir, const std::vector<Entry>& before,
                                    const std::vector<Entry>& after) {
    {
        std::map<std::wstring, const Entry*> now;
        for (const auto& e : after) {
            now[e.name] = &e;
        }
        for (const auto& o : before) {
            if (o.isDir) {
                continue;
            }
            auto it = now.find(o.name);
            if (it == now.end() || it->second->size != o.size ||
                CompareFileTime(&it->second->modified, &o.modified) != 0) {
                notePhoneChanged(joinBackend(dir, o.name));
            }
        }
    }
    // field switch: open windows then update on refresh or F5
    static const bool disabled = [] {
        size_t n = 0;
        char b[4] = {0};
        getenv_s(&n, b, sizeof(b), "TETHERFS_NO_NOTIFY");
        return n != 0 && b[0] == '1';
    }();
    // unmountBegin deletes fs_ under the exclusive lock once stop_ is set
    std::shared_lock<std::shared_mutex> fsLock(fsMutex_);
    if (disabled || !fs_ || stop_.load()) {
        return;
    }
    struct Change {
        std::wstring name;
        UINT32 action;
        UINT32 filter;
    };
    auto nameFilter = [](const Entry& e) -> UINT32 {
        return e.isDir ? FILE_NOTIFY_CHANGE_DIR_NAME : FILE_NOTIFY_CHANGE_FILE_NAME;
    };
    std::map<std::wstring, const Entry*> old;
    for (const auto& e : before) {
        old[e.name] = &e;
    }
    std::vector<Change> changes;
    for (const auto& e : after) {
        auto it = old.find(e.name);
        if (it == old.end()) {
            changes.push_back({e.name, FILE_ACTION_ADDED, nameFilter(e)});
            continue;
        }
        const Entry& o = *it->second;
        if (o.isDir != e.isDir) {
            changes.push_back({e.name, FILE_ACTION_REMOVED, nameFilter(o)});
            changes.push_back({e.name, FILE_ACTION_ADDED, nameFilter(e)});
        } else if (!e.isDir &&
                   (o.size != e.size || o.readOnly != e.readOnly || o.hidden != e.hidden ||
                    o.isSymlink != e.isSymlink || o.symlinkTarget != e.symlinkTarget ||
                    CompareFileTime(&o.modified, &e.modified) != 0)) {
            // files only: skips folders with open watch handles
            changes.push_back({e.name, FILE_ACTION_MODIFIED,
                               FILE_NOTIFY_CHANGE_ATTRIBUTES | FILE_NOTIFY_CHANGE_SIZE |
                                   FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SECURITY});
        }
        old.erase(it);
    }
    for (const auto& [name, e] : old) {
        changes.push_back({name, FILE_ACTION_REMOVED, nameFilter(*e)});
    }
    if (changes.empty()) {
        return;
    }

    // WinFsp matches watches on a case-insensitive volume against the upper-case
    // folder path; the leaf keeps its real case for the watchers
    std::wstring prefix = L"\\";
    if (dir != L"/") {
        std::wstring winDir = dir;
        for (auto& c : winDir) {
            if (c == L'/') c = L'\\';
        }
        std::wstring upper(winDir.size(), L'\0');
        int n = LCMapStringEx(LOCALE_NAME_INVARIANT, LCMAP_UPPERCASE, winDir.c_str(),
                              static_cast<int>(winDir.size()), upper.data(),
                              static_cast<int>(upper.size()), nullptr, nullptr, 0);
        prefix = (n > 0 ? upper.substr(0, static_cast<size_t>(n)) : winDir) + L"\\";
    }
    // STATUS_CANT_WAIT: a rename is in flight; the next tick re-diffs
    NTSTATUS begin = FspFileSystemNotifyBegin(fs_, 500);
    if (!NT_SUCCESS(begin)) {
        logf(L"notify %s: begin 0x%08X, retrying next tick", dir.c_str(),
             static_cast<unsigned>(begin));
        return;
    }
    std::vector<uint8_t> buf(64 * 1024);
    ULONG used = 0;
    std::vector<uint8_t> one;
    for (const auto& c : changes) {
        std::wstring path = prefix + c.name;
        size_t bytes = sizeof(FSP_FSCTL_NOTIFY_INFO) + path.size() * sizeof(WCHAR);
        if (bytes > 0xFFFF) {
            continue;
        }
        one.assign(bytes, 0);
        auto* ni = reinterpret_cast<FSP_FSCTL_NOTIFY_INFO*>(one.data());
        ni->Size = static_cast<UINT16>(bytes);
        ni->Filter = c.filter;
        ni->Action = c.action;
        memcpy(ni->FileNameBuf, path.data(), path.size() * sizeof(WCHAR));
        if (!FspFileSystemAddNotifyInfo(ni, buf.data(), static_cast<ULONG>(buf.size()), &used)) {
            FspFileSystemNotify(fs_, reinterpret_cast<FSP_FSCTL_NOTIFY_INFO*>(buf.data()), used);
            used = 0;
            FspFileSystemAddNotifyInfo(ni, buf.data(), static_cast<ULONG>(buf.size()), &used);
        }
    }
    NTSTATUS sent = STATUS_SUCCESS;
    if (used) {
        sent = FspFileSystemNotify(fs_, reinterpret_cast<FSP_FSCTL_NOTIFY_INFO*>(buf.data()), used);
    }
    NTSTATUS end = FspFileSystemNotifyEnd(fs_);
    logf(L"notify %s: %zu change(s), notify 0x%08X end 0x%08X", dir.c_str(), changes.size(),
         static_cast<unsigned>(sent), static_cast<unsigned>(end));
}

void TetherVolume::refreshViewed(FsBackend& src) {
    const auto now = Clock::now();
    std::vector<std::wstring> due;
    {
        std::lock_guard<std::mutex> lock(modelMutex_);
        for (auto it = viewed_.begin(); it != viewed_.end();) {
            bool open = openDirs_.count(it->first) != 0 || openFileDirs_.count(it->first) != 0;
            if (!open && now - it->second > kViewedGrace) {
                it = viewed_.erase(it);
                continue;
            }
            auto back = refreshBackoff_.find(it->first);
            if (back != refreshBackoff_.end() && now < back->second) {
                ++it;
                continue;
            }
            auto m = model_.find(it->first);
            auto every = (m != model_.end() && m->second.entries.size() > kLargeFolderEntries)
                             ? std::chrono::duration_cast<Clock::duration>(kLargeFolderRefresh)
                             : std::chrono::duration_cast<Clock::duration>(kViewedRefresh);
            if (m == model_.end() || m->second.partial || now - m->second.fetched >= every) {
                due.push_back(it->first);
            }
            ++it;
        }
    }
    for (const auto& d : due) {
        if (stop_.load()) {
            break;
        }
        bool ok = false;
        try {
            FsError err = FsError::Ok;
            auto fetchStarted = Clock::now();
            std::vector<Entry> entries = src.enumerate(d, err);
            if (err == FsError::Ok) {
                applyListing(d, std::move(entries), false, fetchStarted);
                ok = true;
            }
        } catch (...) {
        }
        // resending a folder the phone is struggling with only adds work
        std::lock_guard<std::mutex> lock(modelMutex_);
        if (ok) {
            refreshBackoff_.erase(d);
        } else {
            refreshBackoff_[d] = Clock::now() + kFailedRefreshBackoff;
        }
    }
}

// the notice goes out from the refresh thread, never inside a callback
void TetherVolume::queueNotify(const std::wstring& dir, const Entry& before, const Entry& after) {
    std::lock_guard<std::mutex> lock(notifyMutex_);
    pendingNotify_.push_back({normalizeBackend(dir), before, after});
}

void TetherVolume::flushNotifies() {
    std::vector<PendingNotify> todo;
    {
        std::lock_guard<std::mutex> lock(notifyMutex_);
        todo.swap(pendingNotify_);
    }
    for (const auto& n : todo) {
        // an unnamed side means absent
        std::vector<Entry> before, after;
        if (!n.before.name.empty()) before.push_back(n.before);
        if (!n.after.name.empty()) after.push_back(n.after);
        notifyDirChanges(n.dir, before, after);
    }
}

void TetherVolume::refreshOnce() {
    flushNotifies();
    // the full re-stream runs on the sweep connection so it never stalls this
    FsBackend& changes = changes_ ? *changes_ : backend_;
    if (!hostDeviceInfo_ &&
        (lastDeviceInfo_ == Clock::time_point{} || Clock::now() - lastDeviceInfo_ >= kDeviceInfoEvery)) {
        refreshDeviceInfo(changes);
    }
    refreshViewed(changes);
}

void TetherVolume::setBackgroundPolicy(std::vector<ULONG> cpuSets, bool lowPriority) {
    bgCpus_ = std::move(cpuSets);
    bgLow_ = lowPriority;
}

void TetherVolume::applyBackgroundPolicy(bool lowPriority) {
    if (!bgCpus_.empty()) {
        SetThreadSelectedCpuSets(GetCurrentThread(), bgCpus_.data(), static_cast<ULONG>(bgCpus_.size()));
    }
    if (bgLow_ && lowPriority) {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
    }
}

void TetherVolume::phoneChanged(const std::wstring& path, uint32_t kind) {
    std::wstring nd = normalizeBackend(path);
    {
        std::lock_guard<std::mutex> lk(waitMutex_);
        if (kind == 3) {
            pushAll_ = true;
        } else if (kind == 0) {
            pushed_.insert(nd);
        } else {
            // the fresh listing only notifies when size or time moved, so the phone's
            // echo of our own writes changes nothing
            pushed_.insert(normalizeBackend(backendParent(nd)));
        }
    }
    waitCv_.notify_all();
}

std::vector<std::wstring> TetherVolume::watchSet() {
    std::vector<std::wstring> out;
    std::lock_guard<std::mutex> lock(modelMutex_);
    const auto now = Clock::now();
    std::set<std::wstring> dirs;
    for (const auto& [d, at] : viewed_) {
        if (openDirs_.count(d) || openFileDirs_.count(d) || now - at <= kViewedGrace) {
            dirs.insert(d);
        }
    }
    for (const auto& [d, n] : openDirs_) {
        dirs.insert(d);
    }
    out.assign(dirs.begin(), dirs.end());
    for (const auto& [f, n] : openFiles_) {
        out.push_back(f);
    }
    return out;
}

void TetherVolume::refreshPushed(FsBackend& src) {
    std::set<std::wstring> todo;
    bool all = false;
    {
        std::lock_guard<std::mutex> lk(waitMutex_);
        todo.swap(pushed_);
        all = pushAll_;
        pushAll_ = false;
    }
    if (all) {
        std::lock_guard<std::mutex> lock(modelMutex_);
        for (const auto& [d, at] : viewed_) {
            todo.insert(d);
        }
    }
    for (const auto& d : todo) {
        if (stop_.load()) {
            break;
        }
        {
            std::lock_guard<std::mutex> lock(modelMutex_);
            if (model_.find(d) == model_.end() && !viewed_.count(d)) {
                continue;
            }
        }
        try {
            FsError err = FsError::Ok;
            auto fetchStarted = Clock::now();
            std::vector<Entry> entries = src.enumerate(d, err);
            if (err == FsError::Ok) {
                applyListing(d, std::move(entries), false, fetchStarted);
            } else if (err == FsError::NotFound) {
                onDeviceNotFound(d);
            }
        } catch (...) {
        }
    }
}

// else an app that keeps its file open has its last bytes only here until close
void TetherVolume::flushIdleWrites() {
    if (!io_.writeIdleMs) {
        return;
    }
    const auto now = Clock::now();
    const auto idle = std::chrono::milliseconds(io_.writeIdleMs);
    std::lock_guard<std::mutex> lock(writersMutex_);
    for (FileContext* ctx : writers_) {
        std::unique_lock<std::mutex> io(ctx->io, std::try_to_lock);
        if (!io.owns_lock()) {
            continue;
        }
        // a full pipeline is already sending
        if (!ctx->wbuf.empty() && now - ctx->lastWrite >= idle && ctx->pending.size() < io_.writeDepth &&
            ctx->wbuf.size() <= io_.writeBlock) {
            if (FsError e = handOffLocked(ctx); e != FsError::Ok) {
                logf(L"idle flush of %s failed (%s)", ctx->backendPath.c_str(), toString(e));
            }
        }
    }
}

void TetherVolume::refreshLoop() {
    // normal priority: at the lowest, a busy machine starved it for seconds
    applyBackgroundPolicy(false);
    int tick = 0;
    auto lastFull = Clock::time_point{};
    while (!stop_.load()) {
        bool didFull = false;
        try {
            refreshPushed(changes_ ? *changes_ : backend_);
            flushIdleWrites();
            if (Clock::now() - lastFull >= kTick) {
                lastFull = Clock::now();
                didFull = true;
                refreshOnce();
            }
        } catch (...) {
        }
        if (didFull && ++tick % kHeartbeatTicks == 0) {
            size_t folders = 0, onScreen = 0;
            {
                std::lock_guard<std::mutex> lock(modelMutex_);
                folders = model_.size();
                onScreen = openDirs_.size();
            }
            uint64_t freeBytes = 0;
            {
                std::lock_guard<std::mutex> lock(infoMutex_);
                freeBytes = freeCapacity_;
            }
            size_t crawledNow = 0, queued = 0, urgentNow = 0;
            bool active = false;
            {
                std::lock_guard<std::mutex> lock(crawlMutex_);
                crawledNow = passFolders_;
                queued = bfs_.size();
                urgentNow = urgent_.size();
                active = passActive_;
            }
            logf(L"alive: %zu folders known, %zu open, crawl %s %zu done %zu queued %zu urgent, free %.2f GB",
                 folders, onScreen, active ? L"running" : L"idle", crawledNow, queued, urgentNow,
                 static_cast<double>(freeBytes) / 1e9);
        }
        std::unique_lock<std::mutex> lk(waitMutex_);
        auto due = std::min(lastFull + kTick, Clock::now() + std::chrono::milliseconds(250));
        waitCv_.wait_until(lk, due, [&] { return stop_.load() || pushAll_ || !pushed_.empty(); });
    }
}

bool TetherVolume::mount(wchar_t letter, std::wstring& err) {
    // before any Fsp* call (delay-loaded)
    if (!NT_SUCCESS(FspLoad(nullptr))) {
        err = L"WinFsp runtime is not available";
        return false;
    }

    loadCacheOnce();
    loadDeviceInfo();

    FSP_FSCTL_VOLUME_PARAMS params;
    memset(&params, 0, sizeof(params));
    // without Version WinFsp ignores every *TimeoutValid field and caches the
    // mount-time label and sizes forever
    params.Version = sizeof(FSP_FSCTL_VOLUME_PARAMS);
    params.SectorSize = static_cast<UINT16>(kAllocationUnit);
    params.SectorsPerAllocationUnit = 1;
    params.VolumeCreationTime = kFallbackTicks;
    params.VolumeSerialNumber = 0x54465331; // 'TFS1'
    // data is cached only with an infinite FileInfoTimeout; a phone-side change is
    // notified (FILE_ACTION_MODIFIED), which flushes and purges the file
    params.FileInfoTimeout = io_.kernelCache ? static_cast<UINT32>(-1) : io_.fileInfoTimeoutMs;
    params.FlushAndPurgeOnCleanup = io_.kernelCache && io_.flushPurgeOnCleanup ? 1 : 0;
    params.DirInfoTimeoutValid = 1;
    params.DirInfoTimeout = 10000;
    params.SecurityTimeoutValid = 1;
    params.SecurityTimeout = 30000;
    params.VolumeInfoTimeoutValid = 1;
    params.VolumeInfoTimeout = 1000;
    params.CaseSensitiveSearch = 0;
    params.CasePreservedNames = 1;
    params.UnicodeOnDisk = 1;
    params.PersistentAcls = 1;
    params.ReparsePoints = 1;
    params.UmFileContextIsUserContext2 = 1;
    wcscpy_s(params.FileSystemName, sizeof(params.FileSystemName) / sizeof(WCHAR), L"TetherFS");

    // FspFileSystemCreate keeps a pointer to the interface, so it must outlive the file system
    static FSP_FILE_SYSTEM_INTERFACE iface = [] {
        FSP_FILE_SYSTEM_INTERFACE i{};
        i.GetVolumeInfo = &TetherVolume::getVolumeInfo;
        i.GetSecurityByName = &TetherVolume::getSecurityByName;
        i.Create = &TetherVolume::create;
        i.Open = &TetherVolume::open;
        i.Overwrite = &TetherVolume::overwrite;
        i.Cleanup = &TetherVolume::cleanup;
        i.Close = &TetherVolume::close;
        i.Read = &TetherVolume::read;
        i.Write = &TetherVolume::write;
        i.Flush = &TetherVolume::flush;
        i.GetFileInfo = &TetherVolume::getFileInfo;
        i.SetBasicInfo = &TetherVolume::setBasicInfo;
        i.SetFileSize = &TetherVolume::setFileSize;
        i.CanDelete = &TetherVolume::canDelete;
        i.Rename = &TetherVolume::rename;
        i.ReadDirectory = &TetherVolume::readDirectory;
        i.GetDirInfoByName = &TetherVolume::getDirInfoByName;
        i.ResolveReparsePoints = &TetherVolume::resolveReparsePoints;
        i.GetReparsePoint = &TetherVolume::getReparsePoint;
        return i;
    }();

    NTSTATUS result = FspFileSystemCreate(const_cast<PWSTR>(L"" FSP_FSCTL_DISK_DEVICE_NAME),
                                          &params, &iface, &fs_);
    if (!NT_SUCCESS(result)) {
        err = L"FspFileSystemCreate failed";
        return false;
    }
    fs_->UserContext = this;

    {
        size_t n = 0;
        char buf[8] = {0};
        getenv_s(&n, buf, sizeof(buf), "TETHERFS_WINFSP_DEBUG");
        if (n != 0 && buf[0] == '1') {
            FspDebugLogSetHandle(GetStdHandle(STD_ERROR_HANDLE));
            FspFileSystemSetDebugLog(fs_, static_cast<UINT32>(-1));
        }
    }

    wchar_t mountPoint[3] = {letter, L':', 0};
    result = FspFileSystemSetMountPoint(fs_, mountPoint);
    if (!NT_SUCCESS(result)) {
        err = L"could not mount drive (letter in use?)";
        FspFileSystemDelete(fs_);
        fs_ = nullptr;
        return false;
    }

    result = FspFileSystemStartDispatcher(fs_, 32);
    if (!NT_SUCCESS(result)) {
        err = L"could not start the file system dispatcher";
        FspFileSystemDelete(fs_);
        fs_ = nullptr;
        return false;
    }

    stop_ = false;
    {
        std::lock_guard<std::mutex> lock(modelMutex_);
        logf(L"mount: %c: up, %zu folders known%s, crawl connections %s", letter, model_.size(),
             restoreDone_.load() ? L"" : L" (the saved tree loads in the background)", sweep_ ? L"dedicated" : L"shared");
    }
    logf(L"mount: reads %u KB x %u, writes %u KB x %u, first read %u KB, kernel cache %s",
         io_.readBlock >> 10, io_.readDepth, io_.writeBlock >> 10, io_.writeDepth, io_.firstRead >> 10,
         io_.kernelCache ? (io_.flushPurgeOnCleanup ? L"on (purged at last close)" : L"on") : L"off");
    pool_.warm(static_cast<size_t>(io_.readDepth) + io_.writeDepth + 2);
    startCrawl();
    requestPrefetch(L"/", 1, true);
    refreshThread_ = std::thread([this] { refreshLoop(); });
    return true;
}

// the drive goes first: a thread in a phone request held the unmount 7 to 10 s
void TetherVolume::stopBackground() {
    {
        std::lock_guard<std::mutex> lk(waitMutex_);
        stop_ = true;
    }
    waitCv_.notify_all();
    {
        std::lock_guard<std::mutex> lk(crawlMutex_);
    }
    crawlCv_.notify_all();
}

void TetherVolume::unmountBegin() {
    std::lock_guard<std::mutex> g(unmountMutex_);
    if (unmountBegun_) {
        return;
    }
    unmountBegun_ = true;
    stopBackground();
    std::unique_lock<std::shared_mutex> fsLock(fsMutex_);
    if (fs_) {
        auto t0 = Clock::now();
        FspFileSystemStopDispatcher(fs_);
        FspFileSystemDelete(fs_);
        fs_ = nullptr;
        logf(L"unmount: drive gone in %lld ms", msSince(t0));
    }
}

void TetherVolume::unmount() {
    unmountBegin();
    std::lock_guard<std::mutex> g(unmountMutex_);
    if (threadsStopped_) {
        return;
    }
    auto t0 = Clock::now();
    if (refreshThread_.joinable()) {
        refreshThread_.join();
    }
    for (auto& t : crawlThreads_) {
        if (t.joinable()) {
            t.join();
        }
    }
    crawlThreads_.clear();
    waitRestore();
    threadsStopped_ = true;
    logf(L"unmount: background threads stopped in %lld ms", msSince(t0));
}

} // namespace tether
