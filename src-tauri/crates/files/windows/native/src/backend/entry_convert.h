#pragma once

#include "backend/fs_backend.h"
#include "protocol/tetherfs_proto.h"

namespace tether {

// protocol Entry (UTF-8, ticks) <-> backend Entry (wide, FILETIME)
proto::Entry toProtoEntry(const Entry& e);
Entry fromProtoEntry(const proto::Entry& pe);

} // namespace tether
