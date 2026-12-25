//! Scheduling fixtures hold real v2 material without claiming network scale.
use super::*;
use crate::mobile_memory::{
    config::atomic_replace_private,
    gateway::transport_tests::Fixture,
    grant::DeviceScope,
    identity::load_existing_host_identity,
    registry::DeviceRecord,
    test_io::{Counts, Measurement},
};
use p256::pkcs8::DecodePrivateKey;
use std::sync::mpsc::{self, Sender};

fn configured() -> (Fixture, Arc<SigningKey>, Manager) {
    let fixture = Fixture::new();
    let host = Arc::new(
        SigningKey::from_pkcs8_der(
            &load_existing_host_identity(&fixture.state.coven_home)
                .unwrap()
                .private_key_der,
        )
        .unwrap(),
    );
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
    (fixture, host, manager)
}

fn hold(
    manager: &mut Manager,
    state: &MobileGatewayState,
    host: &SigningKey,
    id: Uuid,
) -> (Key, Sender<()>) {
    let handover = v2::prepare_direct(&state.coven_home, &state.registry, host, id).unwrap();
    v2::acknowledge_direct(
        &state.coven_home,
        &state.registry,
        host,
        id,
        &handover.acknowledgment(),
    )
    .unwrap();
    let snapshot = v2::load(
        &state.coven_home,
        &state.registry,
        host.verifying_key(),
        id,
        Transport::Relay,
    )
    .unwrap()
    .unwrap();
    let key = Key {
        id,
        generation: snapshot.generation,
        counter: 0,
        endpoint: 0,
    };
    let (send, receive) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        let _ = receive.recv();
    });
    manager.counters.workers.insert(
        key,
        CounterWorker {
            worker: Worker {
                _listener: manager.budget.acquire().unwrap(),
                control: Arc::new(WorkerControl::default()),
                authenticated: Arc::new(AtomicBool::new(true)),
                pairing: snapshot.material.pairing,
                thread: Some(thread),
            },
            consumption: Arc::new(AtomicU8::new(CONSUMED)),
        },
    );
    (key, send)
}

#[test]
fn thirty_two_idle_v2_pairings_do_not_read_or_lock_unchanged_authority() {
    let (fixture, host, mut manager) = configured();
    // Keep senders after Manager so unwinding releases fixture threads first.
    let mut held = Vec::new();
    let mut ids = vec![fixture.pairing.device_id];
    for index in 1..32_u8 {
        let key = SigningKey::from_slice(&[index; 32]).unwrap();
        let id = Uuid::new_v4();
        fixture
            .state
            .registry
            .register(DeviceRecord {
                id,
                display_name: "Synthetic counter peer".into(),
                public_key_x963: URL_SAFE_NO_PAD
                    .encode(key.verifying_key().to_sec1_point(false).as_bytes()),
                paired_at: UtcTime::now(),
                revoked_at: None,
                suspended_at: None,
                scopes: vec![DeviceScope::MemoryRead],
            })
            .unwrap();
        ids.push(id);
    }
    for id in &ids {
        held.push(hold(&mut manager, &fixture.state, &host, *id).1);
    }
    let state = Arc::new(fixture.state);
    let now = Instant::now();
    manager.tick(&state, &host, &Stop::default(), now);
    let mut paths: Vec<_> = ["host-key.pem", "host-identity.json", "devices.json"]
        .iter()
        .map(|name| state.coven_home.join("mobile").join(name))
        .collect();
    paths.extend(
        ids.iter()
            .map(|id| state.coven_home.join(format!("mobile/transport-{id}.json"))),
    );
    let measurement = Measurement::start(paths.clone());
    for _ in 0..10 {
        manager.tick(&state, &host, &Stop::default(), now);
    }
    for path in &paths {
        assert_eq!(measurement.count(path), Counts::default());
    }
    assert!(manager
        .counters
        .workers
        .values()
        .all(|entry| !entry.worker.control.cancelled()));
    assert_eq!(manager.counters.pairing_count(), 32);
    eprintln!("32 v2 pairings, 10 unchanged idle polls: zero identity/registry/material reads or store locks");
    drop(held);
}

#[test]
fn cancelled_authenticated_counter_keeps_retry_history_through_policy_repair_and_disable() {
    let (fixture, host, mut manager) = configured();
    let (key, held) = hold(
        &mut manager,
        &fixture.state,
        &host,
        fixture.pairing.device_id,
    );
    let state = Arc::new(fixture.state);
    let now = Instant::now();
    manager.tick(&state, &host, &Stop::default(), now);
    manager.counters.retries.insert(
        key,
        Retry {
            count: 4,
            after: now,
        },
    );
    DeviceRegistry::load(&state.coven_home)
        .unwrap()
        .suspend(key.id, UtcTime::now())
        .unwrap();
    manager.tick(&state, &host, &Stop::default(), now);
    assert!(manager.counters.workers[&key].worker.control.cancelled());
    drop(held);
    manager
        .counters
        .workers
        .get_mut(&key)
        .unwrap()
        .worker
        .thread
        .take()
        .unwrap()
        .join()
        .unwrap();
    manager.tick(&state, &host, &Stop::default(), now);
    assert_eq!(manager.counters.retries[&key].count, 5);
    let after = manager.counters.retries[&key].after;
    storage::RelayConfig::disable(&state.coven_home).unwrap();
    manager.tick(&state, &host, &Stop::default(), now);
    assert_eq!(manager.counters.retries[&key].count, 5);
    assert_eq!(manager.counters.retries[&key].after, after);
    DeviceRegistry::load(&state.coven_home)
        .unwrap()
        .resume(key.id)
        .unwrap();
    let mut config = storage::RelayConfig::load(&state.coven_home)
        .unwrap()
        .unwrap();
    config.enabled = true;
    config.save(&state.coven_home).unwrap();
    manager.tick(&state, &host, &Stop::default(), now);
    assert_eq!(manager.counters.retries[&key].count, 5);
    assert!(
        manager.counters.workers.is_empty(),
        "policy repair ignored retained backoff"
    );
    // Positive control: a later uncancelled, authenticated current session may
    // recover both the per-room and material/policy retry histories.
    let pairing = manager.counters.snapshots[&key.id]
        .value
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap()
        .material
        .pairing
        .clone();
    manager.counters.workers.insert(
        key,
        CounterWorker {
            worker: Worker {
                _listener: manager.budget.acquire().unwrap(),
                control: Arc::new(WorkerControl::default()),
                authenticated: Arc::new(AtomicBool::new(true)),
                pairing,
                thread: None,
            },
            consumption: Arc::new(AtomicU8::new(CLOSED)),
        },
    );
    manager.tick(&state, &host, &Stop::default(), now);
    assert_eq!(manager.counters.retries[&key].count, 0);
    assert_eq!(manager.counters.load_retries[&key.id].count, 0);
}

#[test]
fn idle_counter_snapshot_observes_generation_and_restore_fences() {
    for change in ["generation", "restore", "enrollment", "missing-material"] {
        let (fixture, host, mut manager) = configured();
        let (key, held) = hold(
            &mut manager,
            &fixture.state,
            &host,
            fixture.pairing.device_id,
        );
        let state = Arc::new(fixture.state);
        let now = Instant::now();
        manager.tick(&state, &host, &Stop::default(), now);
        assert!(!manager.counters.workers[&key].worker.control.cancelled());
        let registry = std::fs::read(state.coven_home.join("mobile/devices.json")).unwrap();
        match change {
            "generation" => {
                v2::prepare_direct(&state.coven_home, &state.registry, &host, key.id).unwrap();
            }
            "restore" => {
                atomic_replace_private(
                    &state.coven_home.join("mobile/.transport-restore.required"),
                    b"invalid",
                )
                .unwrap();
            }
            "enrollment" => {
                atomic_replace_private(
                    &state.coven_home.join("mobile/.initial-enrollment.json"),
                    b"invalid",
                )
                .unwrap();
            }
            "missing-material" => {
                std::fs::remove_file(
                    state
                        .coven_home
                        .join(format!("mobile/transport-{}.json", key.id)),
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        manager.tick(&state, &host, &Stop::default(), now);
        assert!(
            manager.counters.workers[&key].worker.control.cancelled(),
            "{change} did not invalidate idle counter authority"
        );
        assert_eq!(
            std::fs::read(state.coven_home.join("mobile/devices.json")).unwrap(),
            registry
        );
        drop(held);
    }
}

#[test]
fn unchanged_counter_snapshot_still_enforces_grant_time_windows() {
    for not_yet_active in [false, true] {
        let (fixture, host, mut manager) = configured();
        let (key, held) = hold(
            &mut manager,
            &fixture.state,
            &host,
            fixture.pairing.device_id,
        );
        let state = Arc::new(fixture.state);
        let now = Instant::now();
        manager.tick(&state, &host, &Stop::default(), now);
        let record = &mut manager.registry.value.as_mut().unwrap()[0];
        if not_yet_active {
            record.grant.issued_at = UtcTime::now();
            record.grant.not_before = UtcTime::now() + jiff::SignedDuration::from_hours(1);
            record.grant.expires_at = None;
        } else {
            record.grant.issued_at = UtcTime::now() - jiff::SignedDuration::from_hours(1);
            record.grant.not_before = record.grant.issued_at;
            record.grant.expires_at = Some(UtcTime::now() - jiff::SignedDuration::from_secs(1));
        }
        assert_eq!(
            authority::check_record(
                record,
                &manager.counters.workers[&key].worker.pairing,
                false,
                UtcTime::now()
            )
            .unwrap_err()
            .to_string(),
            "grant inactive"
        );
        let path = state.coven_home.join("mobile/devices.json");
        let measurement = Measurement::start(vec![path.clone()]);
        manager.tick(&state, &host, &Stop::default(), now);
        assert!(manager.counters.workers[&key].worker.control.cancelled());
        assert_eq!(measurement.count(&path), Counts::default());
        drop(held);
    }
}

#[test]
fn a_raced_host_identity_read_closes_the_counter_room() {
    let (fixture, host, mut manager) = configured();
    let (key, held) = hold(
        &mut manager,
        &fixture.state,
        &host,
        fixture.pairing.device_id,
    );
    let state = Arc::new(fixture.state);
    let now = Instant::now();
    manager.tick(&state, &host, &Stop::default(), now);
    assert!(!manager.counters.workers[&key].worker.control.cancelled());
    let path = state.coven_home.join("mobile/host-identity.json");
    let rewrite = move || {
        let bytes = std::fs::read(&path).unwrap();
        atomic_replace_private(&path, &bytes).unwrap();
    };
    rewrite(); // Make the next pass read, and race that read.
    manager.identity.after_load = Some(Box::new(rewrite));
    manager.tick(&state, &host, &Stop::default(), now);
    assert!(
        manager.identity.raced == Some(true),
        "the read was not raced"
    );
    assert!(manager.counters.workers[&key].worker.control.cancelled());
    drop(held);
}

#[test]
fn a_raced_registry_read_starts_no_counter_worker() {
    let (fixture, host, mut manager) = configured();
    let relay = transport::test_support::Relay::start_literal();
    let configuration = manager.configuration.as_mut().unwrap();
    configuration.endpoints = vec![relay.configuration()];
    configuration.save(&fixture.state.coven_home).unwrap();
    manager.endpoints = vec![Arc::new(relay.configuration().parse().unwrap())];
    let id = fixture.pairing.device_id;
    // Hand the pairing over to v2, then forget the synthetic worker.
    let (key, held) = hold(&mut manager, &fixture.state, &host, id);
    drop(held);
    drop(manager.counters.workers.remove(&key));
    let state = Arc::new(fixture.state);
    let writer = Arc::clone(&state);
    manager.registry.after_load = Some(Box::new(move || {
        writer.registry.rename(id, "Renamed".into()).unwrap();
    }));
    let now = Instant::now();
    manager.tick(&state, &host, &Stop::default(), now);
    assert!(manager.registry.raced.is_some(), "the read was not raced");
    assert!(
        manager.counters.workers.is_empty(),
        "a raced registry read started a counter worker"
    );
    manager.registry.after_load = None;
    // The legacy path refused the pairing, which now has v2 state.
    manager.tick(&state, &host, &Stop::default(), now);
    assert_eq!(
        manager.counters.workers.len(),
        routing::WINDOW as usize,
        "the stable pass did not start the window"
    );
}
