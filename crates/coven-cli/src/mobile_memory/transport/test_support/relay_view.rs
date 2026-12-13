//! What a relay operator can read from one connection, and the recurrence
//! oracle for multi-Coven unlinkability (#1530).
//!
//! A relay terminates TLS, so it reads the HTTP upgrade and every WebSocket
//! frame a peer sends. [`Connection::parse`] turns those bytes into labelled
//! values. [`links`] reports each byte string of [`MIN_RECURRENCE`] bytes or
//! more that two connections share, as sent or in a decoded form, unless both
//! sides sent it as an allowlisted protocol constant.
//!
//! The oracle is evidence about application bytes only. It says nothing about
//! what a relay learns from addresses, timing, connection order or sizes; the
//! journey that uses it records those separately. A value shorter than the
//! threshold is never reported, so a short stable value would pass unseen.
//! Every value the endpoints derive is 16 bytes or longer.
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use std::collections::HashSet;

/// The shortest shared byte string that counts as a link. Eight random bytes
/// collide by chance with probability 2^-64 per pair of positions.
pub(crate) const MIN_RECURRENCE: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Value {
    pub(crate) label: String,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) opcode: u8,
    pub(crate) length: usize,
}

/// Everything one peer sent on one relay connection.
#[derive(Debug, Default)]
pub(crate) struct Connection {
    pub(crate) values: Vec<Value>,
    pub(crate) frames: Vec<Frame>,
}

impl Connection {
    fn push(&mut self, label: impl Into<String>, bytes: &[u8]) {
        self.values.push(Value {
            label: label.into(),
            bytes: bytes.to_vec(),
        });
    }

    /// The first value with this label, as sent.
    pub(crate) fn value(&self, label: &str) -> Option<&[u8]> {
        self.values
            .iter()
            .find(|value| value.label == label)
            .map(|value| value.bytes.as_slice())
    }

    /// The first value with this label, decoded from unpadded URL-safe Base64.
    pub(crate) fn decoded(&self, label: &str) -> Option<Vec<u8>> {
        URL_SAFE_NO_PAD.decode(self.value(label)?).ok()
    }

    /// Parse the bytes a peer sent: an HTTP/1.1 upgrade request, then WebSocket
    /// frames. Nothing is dropped. Bytes that do not parse are kept as a value,
    /// so the oracle still compares them.
    pub(crate) fn parse(inbound: &[u8]) -> Self {
        let mut connection = Self::default();
        let Some(end) = inbound.windows(4).position(|part| part == b"\r\n\r\n") else {
            connection.push("unparsed bytes", inbound);
            return connection;
        };
        let mut lines = inbound[..end]
            .split(|byte| *byte == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line));
        connection.request_line(lines.next().unwrap_or_default());
        for line in lines {
            connection.header(line);
        }
        connection.frames(&inbound[end + 4..]);
        connection
    }

    fn request_line(&mut self, line: &[u8]) {
        let parts: Vec<&[u8]> = line.split(|byte| *byte == b' ').collect();
        let [method, target, version] = parts.as_slice() else {
            self.push("unparsed request line", line);
            return;
        };
        self.push("method", method);
        self.push("http version", version);
        let (path, query) = match target.iter().position(|byte| *byte == b'?') {
            Some(at) => (&target[..at], &target[at + 1..]),
            None => (*target, &[][..]),
        };
        self.push("path", path);
        for pair in query
            .split(|byte| *byte == b'&')
            .filter(|pair| !pair.is_empty())
        {
            match pair.iter().position(|byte| *byte == b'=') {
                Some(at) => self.push(
                    format!("query {}", String::from_utf8_lossy(&pair[..at])),
                    &pair[at + 1..],
                ),
                None => self.push("unparsed query pair", pair),
            }
        }
    }

    fn header(&mut self, line: &[u8]) {
        let Some(at) = line.iter().position(|byte| *byte == b':') else {
            self.push("unparsed header line", line);
            return;
        };
        let name = String::from_utf8_lossy(&line[..at]).to_ascii_lowercase();
        let value = line[at + 1..].trim_ascii();
        // The scheme is a constant next to a secret. Split them, or two
        // credentials that start with the same character would share
        // `Bearer ` plus one byte.
        if name == "authorization" {
            if let Some(at) = value.iter().position(|byte| *byte == b' ') {
                self.push("header authorization scheme", &value[..at]);
                self.push("header authorization credential", &value[at + 1..]);
                return;
            }
        }
        self.push(format!("header {name}"), value);
    }

    fn frames(&mut self, mut rest: &[u8]) {
        while !rest.is_empty() {
            let Some((opcode, payload, used)) = frame(rest) else {
                self.push("unparsed frame bytes", rest);
                return;
            };
            self.frames.push(Frame {
                opcode,
                length: payload.len(),
            });
            let name = match opcode {
                0x0 => "continuation",
                0x1 => "text",
                0x2 => "binary",
                0x8 => "close",
                0x9 => "ping",
                0xA => "pong",
                _ => "reserved",
            };
            self.push(format!("frame {name}"), &payload);
            rest = &rest[used..];
        }
    }
}

/// One WebSocket frame: its opcode, its payload with any mask removed, and the
/// number of bytes it occupied.
fn frame(bytes: &[u8]) -> Option<(u8, Vec<u8>, usize)> {
    let (&first, &second) = (bytes.first()?, bytes.get(1)?);
    let (length, mut at) = match second & 0x7f {
        126 => (
            usize::from(u16::from_be_bytes(bytes.get(2..4)?.try_into().ok()?)),
            4,
        ),
        127 => (
            usize::try_from(u64::from_be_bytes(bytes.get(2..10)?.try_into().ok()?)).ok()?,
            10,
        ),
        short => (usize::from(short), 2),
    };
    let mask = if second & 0x80 != 0 {
        let mask: [u8; 4] = bytes.get(at..at + 4)?.try_into().ok()?;
        at += 4;
        Some(mask)
    } else {
        None
    };
    let mut payload = bytes.get(at..at.checked_add(length)?)?.to_vec();
    if let Some(mask) = mask {
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
    }
    Some((first & 0x0f, payload, at + length))
}

/// The bytes as sent, plus every decoding a relay could try on a text token:
/// unpadded URL-safe Base64, standard Base64 and hexadecimal.
fn forms(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut forms = vec![bytes.to_vec()];
    let token = |byte: &u8| byte.is_ascii_alphanumeric() || b"-_+/=".contains(byte);
    for token in bytes
        .split(|byte| !token(byte))
        .filter(|token| token.len() >= MIN_RECURRENCE)
    {
        forms.extend(
            [
                URL_SAFE_NO_PAD.decode(token).ok(),
                STANDARD.decode(token).ok(),
                hex(token),
            ]
            .into_iter()
            .flatten()
            .filter(|decoded| decoded.len() >= MIN_RECURRENCE),
        );
    }
    forms
}

fn hex(token: &[u8]) -> Option<Vec<u8>> {
    let digit = |byte: u8| {
        char::from(byte)
            .to_digit(16)
            .and_then(|d| u8::try_from(d).ok())
    };
    if !token.len().is_multiple_of(2) {
        return None;
    }
    token
        .chunks(2)
        .map(|pair| Some((digit(pair[0])? << 4) | digit(pair[1])?))
        .collect()
}

/// The longest run both byte strings share, if it reaches the threshold.
fn shared(left: &[u8], right: &[u8]) -> Option<Vec<u8>> {
    if left.len() < MIN_RECURRENCE || right.len() < MIN_RECURRENCE {
        return None;
    }
    let windows: HashSet<&[u8]> = left.windows(MIN_RECURRENCE).collect();
    let mut best: Option<&[u8]> = None;
    let mut at = 0;
    while at + MIN_RECURRENCE <= right.len() {
        if !windows.contains(&right[at..at + MIN_RECURRENCE]) {
            at += 1;
            continue;
        }
        // Extend to the longest run that also occurs in `left`.
        let mut end = at + MIN_RECURRENCE;
        while end < right.len()
            && left
                .windows(end + 1 - at)
                .any(|part| part == &right[at..=end])
        {
            end += 1;
        }
        if best.is_none_or(|best| best.len() < end - at) {
            best = Some(&right[at..end]);
        }
        at = end;
    }
    best.map(<[u8]>::to_vec)
}

/// Values that are not evidence of a link.
pub(crate) struct Allow {
    /// A value is exempt only when its label and bytes both match exactly.
    constants: Vec<(&'static str, &'static [u8])>,
    /// Labels whose value names the relay itself, whatever it is.
    relay_named: Vec<&'static str>,
}

impl Allow {
    /// What every Coven endpoint sends to every relay. Protocol values under
    /// eight bytes (`GET`, `/ws`, `v=1`, `role=client`, `Bearer`, `13`) cannot
    /// produce a link and need no entry.
    pub(crate) fn production() -> Self {
        Self {
            constants: vec![
                ("http version", b"HTTP/1.1"),
                ("header upgrade", b"websocket"),
                ("header connection", b"Upgrade"),
            ],
            // Two Covens on one relay necessarily name the same relay.
            relay_named: vec!["header host"],
        }
    }

    /// Production constants plus the fixture's registration ping, which no
    /// production endpoint sends.
    pub(crate) fn fixture() -> Self {
        let mut allow = Self::production();
        allow
            .constants
            .push(("frame ping", b"registration-fixture"));
        allow
    }

    fn exempt(&self, value: &Value) -> bool {
        self.relay_named.contains(&value.label.as_str())
            || self
                .constants
                .iter()
                .any(|(label, bytes)| value.label == *label && value.bytes == *bytes)
    }
}

/// One byte string two connections share.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Link {
    pub(crate) left: String,
    pub(crate) right: String,
    pub(crate) shared: Vec<u8>,
}

/// Every link between two connections. Empty means the relay found no
/// application byte string that ties one to the other.
pub(crate) fn links(left: &Connection, right: &Connection, allow: &Allow) -> Vec<Link> {
    let observed = |connection: &Connection| -> Vec<(String, Vec<Vec<u8>>)> {
        connection
            .values
            .iter()
            .filter(|value| !allow.exempt(value))
            .map(|value| (value.label.clone(), forms(&value.bytes)))
            .collect()
    };
    let (left, right) = (observed(left), observed(right));
    let mut links = Vec::new();
    for (left_label, left_forms) in &left {
        for (right_label, right_forms) in &right {
            let found = left_forms
                .iter()
                .find_map(|left| right_forms.iter().find_map(|right| shared(left, right)));
            if let Some(shared) = found {
                links.push(Link {
                    left: left_label.clone(),
                    right: right_label.clone(),
                    shared,
                });
            }
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A masked client frame, as an endpoint sends it.
    fn masked(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
        let mut frame = vec![0x80 | opcode];
        match payload.len() {
            length @ 0..=125 => frame.push(0x80 | u8::try_from(length).unwrap()),
            length @ 126..=65535 => {
                frame.push(0x80 | 126);
                frame.extend(u16::try_from(length).unwrap().to_be_bytes());
            }
            length => {
                frame.push(0x80 | 127);
                frame.extend(u64::try_from(length).unwrap().to_be_bytes());
            }
        }
        frame.extend(mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % 4]),
        );
        frame
    }

    /// The bytes one endpoint sends: the production upgrade shape, then frames.
    fn sent(room: &[u8], credential: &[u8], key: &[u8; 16], frames: &[(u8, &[u8])]) -> Vec<u8> {
        let mut bytes = format!(
            "GET /ws?v=1&room={}&role=client HTTP/1.1\r\nHost: relay.example:443\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {}\r\nauthorization: Bearer {}\r\n\r\n",
            URL_SAFE_NO_PAD.encode(room),
            STANDARD.encode(key),
            URL_SAFE_NO_PAD.encode(credential),
        )
        .into_bytes();
        for (index, (opcode, payload)) in frames.iter().enumerate() {
            bytes.extend(masked(
                *opcode,
                payload,
                [key[0], key[1], key[2], u8::try_from(index).unwrap()],
            ));
        }
        bytes
    }

    /// Distinct bytes per tag with no eight-byte run in common between tags.
    fn fill<const N: usize>(tag: u8) -> [u8; N] {
        use sha2::{Digest, Sha256};
        let mut out = [0; N];
        for (index, chunk) in out.chunks_mut(32).enumerate() {
            let block = Sha256::digest([tag, u8::try_from(index).unwrap()]);
            chunk.copy_from_slice(&block[..chunk.len()]);
        }
        out
    }

    fn independent(tag: u8) -> Vec<u8> {
        sent(
            &fill::<32>(tag),
            &fill::<32>(tag + 1),
            &fill::<16>(tag + 2),
            &[(0x2, &fill::<96>(tag + 3)), (0x9, b"")],
        )
    }

    fn labels(links: &[Link]) -> Vec<(&str, &str)> {
        links
            .iter()
            .map(|link| (link.left.as_str(), link.right.as_str()))
            .collect()
    }

    #[test]
    fn the_parser_reads_the_production_upgrade_and_unmasks_frames() {
        let (room, credential) = (fill::<32>(1), fill::<32>(2));
        let payload = fill::<300>(4);
        let connection = Connection::parse(&sent(
            &room,
            &credential,
            &fill::<16>(3),
            &[(0x2, &payload), (0x9, b"registration-fixture")],
        ));
        assert_eq!(connection.decoded("query room").unwrap(), room);
        assert_eq!(connection.value("query role").unwrap(), b"client");
        assert_eq!(
            connection.value("header authorization scheme").unwrap(),
            b"Bearer"
        );
        assert_eq!(
            connection
                .decoded("header authorization credential")
                .unwrap(),
            credential
        );
        assert_eq!(connection.value("frame binary").unwrap(), payload);
        assert_eq!(
            connection.frames,
            [
                Frame {
                    opcode: 0x2,
                    length: 300
                },
                Frame {
                    opcode: 0x9,
                    length: 20
                }
            ]
        );
        assert!(
            connection
                .values
                .iter()
                .all(|value| !value.label.starts_with("unparsed")),
            "{:?}",
            connection.values
        );
    }

    #[test]
    fn independent_connections_have_no_link() {
        let (left, right) = (
            Connection::parse(&independent(10)),
            Connection::parse(&independent(20)),
        );
        assert_eq!(links(&left, &right, &Allow::production()), []);
    }

    #[test]
    fn a_shared_room_credential_or_payload_is_a_link() {
        let base = Connection::parse(&independent(10));
        let room = sent(&fill::<32>(10), &fill::<32>(31), &fill::<16>(32), &[]);
        let credential = sent(&fill::<32>(40), &fill::<32>(11), &fill::<16>(42), &[]);
        let mut payload = fill::<64>(50).to_vec();
        payload[20..28].copy_from_slice(&fill::<96>(13)[40..48]);
        let frame = sent(
            &fill::<32>(60),
            &fill::<32>(61),
            &fill::<16>(62),
            &[(0x2, &payload)],
        );
        for (bytes, expected) in [
            (room, ("query room", "query room")),
            (
                credential,
                (
                    "header authorization credential",
                    "header authorization credential",
                ),
            ),
            (frame, ("frame binary", "frame binary")),
        ] {
            let found = links(&base, &Connection::parse(&bytes), &Allow::production());
            assert_eq!(labels(&found), [expected]);
        }
    }

    #[test]
    fn a_value_sent_in_another_encoding_or_place_is_still_a_link() {
        let base = Connection::parse(&independent(10));
        let room = fill::<32>(10);
        let as_hex: String = room.iter().map(|byte| format!("{byte:02x}")).collect();
        for payload in [
            room.to_vec(),
            as_hex.into_bytes(),
            STANDARD.encode(room).into_bytes(),
        ] {
            let other = Connection::parse(&sent(
                &fill::<32>(70),
                &fill::<32>(71),
                &fill::<16>(72),
                &[(0x1, &payload)],
            ));
            assert_eq!(
                labels(&links(&base, &other, &Allow::production())),
                [("query room", "frame text")]
            );
        }
    }

    #[test]
    fn seven_shared_bytes_are_below_the_threshold_and_eight_are_not() {
        let base = Connection::parse(&independent(10));
        for (length, linked) in [(7, false), (8, true)] {
            let mut payload = fill::<64>(80).to_vec();
            payload[9..9 + length].copy_from_slice(&fill::<96>(13)[..length]);
            let other = Connection::parse(&sent(
                &fill::<32>(81),
                &fill::<32>(82),
                &fill::<16>(83),
                &[(0x2, &payload)],
            ));
            let found = links(&base, &other, &Allow::production());
            assert_eq!(!found.is_empty(), linked, "{length} shared bytes");
            if linked {
                assert_eq!(found[0].shared, fill::<96>(13)[..8]);
            }
        }
    }

    #[test]
    fn a_stable_header_or_unparsed_tail_is_a_link_and_only_exact_constants_are_exempt() {
        let extra = |tag: u8, header: &str, tail: &[u8]| {
            let mut bytes = independent(tag);
            let at = bytes
                .windows(4)
                .position(|part| part == b"\r\n\r\n")
                .unwrap();
            bytes.splice(at..at, format!("\r\n{header}").into_bytes());
            bytes.extend_from_slice(tail);
            Connection::parse(&bytes)
        };
        // A header both peers send with the same value.
        let found = links(
            &extra(10, "X-Client: coven-ios/1.4.2", b""),
            &extra(20, "X-Client: coven-ios/1.4.2", b""),
            &Allow::production(),
        );
        assert_eq!(labels(&found), [("header x-client", "header x-client")]);
        // An allowlisted label with another value is not exempt.
        let found = links(
            &extra(10, "Upgrade: websocket-private", b""),
            &extra(20, "Upgrade: websocket-private", b""),
            &Allow::production(),
        );
        assert!(labels(&found).contains(&("header upgrade", "header upgrade")));
        // Bytes after the last whole frame are compared, not dropped.
        let tail = [0x82, 0xfe, 0x01, 0x00, 9, 9, 9, 9, 1, 2, 3, 4, 5, 6, 7, 8];
        let found = links(
            &extra(10, "X-A: 1", &tail),
            &extra(20, "X-B: 2", &tail),
            &Allow::production(),
        );
        assert_eq!(
            labels(&found),
            [("unparsed frame bytes", "unparsed frame bytes")]
        );
        // The fixture ping is exempt only under the fixture allowlist.
        let ping = |tag: u8| {
            Connection::parse(&sent(
                &fill::<32>(tag),
                &fill::<32>(tag + 1),
                &fill::<16>(tag + 2),
                &[(0x9, b"registration-fixture")],
            ))
        };
        assert_eq!(links(&ping(10), &ping(20), &Allow::fixture()), []);
        assert_eq!(
            labels(&links(&ping(10), &ping(20), &Allow::production())),
            [("frame ping", "frame ping")]
        );
    }
}
