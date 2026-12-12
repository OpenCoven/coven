//! Relay-only capture harness for multi-Coven unlinkability (#1530).
//!
//! Each Coven here is a separate installation: its own home, host identity,
//! device registry, production runtime and relay router. A device is enrolled
//! with each, rotates its routing generation once and reconnects on several
//! counter rooms. The relay records what every peer sent it, per connection,
//! after TLS termination. The oracle in `relay_view` then looks for any byte
//! string of eight bytes or more that two connections share.
//!
//! What this proves. Under the relay's view of application bytes, connections
//! in different rooms share nothing, whether the rooms belong to two Covens,
//! to two routing generations of one pairing, or to two counter rooms of one
//! generation. That holds for a device with pairwise keys and for a device
//! that reuses one key with both Covens.
//!
//! What it does not prove. The Covens run one after the other in one process,
//! because the gateway state is a process singleton, so nothing here measures
//! timing. Both use a loopback relay, so nothing here measures addresses. The
//! relay still learns the peer address, connection times and order, the role,
//! and every frame size. Frame sizes are compared below so that a size which
//! depends on the pairing would fail, but equal sizes are themselves a
//! residual observation: a relay can tell a Coven connection from other
//! traffic. LAN discovery (#1529) and the active-probe review are not covered.
use super::*;
use crate::mobile_memory::transport::test_support::relay_view::{links, Allow, Connection, Link};
use std::collections::{BTreeMap, BTreeSet};

/// Relay reconnections observed per routing generation.
const RECONNECTS: usize = 2;
/// Routing generations observed per Coven: the first handover and one rotation.
const GENERATIONS: u64 = 2;

struct Observed {
    /// One entry per relay connection, in accept order: what that peer sent.
    connections: Vec<Connection>,
    /// Every byte the relay read or wrote, as the existing captures use.
    raw: Vec<u8>,
    /// Each generation's pairing, as the device verified it.
    pairings: Vec<Pairing>,
    /// The room and credential the device derived for each connection attempt.
    derived: Vec<([u8; 32], [u8; 32])>,
}

/// One installation, one device, `GENERATIONS` generations and `RECONNECTS`
/// admitted relay connections in each, with a signed read on every channel.
fn observe(device_seed: u8) -> Observed {
    let mut host = Host::new();
    let phone = host.enroll(device_seed);
    host.start();
    let (mut pairings, mut derived) = (Vec::new(), Vec::new());
    for generation in 0..GENERATIONS {
        let (committed, pairing) = phone.handover(&host, Assurance::Possession);
        assert_eq!(committed, generation);
        pairings.push(pairing);
        for _ in 0..RECONNECTS {
            let attempt = v2::device::begin(
                phone.home.path(),
                &host.key,
                phone.id,
                phone.key.verifying_key(),
                Transport::Relay,
            )
            .unwrap();
            let (room, credential) = attempt.rendezvous().unwrap();
            derived.push((room, *credential));
            drop(attempt);
            let mut live = phone.connect(&host, Transport::Relay);
            let reply = live.exchange(&phone.request("GET", DEVICE, &[])).unwrap();
            assert_eq!(reply.outcome(), (200, ""));
            assert_eq!(reply.data()["id"], phone.id.to_string());
        }
    }
    host.stop();
    Observed {
        // A socket that closed before it sent anything has nothing to compare.
        connections: host
            .relay
            .transcripts()
            .iter()
            .filter(|transcript| !transcript.inbound.is_empty())
            .map(|transcript| Connection::parse(&transcript.inbound))
            .collect(),
        raw: host.relay.captured(),
        pairings,
        derived,
    }
}

fn room(connection: &Connection) -> Vec<u8> {
    connection
        .decoded("query room")
        .expect("a relay connection carried no room")
}

fn role(connection: &Connection) -> &[u8] {
    connection.value("query role").unwrap()
}

fn describe(found: &[Link]) -> String {
    found
        .iter()
        .map(|link| {
            format!(
                "{} / {} share {} bytes",
                link.left,
                link.right,
                link.shared.len()
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The capture is the production protocol and the parser read all of it.
fn assert_capture_is_real(name: &str, observed: &Observed) {
    for connection in &observed.connections {
        // A frame cut short by a cancelled worker stays in the comparison as
        // raw bytes. Anything else the parser could not read is a protocol
        // shape this harness does not understand, and it must say so.
        let unread: Vec<&str> = connection
            .values
            .iter()
            .map(|value| value.label.as_str())
            .filter(|label| label.starts_with("unparsed") && *label != "unparsed frame bytes")
            .collect();
        assert!(
            unread.is_empty(),
            "{name}: the parser could not read a relay connection: {unread:?}"
        );
    }
    // Known answer: every room and credential the device derived reached the
    // relay on a client connection, exactly as derived.
    for (derived_room, credential) in &observed.derived {
        assert!(
            observed.connections.iter().any(|connection| {
                role(connection) == b"client"
                    && room(connection) == derived_room
                    && connection
                        .decoded("header authorization credential")
                        .is_some_and(|sent| sent == credential)
            }),
            "{name}: a derived room never reached the relay"
        );
    }
    let rooms = |wanted: &[u8]| -> BTreeSet<Vec<u8>> {
        observed
            .connections
            .iter()
            .filter(|connection| role(connection) == wanted)
            .map(room)
            .collect()
    };
    let (host_rooms, client_rooms) = (rooms(b"host"), rooms(b"client"));
    let admitted = client_rooms.intersection(&host_rooms).count();
    assert!(
        admitted >= RECONNECTS * usize::try_from(GENERATIONS).unwrap(),
        "{name}: only {admitted} rooms were joined by both roles"
    );
    assert!(
        host_rooms.len() > admitted,
        "{name}: the daemon joined no room ahead of the device"
    );
}

/// Positive control on real bytes: the relay pairs a host and a client by
/// their room, so the oracle must report that link. If it reports nothing for
/// two connections known to be linked, an empty result elsewhere means nothing.
fn assert_oracle_sees_the_room_link(name: &str, observed: &Observed) {
    let pair = observed.connections.iter().find_map(|host| {
        let client = observed.connections.iter().find(|client| {
            role(client) == b"client" && role(host) == b"host" && room(client) == room(host)
        })?;
        Some((host, client))
    });
    let (host, client) = pair.unwrap_or_else(|| panic!("{name}: no room has both roles"));
    let found = links(host, client, &Allow::fixture());
    assert!(
        found
            .iter()
            .any(|link| link.left == "query room" && link.right == "query room"),
        "{name}: the oracle missed the room both roles sent: {}",
        describe(&found)
    );
}

fn assert_unlinked(left: (&str, &Observed), right: (&str, &Observed)) -> usize {
    let mut compared = 0;
    for (a, first) in left.1.connections.iter().enumerate() {
        for (b, second) in right.1.connections.iter().enumerate() {
            // Within one installation, the two roles of one room are linked
            // by construction. Every other pair must share nothing.
            if std::ptr::eq(left.1, right.1) && (b <= a || room(first) == room(second)) {
                continue;
            }
            let found = links(first, second, &Allow::fixture());
            assert!(
                found.is_empty(),
                "{} connection {a} and {} connection {b} are linkable at the relay: {}",
                left.0,
                right.0,
                describe(&found)
            );
            compared += 1;
        }
    }
    compared
}

/// The length of each role's first binary frame, across every connection that
/// sent one. A length that varied with the pairing would identify it.
fn first_frame_lengths(all: &[(&str, &Observed)]) -> BTreeMap<Vec<u8>, BTreeSet<usize>> {
    let mut lengths: BTreeMap<Vec<u8>, BTreeSet<usize>> = BTreeMap::new();
    for (_, observed) in all {
        for connection in &observed.connections {
            if let Some(frame) = connection.frames.iter().find(|frame| frame.opcode == 0x2) {
                lengths
                    .entry(role(connection).to_vec())
                    .or_default()
                    .insert(frame.length);
            }
        }
    }
    lengths
}

#[test]
fn one_device_on_two_covens_is_unlinkable_at_the_relay() {
    let _guard = super::super::super::tests::TEST_GATEWAY_LOCK
        .lock()
        .unwrap();
    // Pairwise device keys, as the contract requires, and then the worst
    // case: a device that presents one key to a third installation as well.
    let first = observe(42);
    let second = observe(62);
    let reused = observe(42);
    let all = [
        ("first Coven", &first),
        ("second Coven", &second),
        ("reused-key Coven", &reused),
    ];
    assert_eq!(
        first.pairings[0].device_key, reused.pairings[0].device_key,
        "the reused-key control did not reuse the device key"
    );
    assert_ne!(first.pairings[0].device_key, second.pairings[0].device_key);

    let mut compared = 0;
    for (name, observed) in all {
        assert_capture_is_real(name, observed);
        assert_oracle_sees_the_room_link(name, observed);
    }
    for (index, left) in all.iter().enumerate() {
        for right in &all[index..] {
            compared += assert_unlinked(*left, *right);
        }
    }

    // No stable identifier of any pairing appears in any capture, including
    // the captures of the installations it does not belong to.
    let mut markers = Vec::new();
    for (_, observed) in all {
        for pairing in &observed.pairings {
            markers.extend(stable_identifier_markers(pairing));
        }
    }
    markers.push(("request path", DEVICE.as_bytes().to_vec()));
    markers.push(("request header", b"x-coven-device".to_vec()));
    for (_, observed) in all {
        assert_bytes_exclude(&observed.raw, &markers);
    }

    let lengths = first_frame_lengths(&all);
    for (role, lengths) in &lengths {
        assert_eq!(
            lengths.len(),
            1,
            "the first {} frame has a pairing-dependent length: {lengths:?}",
            String::from_utf8_lossy(role)
        );
    }
    let labels: BTreeSet<&str> = all
        .iter()
        .flat_map(|(_, observed)| &observed.connections)
        .flat_map(|connection| &connection.values)
        .map(|value| value.label.as_str())
        .collect();
    // The relay-visible shape is reviewed, not open-ended. A new header, query
    // key or frame kind fails here until someone decides what it reveals.
    let reviewed = BTreeSet::from([
        "method",
        "path",
        "http version",
        "query v",
        "query room",
        "query role",
        "header host",
        "header connection",
        "header upgrade",
        "header sec-websocket-version",
        "header sec-websocket-key",
        "header authorization scheme",
        "header authorization credential",
        "frame binary",
        "frame ping",
        "frame pong",
        "frame close",
        "unparsed frame bytes",
    ]);
    let unreviewed: Vec<_> = labels.difference(&reviewed).collect();
    assert!(
        unreviewed.is_empty(),
        "the relay saw values nobody reviewed: {unreviewed:?}"
    );
    println!(
        "v2-unlinkability relay-capture installations={} connections={:?} pairs_compared={compared} links=0 labels={} first_frame_lengths={:?}",
        all.len(),
        all.map(|(_, observed)| observed.connections.len()),
        labels.len(),
        lengths
            .iter()
            .map(|(role, lengths)| (String::from_utf8_lossy(role).into_owned(), lengths.clone()))
            .collect::<Vec<_>>()
    );
}
