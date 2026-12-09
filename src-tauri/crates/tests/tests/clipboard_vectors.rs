//! Codec tests against the protocol test vectors in data/clipboard/vectors.

use std::path::PathBuf;

use base64::Engine;
use clipboard_windows::core::*;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("data").join("clipboard").join("vectors")
}

fn manifest() -> Value {
    serde_json::from_slice(&std::fs::read(dir().join("manifest.json")).unwrap()).unwrap()
}

fn bytes(v: &Value) -> Vec<u8> {
    std::fs::read(dir().join(v["file"].as_str().unwrap())).unwrap()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sha(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

struct Decoded {
    header: FrameHeader,
    payload: Vec<u8>,
    manifest: Option<BundleManifest>,
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

fn decode_all(data: &[u8]) -> (Vec<Decoded>, Option<CbError>, i32) {
    rt().block_on(async {
        let mut frames = Vec::new();
        let mut r = FrameReader::new(data, None);
        loop {
            match r.read_header().await {
                Ok(None) => return (frames, None, -1),
                Ok(Some(h)) => match r.read_payload().await {
                    Ok(p) => {
                        let m = if h.ty == FrameType::BundleManifest {
                            Some(BundleManifest::decode(&p, &ReaderLimits::default()).unwrap())
                        } else {
                            None
                        };
                        frames.push(Decoded { header: h, payload: p, manifest: m });
                    }
                    Err(e) => {
                        let n = frames.len() as i32;
                        return (frames, Some(e), n);
                    }
                },
                Err(e) => {
                    let n = frames.len() as i32;
                    return (frames, Some(e), n);
                }
            }
        }
    })
}

fn encode(frames: &[Decoded]) -> Vec<u8> {
    rt().block_on(async {
        let mut w = FrameWriter::new(Vec::new());
        for f in frames {
            w.write_frame(&f.header, &f.payload).await.unwrap();
        }
        w.into_inner()
    })
}

fn encode_structured(frames: &[Decoded]) -> Vec<u8> {
    rt().block_on(async {
        let mut w = FrameWriter::new(Vec::new());
        for f in frames {
            let payload = match f.header.ty {
                FrameType::Hello => Hello::decode(&f.payload).unwrap().encode().to_vec(),
                FrameType::BundleManifest => f.manifest.as_ref().unwrap().encode(),
                FrameType::Error => ErrorFrame::decode(&f.payload).unwrap().encode(),
                FrameType::StatusReply => status_json_serialize(&status_json_parse(&f.payload).unwrap()),
                _ => f.payload.clone(),
            };
            let h = if f.header.ty == FrameType::Item {
                let desc = if f.header.desc.is_empty() { None } else { Some(WinFormatDescriptor::decode(&f.header.desc).unwrap().encode()) };
                FrameHeader::item(f.header.index, f.header.count, &f.header.uti, f.header.name.as_deref(), desc, payload.len() as u64, f.header.flags)
            } else {
                FrameHeader::control(f.header.ty, payload.len() as u64, f.header.count)
            };
            w.write_frame(&h, &payload).await.unwrap();
        }
        w.into_inner()
    })
}

fn vectors() -> Vec<Value> {
    manifest()["vectors"].as_array().unwrap().clone()
}

fn valid() -> Vec<Value> {
    vectors().into_iter().filter(|v| v["expect"]["decode"] == "ok").collect()
}

fn invalid() -> Vec<Value> {
    vectors().into_iter().filter(|v| v["expect"]["decode"] == "error").collect()
}

fn assert_frame(e: &Value, f: &Decoded, name: &str) {
    let h = &f.header;
    assert_eq!(e["type"].as_str().unwrap(), h.ty.wire_name(), "{name}");
    assert_eq!(e["flags"].as_u64().unwrap(), h.flags as u64, "{name}");
    assert_eq!(e["index"].as_u64().unwrap(), h.index as u64, "{name}");
    assert_eq!(e["count"].as_u64().unwrap(), h.count as u64, "{name}");
    assert_eq!(e["uti"].as_str().unwrap(), h.uti, "{name}");
    assert_eq!(e["name"].as_str().unwrap(), h.name.as_deref().unwrap_or(""), "{name}");
    assert_eq!(e["desc_hex"].as_str().unwrap(), hex(&h.desc), "{name}");
    assert_eq!(e["payload_len"].as_u64().unwrap(), h.payload_len, "{name}");
    assert_eq!(e["payload_sha256"].as_str().unwrap(), sha(&f.payload), "{name}");
    if let Some(b) = e.get("payload_b64") {
        assert_eq!(b.as_str().unwrap(), base64::engine::general_purpose::STANDARD.encode(&f.payload), "{name}");
    }
    if let Some(d) = e.get("desc") {
        let wd = WinFormatDescriptor::decode(&h.desc).unwrap();
        assert_eq!(d["kind"].as_u64().unwrap(), wd.kind as u64);
        assert_eq!(d["source"].as_u64().unwrap(), wd.source as u64);
        assert_eq!(d["status"].as_u64().unwrap(), wd.status as u64);
        assert_eq!(d["dflags"].as_u64().unwrap(), wd.flags as u64);
        assert_eq!(d["format_id"].as_u64().unwrap(), wd.format_id as u64);
        assert_eq!(d["tymed"].as_u64().unwrap(), wd.tymed as u64);
        assert_eq!(d["aspect"].as_u64().unwrap(), wd.aspect as u64);
        assert_eq!(d["lindex"].as_i64().unwrap(), wd.lindex as i64);
        assert_eq!(d["fname"].as_str().unwrap(), wd.name);
        assert_eq!(wd.to_uti(), h.uti);
    }
    if let Some(he) = e.get("hello") {
        let hello = Hello::decode(&f.payload).unwrap();
        assert_eq!(he["intent"].as_u64().unwrap(), hello.intent as u64);
        assert_eq!(he["role"].as_u64().unwrap(), hello.role as u64);
        assert_eq!(he["features"].as_u64().unwrap(), hello.features as u64);
        assert_eq!(he["token_hash_hex"].as_str().unwrap(), hex(&hello.token_hash));
    }
    if let Some(ee) = e.get("error") {
        let err = ErrorFrame::decode(&f.payload).unwrap();
        assert_eq!(ee["code"].as_u64().unwrap(), err.raw_code as u64);
        assert_eq!(ee["message"].as_str().unwrap(), err.message);
    }
    if let Some(sj) = e.get("status_json") {
        let s = status_json_parse(&f.payload).unwrap();
        assert_eq!(sj["mode"].as_str().unwrap(), s.mode);
        assert_eq!(sj["pcName"].as_str().unwrap(), s.pc_name);
        assert_eq!(sj["protocol"].as_i64().unwrap(), s.protocol as i64);
        let caps: Vec<String> = sj["capabilities"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
        assert_eq!(caps, s.capabilities);
        assert_eq!(sj["formats"].as_bool().unwrap(), s.formats);
        assert_eq!(sj["paired"].as_bool().unwrap(), s.paired);
    }
    if let Some(me) = e.get("manifest") {
        let m = f.manifest.as_ref().unwrap();
        assert_eq!(me["item_count"].as_u64().unwrap(), m.item_count as u64);
        assert_eq!(me["rep_count"].as_u64().unwrap(), m.entries.len() as u64);
        assert_eq!(me["mflags"].as_u64().unwrap(), m.flags as u64);
        assert_eq!(me["total_bytes"].as_u64().unwrap(), m.total_bytes);
        for (i, r) in me["reps"].as_array().unwrap().iter().enumerate() {
            let x = &m.entries[i];
            assert_eq!(r["index"].as_u64().unwrap(), x.index as u64);
            assert_eq!(r["flags"].as_u64().unwrap(), if x.derived { 2 } else { 0 });
            assert_eq!(r["status"].as_u64().unwrap(), x.status as u64);
            assert_eq!(r["uti"].as_str().unwrap(), x.uti);
            assert_eq!(r["name"].as_str().unwrap(), x.name.as_deref().unwrap_or(""));
            assert_eq!(r["payload_len"].as_u64().unwrap(), x.payload_len);
        }
        let mf = me["mflags"].as_u64().unwrap();
        assert_eq!(mf & 1 != 0, m.needs_foreground());
        assert_eq!(mf & 2 != 0, m.has_win_entries());
    }
}

#[test]
fn valid_vectors_decode_and_match_manifest() {
    let vs = valid();
    assert!(vs.len() >= 28);
    for v in &vs {
        let name = v["name"].as_str().unwrap();
        let data = bytes(v);
        assert_eq!(v["sha256"].as_str().unwrap(), sha(&data), "{name}");
        let (frames, err, _) = decode_all(&data);
        assert!(err.is_none(), "{name}: {err:?}");
        let expected = v["frames"].as_array().unwrap();
        assert_eq!(expected.len(), frames.len(), "{name}");
        for (e, f) in expected.iter().zip(&frames) {
            assert_frame(e, f, name);
        }
    }
}

#[test]
fn valid_vectors_reencode_exactly() {
    for v in valid() {
        let name = v["name"].as_str().unwrap();
        let data = bytes(&v);
        let (frames, err, _) = decode_all(&data);
        assert!(err.is_none());
        assert_eq!(data, encode(&frames), "{name} raw");
        assert_eq!(data, encode_structured(&frames), "{name} structured");
    }
}

#[test]
fn session_validator_matches_expectation() {
    for v in valid() {
        let name = v["name"].as_str().unwrap();
        let (frames, _, _) = decode_all(&bytes(&v));
        let ctx = if v["context"] == "bundle" { SessionContext::Bundle } else { SessionContext::Wired };
        let result = SessionValidator::check(frames.iter().map(|f| (&f.header, f.manifest.as_ref())), ctx);
        let expect = v["expect"]["session"].as_str().unwrap();
        if expect == "ok" {
            assert_eq!(result, None, "{name}");
        } else {
            assert_eq!(Some(result), ErrorCode::parse_manifest_name(expect), "{name}");
        }
    }
}

#[test]
fn invalid_vectors_fail_with_expected_error() {
    let vs = invalid();
    assert!(vs.len() >= 20);
    for v in &vs {
        let name = v["name"].as_str().unwrap();
        let e = &v["expect"];
        let data = bytes(v);
        let (_, err, at) = decode_all(&data);
        let err = err.unwrap_or_else(|| panic!("{name} decoded"));
        let want = ErrorCode::parse_manifest_name(e["error"].as_str().unwrap()).unwrap();
        match want {
            None => assert!(err.is_truncated(), "{name}: {err:?}"),
            Some(c) => assert_eq!(err.code(), Some(c), "{name}: {err:?}"),
        }
        assert_eq!(e["at_frame"].as_i64().unwrap(), at as i64, "{name}");
        if e.get("header").and_then(|h| h.as_str()) == Some("ok") {
            rt().block_on(async {
                let mut r = FrameReader::new(&data[..], None);
                let h = r.read_header().await.unwrap().unwrap();
                assert_eq!(h.payload_len, limits::MAX_PAYLOAD);
                assert!(r.read_payload().await.unwrap_err().is_truncated());
            });
        }
    }
}

fn bundle_names() -> Vec<Value> {
    valid()
        .into_iter()
        .filter(|v| {
            if v["expect"]["session"] != "ok" {
                return false;
            }
            let types: Vec<&str> = v["frames"].as_array().unwrap().iter().map(|f| f["type"].as_str().unwrap()).collect();
            types.contains(&"BUNDLE_MANIFEST") && types.last() == Some(&"END")
        })
        .collect()
}

#[test]
fn bundle_reader_writer_round_trip() {
    let names = bundle_names();
    assert!(names.len() >= 10);
    for v in names {
        let name = v["name"].as_str().unwrap();
        let data = bytes(&v);
        let (frames, _, _) = decode_all(&data);
        let skip: usize =
            frames.iter().take_while(|f| f.header.ty != FrameType::BundleManifest).map(|f| f.header.encode().unwrap().len() + f.payload.len()).sum();
        let bundle_bytes = &data[skip..];
        let spill = tempfile::tempdir().unwrap();
        rt().block_on(async {
            let mut r = FrameReader::new(bundle_bytes, None);
            let content = read_bundle(&mut r, spill.path()).await.unwrap();
            let mf = frames.iter().find(|f| f.header.ty == FrameType::BundleManifest).unwrap();
            assert_eq!(mf.payload, BundleManifest::from_content(&content).unwrap().encode(), "{name}");
            assert_eq!(mf.manifest.as_ref().unwrap().item_count as usize, content.items.len());
            let mut w = FrameWriter::new(Vec::new());
            write_bundle(&mut w, &content).await.unwrap();
            assert_eq!(bundle_bytes, &w.into_inner()[..], "{name}");
            for rep in content.items.iter().flat_map(|i| i.reps.iter()) {
                if rep.length >= SPILL_THRESHOLD {
                    assert!(rep.backing_path().unwrap().starts_with(spill.path()));
                } else {
                    assert!(rep.backing_path().is_none());
                }
            }
        });
    }
}

#[test]
fn bundle_reader_rebuilds_descriptors_and_derived() {
    let v = vectors().into_iter().find(|v| v["name"] == "win_bundle_virtual_file").unwrap();
    let data = bytes(&v);
    rt().block_on(async {
        let mut r = FrameReader::new(&data[..], None);
        let h = r.read_header().await.unwrap().unwrap();
        assert_eq!(h.ty, FrameType::Hello);
        assert_eq!(r.read_hello().await.unwrap().role, Hello::ROLE_PC);
        let content = read_bundle(&mut r, &std::env::temp_dir()).await.unwrap();
        assert_eq!(content.items.len(), 2);
        let fc = &content.items[0].reps[1];
        assert_eq!(fc.descriptor.as_ref().unwrap().source, WinFormatSource::Ole);
        assert_eq!(fc.descriptor.as_ref().unwrap().lindex, 0);
        assert_eq!(fc.uti, "com.clipbridge.win.r.46696c65436f6e74656e7473.ole.a1.l0.t4");
        let file = &content.items[1].reps[0];
        assert!(file.derived);
        assert_eq!(file.file_name.as_deref(), Some("report.txt"));
        assert!(r.read_header().await.unwrap().is_none());
    });
}

#[test]
fn bundle_reader_rejects_sequence_violations() {
    for n in ["seq_index_gap", "seq_end_count_mismatch", "seq_duplicate_rep", "seq_manifest_mismatch"] {
        let v = vectors().into_iter().find(|v| v["name"] == n).unwrap();
        let data = bytes(&v);
        rt().block_on(async {
            let mut r = FrameReader::new(&data[..], None);
            r.read_header().await.unwrap();
            r.read_hello().await.unwrap();
            let e = read_bundle(&mut r, &std::env::temp_dir()).await.unwrap_err();
            assert_eq!(e.code(), Some(ErrorCode::Sequence), "{n}");
        });
    }
}

#[test]
fn bundle_reader_surfaces_peer_error() {
    let v = vectors().into_iter().find(|v| v["name"] == "error_empty").unwrap();
    let data = bytes(&v);
    rt().block_on(async {
        let mut r = FrameReader::new(&data[..], None);
        match read_bundle(&mut r, &std::env::temp_dir()).await {
            Err(CbError::Peer { code, .. }) => assert_eq!(code, ErrorCode::Empty),
            other => panic!("{other:?}"),
        }
    });
}

#[test]
fn bundle_reader_honors_lower_limits() {
    let v = vectors().into_iter().find(|v| v["name"] == "one_mib_file").unwrap();
    let data = bytes(&v);
    rt().block_on(async {
        let lim = ReaderLimits { max_payload: 1000, ..Default::default() };
        let mut r = FrameReader::new(&data[..], Some(lim));
        r.read_header().await.unwrap();
        r.read_hello().await.unwrap();
        assert_eq!(read_bundle(&mut r, &std::env::temp_dir()).await.unwrap_err().code(), Some(ErrorCode::TooLarge));
    });
}

#[test]
fn blobs_round_trip() {
    for b in manifest()["blobs"].as_array().unwrap() {
        let data = bytes(b);
        assert!(opaque_blob::is_blob(&data));
        let (d, payload) = opaque_blob::unwrap(&data).unwrap();
        assert_eq!(b["desc_hex"].as_str().unwrap(), hex(&d.encode()));
        assert_eq!(b["payload_len"].as_u64().unwrap(), payload.len() as u64);
        assert_eq!(b["payload_sha256"].as_str().unwrap(), sha(&payload));
        assert_eq!(data, opaque_blob::wrap(&d, &payload));
    }
}

#[test]
fn blob_rejects_bad_layouts() {
    assert!(opaque_blob::unwrap(b"CBW1\0\x14").is_err());
    assert!(opaque_blob::unwrap(b"CBW2\0\x14").is_err());
    let mut b = b"CBW2\0\x13".to_vec();
    b.extend_from_slice(&[0u8; 19]);
    assert!(opaque_blob::unwrap(&b).is_err());
}

#[test]
fn win_uti_examples_match() {
    let m = manifest();
    let ex = &m["win_uti_examples"];
    let d = |kind, source, id, tymed, lindex, name: &str| WinFormatDescriptor {
        kind,
        source,
        status: WinEntryStatus::Ok,
        flags: 0,
        format_id: id,
        tymed,
        aspect: 1,
        lindex,
        name: name.into(),
    };
    assert_eq!(ex["HTML Format"].as_str().unwrap(), d(WinFormatKind::Registered, WinFormatSource::Clipboard, 0, 1, -1, "HTML Format").to_uti());
    assert_eq!(ex["CF_UNICODETEXT"].as_str().unwrap(), d(WinFormatKind::Standard, WinFormatSource::Clipboard, 13, 1, -1, "CF_UNICODETEXT").to_uti());
    assert_eq!(
        ex["FileContents ole lindex 0 istream"].as_str().unwrap(),
        d(WinFormatKind::Registered, WinFormatSource::Ole, 0, 4, 0, "FileContents").to_uti()
    );
}

#[test]
fn cf_html_reference_matches_restore_builder() {
    let m = manifest();
    let r = &m["cf_html_reference"];
    let want = base64::engine::general_purpose::STANDARD.decode(r["b64"].as_str().unwrap()).unwrap();
    assert_eq!(clipboard_windows::clip::restore_cfhtml::from_fragment(r["fragment"].as_str().unwrap().as_bytes()), want);
}

#[test]
fn status_json_ignores_unknown_keys_and_round_trips() {
    let s = status_json_parse(
        r#"{"mode":"wireless","extra":{"a":[1,2]},"pcName":"PC é","protocol":2,"capabilities":["send",3],"formats":false,"paired":true}"#.as_bytes(),
    )
    .unwrap();
    assert_eq!(s.mode, "wireless");
    assert_eq!(s.pc_name, "PC é");
    assert_eq!(s.capabilities, vec!["send".to_string()]);
    assert!(s.paired);
    let again = status_json_parse(&status_json_serialize(&s)).unwrap();
    assert_eq!(again, s);
    assert_eq!(status_json_parse(b"{nope").unwrap_err().code(), Some(ErrorCode::BadFrame));
}

#[test]
fn hello_hashes_token() {
    let v = vectors().into_iter().find(|v| v["name"] == "hello_with_token").unwrap();
    assert_eq!(v["frames"][0]["hello"]["token_hash_hex"].as_str().unwrap(), hex(&Hello::hash_token(Some("test-token-not-secret"))));
    assert_eq!(Hello::hash_token(None), [0u8; 32]);
}

#[test]
fn error_message_is_cut_at_utf8_boundary() {
    let p = ErrorFrame::new(ErrorCode::Internal, &"é".repeat(400)).encode();
    assert_eq!(p.len(), 2 + 512);
    let long3 = ErrorFrame::new(ErrorCode::Internal, &format!("a{}", "€".repeat(300))).encode();
    assert!(long3.len() <= 514);
    assert_eq!(ErrorFrame::decode(&long3).unwrap().message, format!("a{}", "€".repeat(170)));
}

#[test]
fn descriptor_rejects_what_protocol_forbids() {
    // tymed 2/0/3/128, empty registered name, NUL, invalid UTF-8
    let base = WinFormatDescriptor {
        kind: WinFormatKind::Registered,
        source: WinFormatSource::Clipboard,
        status: WinEntryStatus::Ok,
        flags: 0,
        format_id: 0xC001,
        tymed: 1,
        aspect: 1,
        lindex: -1,
        name: "X".into(),
    };
    for t in [0u32, 2, 3, 128] {
        let mut b = base.encode();
        b[8..12].copy_from_slice(&t.to_be_bytes());
        assert!(WinFormatDescriptor::decode(&b).is_err());
    }
    let mut empty = base.clone();
    empty.name.clear();
    assert!(WinFormatDescriptor::decode(&empty.encode()).is_err());
    let mut b = base.encode();
    b.truncate(20);
    b.extend_from_slice(&[0x43, 0x46, 0xFF]);
    assert!(WinFormatDescriptor::decode(&b).is_err());
    // ERROR and STATUS_REPLY payloads must be UTF-8
    assert!(ErrorFrame::decode(&[0x00, 0x03, 0xC3, 0x28]).is_err());
}
