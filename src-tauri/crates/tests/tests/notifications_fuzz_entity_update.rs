//! The AMS Entity Update / Remote Command parsers and the state model never
//! panic on arbitrary bytes. A property test rather than a cargo-fuzz target, so it runs
//! with `cargo test`.

use media_ios::ams::{model, parser};
use proptest::prelude::*;

fn fuzz_one(data: &[u8]) {
    let now = std::time::Instant::now();
    let _ = parser::parse_supported_commands(data);
    let _ = parser::decode_text(data, true);
    if let Ok(upd) = parser::parse_entity_update(data) {
        let mut state = model::MediaState::default();
        let ch = state.apply(&upd, now);
        let _ = ch.names().count();
        let gen = state
            .generation(upd.entity_id, upd.attribute_id)
            .unwrap_or(0);
        let _ = state.apply_readback(upd.entity_id, upd.attribute_id, gen, upd.value, now);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]
    #[test]
    fn fuzz_entity_update(data in proptest::collection::vec(any::<u8>(), 0..600)) {
        fuzz_one(&data);
    }
}
