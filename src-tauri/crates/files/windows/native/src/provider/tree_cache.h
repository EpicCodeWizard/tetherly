#pragma once

#include <atomic>
#include <chrono>
#include <map>
#include <unordered_map>
#include <string>
#include <vector>

#include "backend/fs_backend.h"

namespace tether {

struct DirListing {
    std::vector<Entry> entries;
    bool partial = false;
    // not persisted: a restored listing counts as never fetched
    std::chrono::steady_clock::time_point fetched{};
    // case-folded, built on first lookup
    mutable std::unordered_map<std::wstring, size_t> byName;
    mutable bool indexed = false;
};

// directory path -> listing, metadata only
using TreeModel = std::map<std::wstring, DirListing>;

// tree.bin: a sequence of protocol tree-chunk frames
class TreeCache {
public:
    explicit TreeCache(std::wstring path) : path_(std::move(path)) {}

    struct LoadTimes {
        size_t bytes = 0;
        long long readMs = 0;
        long long parseMs = 0;
    };

    const std::wstring& path() const { return path_; }
    bool exists() const;
    // Gives up (false) as soon as *cancel turns true.
    bool load(TreeModel& out, const std::atomic<bool>* cancel = nullptr, LoadTimes* times = nullptr) const;
    bool save(const TreeModel& model) const;

private:
    std::wstring path_;
};

} // namespace tether
