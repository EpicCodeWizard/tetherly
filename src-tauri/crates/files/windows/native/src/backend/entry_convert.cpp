#include "backend/entry_convert.h"

#include "common/ft_util.h"
#include "common/str_util.h"

namespace tether {

proto::Entry toProtoEntry(const Entry& e) {
    proto::Entry pe;
    pe.name = toUtf8(e.name);
    pe.isDir = e.isDir;
    pe.isSymlink = e.isSymlink;
    pe.readOnly = e.readOnly;
    pe.hidden = e.hidden;
    pe.symlinkTarget = toUtf8(e.symlinkTarget);
    pe.size = e.size;
    pe.created = fileTimeToTicks(e.created);
    pe.modified = fileTimeToTicks(e.modified);
    pe.accessed = fileTimeToTicks(e.accessed);
    pe.changed = fileTimeToTicks(e.changed);
    return pe;
}

Entry fromProtoEntry(const proto::Entry& pe) {
    Entry e;
    e.name = fromUtf8(pe.name);
    e.isDir = pe.isDir;
    e.isSymlink = pe.isSymlink;
    e.symlinkTarget = fromUtf8(pe.symlinkTarget);
    e.size = pe.size;
    e.created = ticksToFileTime(pe.created);
    e.modified = ticksToFileTime(pe.modified);
    e.accessed = ticksToFileTime(pe.accessed);
    e.changed = ticksToFileTime(pe.changed);
    e.readOnly = pe.readOnly;
    e.hidden = pe.hidden;
    return e;
}

} // namespace tether
