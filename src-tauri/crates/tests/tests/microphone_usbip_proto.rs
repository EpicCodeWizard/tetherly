// USB/IP and UAC bytes against the C++ reference: data/microphone/usbip_cpp_dump.txt is what
// `usbip_ref dump` (microphone-windows native/cpp_ref, no longer built) printed.
use microphone_windows::usbip::{self, Device, Identity, wire};

fn hex(v: &[u8]) -> String {
    v.iter().map(|b| format!("{b:02X}")).collect()
}

/// The text `usbip_ref dump` prints.
fn rust_dump() -> String {
    let serial = usbip::serial_for("00008110-0000000000000001");
    let mut d = Device::new(&Identity {
        product: "Test Phone".into(),
        serial: serial.clone(),
    });
    let mut s = String::new();
    s += &format!("device {}\n", hex(d.device_descriptor()));
    s += &format!("config {}\n", hex(d.config_descriptor()));
    let mut input = Vec::new();
    for i in 0..6u8 {
        if d.control(&[0x80, 6, i, 3, 0x09, 0x04, 255, 0], &[], &mut input) {
            s += &format!("string{i} {}\n", hex(&input));
        } else {
            s += &format!("string{i} stall\n");
        }
    }
    s += &format!("record {}\n", hex(&wire::device_record()));
    s += &format!(
        "serial {serial}\nserial_a {}\nserial_empty {}\n",
        usbip::serial_for("a"),
        usbip::serial_for("")
    );
    let reqs: [[u8; 11]; 20] = [
        [0x80, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0],
        [0x00, 9, 1, 0, 0, 0, 0, 0, 0, 0, 0],
        [0x80, 8, 0, 0, 0, 0, 1, 0, 0, 0, 0],
        [0x01, 11, 1, 0, 1, 0, 0, 0, 0, 0, 0],
        [0x81, 10, 0, 0, 1, 0, 1, 0, 0, 0, 0],
        [0x01, 11, 2, 0, 1, 0, 0, 0, 0, 0, 0],
        [0x22, 1, 0, 1, 0x81, 0, 3, 0, 0x80, 0xBB, 0],
        [0xA2, 0x81, 0, 1, 0x81, 0, 3, 0, 0, 0, 0],
        [0xA2, 0x84, 0, 1, 0x81, 0, 3, 0, 0, 0, 0],
        [0xA1, 0x81, 0, 2, 0, 3, 2, 0, 0, 0, 0],
        [0xA1, 0x82, 0, 2, 0, 3, 2, 0, 0, 0, 0],
        [0xA1, 0x83, 0, 2, 0, 3, 2, 0, 0, 0, 0],
        [0xA1, 0x84, 0, 2, 0, 3, 2, 0, 0, 0, 0],
        [0x21, 0x01, 0, 2, 0, 3, 2, 0, 0x00, 0xFA, 0],
        [0xA1, 0x81, 0, 2, 0, 3, 2, 0, 0, 0, 0],
        [0x21, 0x01, 0, 1, 0, 3, 1, 0, 1, 0, 0],
        [0xA1, 0x81, 0, 1, 0, 3, 1, 0, 0, 0, 0],
        [0x80, 6, 0, 6, 0, 0, 10, 0, 0, 0, 0],
        [0x80, 6, 0, 2, 0, 0, 9, 0, 0, 0, 0],
        [0x40, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    ];
    for r in &reqs {
        let out_len = if r[0] & 0x80 != 0 {
            0
        } else {
            (r[6] as usize) | (r[7] as usize) << 8
        };
        let ok = d.control(&r[..8], &r[8..8 + out_len], &mut input);
        s += &format!(
            "ctl {} -> {} {} gain {:.6}\n",
            hex(&r[..8]),
            if ok { "ok" } else { "stall" },
            hex(&input),
            d.gain()
        );
    }
    s
}

#[test]
fn descriptors_and_control_match_cpp_capture() {
    let want = include_str!("../data/microphone/usbip_cpp_dump.txt");
    let got = rust_dump();
    for (i, (g, w)) in got.lines().zip(want.lines()).enumerate() {
        assert_eq!(g, w, "line {i}");
    }
    assert_eq!(got.lines().count(), want.lines().count());
}

#[test]
fn devlist_reply_bytes() {
    let r = wire::devlist_reply();
    assert_eq!(r.len(), 12 + 312 + 8);
    assert_eq!(&r[..12], &[0x01, 0x11, 0x00, 0x05, 0, 0, 0, 0, 0, 0, 0, 1]);
    assert_eq!(&r[12..12 + 312], &wire::device_record()[..]);
    assert_eq!(&r[324..], &[1, 1, 0, 0, 1, 2, 0, 0]);
}

#[test]
fn import_reply_bytes() {
    let mut busid = [0u8; 32];
    busid[..3].copy_from_slice(b"1-1");
    let r = wire::import_reply(&busid);
    assert_eq!(&r[..8], &[0x01, 0x11, 0x00, 0x03, 0, 0, 0, 0]);
    assert_eq!(r.len(), 8 + 312);
    busid[2] = b'2';
    assert_eq!(
        wire::import_reply(&busid),
        vec![0x01, 0x11, 0x00, 0x03, 0, 0, 0, 1]
    );
}

#[test]
fn ret_submit_and_unlink_bytes() {
    let mut desc = vec![0u8; 3 * 16];
    for i in 0..3u32 {
        wire::put32(&mut desc[i as usize * 16..], i * 96);
        wire::put32(
            &mut desc[i as usize * 16 + 4..],
            if i == 2 { 50 } else { 200 },
        );
    }
    // capped at 1 ms (96 bytes), whole frames
    assert_eq!(wire::complete_iso_descriptors(&mut desc, 3), 48 + 48 + 25);
    assert_eq!(wire::get32(&desc[8..]), 96);
    assert_eq!(wire::get32(&desc[16 + 8..]), 96);
    assert_eq!(wire::get32(&desc[32 + 8..]), 50);
    assert_eq!(wire::get32(&desc[32 + 12..]), 0);
    let m = wire::ret_submit(0x1234, 0, 4, &[1, 2, 3, 4], 0x7FF, 3, &desc);
    let mut want = vec![0u8; 48];
    want[3] = 3;
    want[6] = 0x12;
    want[7] = 0x34;
    want[27] = 4;
    want[30] = 0x07;
    want[31] = 0xFF;
    want[35] = 3;
    want.extend_from_slice(&[1, 2, 3, 4]);
    want.extend_from_slice(&desc);
    assert_eq!(m, want);
    let stall = wire::ret_submit(5, wire::EPIPE, 0, &[], 0, 0, &[]);
    assert_eq!(&stall[20..24], &[0xFF, 0xFF, 0xFF, 0xE0]);
    let u = wire::ret_unlink(9, wire::ECONNRESET);
    assert_eq!(&u[..8], &[0, 0, 0, 4, 0, 0, 0, 9]);
    assert_eq!(&u[20..24], &[0xFF, 0xFF, 0xFF, 0x98]);
}

#[test]
fn usbip_port_output_parsing() {
    let out = "Imported USB devices\n====================\nPort 01: <Device in Use> at Full Speed(12Mbps)\n       unknown vendor : unknown product (1209:0001)\n       1-1 -> usbip://127.0.0.1:3241/1-1\nPort 02: <Device in Use> at High Speed(480Mbps)\n       2-6 -> usbip://172.20.0.1:3240/2-6\n";
    assert_eq!(usbip::port_for(out, 3241), Some(1));
    assert_eq!(usbip::port_for(out, 3240), None);
}

fn uac2() -> Device {
    Device::with_class(
        &Identity {
            product: "Test Phone".into(),
            serial: usbip::serial_for("x"),
        },
        usbip::UsbClass::Uac2,
    )
}

#[test]
fn uac2_descriptors_are_well_formed() {
    let d = uac2();
    let dev = d.device_descriptor();
    assert_eq!((dev[0], dev[1], dev[2], dev[3]), (18, 1, 0x00, 0x02));
    assert_eq!(
        (dev[4], dev[5], dev[6]),
        (0xEF, 0x02, 0x01),
        "IAD device class"
    );
    let c = d.config_descriptor();
    assert_eq!(c[2] as usize | (c[3] as usize) << 8, c.len());
    let mut i = 0;
    let mut kinds = Vec::new();
    while i < c.len() {
        assert!(c[i] >= 2 && i + c[i] as usize <= c.len());
        kinds.push((c[i + 1], if c[i + 1] == 0x24 { c[i + 2] } else { 0 }, i));
        i += c[i] as usize;
    }
    let header = kinds.iter().find(|k| k.0 == 0x24 && k.1 == 1).unwrap().2;
    assert_eq!(&c[header + 3..header + 5], &[0x00, 0x02], "bcdADC 2.0");
    let total = c[header + 6] as usize | (c[header + 7] as usize) << 8;
    let ac_end = kinds.iter().find(|k| k.0 == 4 && k.2 > header).unwrap().2;
    assert_eq!(total, ac_end - header, "AC wTotalLength");
    assert!(kinds.iter().any(|k| k.0 == 0x0B), "interface association");
    assert!(
        kinds.iter().any(|k| k.0 == 0x24 && k.1 == 0x0A),
        "clock source"
    );
    // high speed, every microframe, room for 7 frames
    let ep = kinds.iter().find(|k| k.0 == 5).unwrap().2;
    assert_eq!(
        (c[ep + 2], c[ep + 3], c[ep + 4], c[ep + 6]),
        (0x81, 0x05, 14, 1)
    );
}

#[test]
fn uac2_control_requests() {
    let mut d = uac2();
    let mut input = Vec::new();
    // a high-speed device answers the device qualifier
    assert!(
        d.control(&[0x80, 6, 0, 6, 0, 0, 10, 0], &[], &mut input)
            && input.len() == 10
            && input[1] == 6
    );
    assert!(d.control(&[0xA1, 1, 0, 1, 0, 0x10, 4, 0], &[], &mut input));
    assert_eq!(u32::from_le_bytes(input[..4].try_into().unwrap()), 48000);
    assert!(
        d.control(&[0xA1, 2, 0, 1, 0, 0x10, 2, 0], &[], &mut input) && input == [1, 0],
        "subrange count first"
    );
    assert!(d.control(&[0xA1, 2, 0, 1, 0, 0x10, 14, 0], &[], &mut input) && input.len() == 14);
    assert!(d.control(&[0xA1, 1, 0, 2, 0, 0x10, 1, 0], &[], &mut input) && input == [1]);
    assert!(d.control(
        &[0x21, 1, 0, 1, 0, 0x10, 4, 0],
        &48000u32.to_le_bytes(),
        &mut input
    ));
    assert!(
        !d.control(
            &[0x21, 1, 0, 1, 0, 0x10, 4, 0],
            &44100u32.to_le_bytes(),
            &mut input
        ),
        "fixed clock"
    );
    assert!(d.control(&[0xA1, 2, 0, 2, 0, 3, 8, 0], &[], &mut input) && input.len() == 8);
    assert_eq!(i16::from_le_bytes([input[2], input[3]]), -60 * 256);
    assert!(
        d.control(&[0x21, 1, 0, 2, 0, 3, 2, 0], &[0x00, 0xFA], &mut input)
            && d.gain() > 0.49
            && d.gain() < 0.51
    );
    assert!(d.control(&[0xA1, 1, 0, 2, 0, 3, 2, 0], &[], &mut input) && input == [0x00, 0xFA]);
    assert!(d.control(&[0x21, 1, 0, 1, 0, 3, 1, 0], &[1], &mut input) && d.gain() == 0.0);
    assert!(!d.control(&[0xA1, 0x82, 0, 2, 0, 3, 2, 0], &[], &mut input));
    assert!(
        d.control(&[0x80, 6, 5, 3, 0x09, 0x04, 255, 0], &[], &mut input)
            && input.len() == 2 + 17 * 2
    );
}

#[test]
fn uac2_record_is_high_speed() {
    let r = wire::device_record_for(usbip::UsbClass::Uac2);
    assert_eq!(wire::get32(&r[296..]), 3);
    let l = wire::devlist_reply_for(usbip::UsbClass::Uac2);
    assert_eq!(&l[l.len() - 8..], &[1, 1, 0x20, 0, 1, 2, 0x20, 0]);
    assert_eq!(
        wire::device_record(),
        wire::device_record_for(usbip::UsbClass::Uac1)
    );
    assert_eq!(
        usbip::endpoint_name("P", usbip::UsbClass::Uac1),
        "P Microphone (Tether)"
    );
    assert_eq!(
        usbip::endpoint_name("P", usbip::UsbClass::Uac2),
        "Microphone (P Tether)"
    );
}
