//! `fill_dxva` must list the same reference frames as the CUVID dpb of the same picture (a
//! post-marking list breaks from the third picture on). No GPU needed.

use common::Unit;
use tetherly_tests::h264::common;
use h264_config::{DxvaPicParamsH264, DxvaQmatrixH264, DxvaSliceH264Short, MAX_SLICES, Parser, Picture};

/// The NVDEC parameters for `p`, as the decoders build them.
fn cuvid(p: &h264_config::Picture) -> Box<gpu_nvidia::cuvid::CuvidPicParams> {
    let mut c = Box::<gpu_nvidia::cuvid::CuvidPicParams>::default();
    gpu_nvidia::cuvid::fill(&mut c, p);
    c
}

type RefKey = (i32, i32, bool, bool, [i32; 2]);

fn dxva_refs(p: &Picture) -> Vec<RefKey> {
    let mut pp = DxvaPicParamsH264::default();
    let mut qm = DxvaQmatrixH264::default();
    let mut sl = [DxvaSliceH264Short::default(); MAX_SLICES];
    p.fill_dxva(1, &mut pp, &mut qm, &mut sl).expect("slices fit");
    let mut v = Vec::new();
    for k in 0..16 {
        if (pp.UsedForReferenceFlags >> (2 * k)) & 3 == 0 {
            continue;
        }
        let nonex = pp.NonExistingFrameFlags & (1 << k) != 0;
        let e = pp.RefFrameList[k];
        let idx = if nonex { -1 } else { (e & 0x7F) as i32 };
        v.push((idx, pp.FrameNumList[k] as i32, e & 0x80 != 0, nonex, pp.FieldOrderCntList[k]));
    }
    v.sort();
    v
}

fn cuvid_refs(p: &Picture) -> Vec<RefKey> {
    let mut v: Vec<RefKey> = cuvid(p)
        .h264
        .dpb
        .iter()
        .filter(|e| e.used_for_reference != 0)
        .map(|e| (if e.not_existing != 0 { -1 } else { e.PicIdx }, e.FrameIdx, e.is_long_term != 0, e.not_existing != 0, e.FieldOrderCnt))
        .collect();
    v.sort();
    v
}

#[test]
fn dxva_reference_lists_match_the_cuvid_dpb() {
    let streams = common::all_streams();
    assert!(!streams.is_empty(), "no test streams found");
    for (name, units) in streams {
        let mut parser = Parser::new();
        let (mut pics, mut with_refs) = (0usize, 0usize);
        for u in &units {
            let annexb = match u {
                Unit::Params(p) => {
                    parser.put_params(p).expect("params");
                    continue;
                }
                Unit::Picture(a) => a.clone(),
                Unit::PictureAvcc(s) => common::avcc_to_annexb(s).unwrap(),
            };
            match parser.parse_annexb(&annexb) {
                Ok(Some(p)) => {
                    check(&name, pics, &p);
                    with_refs += (!cuvid_refs(&p).is_empty()) as usize;
                    pics += 1;
                }
                Ok(None) => {}
                Err(e) => panic!("{name}: picture {pics} refused: {e}"),
            }
        }
        eprintln!("{name}: {pics} pictures, {with_refs} with references, DXVA lists match");
        assert!(pics > 2, "{name}: too few pictures to exercise the sliding window");
    }
}

fn check(name: &str, k: usize, p: &Picture) {
    let d = dxva_refs(p);
    let c = cuvid_refs(p);
    assert_eq!(d, c, "{name}: picture {k}: DXVA reference frames differ from the CUVID dpb");
    let cur = p.info.curr_pic_idx;
    assert!(
        d.iter().all(|r| r.0 != cur),
        "{name}: picture {k}: the current surface {cur} is listed as its own reference"
    );
}
