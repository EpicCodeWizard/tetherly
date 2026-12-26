#include "backend/fs_backend.h"

#include <deque>

#include "common/path_util.h"

namespace tether {

FsError FsBackend::enumerateTree(const std::wstring& root, const TreeChunkFn& onChunk) {
    // soft cap so a huge or cyclic tree never runs away
    constexpr size_t kMaxDirs = 200000;

    std::deque<std::wstring> queue;
    queue.push_back(normalizeBackend(root));
    size_t processed = 0;
    bool capped = false;

    while (!queue.empty()) {
        if (processed++ >= kMaxDirs) {
            capped = true;
            break;
        }
        std::wstring dir = queue.front();
        queue.pop_front();

        FsError err = FsError::Ok;
        std::vector<Entry> entries = enumerate(dir, err);
        // unreadable: streamed empty and left on demand
        bool partial = (err != FsError::Ok);
        if (!onChunk(dir, partial ? std::vector<Entry>{} : entries, partial)) {
            return FsError::Ok;
        }
        if (partial) {
            continue;
        }
        for (const auto& e : entries) {
            if (e.isDir && !e.isSymlink) {
                queue.push_back(joinBackend(dir, e.name));
            }
        }
    }
    (void)capped;
    return FsError::Ok;
}

} // namespace tether
