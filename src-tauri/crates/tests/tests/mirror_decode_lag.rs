//! A presenter that falls behind: what it shows matches the unlagged decode, the rest is
//! dropped and the stream recovers. Skips without NVIDIA or the recording.

use screen_mirror_windows::options::{DecoderBackend, H264Parser, Options, PresentThread};
use std::path::PathBuf;

fn recording() -> Option<PathBuf> {
    if gpu_nvidia::nvdec::load().is_err() {
        eprintln!("skipped: no NVIDIA driver");
        return None;
    }
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(r"..\..\..\..\screen-mirror\testdata\captures\live20.csrec");
    if !p.exists() {
        eprintln!("skipped: {} not found", p.display());
        return None;
    }
    Some(p)
}

fn options() -> Options {
    Options::default()
}

const THREADS: [PresentThread; 2] = [PresentThread::Separate, PresentThread::Inline];

#[test]
fn lagging_presenter_never_shows_a_wrong_picture_nvdec() {
    let Some(p) = recording() else { return };
    let mut failed = Vec::new();
    for parser in [H264Parser::Own, H264Parser::BuiltIn] {
        for thread in THREADS {
            match tetherly_tests::mirror::selftest::decoder_lag_check(
                &options(),
                &p,
                parser,
                DecoderBackend::Vendor,
                thread,
                true,
                u64::MAX,
            ) {
                Ok(d) => eprintln!("{d}"),
                Err(e) => failed.push(e),
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// D3D11 checks each slice's tag under the decoder's lock: reused slices are skipped.
#[test]
fn lagging_presenter_never_shows_a_wrong_picture_d3d11() {
    let Some(p) = recording() else { return };
    let mut failed = Vec::new();
    for thread in THREADS {
        match tetherly_tests::mirror::selftest::decoder_lag_check(
            &options(),
            &p,
            H264Parser::Own,
            DecoderBackend::D3d11,
            thread,
            true,
            u64::MAX,
        ) {
            Ok(d) => eprintln!("{d}"),
            Err(e) if e.contains("Direct3D 11 video decode:") => eprintln!("skipped: {e}"),
            Err(e) => failed.push(e),
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

/// Same scenarios with the NVDEC surface check off: with a separate present thread pictures
/// differ. `cargo test -p tetherly-tests --features mirror --test mirror_decode_lag -- --ignored`
#[test]
#[ignore]
fn without_the_surface_check_pictures_differ() {
    let Some(p) = recording() else { return };
    for parser in [H264Parser::Own, H264Parser::BuiltIn] {
        for thread in THREADS {
            let r = tetherly_tests::mirror::selftest::decoder_lag_check(
                &options(),
                &p,
                parser,
                DecoderBackend::Vendor,
                thread,
                false,
                u64::MAX,
            );
            eprintln!("{r:?}");
            match thread {
                PresentThread::Separate => assert!(
                    matches!(&r, Err(e) if e.contains("differ from the unlagged decode")),
                    "{r:?}"
                ),
                PresentThread::Inline => assert!(r.is_ok(), "{r:?}"),
            }
        }
    }
}

/// The self-test row: own parser, NVDEC, separate present thread, 240 pictures per scenario.
#[test]
fn self_test_row_on_live18() {
    let Some(p) = recording() else { return };
    let p = p.with_file_name("live18.vrec");
    if !p.exists() {
        eprintln!("skipped: {} not found", p.display());
        return;
    }
    let r = tetherly_tests::mirror::selftest::decoder_lag_check(
        &options(),
        &p,
        H264Parser::Own,
        DecoderBackend::Vendor,
        PresentThread::Separate,
        true,
        240,
    );
    eprintln!("{r:?}");
    assert!(r.is_ok());
}
