#include "common/path_util.h"

#include <vector>

namespace tether {

std::wstring normalizeBackend(const std::wstring& path) {
    std::wstring out;
    out.reserve(path.size() + 1);
    out.push_back(L'/');
    bool lastSlash = true;
    for (wchar_t c : path) {
        if (c == L'\\') {
            c = L'/';
        }
        if (c == L'/') {
            if (!lastSlash) {
                out.push_back(L'/');
            }
            lastSlash = true;
        } else {
            out.push_back(c);
            lastSlash = false;
        }
    }
    if (out.size() > 1 && out.back() == L'/') {
        out.pop_back();
    }
    return out;
}

std::wstring joinBackend(const std::wstring& dir, const std::wstring& name) {
    std::wstring base = normalizeBackend(dir);
    if (base == L"/") {
        return normalizeBackend(L"/" + name);
    }
    return normalizeBackend(base + L"/" + name);
}

std::wstring backendLeaf(const std::wstring& path) {
    std::wstring p = normalizeBackend(path);
    if (p == L"/") {
        return L"";
    }
    auto pos = p.find_last_of(L'/');
    return p.substr(pos + 1);
}

std::wstring backendParent(const std::wstring& path) {
    std::wstring p = normalizeBackend(path);
    if (p == L"/") {
        return L"/";
    }
    auto pos = p.find_last_of(L'/');
    if (pos == 0) {
        return L"/";
    }
    return p.substr(0, pos);
}

std::wstring backendToWindowsRelative(const std::wstring& path) {
    std::wstring p = normalizeBackend(path);
    std::wstring out;
    out.reserve(p.size());
    for (size_t i = 1; i < p.size(); ++i) {
        out.push_back(p[i] == L'/' ? L'\\' : p[i]);
    }
    return out;
}

std::wstring resolveBackendTarget(const std::wstring& linkParentDir, const std::wstring& target) {
    std::wstring t;
    t.reserve(target.size());
    for (wchar_t c : target) {
        t.push_back(c == L'\\' ? L'/' : c);
    }
    bool absolute = !t.empty() && t[0] == L'/';

    std::vector<std::wstring> segs;
    auto pushSplit = [&segs](const std::wstring& p) {
        size_t i = 0;
        while (i < p.size()) {
            if (p[i] == L'/') {
                ++i;
                continue;
            }
            size_t j = p.find(L'/', i);
            if (j == std::wstring::npos) {
                j = p.size();
            }
            std::wstring seg = p.substr(i, j - i);
            if (seg == L"..") {
                if (!segs.empty()) {
                    segs.pop_back(); // clamp at root
                }
            } else if (seg != L"." && !seg.empty()) {
                segs.push_back(seg);
            }
            i = j;
        }
    };

    if (!absolute) {
        pushSplit(normalizeBackend(linkParentDir));
    }
    pushSplit(t);

    if (segs.empty()) {
        return L"/";
    }
    std::wstring out;
    for (const auto& s : segs) {
        out.push_back(L'/');
        out += s;
    }
    return out;
}

std::wstring windowsJoin(const std::wstring& a, const std::wstring& b) {
    if (a.empty()) {
        return b;
    }
    if (b.empty()) {
        return a;
    }
    std::wstring out = a;
    if (out.back() != L'\\') {
        out.push_back(L'\\');
    }
    out += b;
    return out;
}

} // namespace tether
