use super::super::transport_tests::Fixture;
use super::*;
use crate::mobile_memory::{
    config::atomic_replace_private,
    grant::{DeviceScope, GrantTransportConstraint},
    identity::load_existing_host_identity,
    registry::DeviceRecord,
    test_io::{Counts, Measurement},
};
use p256::pkcs8::DecodePrivateKey;
use std::sync::mpsc::{self, Sender};

fn signer(fixture: &Fixture) -> Arc<SigningKey> {
    Arc::new(
        SigningKey::from_pkcs8_der(
            &load_existing_host_identity(&fixture.state.coven_home)
                .unwrap()
                .private_key_der,
        )
        .unwrap(),
    )
}

fn configured() -> (Fixture, Arc<SigningKey>, Manager) {
    let fixture = Fixture::new();
    let signer = signer(&fixture);
    let config = storage::RelayConfig {
        listener_limit: storage::MAX_LISTENERS,
        version: 1,
        enabled: true,
        endpoints: vec![websocket::EndpointConfig {
            url: "wss://relay.example.test/ws".into(),
            ca_certificates: Vec::new(),
        }],
    };
    config.save(&fixture.state.coven_home).unwrap();
    let manager = Manager {
        endpoints: vec![Arc::new(config.endpoints[0].parse().unwrap())],
        configuration: Some(config),
        ..Manager::default()
    };
    (fixture, signer, manager)
}

// Sender ownership is declared after Manager in each test, so unwinding drops
// senders before Worker::drop joins. No fixture thread can strand the suite.
fn hold(manager: &mut Manager, pairing: transport::Pairing) -> Sender<()> {
    let (send, receive) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let _ = receive.recv();
    });
    manager.workers.insert(
        pairing.device_id,
        Worker {
            _listener: manager.budget.acquire().unwrap(),
            control: Arc::new(WorkerControl::default()),
            authenticated: Arc::new(AtomicBool::new(true)),
            pairing,
            thread: Some(thread),
        },
    );
    send
}

fn reap_fixture(manager: &mut Manager, id: Uuid, sender: Sender<()>) {
    drop(sender);
    manager
        .workers
        .get_mut(&id)
        .unwrap()
        .thread
        .take()
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn thirty_two_idle_workers_share_one_change_aware_snapshot_and_refresh_on_events() {
    let now = Instant::now();
    let (fixture, signer, mut manager) = configured();
    let mut held = Vec::new();
    held.push(hold(&mut manager, fixture.pairing.clone()));
    for index in 1..32_u8 {
        let key = SigningKey::from_slice(&[index; 32]).unwrap();
        let id = Uuid::new_v4();
        fixture
            .state
            .registry
            .register(DeviceRecord {
                id,
                display_name: "Synthetic peer".into(),
                public_key_x963: URL_SAFE_NO_PAD
                    .encode(key.verifying_key().to_sec1_point(false).as_bytes()),
                paired_at: UtcTime::now(),
                revoked_at: None,
                suspended_at: None,
                scopes: vec![DeviceScope::MemoryRead],
            })
            .unwrap();
        let material = storage::load_or_provision(
            &fixture.state.coven_home,
            &fixture.state.registry,
            &signer,
            id,
        )
        .unwrap();
        held.push(hold(&mut manager, material.pairing));
    }
    let home = fixture.state.coven_home.clone();
    let paths: Vec<_> = ["host-key.pem", "host-identity.json", "devices.json"]
        .iter()
        .map(|name| home.join("mobile").join(name))
        .collect();
    let measurement = Measurement::start(paths.clone());
    // Reproduce the old idle poll's real read/lock boundaries as a baseline.
    load_existing_host_identity(&home).unwrap();
    fixture.state.registry.reload().unwrap();
    for worker in manager.workers.values() {
        authority::check_current(
            &fixture.state.registry,
            &worker.pairing,
            false,
            UtcTime::now(),
        )
        .unwrap();
    }
    assert_eq!(
        measurement.count(&paths[2]),
        Counts {
            reads: 33,
            locks: 33
        }
    );
    eprintln!("legacy 32-worker idle poll: identity content reads=2, registry content reads=33, store locks=33");
    drop(measurement);
    let state = Arc::new(fixture.state);
    manager.tick(&state, &signer, &Stop::default(), now);
    // Initial refresh retains the current durable routing/restore checks. Only
    // unchanged idle polls claim zero content reads and store-lock acquisitions.
    let measurement = Measurement::start(paths.clone());
    for _ in 0..10 {
        manager.tick(&state, &signer, &Stop::default(), now);
    }
    for path in &paths {
        assert_eq!(measurement.count(path), Counts::default());
    }
    assert!(manager
        .workers
        .values()
        .all(|worker| !worker.control.cancelled()));
    eprintln!(
        "32 legacy workers, 10 unchanged idle polls: zero identity/registry reads or store locks"
    );

    reap_fixture(&mut manager, fixture.pairing.device_id, held.remove(0));
    manager.tick(&state, &signer, &Stop::default(), now);
    assert!(measurement.count(&paths[0]).reads > 0);
    assert!(measurement.count(&paths[2]).locks > 0);
    assert_eq!(
        manager.retries[&fixture.pairing.device_id].count, 0,
        "successful uncancelled session should reset backoff"
    );
    drop(held);
}

#[test]
fn cancelled_authenticated_worker_keeps_backoff_across_policy_and_configuration_changes() {
    let now = Instant::now();
    let (fixture, signer, mut manager) = configured();
    let held = hold(&mut manager, fixture.pairing.clone());
    let id = fixture.pairing.device_id;
    manager.retries.insert(
        id,
        Retry {
            count: 4,
            after: now,
        },
    );
    let state = Arc::new(fixture.state);
    manager.tick(&state, &signer, &Stop::default(), now);
    // A separate registry instance represents a CLI/process changing authority.
    DeviceRegistry::load(&state.coven_home)
        .unwrap()
        .suspend(id, UtcTime::now())
        .unwrap();
    manager.tick(&state, &signer, &Stop::default(), now);
    assert!(manager.workers[&id].control.cancelled());
    reap_fixture(&mut manager, id, held);
    manager.tick(&state, &signer, &Stop::default(), now);
    assert_eq!(manager.retries[&id].count, 5);
    let after = manager.retries[&id].after;
    storage::RelayConfig::disable(&state.coven_home).unwrap();
    manager.tick(&state, &signer, &Stop::default(), now);
    assert_eq!(manager.retries[&id].count, 5);
    assert_eq!(manager.retries[&id].after, after);
}

#[test]
fn failed_material_and_policy_get_bounded_retries_instead_of_poll_reloads() {
    let now = Instant::now();
    let (fixture, signer, mut manager) = configured();
    let id = fixture.pairing.device_id;
    let path = fixture
        .state
        .coven_home
        .join(format!("mobile/transport-{id}.json"));
    let original = std::fs::read(&path).unwrap();
    atomic_replace_private(&path, b"invalid").unwrap();
    let measured = Measurement::start(vec![path.clone()]);
    let state = Arc::new(fixture.state);
    manager.tick(&state, &signer, &Stop::default(), now);
    assert_eq!(manager.retries[&id].count, 1);
    for _ in 0..10 {
        manager.tick(&state, &signer, &Stop::default(), now);
    }
    assert_eq!(
        measured.count(&path).reads,
        2,
        "one legacy and one v2 probe, with no repeated idle polling"
    );
    atomic_replace_private(&path, &original).unwrap();
    DeviceRegistry::load(&state.coven_home)
        .unwrap()
        .revoke(id, UtcTime::now())
        .unwrap();
    for count in 2..10 {
        manager.retries.get_mut(&id).unwrap().after = now;
        manager.tick(&state, &signer, &Stop::default(), now);
        assert_eq!(manager.retries[&id].count, count);
        assert!(manager.retries[&id].after.duration_since(now) <= Duration::from_millis(30_255));
        assert!(manager.workers.is_empty());
    }
    assert_eq!(measured.count(&path).reads, 11);
    std::fs::remove_file(&path).unwrap();
    manager.retries.get_mut(&id).unwrap().after = now;
    manager.tick(&state, &signer, &Stop::default(), now);
    assert_eq!(
        manager.retries[&id].count, 10,
        "missing material needs a retry entry too"
    );
    assert_eq!(manager.retries.len(), 1);
    eprintln!("invalid material: 11 polls read material twice (legacy/v2); policy failures and missing material retain bounded retry entries");
}

#[test]
fn unchanged_snapshot_still_enforces_expiry_and_current_admission_reloads() {
    let now = Instant::now();
    let (fixture, signer, mut manager) = configured();
    let held = hold(&mut manager, fixture.pairing.clone());
    let id = fixture.pairing.device_id;
    let state = Arc::new(fixture.state);
    manager.tick(&state, &signer, &Stop::default(), now);
    let mut record = manager.registry.value.as_ref().unwrap()[0].clone();
    record.grant.issued_at = UtcTime::now() - jiff::SignedDuration::from_hours(1);
    record.grant.not_before = record.grant.issued_at;
    record.grant.expires_at = Some(UtcTime::now() - jiff::SignedDuration::from_secs(1));
    assert_eq!(
        authority::check_record(&record, &fixture.pairing, false, UtcTime::now())
            .unwrap_err()
            .to_string(),
        "grant inactive"
    );
    let mut direct_only = manager.registry.value.as_ref().unwrap()[0].clone();
    direct_only.grant.restrictions.transport = GrantTransportConstraint::DirectOnly;
    assert_eq!(
        authority::check_record(&direct_only, &fixture.pairing, false, UtcTime::now())
            .unwrap_err()
            .to_string(),
        "grant requires direct transport"
    );
    // Simulate the passage of the clock with a snapshot already past expiry,
    // without rewriting disk or waiting on a scheduler-selected short budget.
    manager.registry.value.as_mut().unwrap()[0] = record;
    manager.tick(&state, &signer, &Stop::default(), now);
    assert!(manager.workers[&id].control.cancelled());
    DeviceRegistry::load(&state.coven_home)
        .unwrap()
        .revoke(id, UtcTime::now())
        .unwrap();
    assert!(
        authority::check_current(&state.registry, &fixture.pairing, false, UtcTime::now()).is_err()
    );
    drop(held);
}

#[test]
fn cache_discards_failed_raced_and_unsafe_snapshots_and_recovers_on_change() {
    let fixture = Fixture::new();
    let home = &fixture.state.coven_home;
    let path = home.join("mobile/host-key.pem");
    let original = std::fs::read(&path).unwrap();
    let mut cached = Cache::default();
    let now = Instant::now();
    let mut loads = 0;
    for _ in 0..3 {
        cached.refresh(home, &["host-key.pem"], false, now, || {
            loads += 1;
            Ok(true)
        });
    }
    assert_eq!(loads, 1);
    cached.refresh(home, &["host-key.pem"], true, now, || {
        atomic_replace_private(&path, b"bad").unwrap();
        Ok(true)
    });
    assert_eq!(cached.value, None, "raced stamp cannot bless a stale read");
    cached.refresh(home, &["host-key.pem"], false, now, || {
        Err::<bool, _>(anyhow::anyhow!("invalid"))
    });
    cached.refresh(home, &["host-key.pem"], false, now, || {
        panic!("unchanged failure was parsed again")
    });
    assert_eq!(cached.value, None);
    atomic_replace_private(&path, &original).unwrap();
    cached.refresh(home, &["host-key.pem"], false, now, || Ok(true));
    assert_eq!(cached.value, Some(true));
    std::fs::remove_file(&path).unwrap();
    cached.refresh(home, &["host-key.pem"], false, now, || {
        Err::<bool, _>(anyhow::anyhow!("missing"))
    });
    assert_eq!(cached.value, None);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(home.join("mobile/host-identity.json"), &path).unwrap();
        cached.refresh(home, &["host-key.pem"], false, now, || {
            panic!("unsafe file read")
        });
        assert_eq!(cached.value, None);
    }
}

#[test]
fn a_raced_read_is_reported_for_one_pass_and_a_failed_read_never_is() {
    let fixture = Fixture::new();
    let home = &fixture.state.coven_home;
    let path = home.join("mobile/host-key.pem");
    let original = std::fs::read(&path).unwrap();
    let now = Instant::now();
    let raced = |cached: &mut Cache<u8>, read: Result<u8>| {
        let (path, original) = (path.clone(), original.clone());
        cached.after_load = Some(Box::new(move || {
            atomic_replace_private(&path, &original).unwrap();
        }));
        cached.refresh(home, &["host-key.pem"], true, now, || read);
        cached.after_load = None;
    };
    let mut cached = Cache::default();
    raced(&mut cached, Ok(1));
    assert_eq!((cached.value, cached.raced), (None, Some(1)));
    assert_eq!(cached.observed(), Some(&1));
    // Unforced and without another write, it still reads again.
    cached.refresh(home, &["host-key.pem"], false, now, || Ok(2));
    assert_eq!((cached.value, cached.raced), (Some(2), None));
    raced(&mut cached, Err(anyhow::anyhow!("refused")));
    assert_eq!(cached.observed(), None, "a failed read was reported");
    #[cfg(unix)]
    {
        let (path, link) = (path.clone(), home.join("mobile/host-identity.json"));
        cached.after_load = Some(Box::new(move || {
            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(&link, &path).unwrap();
        }));
        cached.refresh(home, &["host-key.pem"], true, now, || Ok(3));
        assert_eq!(cached.observed(), None, "an unsafe file vouched for a read");
    }
}

/// Every enrollment creates and then deletes its journal, a watched file. The
/// deletion can land after the manager read the journal's metadata.
#[test]
fn an_enrollment_journal_deleted_during_inspection_closes_no_room() {
    #[derive(Clone, Copy, Debug)]
    enum Inspection {
        BeforeRegistry,
        AfterRegistry,
        AfterChannel,
    }
    for inspection in [
        Inspection::BeforeRegistry,
        Inspection::AfterRegistry,
        Inspection::AfterChannel,
    ] {
        let (fixture, signer, mut manager) = configured();
        let id = fixture.pairing.device_id;
        let held = hold(&mut manager, fixture.pairing.clone());
        let state = Arc::new(fixture.state);
        let stop = Stop::default();
        stop.request(); // Exercise policy without opening network sockets.
        let now = Instant::now();
        let journal = state.coven_home.join("mobile/.initial-enrollment.json");
        let create = {
            let journal = journal.clone();
            move || atomic_replace_private(&journal, b"{}").unwrap()
        };
        match inspection {
            Inspection::BeforeRegistry => create(),
            Inspection::AfterRegistry => manager.registry.after_load = Some(Box::new(create)),
            Inspection::AfterChannel => {
                manager.current.entry(id).or_default().after_load = Some(Box::new(create));
            }
        }
        let deleted = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = std::rc::Rc::clone(&deleted);
        cache::INSPECTED.set(Some(Box::new(move |path| {
            if path == journal {
                std::fs::remove_file(path).unwrap();
                count.set(count.get() + 1);
            }
        })));
        manager.tick(&state, &signer, &stop, now);
        cache::INSPECTED.set(None);
        assert_eq!(deleted.get(), 1, "{inspection:?}: the race did not happen");
        assert!(
            !manager.workers[&id].control.cancelled(),
            "{inspection:?}: an ordinary enrollment closed another device's room"
        );
        manager.registry.after_load = None;
        manager.current.get_mut(&id).unwrap().after_load = None;
        manager.tick(&state, &signer, &stop, now);
        assert!(!manager.workers[&id].control.cancelled());
        assert!(manager.registry.value.is_some(), "{inspection:?}");
        drop(held);
    }
}

/// Only a missing file counts as absent. Anything else that is not a private
/// regular file still stops the read, or voids it if it appears during the read.
#[cfg(unix)]
#[test]
fn an_unsafe_watched_file_still_fails_closed() {
    use std::os::unix::fs::PermissionsExt;
    type MakeUnsafe = fn(&std::path::Path);
    let makes_unsafe: [(&str, MakeUnsafe); 3] = [
        ("mode", |path| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }),
        ("type", |path| {
            std::fs::remove_file(path).unwrap();
            std::fs::create_dir(path).unwrap();
        }),
        ("symlink", |path| {
            std::fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink(path.with_file_name("host-identity.json"), path).unwrap();
        }),
    ];
    for (name, make_unsafe) in makes_unsafe {
        for during_read in [false, true] {
            let fixture = Fixture::new();
            let home = &fixture.state.coven_home;
            let path = home.join("mobile/host-key.pem");
            let mut cached = Cache::default();
            if during_read {
                cached.after_load = Some(Box::new(move || make_unsafe(&path)));
            } else {
                make_unsafe(&path);
            }
            let mut read = false;
            cached.refresh(home, &["host-key.pem"], false, Instant::now(), || {
                read = true;
                Ok(())
            });
            assert_eq!(read, during_read, "{name}");
            assert_eq!(
                cached.observed(),
                None,
                "{name}, during read: {during_read}"
            );
        }
    }
}

/// Unlike the registry, the host identity has no routine writer.
#[test]
fn a_raced_host_identity_read_closes_the_room() {
    let (fixture, signer, mut manager) = configured();
    let id = fixture.pairing.device_id;
    let held = hold(&mut manager, fixture.pairing.clone());
    let state = Arc::new(fixture.state);
    let stop = Stop::default();
    stop.request(); // Exercise policy without opening network sockets.
    let now = Instant::now();
    manager.tick(&state, &signer, &stop, now);
    assert!(!manager.workers[&id].control.cancelled());
    let path = state.coven_home.join("mobile/host-identity.json");
    let rewrite = move || {
        let bytes = std::fs::read(&path).unwrap();
        atomic_replace_private(&path, &bytes).unwrap();
    };
    rewrite(); // Make the next pass read, and race that read.
    manager.identity.after_load = Some(Box::new(rewrite));
    manager.tick(&state, &signer, &stop, now);
    assert!(
        manager.identity.raced == Some(true),
        "the read was not raced"
    );
    assert!(manager.workers[&id].control.cancelled());
    drop(held);
}

#[test]
fn a_raced_registry_read_starts_no_legacy_worker() {
    let (fixture, signer, mut manager) = configured();
    let relay = transport::test_support::Relay::start_literal();
    let configuration = manager.configuration.as_mut().unwrap();
    configuration.endpoints = vec![relay.configuration()];
    configuration.save(&fixture.state.coven_home).unwrap();
    manager.endpoints = vec![Arc::new(relay.configuration().parse().unwrap())];
    let id = fixture.pairing.device_id;
    let state = Arc::new(fixture.state);
    let writer = Arc::clone(&state);
    manager.registry.after_load = Some(Box::new(move || {
        writer.registry.rename(id, "Renamed".into()).unwrap();
    }));
    let now = Instant::now();
    manager.tick(&state, &signer, &Stop::default(), now);
    assert!(manager.registry.raced.is_some(), "the read was not raced");
    assert!(
        manager.workers.is_empty(),
        "a raced registry read started a worker"
    );
    manager.registry.after_load = None;
    manager.tick(&state, &signer, &Stop::default(), now);
    assert!(manager.workers.contains_key(&id));
}

/// `devices.json` holds every device, so a routine change to one of them must
/// not look like the loss of authority for all of them.
#[test]
fn a_registry_write_during_the_managers_read_closes_only_what_it_withdraws() {
    #[derive(Clone, Copy, Debug)]
    enum Read {
        Registry,
        Channel,
    }
    for read in [Read::Registry, Read::Channel] {
        for revoke in [false, true] {
            let (fixture, signer, mut manager) = configured();
            let id = fixture.pairing.device_id;
            let held = hold(&mut manager, fixture.pairing.clone());
            let state = Arc::new(fixture.state);
            let writer = Arc::clone(&state);
            let mut name = 0;
            let write: Box<dyn FnMut() + Send + Sync> = Box::new(move || {
                name += 1;
                if revoke {
                    writer.registry.revoke(id, UtcTime::now()).unwrap();
                } else {
                    let renamed = format!("Phone {name}");
                    writer.registry.rename(id, renamed).unwrap();
                }
            });
            match read {
                Read::Registry => manager.registry.after_load = Some(write),
                Read::Channel => {
                    manager.current.entry(id).or_default().after_load = Some(write);
                }
            }
            let stop = Stop::default();
            stop.request(); // Exercise policy without opening network sockets.
            let now = Instant::now();
            for _ in 0..3 {
                manager.tick(&state, &signer, &stop, now);
            }
            assert_eq!(
                manager.workers[&id].control.cancelled(),
                revoke,
                "{read:?} read, revoke: {revoke}"
            );
            drop(held);
        }
    }
}

#[test]
fn corrupt_identity_or_registry_cancels_live_workers_without_reparsing_each_poll() {
    for name in ["devices.json", "host-key.pem", "host-identity.json"] {
        let (fixture, signer, mut manager) = configured();
        let held = hold(&mut manager, fixture.pairing.clone());
        let id = fixture.pairing.device_id;
        let path = fixture.state.coven_home.join("mobile").join(name);
        let original = std::fs::read(&path).unwrap();
        let measured = Measurement::start(vec![path.clone()]);
        let state = Arc::new(fixture.state);
        let now = Instant::now();
        manager.tick(&state, &signer, &Stop::default(), now);
        atomic_replace_private(&path, b"invalid").unwrap();
        manager.tick(&state, &signer, &Stop::default(), now);
        let failed_reads = measured.count(&path).reads;
        for _ in 0..10 {
            manager.tick(&state, &signer, &Stop::default(), now);
        }
        assert!(
            manager.workers[&id].control.cancelled(),
            "{name} corruption left worker active"
        );
        assert_eq!(
            measured.count(&path).reads,
            failed_reads,
            "{name} was read again before change/event/backoff"
        );
        atomic_replace_private(&path, &original).unwrap();
        manager.tick(&state, &signer, &Stop::default(), now);
        assert!(manager.registry.value.is_some());
        assert_eq!(manager.identity.value, Some(true));
        assert!(measured.count(&path).reads > failed_reads);
        drop(held);
    }
}

#[test]
fn transient_registry_load_failure_recovers_without_a_registry_rewrite() {
    let (fixture, signer, mut manager) = configured();
    let state = Arc::new(fixture.state);
    let lock = state.coven_home.join("mobile/.devices.lock");
    let registry = state.coven_home.join("mobile/devices.json");
    let original = std::fs::read(&registry).unwrap();
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    let now = Instant::now();
    let stop = Stop::default();
    stop.request(); // Exercise scheduling without opening fixture network sockets.
    manager.tick(&state, &signer, &stop, now);
    assert!(manager.registry.value.is_none());
    std::fs::remove_dir(&lock).unwrap();
    manager.tick(&state, &signer, &stop, now);
    assert!(
        manager.registry.value.is_none(),
        "failed load ignored its retry delay"
    );
    manager.tick(&state, &signer, &stop, now + Duration::from_secs(3));
    assert!(
        manager.registry.value.is_some(),
        "repaired lock dependency remained permanently negative-cached"
    );
    assert_eq!(std::fs::read(&registry).unwrap(), original);
}

#[test]
fn legacy_idle_workers_observe_protocol_and_restore_fences_without_registry_changes() {
    for marker in [
        ".transport-v2-DEVICE.required",
        ".transport-restore.required",
        ".initial-enrollment.json",
    ] {
        let (fixture, signer, mut manager) = configured();
        let held = hold(&mut manager, fixture.pairing.clone());
        let id = fixture.pairing.device_id;
        let state = Arc::new(fixture.state);
        let now = Instant::now();
        manager.tick(&state, &signer, &Stop::default(), now);
        assert!(!manager.workers[&id].control.cancelled());
        let registry = std::fs::read(state.coven_home.join("mobile/devices.json")).unwrap();
        let name = marker.replace("DEVICE", &id.to_string());
        atomic_replace_private(&state.coven_home.join("mobile").join(name), b"invalid").unwrap();
        manager.tick(&state, &signer, &Stop::default(), now);
        assert!(
            manager.workers[&id].control.cancelled(),
            "{marker} did not invalidate idle authority"
        );
        assert_eq!(
            std::fs::read(state.coven_home.join("mobile/devices.json")).unwrap(),
            registry
        );
        drop(held);
    }
}

#[test]
fn saturated_listener_budget_does_not_reload_waiting_legacy_material() {
    let (fixture, signer, mut manager) = configured();
    let held = hold(&mut manager, fixture.pairing.clone());
    let id = Uuid::new_v4();
    let key = SigningKey::from_slice(&[99; 32]).unwrap();
    fixture
        .state
        .registry
        .register(DeviceRecord {
            id,
            display_name: "Synthetic waiting peer".into(),
            public_key_x963: URL_SAFE_NO_PAD
                .encode(key.verifying_key().to_sec1_point(false).as_bytes()),
            paired_at: UtcTime::now(),
            revoked_at: None,
            suspended_at: None,
            scopes: vec![DeviceScope::MemoryRead],
        })
        .unwrap();
    storage::load_or_provision(
        &fixture.state.coven_home,
        &fixture.state.registry,
        &signer,
        id,
    )
    .unwrap();
    let mut config = storage::RelayConfig::load(&fixture.state.coven_home)
        .unwrap()
        .unwrap();
    config.listener_limit = 1;
    config.save(&fixture.state.coven_home).unwrap();
    let path = fixture
        .state
        .coven_home
        .join(format!("mobile/transport-{id}.json"));
    let state = Arc::new(fixture.state);
    let now = Instant::now();
    manager.tick(&state, &signer, &Stop::default(), now);
    let measurement = Measurement::start(vec![path.clone()]);
    for _ in 0..10 {
        manager.tick(&state, &signer, &Stop::default(), now);
    }
    assert_eq!(measurement.count(&path), Counts::default());
    assert_eq!(manager.workers.len(), 1);
    assert!(
        !manager.workers[&fixture.pairing.device_id]
            .control
            .cancelled(),
        "a listener-limit-only change cancelled the live worker"
    );
    assert!(manager.budget.acquire().is_none());
    drop(held);
}
