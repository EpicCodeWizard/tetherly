#pragma once

#include <string>

namespace tether {

// Backend paths are POSIX: '/' separators, '/' is the root.

std::wstring normalizeBackend(const std::wstring& path);
std::wstring joinBackend(const std::wstring& dir, const std::wstring& name);
std::wstring backendLeaf(const std::wstring& path);
std::wstring backendParent(const std::wstring& path);

// "/a/b" -> "a\\b", "/" -> ""
std::wstring backendToWindowsRelative(const std::wstring& path);

// relative targets resolve against linkParentDir; '..' clamps at the root
std::wstring resolveBackendTarget(const std::wstring& linkParentDir, const std::wstring& target);

std::wstring windowsJoin(const std::wstring& a, const std::wstring& b);

} // namespace tether
