//! What a LAN observer can read from mDNS/DNS-SD packets, and the leak oracle
//! for local discovery privacy (#1529).
//!
//! This is the capture test that comes before any advertiser. It has three
//! parts: a parser for multicast DNS messages, an oracle that reports what an
//! advertisement reveals, and the proposed advertisement built by a pure
//! function so the oracle has something real to judge. Nothing here opens a
//! socket or is compiled outside tests. When an advertiser exists, its
//! packets go through the same [`leaks`] call.
//!
//! The oracle is necessary evidence, not a proof. It cannot see the TLS
//! certificate or any other answer of the advertised port, the address and
//! hardware address every packet carries, or timing. Those are listed with
//! the proposal on #1529.
use std::collections::BTreeMap;
use std::net::IpAddr;

/// The shortest byte string that counts when it recurs between captures.
pub(crate) const MIN_RECURRENCE: usize = 8;

const PTR: u16 = 12;
const TXT: u16 = 16;
const A: u16 = 1;
const AAAA: u16 = 28;
const SRV: u16 = 33;
const NSEC: u16 = 47;

/// A domain name as its labels, exactly as sent.
pub(crate) type Name = Vec<Vec<u8>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Data {
    Ptr(Name),
    Srv { port: u16, target: Name },
    Txt(Vec<Vec<u8>>),
    Address(IpAddr),
    Nsec { next: Name, types: Vec<u8> },
    Other(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub(crate) name: Name,
    pub(crate) kind: u16,
    pub(crate) data: Data,
}

/// Every question name and resource record of one packet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Message {
    pub(crate) questions: Vec<Name>,
    pub(crate) records: Vec<Record>,
}

struct Reader<'a> {
    packet: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let bytes = self.packet.get(self.at..self.at.checked_add(length)?)?;
        self.at += length;
        Some(bytes)
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.take(2)?.try_into().ok()?))
    }

    /// A name at the cursor, following compression pointers. A pointer must
    /// point backwards, which also bounds the walk.
    fn name(&mut self) -> Option<Name> {
        let (name, next) = name_at(self.packet, self.at)?;
        self.at = next;
        Some(name)
    }
}

fn name_at(packet: &[u8], mut at: usize) -> Option<(Name, usize)> {
    let mut labels = Name::new();
    let mut resume = None;
    let mut total = 0;
    loop {
        let length = usize::from(*packet.get(at)?);
        match length {
            0 => return Some((labels, resume.unwrap_or(at + 1))),
            1..=63 => {
                total += length + 1;
                if total > 255 {
                    return None;
                }
                labels.push(packet.get(at + 1..at + 1 + length)?.to_vec());
                at += 1 + length;
            }
            192..=255 => {
                let target = ((length & 0x3f) << 8) | usize::from(*packet.get(at + 1)?);
                if target >= at {
                    return None;
                }
                resume.get_or_insert(at + 2);
                at = target;
            }
            _ => return None,
        }
    }
}

impl Message {
    /// Parse one multicast DNS packet. `None` means the packet is malformed;
    /// the oracle reports that instead of skipping it.
    pub(crate) fn parse(packet: &[u8]) -> Option<Self> {
        let mut reader = Reader { packet, at: 4 };
        let questions = reader.u16()?;
        let records =
            usize::from(reader.u16()?) + usize::from(reader.u16()?) + usize::from(reader.u16()?);
        let mut message = Self::default();
        for _ in 0..questions {
            message.questions.push(reader.name()?);
            reader.take(4)?;
        }
        for _ in 0..records {
            let name = reader.name()?;
            let kind = reader.u16()?;
            reader.take(6)?;
            let length = usize::from(reader.u16()?);
            let end = reader.at.checked_add(length)?;
            let data = match kind {
                PTR => Data::Ptr(reader.name()?),
                SRV => {
                    reader.take(4)?;
                    Data::Srv {
                        port: reader.u16()?,
                        target: reader.name()?,
                    }
                }
                TXT => {
                    let mut strings = Vec::new();
                    while reader.at < end {
                        let length = usize::from(*reader.take(1)?.first()?);
                        strings.push(reader.take(length)?.to_vec());
                    }
                    Data::Txt(strings)
                }
                A => Data::Address(IpAddr::from(<[u8; 4]>::try_from(reader.take(4)?).ok()?)),
                AAAA => Data::Address(IpAddr::from(<[u8; 16]>::try_from(reader.take(16)?).ok()?)),
                NSEC => Data::Nsec {
                    next: reader.name()?,
                    types: reader.take(end.checked_sub(reader.at)?)?.to_vec(),
                },
                _ => Data::Other(reader.take(length)?.to_vec()),
            };
            if reader.at != end {
                return None;
            }
            message.records.push(Record { name, kind, data });
        }
        (reader.at == packet.len()).then_some(message)
    }
}

/// What the observer must not find, and what the advertiser is allowed to say.
pub(crate) struct Policy {
    /// The constant service type, for example `_coven-m._tcp.local`. Its labels
    /// and the DNS-SD enumeration name are the only names allowed to recur.
    pub(crate) service: &'static str,
    /// The one address the listener is bound to.
    pub(crate) bound: IpAddr,
    /// Whether a port may stay the same from one rotation to the next.
    pub(crate) stable_port: bool,
    /// Named byte strings that identify the host, its owner or a pairing, in
    /// every encoding the caller wants searched. Text is matched without case.
    pub(crate) secrets: Vec<(&'static str, Vec<u8>)>,
}

/// One period between rotations: every packet the advertiser sent in it.
pub(crate) struct Capture<'a> {
    pub(crate) label: &'static str,
    pub(crate) packets: &'a [Vec<u8>],
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Leak {
    Malformed {
        capture: &'static str,
    },
    Secret {
        capture: &'static str,
        secret: &'static str,
    },
    Recurrence {
        first: &'static str,
        second: &'static str,
        shared: Vec<u8>,
    },
    StablePort {
        first: &'static str,
        second: &'static str,
        port: u16,
    },
    Txt {
        capture: &'static str,
    },
    Address {
        capture: &'static str,
        address: IpAddr,
    },
    RecordType {
        capture: &'static str,
        kind: u16,
    },
    Name {
        capture: &'static str,
        name: String,
    },
}

fn text(name: &Name) -> String {
    name.iter()
        .map(|label| String::from_utf8_lossy(label).to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(".")
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|part| part.eq_ignore_ascii_case(needle))
}

fn shared(left: &[u8], right: &[u8]) -> Option<Vec<u8>> {
    left.windows(MIN_RECURRENCE)
        .find(|window| right.windows(MIN_RECURRENCE).any(|other| other == *window))
        .map(<[u8]>::to_vec)
}

/// What one capture exposes beyond protocol constants.
#[derive(Default)]
struct Exposed {
    /// Labels and other free bytes the advertiser chose.
    chosen: Vec<Vec<u8>>,
    ports: Vec<u16>,
}

/// Everything the captures reveal that the policy forbids. Empty means the
/// observer learned only that a host offering the service type is present.
pub(crate) fn leaks(captures: &[Capture<'_>], policy: &Policy) -> Vec<Leak> {
    let service = policy.service.to_ascii_lowercase();
    let enumeration = "_services._dns-sd._udp.local";
    let constant: Vec<&str> = service.split('.').chain(enumeration.split('.')).collect();
    let mut leaks = Vec::new();
    let mut exposed: BTreeMap<&'static str, Exposed> = BTreeMap::new();
    for capture in captures {
        let label = capture.label;
        let entry = exposed.entry(label).or_default();
        for packet in capture.packets {
            let Some(message) = Message::parse(packet) else {
                leaks.push(Leak::Malformed { capture: label });
                continue;
            };
            // Names are searched after decompression, and the raw packet as
            // well, so a secret split by a compression pointer is still found.
            let mut searched = vec![packet.clone()];
            let mut names: Vec<&Name> = message.questions.iter().collect();
            for record in &message.records {
                names.push(&record.name);
                match &record.data {
                    Data::Ptr(target) => names.push(target),
                    Data::Srv { port, target } => {
                        names.push(target);
                        entry.ports.push(*port);
                    }
                    Data::Txt(strings) => {
                        if strings.as_slice() != [Vec::<u8>::new()] {
                            leaks.push(Leak::Txt { capture: label });
                        }
                        entry.chosen.extend(strings.iter().cloned());
                    }
                    Data::Address(address) => {
                        if *address != policy.bound {
                            leaks.push(Leak::Address {
                                capture: label,
                                address: *address,
                            });
                        }
                    }
                    Data::Nsec { next, .. } => names.push(next),
                    Data::Other(bytes) => {
                        leaks.push(Leak::RecordType {
                            capture: label,
                            kind: record.kind,
                        });
                        entry.chosen.push(bytes.clone());
                    }
                }
            }
            for name in names {
                let dotted = text(name);
                searched.push(dotted.clone().into_bytes());
                // A name must be the service type, the enumeration name, or
                // one advertiser-chosen label in front of `local` or of the
                // service type. Anything else is a shape nobody reviewed.
                let known = dotted == service
                    || dotted == enumeration
                    || dotted
                        .split_once('.')
                        .is_some_and(|(_, rest)| rest == "local" || rest == service);
                if !known {
                    leaks.push(Leak::Name {
                        capture: label,
                        name: dotted.clone(),
                    });
                }
                if dotted != service && dotted != enumeration {
                    entry.chosen.extend(
                        name.iter()
                            .filter(|part| {
                                !constant.contains(
                                    &String::from_utf8_lossy(part).to_ascii_lowercase().as_str(),
                                )
                            })
                            .cloned(),
                    );
                }
            }
            for (secret, bytes) in &policy.secrets {
                if searched.iter().any(|haystack| contains(haystack, bytes)) {
                    leaks.push(Leak::Secret {
                        capture: label,
                        secret,
                    });
                }
            }
        }
    }
    let periods: Vec<_> = exposed.iter().collect();
    for (index, (first, left)) in periods.iter().enumerate() {
        for (second, right) in &periods[index + 1..] {
            for chosen in &left.chosen {
                if let Some(shared) = right.chosen.iter().find_map(|other| shared(chosen, other)) {
                    leaks.push(Leak::Recurrence {
                        first,
                        second,
                        shared,
                    });
                }
            }
            if !policy.stable_port {
                if let Some(port) = left.ports.iter().find(|port| right.ports.contains(port)) {
                    leaks.push(Leak::StablePort {
                        first,
                        second,
                        port: *port,
                    });
                }
            }
        }
    }
    leaks.sort();
    leaks.dedup();
    leaks
}

/// The advertisement proposed on #1529, as one unsolicited response: the
/// enumeration pointer, the service pointer, SRV, an empty TXT and the bound
/// address. `instance` and `host` are fresh random labels for each rotation.
/// Names after the first use compression pointers, as responders send them.
pub(crate) fn proposed_advertisement(
    service: &str,
    instance: &str,
    host: &str,
    port: u16,
    bound: IpAddr,
) -> Vec<u8> {
    fn name(packet: &mut Vec<u8>, labels: &[&str], pointer: Option<usize>) -> usize {
        let at = packet.len();
        for label in labels {
            packet.push(u8::try_from(label.len()).unwrap());
            packet.extend(label.as_bytes());
        }
        match pointer {
            Some(target) => packet.extend((0xc000 | u16::try_from(target).unwrap()).to_be_bytes()),
            None => packet.push(0),
        }
        at
    }
    fn record(packet: &mut Vec<u8>, kind: u16, data: impl FnOnce(&mut Vec<u8>)) {
        packet.extend(kind.to_be_bytes());
        packet.extend(0x8001_u16.to_be_bytes());
        packet.extend(120_u32.to_be_bytes());
        let length_at = packet.len();
        packet.extend([0, 0]);
        data(packet);
        let length = u16::try_from(packet.len() - length_at - 2).unwrap();
        packet[length_at..length_at + 2].copy_from_slice(&length.to_be_bytes());
    }
    let labels: Vec<&str> = service.split('.').collect();
    let mut packet = vec![0, 0, 0x84, 0, 0, 0];
    packet.extend(5_u16.to_be_bytes());
    packet.extend([0, 0, 0, 0]);
    // _services._dns-sd._udp.local PTR <service>
    name(
        &mut packet,
        &["_services", "_dns-sd", "_udp", "local"],
        None,
    );
    let mut service_at = 0;
    record(&mut packet, PTR, |packet| {
        service_at = name(packet, &labels, None);
    });
    let local_at = service_at
        + labels[..labels.len() - 1]
            .iter()
            .map(|label| label.len() + 1)
            .sum::<usize>();
    // <service> PTR <instance>.<service>
    name(&mut packet, &[], Some(service_at));
    let mut instance_at = 0;
    record(&mut packet, PTR, |packet| {
        instance_at = name(packet, &[instance], Some(service_at));
    });
    // <instance>.<service> SRV 0 0 <port> <host>.local
    name(&mut packet, &[], Some(instance_at));
    let mut host_at = 0;
    record(&mut packet, SRV, |packet| {
        packet.extend([0, 0, 0, 0]);
        packet.extend(port.to_be_bytes());
        host_at = name(packet, &[host], Some(local_at));
    });
    // <instance>.<service> TXT ""
    name(&mut packet, &[], Some(instance_at));
    record(&mut packet, TXT, |packet| packet.push(0));
    // <host>.local A or AAAA <bound>
    name(&mut packet, &[], Some(host_at));
    match bound {
        IpAddr::V4(address) => record(&mut packet, A, |packet| packet.extend(address.octets())),
        IpAddr::V6(address) => record(&mut packet, AAAA, |packet| packet.extend(address.octets())),
    }
    packet
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVICE: &str = "_coven-m._tcp.local";

    fn bound() -> IpAddr {
        "192.168.50.7".parse().unwrap()
    }

    /// A 26-character Base32 label from 16 bytes, as the proposal specifies.
    fn label(seed: u8) -> String {
        use sha2::{Digest, Sha256};
        let bytes = Sha256::digest([seed]);
        let mut bits = bytes[..16]
            .iter()
            .fold(0_u128, |all, byte| (all << 8) | u128::from(*byte));
        let mut out = String::new();
        for _ in 0..26 {
            // RFC 4648 Base32 in lower case: `a` to `z`, then `2` to `7`.
            let digit = u8::try_from(bits & 31).unwrap();
            out.push(char::from(if digit < 26 {
                b'a' + digit
            } else {
                b'2' + (digit - 26)
            }));
            bits >>= 5;
        }
        out
    }

    fn policy() -> Policy {
        Policy {
            service: SERVICE,
            bound: bound(),
            stable_port: false,
            secrets: vec![
                ("system hostname", b"owners-macbook-pro".to_vec()),
                ("user name", b"exampleowner".to_vec()),
                ("familiar name", b"Sage".to_vec()),
                (
                    "device id",
                    b"2b1f6c1e-8d0a-4c57-9a43-0f6d0e6f5a11".to_vec(),
                ),
                ("host key fingerprint", vec![0xa7; 32]),
            ],
        }
    }

    /// One rotation period of the proposed advertisement.
    fn period(seed: u8) -> Vec<Vec<u8>> {
        vec![proposed_advertisement(
            SERVICE,
            &label(seed),
            &label(seed + 100),
            40_000 + u16::from(seed),
            bound(),
        )]
    }

    fn judge(periods: &[(&'static str, Vec<Vec<u8>>)], policy: &Policy) -> Vec<Leak> {
        let captures: Vec<_> = periods
            .iter()
            .map(|(label, packets)| Capture { label, packets })
            .collect();
        leaks(&captures, policy)
    }

    #[test]
    fn the_proposed_advertisement_parses_to_exactly_the_reviewed_records() {
        let packet = proposed_advertisement(SERVICE, "instance", "host", 40_001, bound());
        let message = Message::parse(&packet).unwrap();
        let name = |dotted: &str| -> Name {
            dotted
                .split('.')
                .map(|label| label.as_bytes().to_vec())
                .collect()
        };
        assert_eq!(
            message.records,
            [
                Record {
                    name: name("_services._dns-sd._udp.local"),
                    kind: PTR,
                    data: Data::Ptr(name(SERVICE)),
                },
                Record {
                    name: name(SERVICE),
                    kind: PTR,
                    data: Data::Ptr(name("instance._coven-m._tcp.local")),
                },
                Record {
                    name: name("instance._coven-m._tcp.local"),
                    kind: SRV,
                    data: Data::Srv {
                        port: 40_001,
                        target: name("host.local"),
                    },
                },
                Record {
                    name: name("instance._coven-m._tcp.local"),
                    kind: TXT,
                    data: Data::Txt(vec![Vec::new()]),
                },
                Record {
                    name: name("host.local"),
                    kind: A,
                    data: Data::Address(bound()),
                },
            ]
        );
        // Truncation anywhere is malformed, never a shorter valid message.
        for length in 0..packet.len() {
            assert_eq!(Message::parse(&packet[..length]), None, "{length}");
        }
    }

    #[test]
    fn fresh_labels_and_ports_across_rotations_restarts_and_covens_leak_nothing() {
        let periods = [
            ("first rotation", period(1)),
            ("second rotation", period(2)),
            ("after restart", period(3)),
            ("second Coven", period(4)),
        ];
        assert_eq!(judge(&periods, &policy()), []);
        // IPv6 uses the same records with an AAAA address.
        let bound: IpAddr = "fd00::7".parse().unwrap();
        let packet = proposed_advertisement(SERVICE, &label(9), &label(10), 40_009, bound);
        let v6 = Policy { bound, ..policy() };
        assert_eq!(judge(&[("ipv6", vec![packet])], &v6), []);
    }

    /// One seeded capture per rule. Each must fail, and for that rule's reason.
    #[test]
    fn each_leak_is_reported_for_its_own_reason() {
        let advert = |instance: &str, host: &str, port: u16| {
            vec![proposed_advertisement(
                SERVICE,
                instance,
                host,
                port,
                bound(),
            )]
        };
        let clean = ("first rotation", period(1));
        let with = |label: &'static str, packets: Vec<Vec<u8>>| {
            judge(&[clean.clone(), (label, packets)], &policy())
        };

        // The system hostname as the SRV target, in another case.
        assert_eq!(
            with("hostname", advert(&label(2), "Owners-MacBook-Pro", 40_002)),
            [Leak::Secret {
                capture: "hostname",
                secret: "system hostname"
            }]
        );
        // A display name inside an otherwise random instance label.
        assert_eq!(
            with(
                "display",
                advert(&format!("sage-{}", &label(2)[..20]), &label(3), 40_002)
            ),
            [Leak::Secret {
                capture: "display",
                secret: "familiar name"
            }]
        );
        // A device identifier as the instance.
        assert_eq!(
            with(
                "device",
                advert("2b1f6c1e-8d0a-4c57-9a43-0f6d0e6f5a11", &label(3), 40_002)
            ),
            [Leak::Secret {
                capture: "device",
                secret: "device id"
            }]
        );
        // The same instance label after a rotation.
        assert_eq!(
            with("reused instance", advert(&label(1), &label(3), 40_002)),
            [Leak::Recurrence {
                first: "first rotation",
                second: "reused instance",
                shared: label(1).as_bytes()[..MIN_RECURRENCE].to_vec(),
            }]
        );
        // A label that keeps a stable eight-byte part.
        let partly = format!("{}{}", &label(2)[..18], &label(101)[4..12]);
        assert_eq!(
            with("stable part", advert(&label(2), &partly, 40_002)),
            [Leak::Recurrence {
                first: "first rotation",
                second: "stable part",
                shared: label(101).as_bytes()[4..12].to_vec(),
            }]
        );
        // The same port after a rotation, unless the policy allows it.
        let same_port = advert(&label(2), &label(3), 40_001);
        assert_eq!(
            with("same port", same_port.clone()),
            [Leak::StablePort {
                first: "first rotation",
                second: "same port",
                port: 40_001
            }]
        );
        let stable = Policy {
            stable_port: true,
            ..policy()
        };
        assert_eq!(
            judge(&[clean.clone(), ("same port", same_port)], &stable),
            []
        );
        // An address other than the bound one.
        let other: IpAddr = "10.0.0.9".parse().unwrap();
        assert_eq!(
            with(
                "other address",
                vec![proposed_advertisement(
                    SERVICE,
                    &label(2),
                    &label(3),
                    40_002,
                    other
                )]
            ),
            [Leak::Address {
                capture: "other address",
                address: other
            }]
        );
    }

    /// Leaks that need a packet the proposal's builder cannot produce.
    #[test]
    fn txt_content_unknown_records_odd_names_and_malformed_packets_are_reported() {
        let base = period(2).remove(0);
        let clean = ("first rotation", period(1));
        let with = |label: &'static str, packet: Vec<u8>| {
            judge(&[clean.clone(), (label, vec![packet])], &policy())
        };
        let txt_at = base
            .windows(4)
            .position(|part| part == [0, 16, 0x80, 1])
            .unwrap();
        // A TXT key, including a hint derived from the host key.
        let mut txt = base.clone();
        let hint = [&[9][..], b"v=1,h=", &[0xa7; 3]].concat();
        txt.splice(txt_at + 8..txt_at + 11, [&[0, 10][..], &hint].concat());
        assert_eq!(with("txt", txt), [Leak::Txt { capture: "txt" }]);
        // A record type nobody reviewed, here HINFO with the platform.
        let mut hinfo = base.clone();
        hinfo[txt_at + 1] = 13;
        assert_eq!(
            with("hinfo", hinfo),
            [Leak::RecordType {
                capture: "hinfo",
                kind: 13
            }]
        );
        // A second, unrelated service on the same host.
        let other = proposed_advertisement("_ssh._tcp.local", &label(2), &label(3), 22, bound());
        assert!(with("other service", other).contains(&Leak::Name {
            capture: "other service",
            name: "_ssh._tcp.local".into(),
        }));
        // A packet cut short is reported, not skipped.
        assert_eq!(
            with("cut", base[..base.len() - 1].to_vec()),
            [Leak::Malformed { capture: "cut" }]
        );
        // A compression pointer that does not point backwards.
        let mut looped = base.clone();
        let pointer = looped.len() - 16;
        looped[pointer..pointer + 2].copy_from_slice(&[0xc0, u8::MAX]);
        assert_eq!(with("loop", looped), [Leak::Malformed { capture: "loop" }]);
    }
}
