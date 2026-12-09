//! AmsHub behaviour against the scripted fake transport.

use super::client::*;
use super::commands::CommandError;
use super::fake::{FakeTransport, Op, OpKind};
use super::model::LinkState;
use super::protocol::{att, RemoteCommand, REGISTER_PLAYER, REGISTER_QUEUE, REGISTER_TRACK};
use std::sync::Arc;
use std::time::Instant;

fn pdu(e: u8, a: u8, flags: u8, v: &[u8]) -> Vec<u8> {
    let mut p = vec![e, a, flags];
    p.extend_from_slice(v);
    p
}

fn hub_with(chars: Characteristics, cfg: HubConfig) -> (AmsHub, Arc<FakeTransport>) {
    let hub = AmsHub::new_manual(cfg);
    let fake = Arc::new(FakeTransport::new(chars));
    let epoch = hub.begin_connection();
    hub.attach(fake.clone(), None, epoch).unwrap();
    (hub, fake)
}

/// Ops except the attach-time Entity Attribute resync.
fn setup_ops(fake: &FakeTransport) -> Vec<Op> {
    fake.ops()
        .into_iter()
        .filter(|o| {
            !matches!(
                o,
                Op::Write(AmsChar::EntityAttribute, _, _) | Op::Read(AmsChar::EntityAttribute)
            )
        })
        .collect()
}

fn ready_hub() -> (AmsHub, Arc<FakeTransport>) {
    hub_with(Characteristics::all(), HubConfig::default())
}

fn eu(hub: &AmsHub, e: u8, a: u8, v: &str) {
    hub.on_notify(
        AmsChar::EntityUpdate,
        &pdu(e, a, 0, v.as_bytes()),
        Instant::now(),
    );
}

#[test]
fn setup_subscribes_eu_first_then_registers_in_order() {
    let (hub, fake) = ready_hub();
    assert_eq!(
        setup_ops(&fake),
        vec![
            Op::Enable(AmsChar::EntityUpdate),
            Op::Enable(AmsChar::RemoteCommand),
            Op::Write(
                AmsChar::EntityUpdate,
                REGISTER_PLAYER.to_vec(),
                WriteMode::WithResponse
            ),
            Op::Write(
                AmsChar::EntityUpdate,
                REGISTER_QUEUE.to_vec(),
                WriteMode::WithResponse
            ),
            Op::Write(
                AmsChar::EntityUpdate,
                REGISTER_TRACK.to_vec(),
                WriteMode::WithResponse
            ),
        ]
    );
    assert_eq!(hub.snapshot().link.state, LinkState::Ready);
}

#[test]
fn invalid_state_resubscribes_and_retries_once() {
    let hub = AmsHub::new_manual(HubConfig::default());
    let fake = Arc::new(FakeTransport::new(Characteristics::all()));
    fake.fail_next(
        OpKind::Write(AmsChar::EntityUpdate),
        GattError::Att(att::INVALID_STATE),
    );
    let epoch = hub.begin_connection();
    hub.attach(fake.clone(), None, epoch).unwrap();
    let ops = setup_ops(&fake);
    assert_eq!(
        ops[2],
        Op::Write(
            AmsChar::EntityUpdate,
            REGISTER_PLAYER.to_vec(),
            WriteMode::WithResponse
        )
    );
    assert_eq!(ops[3], Op::Enable(AmsChar::EntityUpdate));
    assert_eq!(
        ops[4],
        Op::Write(
            AmsChar::EntityUpdate,
            REGISTER_PLAYER.to_vec(),
            WriteMode::WithResponse
        )
    );
    assert_eq!(ops.len(), 7);
    assert_eq!(hub.metrics().att_invalid_state, 1);
    assert_eq!(hub.snapshot().link.state, LinkState::Ready);
}

#[test]
fn invalid_state_twice_fails_setup_without_breaking() {
    let hub = AmsHub::new_manual(HubConfig::default());
    let fake = Arc::new(FakeTransport::new(Characteristics::all()));
    for _ in 0..2 {
        fake.fail_next(
            OpKind::Write(AmsChar::EntityUpdate),
            GattError::Att(att::INVALID_STATE),
        );
    }
    let epoch = hub.begin_connection();
    assert_eq!(
        hub.attach(fake, None, epoch),
        Err(GattError::Att(att::INVALID_STATE))
    );
    assert_eq!(hub.snapshot().link.state, LinkState::NoMediaService);
    assert_eq!(
        hub.send(RemoteCommand::Play),
        Err(CommandError::NotConnected)
    );
}

#[test]
fn invalid_command_is_logged_and_counted() {
    let hub = AmsHub::new_manual(HubConfig::default());
    let fake = Arc::new(FakeTransport::new(Characteristics::all()));
    fake.fail_next(
        OpKind::Write(AmsChar::EntityUpdate),
        GattError::Att(att::INVALID_COMMAND),
    );
    let epoch = hub.begin_connection();
    hub.attach(fake, None, epoch).unwrap();
    assert_eq!(hub.metrics().att_invalid_command, 1);
}

#[test]
fn security_errors_surface_for_the_pairing_path() {
    for code in [
        att::INSUFFICIENT_AUTHENTICATION,
        att::INSUFFICIENT_ENCRYPTION,
    ] {
        let hub = AmsHub::new_manual(HubConfig::default());
        let fake = Arc::new(FakeTransport::new(Characteristics::all()));
        fake.fail_next(OpKind::Enable(AmsChar::EntityUpdate), GattError::Att(code));
        let epoch = hub.begin_connection();
        let err = hub.attach(fake, None, epoch).unwrap_err();
        assert!(err.is_security(), "{err}");
    }
}

#[test]
fn tolerates_missing_characteristics() {
    let mut chars = Characteristics::default();
    chars.entity_update.present = true;
    let (hub, fake) = hub_with(chars, HubConfig::default());
    assert_eq!(fake.ops().len(), 4); // enable EU + 3 registrations, no RC
    assert_eq!(
        hub.send(RemoteCommand::Play),
        Err(CommandError::Unsupported(RemoteCommand::Play))
    );
    // Truncated values cannot be read back without Entity Attribute.
    hub.on_notify(
        AmsChar::EntityUpdate,
        &pdu(2, 2, 1, b"Trunc"),
        Instant::now(),
    );
    hub.run_pending();
    assert_eq!(hub.snapshot().track.title.as_deref(), Some("Trunc"));

    // Only Remote Command: commands work, no registrations.
    let mut chars = Characteristics::default();
    chars.remote_command.present = true;
    let (hub, fake) = hub_with(chars, HubConfig::default());
    assert_eq!(fake.ops(), vec![Op::Enable(AmsChar::RemoteCommand)]);
    assert!(hub.send(RemoteCommand::Play).is_ok());
}

#[test]
fn stale_epoch_attach_is_discarded() {
    let hub = AmsHub::new_manual(HubConfig::default());
    let fake = Arc::new(FakeTransport::new(Characteristics::all()));
    let epoch = hub.begin_connection();
    hub.detach();
    assert_eq!(
        hub.attach(fake.clone(), None, epoch),
        Err(GattError::NotConnected)
    );
    assert!(fake.ops().is_empty());
    assert_eq!(
        hub.send(RemoteCommand::Play),
        Err(CommandError::NotConnected)
    );
}

#[test]
fn command_gate_follows_supported_set() {
    let (hub, fake) = ready_hub();
    fake.clear_ops();
    // Never received: allowed with a warning.
    let t = hub.send(RemoteCommand::NextTrack).unwrap();
    assert_eq!(t.command, RemoteCommand::NextTrack);
    hub.on_notify(AmsChar::RemoteCommand, &[0, 1, 2], Instant::now());
    assert_eq!(
        hub.send(RemoteCommand::NextTrack),
        Err(CommandError::Unsupported(RemoteCommand::NextTrack))
    );
    hub.send(RemoteCommand::Play).unwrap();
    hub.run_pending();
    assert_eq!(
        fake.ops(),
        vec![
            Op::Write(AmsChar::RemoteCommand, vec![3], WriteMode::WithResponse),
            Op::Write(AmsChar::RemoteCommand, vec![0], WriteMode::WithResponse),
        ]
    );
    assert_eq!(hub.metrics().commands_sent, 2);
    assert_eq!(hub.metrics().commands_rejected, 1);
    let snap = hub.snapshot();
    assert!(AmsHub::is_supported(&snap, RemoteCommand::Pause));
    assert!(!AmsHub::is_supported(&snap, RemoteCommand::LikeTrack));
    assert!(hub.latency().report()[3].count >= 2);
}

#[test]
fn reserved_command_ids_are_never_sent() {
    let (hub, _fake) = ready_hub();
    assert_eq!(
        hub.send(RemoteCommand::Unknown(20)),
        Err(CommandError::Unsupported(RemoteCommand::Unknown(20)))
    );
}

#[test]
fn write_without_response_used_when_property_present() {
    let mut chars = Characteristics::all();
    chars.remote_command.write_without_response = true;
    let (hub, fake) = hub_with(chars, HubConfig::default());
    fake.clear_ops();
    hub.send(RemoteCommand::TogglePlayPause).unwrap();
    hub.run_pending();
    assert_eq!(
        fake.ops(),
        vec![Op::Write(
            AmsChar::RemoteCommand,
            vec![2],
            WriteMode::WithoutResponse
        )]
    );
}

#[test]
fn command_with_no_player_is_rejected() {
    let (hub, _) = ready_hub();
    hub.on_notify(AmsChar::RemoteCommand, &[], Instant::now());
    assert!(hub.snapshot().supported_received);
    for c in RemoteCommand::ALL {
        assert_eq!(hub.send(c), Err(CommandError::Unsupported(c)));
    }
}

#[test]
fn rapid_next_track_converges_to_last_notification() {
    let (hub, fake) = ready_hub();
    hub.on_notify(AmsChar::RemoteCommand, &[0, 1, 2, 3, 4], Instant::now());
    fake.clear_ops();
    for _ in 0..10 {
        hub.send(RemoteCommand::NextTrack).unwrap();
    }
    assert_eq!(hub.pending_commands(), 10);
    hub.run_pending();
    assert_eq!(fake.ops().len(), 10);
    for i in 0..10 {
        eu(&hub, 2, 2, &format!("Track {i}"));
        eu(&hub, 1, 0, &i.to_string());
    }
    let s = hub.snapshot();
    assert_eq!(s.track.title.as_deref(), Some("Track 9"));
    assert_eq!(s.queue.index, Some(9));
}

#[test]
fn readback_replaces_truncated_value() {
    let (hub, fake) = ready_hub();
    fake.values
        .lock()
        .unwrap()
        .insert((2, 2), "A Much Longer Song Title".as_bytes().to_vec());
    fake.clear_ops();
    hub.on_notify(
        AmsChar::EntityUpdate,
        &pdu(2, 2, 1, b"A Much Longer Son"),
        Instant::now(),
    );
    let s = hub.snapshot();
    assert_eq!(s.track.title.as_deref(), Some("A Much Longer Son"));
    assert_eq!(s.truncated, vec!["track.title"]);
    hub.run_pending();
    assert_eq!(
        fake.ops(),
        vec![
            Op::Write(
                AmsChar::EntityAttribute,
                vec![2, 2],
                WriteMode::WithResponse
            ),
            Op::Read(AmsChar::EntityAttribute),
        ]
    );
    let s = hub.snapshot();
    assert_eq!(s.track.title.as_deref(), Some("A Much Longer Song Title"));
    assert!(s.truncated.is_empty());
    assert_eq!(hub.metrics().readbacks_applied, 1);
}

#[test]
fn readback_overtaken_by_new_notification_is_dropped() {
    let (hub, fake) = ready_hub();
    fake.values
        .lock()
        .unwrap()
        .insert((2, 2), b"Old full title".to_vec());
    let h2 = hub.clone();
    *fake.on_read.lock().unwrap() = Some(Box::new(move || {
        h2.on_notify(
            AmsChar::EntityUpdate,
            &pdu(2, 2, 0, b"New title"),
            Instant::now(),
        );
    }));
    hub.on_notify(
        AmsChar::EntityUpdate,
        &pdu(2, 2, 1, b"Old full"),
        Instant::now(),
    );
    hub.run_pending();
    assert_eq!(hub.snapshot().track.title.as_deref(), Some("New title"));
    assert_eq!(hub.metrics().readbacks_stale, 1);
}

#[test]
fn readback_requests_coalesce_per_pair() {
    let (hub, fake) = ready_hub();
    fake.values
        .lock()
        .unwrap()
        .insert((2, 0), b"Final Artist Name".to_vec());
    fake.clear_ops();
    for v in [&b"Artist A"[..], b"Artist B", b"Final Ar"] {
        hub.on_notify(AmsChar::EntityUpdate, &pdu(2, 0, 1, v), Instant::now());
    }
    hub.run_pending();
    assert_eq!(fake.ops().len(), 2); // one select + one read
    assert_eq!(
        hub.snapshot().track.artist.as_deref(),
        Some("Final Artist Name")
    );
}

#[test]
fn absent_attribute_on_readback_is_empty() {
    let (hub, fake) = ready_hub();
    fake.fail_next(
        OpKind::Read(AmsChar::EntityAttribute),
        GattError::Att(att::ABSENT_ATTRIBUTE),
    );
    hub.on_notify(
        AmsChar::EntityUpdate,
        &pdu(2, 1, 1, b"Albu"),
        Instant::now(),
    );
    hub.run_pending();
    assert_eq!(hub.snapshot().track.album, None);
    assert_eq!(hub.metrics().att_absent_attribute, 1);
}

#[test]
fn mtu_sizes_carry_full_values() {
    for mtu in [23u16, 185, 512] {
        let hub = AmsHub::new_manual(HubConfig::default());
        let fake = Arc::new(FakeTransport::new(Characteristics::all()).with_mtu(mtu));
        let epoch = hub.begin_connection();
        hub.attach(fake, None, epoch).unwrap();
        assert_eq!(hub.snapshot().link.mtu, mtu);
        let max = super::protocol::max_value_len(mtu);
        let title = "t".repeat(max);
        eu(&hub, 2, 2, &title);
        assert_eq!(hub.snapshot().track.title.as_deref(), Some(title.as_str()));
        assert!(hub.snapshot().truncated.is_empty());
    }
}

#[test]
fn detach_and_reattach_recovers() {
    let (hub, _) = ready_hub();
    eu(&hub, 2, 2, "Song");
    hub.on_notify(AmsChar::RemoteCommand, &[0, 1], Instant::now());
    hub.detach();
    let s = hub.snapshot();
    assert_eq!(s.link.state, LinkState::Disconnected);
    assert_eq!(s.track.title, None);
    assert!(!s.supported_received);
    assert_eq!(
        hub.send(RemoteCommand::Play),
        Err(CommandError::NotConnected)
    );
    let fake = Arc::new(FakeTransport::new(Characteristics::all()));
    let epoch = hub.begin_connection();
    assert_eq!(hub.snapshot().link.state, LinkState::Connecting);
    hub.attach(fake.clone(), None, epoch).unwrap();
    assert_eq!(setup_ops(&fake).len(), 5);
    eu(&hub, 2, 2, "Song again");
    assert_eq!(hub.snapshot().track.title.as_deref(), Some("Song again"));
}

#[test]
fn no_media_service_state() {
    let hub = AmsHub::new_manual(HubConfig::default());
    let epoch = hub.begin_connection();
    hub.set_no_media_service(epoch);
    assert_eq!(hub.snapshot().link.state, LinkState::NoMediaService);
    assert_eq!(
        hub.send(RemoteCommand::Play),
        Err(CommandError::NotConnected)
    );
}

#[test]
fn deltas_are_ordered_and_watch_tracks_latest() {
    let (hub, _) = ready_hub();
    let mut rx = hub.subscribe_deltas();
    let w = hub.watch();
    eu(&hub, 2, 2, "A");
    eu(&hub, 2, 2, "A"); // no-op: no delta
    eu(&hub, 2, 0, "B");
    let d1 = rx.try_recv().unwrap();
    let d2 = rx.try_recv().unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(d2.seq, d1.seq + 1);
    assert_eq!(d1.changes.names().collect::<Vec<_>>(), vec!["title"]);
    assert_eq!(d2.changes.names().collect::<Vec<_>>(), vec!["artist"]);
    assert!(d2.t_us >= d1.t_us);
    assert_eq!(*w.borrow(), d2.seq);
}

#[test]
fn wakers_run_on_change_only() {
    let (hub, _) = ready_hub();
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n2 = n.clone();
    hub.add_waker(move || {
        n2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });
    eu(&hub, 2, 2, "A");
    eu(&hub, 2, 2, "A");
    assert_eq!(n.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn parse_errors_counted() {
    let (hub, _) = ready_hub();
    hub.on_notify(AmsChar::EntityUpdate, &[1], Instant::now());
    assert_eq!(hub.metrics().parse_errors, 1);
}

#[test]
fn concurrent_bursts_converge() {
    let (hub, _) = ready_hub();
    let threads: Vec<_> = (0..4)
        .map(|t| {
            let h = hub.clone();
            std::thread::spawn(move || {
                for i in 0..200 {
                    let v = format!("{t}-{i}");
                    h.on_notify(
                        AmsChar::EntityUpdate,
                        &pdu(2, t as u8, 0, v.as_bytes()),
                        Instant::now(),
                    );
                    h.on_notify(
                        AmsChar::RemoteCommand,
                        &[0, 1, (i % 14) as u8],
                        Instant::now(),
                    );
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let s = hub.snapshot();
    assert_eq!(s.track.artist.as_deref(), Some("0-199"));
    assert_eq!(s.track.album.as_deref(), Some("1-199"));
    assert_eq!(s.track.title.as_deref(), Some("2-199"));
    assert_eq!(hub.metrics().notifications, 1600);
}

#[test]
fn conn_params_while_playing_with_linger() {
    let (hub, fake) = ready_hub();
    fake.clear_ops();
    eu(&hub, 0, 1, "1,1.0,0");
    hub.run_pending();
    assert_eq!(fake.ops(), vec![Op::LowLatency(true)]);
    let s = hub.snapshot();
    assert!(s.link.low_latency);
    assert_eq!(s.link.conn.unwrap().interval_ms, 15.0);
    eu(&hub, 0, 1, "0,0.0,10");
    hub.run_pending();
    assert_eq!(fake.ops().len(), 1, "release waits for linger");
    eu(&hub, 0, 1, "1,1.0,10"); // resumed within linger: nothing to do
    eu(&hub, 0, 1, "0,0.0,11");
    hub.expire_low_latency_linger();
    hub.run_pending();
    assert_eq!(
        fake.ops(),
        vec![Op::LowLatency(true), Op::LowLatency(false)]
    );
    assert!(!hub.snapshot().link.low_latency);
}

#[test]
fn conn_params_always_and_off() {
    let cfg = HubConfig {
        conn_params: ConnParamPolicy::Always,
        ..Default::default()
    };
    let (hub, fake) = hub_with(Characteristics::all(), cfg);
    hub.run_pending();
    assert_eq!(fake.ops().last(), Some(&Op::LowLatency(true)));

    let cfg = HubConfig {
        conn_params: ConnParamPolicy::Off,
        ..Default::default()
    };
    let (hub, fake) = hub_with(Characteristics::all(), cfg);
    eu(&hub, 0, 1, "1,1.0,0");
    hub.run_pending();
    assert!(!fake.ops().iter().any(|o| matches!(o, Op::LowLatency(_))));
}

#[test]
fn live_stream_and_rate_zero() {
    let (hub, _) = ready_hub();
    eu(&hub, 2, 3, "0");
    eu(&hub, 0, 1, "1,0.0,0");
    let s = hub.snapshot();
    assert_eq!(s.track.duration, Some(0.0));
    let later = Instant::now() + std::time::Duration::from_secs(5);
    assert_eq!(s.position_at(later), Some(0.0));
}

#[test]
fn real_worker_threads_execute_commands() {
    let hub = AmsHub::new(HubConfig::default());
    let fake = Arc::new(FakeTransport::new(Characteristics::all()));
    let epoch = hub.begin_connection();
    hub.attach(fake.clone(), None, epoch).unwrap();
    fake.clear_ops();
    hub.send(RemoteCommand::Play).unwrap();
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if hub.metrics().commands_sent == 1 {
            assert_eq!(
                fake.ops(),
                vec![Op::Write(
                    AmsChar::RemoteCommand,
                    vec![0],
                    WriteMode::WithResponse
                )]
            );
            break;
        }
        assert!(Instant::now() < deadline, "worker did not run");
        std::thread::yield_now();
    }
    hub.shutdown();
}

#[test]
fn service_disappears_then_returns_via_service_changed() {
    let (hub, _) = ready_hub();
    eu(&hub, 2, 2, "Song");
    // Service Changed: detach, ANCS rediscovers, AMS re-attach finds no service
    hub.detach();
    let epoch = hub.begin_connection();
    hub.set_no_media_service(epoch);
    let s = hub.snapshot();
    assert_eq!(s.link.state, LinkState::NoMediaService);
    assert_eq!(s.track.title, None);
    assert_eq!(
        hub.send(RemoteCommand::Play),
        Err(CommandError::NotConnected)
    );
    // A later Service Changed brings it back.
    hub.detach();
    let fake = Arc::new(FakeTransport::new(Characteristics::all()));
    let epoch = hub.begin_connection();
    hub.attach(fake, None, epoch).unwrap();
    assert_eq!(hub.snapshot().link.state, LinkState::Ready);
}

#[test]
fn notifications_from_a_detached_link_do_not_resurrect_commands() {
    let (hub, _) = ready_hub();
    hub.detach();
    // A late ValueChanged from the old link still updates the model (harmless)
    // but commands stay gated on the link.
    hub.on_notify(AmsChar::RemoteCommand, &[0, 1], Instant::now());
    assert_eq!(
        hub.send(RemoteCommand::Play),
        Err(CommandError::NotConnected)
    );
}

#[test]
fn queued_commands_dropped_on_disconnect() {
    let (hub, fake) = ready_hub();
    fake.clear_ops();
    for _ in 0..3 {
        hub.send(RemoteCommand::NextTrack).unwrap();
    }
    hub.detach();
    hub.run_pending();
    assert!(fake.ops().is_empty());
    assert_eq!(hub.metrics().commands_dropped, 3);
}

#[test]
fn volume_spam_is_coalesced() {
    let (hub, fake) = ready_hub();
    fake.clear_ops();
    for _ in 0..20 {
        hub.send(RemoteCommand::VolumeUp).unwrap();
    }
    hub.send(RemoteCommand::Pause).unwrap();
    hub.run_pending();
    let writes = fake.ops().len();
    assert_eq!(writes, 5, "4 volume (cap) + pause");
    assert_eq!(hub.metrics().commands_dropped, 16);
}

#[test]
fn app_names_from_ancs_map_to_bundle_ids() {
    let hub = AmsHub::new_manual(HubConfig::default());
    hub.learn_app("com.spotify.client", "Spotify");
    hub.learn_app("", "Nothing");
    assert_eq!(
        hub.bundle_for_app(" spotify ").as_deref(),
        Some("com.spotify.client")
    );
    assert_eq!(hub.bundle_for_app("Nothing"), None);
}

#[test]
fn attach_reads_current_state_when_phone_sends_nothing() {
    let hub = AmsHub::new_manual(HubConfig::default());
    let fake = Arc::new(FakeTransport::new(Characteristics::all()));
    {
        let mut v = fake.values.lock().unwrap();
        v.insert((0, 0), b"Spotify".to_vec());
        v.insert((0, 1), b"1,1.0,30.5".to_vec());
        v.insert((1, 0), b"3".to_vec());
        v.insert((2, 0), b"Demi Lovato".to_vec());
        v.insert((2, 2), b"Heart Attack".to_vec());
        v.insert((2, 3), b"210".to_vec());
    }
    let epoch = hub.begin_connection();
    hub.attach(fake.clone(), None, epoch).unwrap();
    let s = hub.snapshot();
    assert_eq!(s.player.name.as_deref(), Some("Spotify"));
    assert_eq!(s.player.elapsed, Some(30.5));
    assert_eq!(s.queue.index, Some(3));
    assert_eq!(s.track.title.as_deref(), Some("Heart Attack"));
    assert_eq!(s.track.artist.as_deref(), Some("Demi Lovato"));
    assert_eq!(s.track.duration, Some(210.0));
    // 11 selects + 11 reads.
    assert_eq!(fake.ops().len() - setup_ops(&fake).len(), 22);
}

#[test]
fn service_changed_keeps_state_and_flyout() {
    let (hub, _) = ready_hub();
    eu(&hub, 0, 0, "Spotify");
    eu(&hub, 0, 1, "1,1.0,10");
    eu(&hub, 2, 2, "Heart Attack");
    hub.suspend();
    let s = hub.snapshot();
    assert_eq!(s.link.state, LinkState::Connecting);
    assert_eq!(s.track.title.as_deref(), Some("Heart Attack"));
    assert!(crate::ams::smtc_plan::view(&s).enabled, "flyout stays up");
    assert_eq!(
        hub.send(RemoteCommand::Play),
        Err(CommandError::NotConnected)
    );
    // re-attach: the phone resends nothing, but the resync reads the held values back
    let fake = Arc::new(FakeTransport::new(Characteristics::all()));
    {
        let mut v = fake.values.lock().unwrap();
        v.insert((0, 0), b"Spotify".to_vec());
        v.insert((0, 1), b"1,1.0,12".to_vec());
        v.insert((2, 2), b"Heart Attack".to_vec());
    }
    let epoch = hub.begin_connection();
    hub.attach(fake, None, epoch).unwrap();
    assert_eq!(hub.snapshot().track.title.as_deref(), Some("Heart Attack"));
}
