//! Selector parsing and resolution, and their exit codes, through the public API.

use bluetooth::a2dp::engine::selector::Selector;
use bluetooth::a2dp::engine::Error;
use bluetooth::a2dp::exit::ExitCode;
use bluetooth::a2dp::model::{BtAddr, DeviceRecord};

fn dev(id: &str, name: &str, addr: &str) -> DeviceRecord {
    DeviceRecord {
        id: id.into(),
        name: name.into(),
        address: BtAddr::parse(addr),
        paired: true,
        connected: false,
        a2dp: true,
    }
}

fn devices() -> Vec<DeviceRecord> {
    vec![
        dev("BTHENUM\\A", "Pixel 8", "AA:BB:CC:DD:EE:01"),
        dev("BTHENUM\\B", "Pixel 8 Pro", "AA:BB:CC:DD:EE:02"),
        dev("BTHENUM\\C", "Galaxy S24", "AA:BB:CC:DD:EE:03"),
    ]
}

#[test]
fn address_and_id_resolution() {
    let devs = devices();
    assert_eq!(
        Selector::parse("AA:BB:CC:DD:EE:02")
            .unwrap()
            .resolve(&devs)
            .unwrap()
            .name,
        "Pixel 8 Pro"
    );
    assert_eq!(
        Selector::parse("id:bthenum\\c")
            .unwrap()
            .resolve(&devs)
            .unwrap()
            .name,
        "Galaxy S24"
    );
}

#[test]
fn unique_name_substring_resolves() {
    let devs = devices();
    let rec = Selector::parse("name:galaxy")
        .unwrap()
        .resolve(&devs)
        .unwrap();
    assert_eq!(rec.id, "BTHENUM\\C");
}

#[test]
fn ambiguous_name_maps_to_exit_3() {
    let devs = devices();
    let err = Selector::parse("name:pixel")
        .unwrap()
        .resolve(&devs)
        .unwrap_err();
    assert!(matches!(err, Error::AmbiguousSelector(_)));
    assert_eq!(err.exit_code(), ExitCode::NotFoundOrNotOwned);
}

#[test]
fn not_found_maps_to_exit_3() {
    let devs = devices();
    let err = Selector::parse("00:00:00:00:00:00")
        .unwrap()
        .resolve(&devs)
        .unwrap_err();
    assert_eq!(err.exit_code(), ExitCode::NotFoundOrNotOwned);
}

#[test]
fn bad_selector_maps_to_exit_2() {
    let err = Selector::parse("not-an-address").unwrap_err();
    assert!(matches!(err, Error::BadSelector(_)));
    assert_eq!(err.exit_code(), ExitCode::BadArgs);
}

#[test]
fn pick_phone_prefers_saved_then_connected_iphone() {
    use bluetooth::a2dp::engine::selector::pick_phone;
    let mut devs = devices();
    assert!(pick_phone(&[], None).is_none());
    // no iPhone, none connected: the first listed
    assert_eq!(pick_phone(&devs, None).unwrap().id, "BTHENUM\\A");
    devs[2].connected = true;
    assert_eq!(pick_phone(&devs, None).unwrap().id, "BTHENUM\\C");
    devs.push(dev("BTHENUM\\D", "Sam's iPhone", "AA:BB:CC:DD:EE:04"));
    assert_eq!(pick_phone(&devs, None).unwrap().id, "BTHENUM\\D");
    devs.push(dev("BTHENUM\\E", "Work iPhone", "AA:BB:CC:DD:EE:05"));
    devs[4].connected = true;
    assert_eq!(pick_phone(&devs, None).unwrap().id, "BTHENUM\\E");
    // the saved choice wins while it is listed (ids compare case-insensitively)
    assert_eq!(pick_phone(&devs, Some("bthenum\\b")).unwrap().id, "BTHENUM\\B");
    assert_eq!(pick_phone(&devs, Some("gone")).unwrap().id, "BTHENUM\\E");
}
