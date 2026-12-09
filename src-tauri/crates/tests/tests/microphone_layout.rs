// The shared-memory layout against the static_asserts MSVC checks for ipc.h in x64 and x86
// (native/ds_filter/src/layout/ipc_layout.cpp, built into the DLL).

use std::collections::HashMap;
use std::mem::{align_of, offset_of, size_of};

use microphone_windows::ipc::*;

fn rust_layout() -> HashMap<String, usize> {
    let mut m = HashMap::new();
    let mut put = |k: &str, v: usize| {
        m.insert(k.to_string(), v);
    };
    put("sizeof.PacketEntry", size_of::<PacketEntry>());
    put("alignof.PacketEntry", align_of::<PacketEntry>());
    put(
        "offsetof.PacketEntry.endFrame",
        offset_of!(PacketEntry, end_frame),
    );
    put(
        "offsetof.PacketEntry.publishedQpc",
        offset_of!(PacketEntry, published_qpc),
    );
    put(
        "offsetof.PacketEntry.recvQpc",
        offset_of!(PacketEntry, recv_qpc),
    );
    put(
        "offsetof.PacketEntry.captureQpc",
        offset_of!(PacketEntry, capture_qpc),
    );
    put(
        "offsetof.PacketEntry.frames",
        offset_of!(PacketEntry, frames),
    );
    put("offsetof.PacketEntry.seq", offset_of!(PacketEntry, seq));
    put("sizeof.ConsumeEntry", size_of::<ConsumeEntry>());
    put("alignof.ConsumeEntry", align_of::<ConsumeEntry>());
    put(
        "offsetof.ConsumeEntry.publishedQpc",
        offset_of!(ConsumeEntry, published_qpc),
    );
    put(
        "offsetof.ConsumeEntry.consumedQpc",
        offset_of!(ConsumeEntry, consumed_qpc),
    );
    put(
        "offsetof.ConsumeEntry.captureQpc",
        offset_of!(ConsumeEntry, capture_qpc),
    );
    put(
        "offsetof.ConsumeEntry.frames",
        offset_of!(ConsumeEntry, frames),
    );
    put(
        "offsetof.ConsumeEntry.backlogFrames",
        offset_of!(ConsumeEntry, backlog_frames),
    );
    put("sizeof.ReaderSlot", size_of::<ReaderSlot>());
    put("alignof.ReaderSlot", align_of::<ReaderSlot>());
    put(
        "offsetof.ReaderSlot.claimed",
        offset_of!(ReaderSlot, claimed),
    );
    put(
        "offsetof.ReaderSlot.sleeping",
        offset_of!(ReaderSlot, sleeping),
    );
    put(
        "offsetof.ReaderSlot.heartbeatQpc",
        offset_of!(ReaderSlot, heartbeat_qpc),
    );
    put(
        "offsetof.ReaderSlot.overruns",
        offset_of!(ReaderSlot, overruns),
    );
    put(
        "offsetof.ReaderSlot.catchUps",
        offset_of!(ReaderSlot, catch_ups),
    );
    put(
        "offsetof.ReaderSlot.delivered",
        offset_of!(ReaderSlot, delivered),
    );
    put("sizeof.ConsumeLog", size_of::<ConsumeLog>());
    put("alignof.ConsumeLog", align_of::<ConsumeLog>());
    put("offsetof.ConsumeLog.head", offset_of!(ConsumeLog, head));
    put("offsetof.ConsumeLog.e", offset_of!(ConsumeLog, e));
    put("sizeof.RegionHeader", size_of::<RegionHeader>());
    put("alignof.RegionHeader", align_of::<RegionHeader>());
    for (c, r) in [
        ("magic", offset_of!(RegionHeader, magic)),
        ("version", offset_of!(RegionHeader, version)),
        ("headerBytes", offset_of!(RegionHeader, header_bytes)),
        ("ringFrames", offset_of!(RegionHeader, ring_frames)),
        ("formatSeq", offset_of!(RegionHeader, format_seq)),
        ("sampleRate", offset_of!(RegionHeader, sample_rate)),
        ("channels", offset_of!(RegionHeader, channels)),
        ("catchUpFrames", offset_of!(RegionHeader, catch_up_frames)),
        ("deliverFrames", offset_of!(RegionHeader, deliver_frames)),
        ("streaming", offset_of!(RegionHeader, streaming)),
        ("writerPid", offset_of!(RegionHeader, writer_pid)),
        ("writeFrame", offset_of!(RegionHeader, write_frame)),
        (
            "writerHeartbeatQpc",
            offset_of!(RegionHeader, writer_heartbeat_qpc),
        ),
        (
            "formatStartFrame",
            offset_of!(RegionHeader, format_start_frame),
        ),
        ("packetHead", offset_of!(RegionHeader, packet_head)),
        ("deviceName", offset_of!(RegionHeader, device_name)),
        ("packets", offset_of!(RegionHeader, packets)),
        ("readers", offset_of!(RegionHeader, readers)),
        ("consume", offset_of!(RegionHeader, consume)),
    ] {
        put(&format!("offsetof.RegionHeader.{c}"), r);
    }
    put("kHeaderBytes", HEADER_BYTES);
    put("kRingBytes", RING_BYTES);
    put("kSectionBytes", SECTION_BYTES);
    m
}

/// The `static_assert`s of native/ds_filter/src/layout/ipc_layout.cpp, as "name value" (the same
/// names ipc_layout.exe printed). The DLL target compiles that file for x64 and x86, so MSVC
/// checks them for both bitnesses at build time.
fn cpp_asserts() -> HashMap<String, usize> {
    let src = include_str!("../../microphone/windows/native/ds_filter/src/layout/ipc_layout.cpp");
    let mut m = HashMap::new();
    for line in src.lines() {
        let Some(body) = line
            .trim()
            .strip_prefix("static_assert(")
            .and_then(|l| l.strip_suffix(");"))
        else {
            continue;
        };
        let (lhs, rhs) = body.split_once(" == ").unwrap();
        let v: usize = rhs.trim().parse().unwrap();
        let key = if let Some(a) = lhs.strip_prefix("offsetof(") {
            let (t, f) = a.trim_end_matches(')').split_once(", ").unwrap();
            format!("offsetof.{t}.{f}")
        } else if let Some(t) = lhs.strip_prefix("sizeof(") {
            format!("sizeof.{}", t.trim_end_matches(')'))
        } else if let Some(t) = lhs.strip_prefix("alignof(") {
            format!("alignof.{}", t.trim_end_matches(')'))
        } else {
            lhs.to_string()
        };
        assert!(m.insert(key.clone(), v).is_none(), "{key} twice");
    }
    m
}

fn check(arch: &str) {
    let cpp = cpp_asserts();
    let rust = rust_layout();
    for (k, v) in &cpp {
        assert_eq!(rust.get(k), Some(v), "{arch}: {k}");
    }
    assert_eq!(cpp.len(), rust.len(), "{arch}: field count");
}

#[test]
fn layout_matches_msvc_x64() {
    check("x64");
}

#[test]
fn layout_matches_msvc_x86() {
    check("x86");
}
