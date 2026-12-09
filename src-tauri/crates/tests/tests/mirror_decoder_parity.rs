//! Every recording decodes with no error through CUVID + NVDEC, h264-params + NVDEC and
//! h264-params + D3D11, with identical pictures. Skips without NVIDIA or the recordings.

use screen_mirror_windows::options::Options;
use std::path::PathBuf;

fn captures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(r"..\..\..\..\screen-mirror\testdata\captures")
}

#[test]
fn recordings_decode_identically_on_every_path() {
    if gpu_nvidia::nvdec::load().is_err() {
        eprintln!("skipped: no NVIDIA driver");
        return;
    }
    let mut ran = 0;
    for f in ["live17.vrec", "live18.vrec", "live19.csrec", "live20.csrec"] {
        let p = captures().join(f);
        if !p.exists() {
            eprintln!("skipped {f}: not found");
            continue;
        }
        let o = Options::default();
        match tetherly_tests::mirror::selftest::decoder_parity(&o, &p) {
            Ok(line) => eprintln!("{line}"),
            Err(line) => panic!("{line}"),
        }
        ran += 1;
    }
    eprintln!("{ran} recordings compared");
}

/// A refusal mid-stream (a slice NAL with forbidden_zero_bit set) switches the run to the CUVID
/// parser and, from Direct3D 11, to NVDEC, and the run keeps decoding to the end.
#[test]
fn refusal_falls_back_for_the_rest_of_the_run() {
    use screen_mirror_windows::options::{DecoderBackend, H264Parser};
    if gpu_nvidia::nvdec::load().is_err() {
        eprintln!("skipped: no NVIDIA driver");
        return;
    }
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(r"data\camera\1080p60_4slice_aud.h264");
    let Ok(data) = std::fs::read(&src) else {
        eprintln!("skipped: {} not found", src.display());
        return;
    };
    // Keep 120 access units, then poison a slice NAL of the 60th.
    let aus = screen_mirror_windows::ingest::replay::index_access_units(&data);
    assert!(aus.len() > 120);
    let mut es = data[..aus[120].start].to_vec();
    let au = aus[60];
    let mut p = au.start;
    loop {
        p = screen_mirror_windows::nal::find_start_code(&es, p, au.end);
        assert!(p < au.end, "no slice in the access unit");
        let t = es[p + 3] & 0x1F;
        if t == 1 || t == 5 {
            es[p + 3] |= 0x80;
            break;
        }
        p += 3;
    }
    let path = std::env::temp_dir().join(format!("sm-fallback-{}.h264", std::process::id()));
    std::fs::write(&path, &es).unwrap();
    let o = Options::default();
    for d in [DecoderBackend::Vendor, DecoderBackend::D3d11] {
        let r = tetherly_tests::mirror::selftest::decode_checksums(&o, &path, H264Parser::Own, d).unwrap();
        eprintln!(
            "{}: {} pictures, own {}, fallbacks {}, decode errors {}, status errors {}, d3d11 at the end {}",
            r.name,
            r.checksums.len(),
            r.own_pictures,
            r.parser_fallbacks,
            r.decode_errors,
            r.status_errors,
            r.d3d11
        );
        assert_eq!(r.parser_fallbacks, 1);
        assert_eq!(r.own_pictures, 60);
        assert!(!r.d3d11);
        assert!(
            r.cuda_used,
            "the fallback to NVDEC takes the shared CUDA context"
        );
        assert!(
            r.checksums.len() >= 110,
            "decoding went on after the switch"
        );
    }
    let _ = std::fs::remove_file(&path);
}
