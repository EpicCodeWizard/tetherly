//! Hardware tests: they need a radio and a paired A2DP source, so they are `#[ignore]`d.
//! Run with `cargo test -p tetherly-tests --features speaker --test speaker_hardware -- --ignored`.
#![cfg(windows)]

// needs the `speaker-winrt` feature of `bluetooth` (on with `speaker`)
use bluetooth::a2dp::engine::{discovery, radio};

#[test]
#[ignore = "requires a Bluetooth radio"]
fn enumerate_a2dp_devices_runs() {
    let devices = discovery::enumerate_a2dp().expect("enumeration should not error with a radio");
    println!("found {} A2DP-source device(s):", devices.len());
    for d in &devices {
        println!(
            "  {} [{}] paired={} connected={} id={}",
            d.name,
            d.address_display(),
            d.paired,
            d.connected,
            d.id
        );
    }
}

#[test]
#[ignore = "requires a Bluetooth radio"]
fn radio_state_is_readable() {
    let s = radio::state().expect("radio state should be readable");
    println!("radio state: {s}");
}

/// The PC opens the stream (an iPhone never opens it to a PC itself); afterwards the phone lists
/// this PC as its audio output.
#[test]
#[ignore = "requires a paired A2DP phone in range and unlocked"]
fn pc_opened_stream_opens() {
    use bluetooth::a2dp::engine::selector::pick_phone;
    use bluetooth::a2dp::engine::state::Notice;
    use bluetooth::a2dp::engine::supervisor::{Supervisor, SupervisorConfig};
    use bluetooth::com::Apartment;
    use crossbeam_channel::bounded;
    use std::time::Duration;

    let _mta = Apartment::mta().expect("MTA");
    let mut sup = Supervisor::new(SupervisorConfig {
        watch_devices: true,
        open_on_start: true,
        open_on_connect: true,
        open_timeout: Some(Duration::from_secs(20)),
        ..SupervisorConfig::default()
    })
    .expect("supervisor");

    let devs = discovery::enumerate_a2dp().expect("enumerate");
    let phone = pick_phone(&devs, None).expect("pair a phone first").clone();

    let opened = std::rc::Rc::new(std::cell::Cell::new(false));
    let opened2 = opened.clone();
    let mut emit = move |name: &str, n: &Notice| {
        println!("{name}: {n:?}");
        if matches!(n, Notice::Opened) {
            opened2.set(true);
        }
    };
    sup.enable_listen(&phone, &mut emit).expect("listen");

    // keep it up 15 s to hear audio from the phone
    let (stop_tx, stop_rx) = bounded::<()>(1);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(15));
        let _ = stop_tx.send(());
    });
    sup.run(&stop_rx, &mut emit);
    assert!(opened.get(), "the stream did not open");
}
