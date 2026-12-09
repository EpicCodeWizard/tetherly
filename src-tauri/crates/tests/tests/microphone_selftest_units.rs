// The --self-test unit checks, plist bytes, device choice and CLI parsing.
#[test]
fn self_test_units_pass() {
    let (pass, fail) = tetherly_tests::microphone::selftest::run_unit_tests();
    assert_eq!(fail, 0);
    assert_eq!(pass, 13);
}

#[test]
fn plist_request_is_byte_identical_to_cpp() {
    // what the C++ plist::Writer emits for ListDevices
    let want = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>MessageType</key><string>ListDevices</string><key>ClientVersionString</key><string>continuitymicrophone-1.0</string><key>ProgName</key><string>continuitymicrophone</string><key>kLibUSBMuxVersion</key><integer>3</integer></dict></plist>\n";
    assert_eq!(microphone_windows::usbmux::CLIENT.request("ListDevices", &[]), want);
}

#[test]
fn usbmux_device_list_parses() {
    let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>DeviceList</key><array><dict><key>DeviceID</key><integer>3</integer><key>MessageType</key><string>Attached</string><key>Properties</key><dict><key>ConnectionType</key><string>USB</string><key>DeviceID</key><integer>3</integer><key>LocationID</key><integer>0</integer><key>ProductID</key><integer>4776</integer><key>SerialNumber</key><string>00008110-0000000000000001</string></dict></dict><dict><key>DeviceID</key><integer>9</integer><key>Properties</key><dict><key>ConnectionType</key><string>Network</string><key>SerialNumber</key><string>net-one</string></dict></dict></array></dict></plist>"#;
    let root = microphone_windows::plist::parse(xml).unwrap();
    let list = root.get("DeviceList").and_then(|l| l.as_array()).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(
        list[0]
            .get("Properties")
            .unwrap()
            .get_string("SerialNumber"),
        Some("00008110-0000000000000001")
    );
    assert_eq!(
        list[0]
            .get("Properties")
            .unwrap()
            .get_int("ProductID"),
        Some(4776)
    );
}

#[test]
fn choose_device_is_usb_only() {
    use microphone_windows::usbmux::{CLIENT, Device};
    let choose_device = |d: &[Device], u: &str, i: &mut Vec<String>| CLIENT.choose_device(d, u, Some(i));
    let usb = Device {
        device_id: 3,
        udid: "a".into(),
        connection_type: "USB".into(),
        ..Default::default()
    };
    let net = Device {
        device_id: 9,
        udid: "b".into(),
        connection_type: "Network".into(),
        ..Default::default()
    };
    let mut ign = Vec::new();
    assert_eq!(
        choose_device(&[usb.clone(), net.clone()], "", &mut ign)
            .unwrap()
            .device_id,
        3
    );
    assert_eq!(ign.len(), 1);
    assert!(
        choose_device(std::slice::from_ref(&net), "b", &mut ign)
            .unwrap_err()
            .contains("not USB")
    );
    assert!(
        choose_device(&[net], "", &mut ign)
            .unwrap_err()
            .contains("network-attached")
    );
}

#[test]
fn cli_flags_parse() {
    use clap::Parser;
    use microphone_windows::options::{Cli, Options};
    let cli = Cli::try_parse_from([
        "microphone",
        "--mics",
        "hw",
        "--synthetic",
        "--synthetic-format",
        "s24",
        "--synthetic-drift-ppm",
        "-50",
        "--no-boost",
        "--usbip-port",
        "4000",
    ])
    .unwrap();
    let o = Options::from_cli(&cli).unwrap();
    assert!(o.no_sw && !o.no_hw && o.synthetic && o.syn_format == 3 && o.syn_drift_ppm == -50.0);
    assert!(!o.mmcss && !o.amds_boost && o.usbip_port == 4000);
    assert_eq!(o.name_override, "iPhone-Sim");
    let cli =
        Cli::try_parse_from(["microphone", "--synthetic", "--synthetic-frames", "5000"]).unwrap();
    assert!(Options::from_cli(&cli).is_err());
    assert!(Cli::try_parse_from(["microphone", "install", "--ds-only"]).is_ok());
}
