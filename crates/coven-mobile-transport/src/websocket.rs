//! Bounded outbound WSS. TLS authenticates only the broker; Noise authenticates peers.
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use tungstenite::{
    client::IntoClientRequest, protocol::WebSocketConfig, stream::MaybeTlsStream, Message,
    WebSocket,
};
use url::Url;
use zeroize::Zeroize;

use super::cancellation::{Attempt, Cancellation};
use super::network::{self, remaining};
use super::{Records, MAX_RECORD_BYTES};

/// Idle keepalive for an authenticated relay socket (#1609). After this long
/// without an inbound frame the endpoint sends a WebSocket ping. The relay
/// answers pings itself and resets its 120-second idle timer on every inbound
/// frame, so this cadence holds the socket open with a four-ping margin.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
/// A frame (normally the relay's pong) must arrive this soon after a ping, or
/// the path is dead and the idle wait fails. Dead-relay detection is therefore
/// bounded by `KEEPALIVE_INTERVAL + KEEPALIVE_BUDGET`; the opposite peer's
/// departure is reported by the relay with a close frame as soon as it notices.
pub const KEEPALIVE_BUDGET: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
struct Keepalive {
    interval: Duration,
    budget: Duration,
}

impl Default for Keepalive {
    fn default() -> Self {
        Self {
            interval: KEEPALIVE_INTERVAL,
            budget: KEEPALIVE_BUDGET,
        }
    }
}

/// No Debug/Display implementation: URLs may carry private deployment metadata.
pub struct RelayEndpoint {
    url: Url,
    trust: Option<Arc<rustls::ClientConfig>>,
}

/// Operator-selected trust is scoped to this endpoint, never learned from a relay.
/// Empty roots select the normal WebPKI roots; nonempty roots replace that set.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Zeroize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct EndpointConfig {
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ca_certificates: Vec<String>,
}

impl EndpointConfig {
    pub fn parse(&self) -> Result<RelayEndpoint> {
        let mut endpoint = RelayEndpoint::parse(&self.url)?;
        ensure!(
            self.ca_certificates.len() <= 4,
            "too many relay certificate authorities"
        );
        if !self.ca_certificates.is_empty() {
            let mut roots = rustls::RootCertStore::empty();
            for encoded in &self.ca_certificates {
                ensure!(
                    encoded.len() <= 10923,
                    "relay certificate authority too large"
                );
                let der = URL_SAFE_NO_PAD
                    .decode(encoded)
                    .map_err(|_| anyhow::anyhow!("invalid relay certificate authority"))?;
                ensure!(
                    !der.is_empty() && der.len() <= 8192,
                    "invalid relay certificate authority size"
                );
                ensure!(
                    URL_SAFE_NO_PAD.encode(&der) == *encoded,
                    "noncanonical relay certificate authority"
                );
                roots
                    .add(rustls::pki_types::CertificateDer::from(der))
                    .map_err(|_| anyhow::anyhow!("invalid relay certificate authority"))?;
            }
            let config = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            endpoint.trust = Some(Arc::new(config));
        }
        Ok(endpoint)
    }
}

impl RelayEndpoint {
    /// Resolve only the operator-configured host, with bounded process-wide
    /// resolver admission. Literal addresses bypass DNS entirely.
    pub fn resolve(
        &self,
        cancellation: &Cancellation,
        deadline: Instant,
    ) -> Result<Vec<SocketAddr>> {
        cancellation.ensure_pending()?;
        remaining(deadline)?;
        let port = self
            .url
            .port_or_known_default()
            .ok_or_else(|| anyhow::anyhow!("invalid relay port"))?;
        match self
            .url
            .host()
            .ok_or_else(|| anyhow::anyhow!("invalid relay host"))?
        {
            url::Host::Domain(host) => {
                network::resolve(host.to_owned(), port, cancellation, deadline)
            }
            url::Host::Ipv4(host) => Ok(vec![SocketAddr::new(host.into(), port)]),
            url::Host::Ipv6(host) => Ok(vec![SocketAddr::new(host.into(), port)]),
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        ensure!(value.len() <= 2048, "relay endpoint too long");
        let url = Url::parse(value).map_err(|_| anyhow::anyhow!("invalid relay endpoint"))?;
        ensure!(
            url.scheme() == "wss" && url.host().is_some(),
            "relay endpoint must use WSS"
        );
        ensure!(
            url.username().is_empty() && url.password().is_none(),
            "relay endpoint contains credentials"
        );
        ensure!(
            url.query().is_none() && url.fragment().is_none() && url.path() == "/ws",
            "relay endpoint must use the /ws path without query or fragment"
        );
        ensure!(
            url.port_or_known_default().is_some_and(|port| port != 0),
            "invalid relay port"
        );
        Ok(Self { url, trust: None })
    }
}

#[derive(Clone, Copy)]
pub enum Role {
    Host,
    Client,
}

/// The address must come from resolution of the operator-configured endpoint.
/// DNS resolution belongs to the bounded connection scheduler, not this worker.
/// Redirects are rejected by the single-upgrade client API, never followed.
pub fn connect(
    endpoint: &RelayEndpoint,
    address: SocketAddr,
    role: Role,
    room: &[u8; 32],
    credential: &[u8; 32],
    deadline: Instant,
) -> Result<WebSocketRecords> {
    connect_cancellable(
        endpoint,
        address,
        role,
        room,
        credential,
        deadline,
        &Cancellation::default(),
    )
}

/// A token is single-use, including failed attempts. Cancellation interrupts an
/// pending TCP connection and established socket. The caller supplies one
/// absolute deadline for the complete connection attempt.
pub fn connect_cancellable(
    endpoint: &RelayEndpoint,
    address: SocketAddr,
    role: Role,
    room: &[u8; 32],
    credential: &[u8; 32],
    deadline: Instant,
    cancellation: &Cancellation,
) -> Result<WebSocketRecords> {
    let attempt = cancellation.begin()?;
    super::diagnostics::initialize()?;
    ensure!(
        endpoint.url.port_or_known_default() == Some(address.port()),
        "relay port mismatch"
    );
    let socket = network::connect(address, &attempt, deadline)?;
    let stream = DeadlineStream::new(socket, deadline, &attempt)?;
    let mut url = endpoint.url.clone();
    url.query_pairs_mut()
        .append_pair("v", "1")
        .append_pair("room", &URL_SAFE_NO_PAD.encode(room))
        .append_pair(
            "role",
            match role {
                Role::Host => "host",
                Role::Client => "client",
            },
        );
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|_| anyhow::anyhow!("invalid relay request"))?;
    let mut header = format!("Bearer {}", URL_SAFE_NO_PAD.encode(credential))
        .parse::<tungstenite::http::HeaderValue>()
        .map_err(|_| anyhow::anyhow!("invalid relay credential"))?;
    header.set_sensitive(true);
    request
        .headers_mut()
        .insert(tungstenite::http::header::AUTHORIZATION, header);
    let connector = endpoint
        .trust
        .as_ref()
        .map(|config| tungstenite::Connector::Rustls(Arc::clone(config)));
    let (socket, _) =
        tungstenite::client_tls_with_config(request, stream, Some(limits()), connector)
            .map_err(|_| anyhow::anyhow!("relay TLS or upgrade failed"))?;
    Ok(WebSocketRecords {
        socket,
        deadline: client_deadline,
        attempt,
        keepalive: Keepalive::default(),
    })
}

fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_RECORD_BYTES))
        .max_frame_size(Some(MAX_RECORD_BYTES))
        .write_buffer_size(0)
        .max_write_buffer_size(MAX_RECORD_BYTES * 2)
}

#[cfg(test)]
struct ReadProbe {
    events: std::sync::mpsc::Sender<(&'static str, Instant, String)>,
    resume: Option<std::sync::mpsc::Receiver<()>>,
}

#[doc(hidden)]
pub struct DeadlineStream {
    socket: mio::net::TcpStream,
    poll: mio::Poll,
    events: mio::Events,
    cancellation: Cancellation,
    deadline: Instant,
    #[cfg(test)]
    read_probe: Option<ReadProbe>,
}

impl DeadlineStream {
    fn new(socket: TcpStream, deadline: Instant, attempt: &Attempt) -> Result<Self> {
        socket.set_nonblocking(true)?;
        let mut socket = mio::net::TcpStream::from_std(socket);
        let poll = mio::Poll::new()?;
        poll.registry()
            .register(&mut socket, mio::Token(0), mio::Interest::READABLE)?;
        let waker = Arc::new(mio::Waker::new(poll.registry(), mio::Token(1))?);
        let cancellation = attempt.register_io_waker(waker)?;
        Ok(Self {
            socket,
            poll,
            events: mio::Events::with_capacity(2),
            cancellation,
            deadline,
            #[cfg(test)]
            read_probe: None,
        })
    }

    fn check_active(&self) -> io::Result<()> {
        self.cancellation.ensure_active().map_err(|_| {
            io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "transport attempt cancelled",
            )
        })?;
        remaining(self.deadline)?;
        Ok(())
    }

    fn wait_ready(&mut self, interest: mio::Interest) -> io::Result<()> {
        self.check_active()?;
        self.poll
            .registry()
            .reregister(&mut self.socket, mio::Token(0), interest)?;
        #[cfg(test)]
        if let Some(probe) = &self.read_probe {
            let _ = probe.events.send((
                "waiting for socket readiness",
                Instant::now(),
                String::new(),
            ));
        }
        loop {
            self.check_active()?;
            match self
                .poll
                .poll(&mut self.events, Some(remaining(self.deadline)?))
            {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            }
            self.check_active()?;
            if !self.events.is_empty() {
                return Ok(());
            }
        }
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        loop {
            self.check_active()?;
            #[cfg(test)]
            if let Some(probe) = &mut self.read_probe {
                let _ = probe
                    .events
                    .send(("before socket read", Instant::now(), String::new()));
                if let Some(resume) = probe.resume.take() {
                    resume
                        .recv_timeout(std::time::Duration::from_secs(30))
                        .map_err(|error| io::Error::other(format!("read probe gate: {error}")))?;
                }
            }
            let result = self.socket.read(bytes);
            #[cfg(test)]
            if let Some(probe) = &self.read_probe {
                let _ =
                    probe
                        .events
                        .send(("after socket read", Instant::now(), format!("{result:?}")));
            }
            self.check_active()?;
            match result {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.wait_ready(mio::Interest::READABLE)?
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
}
impl Write for DeadlineStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            self.check_active()?;
            let result = self.socket.write(bytes);
            self.check_active()?;
            match result {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.wait_ready(mio::Interest::WRITABLE)?
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        self.check_active()?;
        self.socket.flush()?;
        self.check_active()
    }
}

fn client_deadline(stream: &mut MaybeTlsStream<DeadlineStream>, deadline: Instant) -> Result<()> {
    match stream {
        MaybeTlsStream::Rustls(stream) => stream.sock.deadline = deadline,
        #[cfg(test)]
        MaybeTlsStream::Plain(stream) => stream.deadline = deadline,
        _ => bail!("unencrypted relay transport forbidden"),
    }
    Ok(())
}

/// Upgrade an already pinned/private TLS listener connection. The caller must
/// validate routing and current pairing admission before sending the upgrade;
/// Noise endpoint proof is still mandatory after the WebSocket handshake.
pub fn accept_tls(
    mut tls: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
    request: tungstenite::http::Request<()>,
    deadline: Instant,
    attempt: Attempt,
) -> Result<WebSocketRecords<rustls::StreamOwned<rustls::ServerConnection, DeadlineStream>>> {
    super::diagnostics::initialize()?;
    attempt.ensure_active()?;
    let response = tungstenite::handshake::server::create_response(&request)
        .map_err(|_| anyhow::anyhow!("invalid direct WebSocket upgrade"))?;
    let mut wire = String::from("HTTP/1.1 101 Switching Protocols\r\n");
    for (name, value) in response.headers() {
        wire.push_str(name.as_str());
        wire.push_str(": ");
        wire.push_str(
            value
                .to_str()
                .map_err(|_| anyhow::anyhow!("invalid direct upgrade response"))?,
        );
        wire.push_str("\r\n");
    }
    wire.push_str("\r\n");
    tls.sock.set_write_timeout(Some(remaining(deadline)?))?;
    tls.write_all(wire.as_bytes())?;
    tls.flush()?;
    let rustls::StreamOwned { conn, sock } = tls;
    let stream = rustls::StreamOwned::new(conn, DeadlineStream::new(sock, deadline, &attempt)?);
    let socket =
        WebSocket::from_raw_socket(stream, tungstenite::protocol::Role::Server, Some(limits()));
    Ok(WebSocketRecords {
        socket,
        deadline: |stream, deadline| {
            stream.sock.deadline = deadline;
            Ok(())
        },
        attempt,
        keepalive: Keepalive::default(),
    })
}

pub struct WebSocketRecords<S = MaybeTlsStream<DeadlineStream>> {
    socket: WebSocket<S>,
    deadline: fn(&mut S, Instant) -> Result<()>,
    attempt: Attempt,
    keepalive: Keepalive,
}

impl<S: Read + Write> WebSocketRecords<S> {
    /// Test-only: shorten the keepalive cadence so fixtures can observe several
    /// probes without waiting for the production interval. Production code has
    /// no way to change these budgets.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn set_keepalive(&mut self, interval: Duration, budget: Duration) {
        self.keepalive = Keepalive { interval, budget };
    }

    /// Fixture barrier only: a pong proves the real router has registered this
    /// role and finished earlier writes on this connection. It is not endpoint
    /// authentication or proof of opposite-peer presence.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn fixture_registration_barrier(&mut self) -> Result<()> {
        self.set_deadline(Instant::now() + std::time::Duration::from_secs(30))?;
        self.socket
            .send(Message::Ping(b"registration-fixture".to_vec().into()))?;
        ensure!(
            matches!(self.socket.read()?, Message::Pong(bytes) if bytes.as_ref() == b"registration-fixture"),
            "relay fixture registration failed"
        );
        Ok(())
    }

    fn set_deadline(&mut self, deadline: Instant) -> Result<()> {
        self.attempt.ensure_active()?;
        remaining(deadline)?;
        (self.deadline)(self.socket.get_mut(), deadline)
    }
}

impl<S: Read + Write> WebSocketRecords<S> {
    /// Consume one inbound frame. Control frames keep the wait going (a read
    /// ping queues Tungstenite's pong, which the flush writes); anything other
    /// than a binary record or a control frame fails the channel. The error
    /// names the frame, and a close's status code, so a report says what the
    /// relay did. A close's reason text is the relay's and is not repeated.
    fn admit(&mut self, message: Message) -> Result<Option<Vec<u8>>> {
        self.attempt.ensure_active()?;
        match message {
            Message::Binary(bytes) => Ok(Some(bytes.to_vec())),
            Message::Ping(_) | Message::Pong(_) => {
                self.socket
                    .flush()
                    .map_err(|_| anyhow::anyhow!("relay control write failed"))?;
                Ok(None)
            }
            Message::Close(Some(frame)) => {
                bail!("unexpected relay record: close {}", u16::from(frame.code))
            }
            Message::Close(None) => bail!("unexpected relay record: close without a status code"),
            Message::Text(_) => bail!("unexpected relay record: text"),
            Message::Frame(_) => bail!("unexpected relay record: raw frame"),
        }
    }
}

impl<S: Read + Write> Records for WebSocketRecords<S> {
    fn send(&mut self, bytes: &[u8], deadline: Instant) -> Result<()> {
        ensure!(bytes.len() <= MAX_RECORD_BYTES, "relay record too large");
        self.set_deadline(deadline)?;
        self.socket
            .send(Message::Binary(bytes.to_vec().into()))
            .map_err(|_| anyhow::anyhow!("relay send failed"))?;
        self.attempt.ensure_active()
    }
    fn receive(&mut self, deadline: Instant) -> Result<Vec<u8>> {
        loop {
            self.set_deadline(deadline)?;
            let message = self
                .socket
                .read()
                .map_err(|_| anyhow::anyhow!("relay receive failed"))?;
            if let Some(bytes) = self.admit(message)? {
                return Ok(bytes);
            }
        }
    }
    /// Idle wait with keepalive. Each read is sliced at the keepalive interval;
    /// a slice that expires with nothing inbound sends a ping and arms the
    /// dead-peer budget. Any inbound frame (the relay's pong included) proves
    /// the path and re-arms the interval. A slice that expires while a probe
    /// is outstanding fails the wait. Cancellation surfaces from the stream as
    /// a non-timeout error and fails the wait immediately; partial frames
    /// buffered across a slice are resumed by Tungstenite on the next read.
    fn receive_idle(&mut self) -> Result<Vec<u8>> {
        let mut probing = false;
        loop {
            let slice = if probing {
                self.keepalive.budget
            } else {
                self.keepalive.interval
            };
            self.set_deadline(Instant::now() + slice)?;
            match self.socket.read() {
                Ok(message) => {
                    probing = false;
                    if let Some(bytes) = self.admit(message)? {
                        return Ok(bytes);
                    }
                }
                Err(tungstenite::Error::Io(error)) if error.kind() == io::ErrorKind::TimedOut => {
                    self.attempt.ensure_active()?;
                    ensure!(!probing, "relay peer unresponsive");
                    self.set_deadline(Instant::now() + self.keepalive.budget)?;
                    self.socket
                        .send(Message::Ping(Vec::new().into()))
                        .map_err(|_| anyhow::anyhow!("relay keepalive failed"))?;
                    probing = true;
                }
                Err(_) => bail!("relay receive failed"),
            }
        }
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
pub fn fixture_connect(address: SocketAddr) -> Result<WebSocketRecords> {
    fixture_connect_cancellable(address, &Cancellation::default())
}

#[cfg(any(test, feature = "test-fixtures"))]
fn fixture_connect_cancellable(
    address: SocketAddr,
    cancellation: &Cancellation,
) -> Result<WebSocketRecords> {
    ensure!(address.ip().is_loopback(), "fixture requires loopback");
    let attempt = cancellation.begin()?;
    super::diagnostics::initialize()?;
    let deadline = Instant::now() + std::time::Duration::from_secs(30);
    let socket = TcpStream::connect_timeout(&address, remaining(deadline)?)?;
    attempt.register(&socket)?;
    let stream = DeadlineStream::new(socket, deadline, &attempt)?;
    let (socket, _) = tungstenite::client::client_with_config(
        format!("ws://{address}/ws"),
        MaybeTlsStream::Plain(stream),
        Some(limits()),
    )
    .map_err(|_| anyhow::anyhow!("fixture upgrade failed"))?;
    Ok(WebSocketRecords {
        socket,
        deadline: |stream, deadline| {
            let MaybeTlsStream::Plain(stream) = stream else {
                bail!("unexpected fixture stream")
            };
            stream.deadline = deadline;
            Ok(())
        },
        attempt,
        keepalive: Keepalive::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_endpoints_resolve_without_dns_and_respect_cancellation() {
        for (url, expected) in [
            ("wss://127.0.0.1:8443/ws", "127.0.0.1:8443"),
            ("wss://[::1]:8443/ws", "[::1]:8443"),
        ] {
            let endpoint = RelayEndpoint::parse(url).unwrap();
            let cancellation = Cancellation::default();
            let deadline = Instant::now() + std::time::Duration::from_secs(30);
            assert_eq!(
                endpoint.resolve(&cancellation, deadline).unwrap(),
                vec![expected.parse::<SocketAddr>().unwrap()]
            );
            cancellation.cancel();
            assert!(endpoint.resolve(&cancellation, deadline).is_err());
        }
    }

    struct CheckRoutingRequest;
    impl tungstenite::handshake::server::Callback for CheckRoutingRequest {
        fn on_request(
            self,
            request: &tungstenite::handshake::server::Request,
            response: tungstenite::handshake::server::Response,
        ) -> std::result::Result<
            tungstenite::handshake::server::Response,
            tungstenite::handshake::server::ErrorResponse,
        > {
            assert!(request.uri().path() == "/ws");
            assert!(
                request.uri().query()
                    == Some(
                        format!("v=1&room={}&role=client", URL_SAFE_NO_PAD.encode([7; 32]))
                            .as_str()
                    )
            );
            assert!(
                request.headers().get("authorization").unwrap().as_bytes()
                    == format!("Bearer {}", URL_SAFE_NO_PAD.encode([9; 32])).as_bytes()
            );
            Ok(response)
        }
    }
    #[test]
    fn explicit_broker_trust_preserves_hostname_verification() {
        use std::net::TcpListener;
        use std::time::Duration;

        for hostname in ["localhost", "wrong-host.test"] {
            let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            let root = URL_SAFE_NO_PAD.encode(certificate.cert.der());
            let config =
                rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                    .with_no_client_auth()
                    .with_single_cert(
                        vec![certificate.cert.der().clone()],
                        rustls::pki_types::PrivatePkcs8KeyDer::from(
                            certificate.signing_key.serialize_der(),
                        )
                        .into(),
                    )
                    .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let accepted = hostname == "localhost";
            let broker = std::thread::spawn(move || {
                let (socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                let mut stream = rustls::StreamOwned::new(
                    rustls::ServerConnection::new(Arc::new(config)).unwrap(),
                    socket,
                );
                if !accepted {
                    match stream.read(&mut [0; 4096]) {
                        Err(_) | Ok(0) => {}
                        Ok(count) => {
                            panic!("hostname-mismatched broker received {count} application bytes")
                        }
                    }
                    return;
                }
                let mut websocket = tungstenite::accept_hdr(stream, CheckRoutingRequest).unwrap();
                let message = websocket.read().unwrap();
                assert!(matches!(message, Message::Binary(_)));
                websocket.send(message).unwrap();
            });
            let endpoint = EndpointConfig {
                url: format!("wss://{hostname}:{}/ws", address.port()),
                ca_certificates: vec![root],
            }
            .parse()
            .unwrap();
            let result = connect(
                &endpoint,
                address,
                Role::Client,
                &[7; 32],
                &[9; 32],
                Instant::now() + Duration::from_secs(30),
            );
            if accepted {
                let mut records = result.unwrap();
                let deadline = Instant::now() + Duration::from_secs(30);
                records.send(b"opaque-fixture-record", deadline).unwrap();
                assert_eq!(records.receive(deadline).unwrap(), b"opaque-fixture-record");
            } else {
                assert!(result.is_err(), "accepted a broker with the wrong hostname");
            }
            broker.join().unwrap();
        }
    }

    #[test]
    fn invalid_explicit_trust_is_rejected_before_network_access() {
        for certificates in [
            vec!["not-base64!".into()],
            vec![URL_SAFE_NO_PAD.encode(b"not a certificate")],
            vec!["A".repeat(10924)],
            vec![String::new(); 5],
        ] {
            assert!(EndpointConfig {
                url: "wss://localhost/ws".into(),
                ca_certificates: certificates
            }
            .parse()
            .is_err());
        }
        assert!(serde_json::from_str::<EndpointConfig>(
            r#"{"url":"wss://localhost/ws","insecure":true}"#
        )
        .is_err());
    }

    #[test]
    fn cancellation_interrupts_established_record_receive() {
        established_receive_cancellation(false, false);
    }

    #[test]
    fn cancellation_before_established_socket_read_is_observed() {
        established_receive_cancellation(true, false);
    }

    /// The relay worker's idle wait (`receive_idle`, production keepalive
    /// budgets) must observe cancellation exactly like a deadline-bounded read,
    /// so the daemon's two-second stop contract holds while a channel is idle.
    #[test]
    fn cancellation_interrupts_established_idle_wait() {
        established_receive_cancellation(false, true);
    }

    #[test]
    fn cancellation_before_idle_socket_read_is_observed() {
        established_receive_cancellation(true, true);
    }

    fn established_receive_cancellation(gate_read: bool, idle: bool) {
        use std::net::{Shutdown, TcpListener};
        use std::sync::mpsc;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let broker = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            tungstenite::accept(stream).unwrap()
        });
        let cancellation = Cancellation::default();
        let mut records = fixture_connect_cancellable(address, &cancellation).unwrap();
        // The parent owns the peer until the result is captured. A peer-side
        // timer must never make a failed local cancellation look successful.
        let peer = broker.join().unwrap();
        let (events, observed) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        match records.socket.get_mut() {
            MaybeTlsStream::Plain(stream) => {
                stream.read_probe = Some(ReadProbe {
                    events,
                    resume: gate_read.then_some(resumed),
                })
            }
            _ => unreachable!(),
        }
        let (done, completed) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = if idle {
                records.receive_idle()
            } else {
                records.receive(Instant::now() + Duration::from_secs(120))
            };
            // Preserve the actual outcome even when the parent hang guard fired.
            let _ = done.send(result);
        });
        let observation_deadline = Instant::now() + Duration::from_secs(30);
        let mut initial_trace = Vec::new();
        let read_entry = loop {
            let event = observed
                .recv_timeout(observation_deadline.saturating_duration_since(Instant::now()));
            match event {
                Ok(event) => {
                    let ready = if gate_read {
                        event.0 == "before socket read"
                    } else {
                        event.0 == "waiting for socket readiness"
                    };
                    initial_trace.push(event.clone());
                    if ready {
                        break Ok(event);
                    }
                }
                Err(error) => break Err(error),
            }
        };
        let started = Instant::now();
        let shutdown = cancellation.cancel_observed();
        if gate_read {
            let _ = resume.send(());
        }
        let outcome = completed.recv_timeout(Duration::from_secs(30));
        let elapsed = started.elapsed();
        // Cleanup precedes assertions: failure must not detach a blocked worker.
        let _ = peer.get_ref().shutdown(Shutdown::Both);
        drop(peer);
        let joined = worker.join();
        let mut trace = initial_trace;
        trace.extend(observed.try_iter());
        assert!(
            read_entry.is_ok(),
            "read never entered: {read_entry:?}; shutdown={shutdown:?}; trace={trace:?}"
        );
        assert!(
            joined.is_ok(),
            "read worker panicked: {joined:?}; shutdown={shutdown:?}; trace={trace:?}"
        );
        assert!(matches!(outcome, Ok(Err(_))), "cancelled record read did not fail before peer cleanup: {outcome:?}; elapsed={elapsed:?}; shutdown={shutdown:?}; entry={read_entry:?}; trace={trace:?}");
        assert!(trace.iter().any(|(phase, _, _)| *phase == "after socket read"), "probe gate failed before socket read: shutdown={shutdown:?}; entry={read_entry:?}; trace={trace:?}");
        if idle {
            // The daemon stop budget is a documented contract, not a jitter
            // guard: an idle worker must leave its wait inside it.
            assert!(
                elapsed < Duration::from_secs(2),
                "idle wait left the stop budget: elapsed={elapsed:?}; trace={trace:?}"
            );
        }
    }

    /// A broker that stays connected and answers pings keeps an idle wait
    /// alive across several keepalive intervals, and the record that finally
    /// arrives is delivered on the same socket. The broker counts the probes,
    /// so the evidence is the exchange itself rather than elapsed time.
    #[test]
    fn idle_wait_probes_the_broker_and_outlives_answered_keepalives() {
        use std::net::TcpListener;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let broker = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            // Hang guards only; the probe count below is the evidence.
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut peer = tungstenite::accept(stream).unwrap();
            let mut pings = 0_usize;
            loop {
                match peer.read().unwrap() {
                    // Reading a ping queues the pong; the next read flushes it.
                    Message::Ping(_) => pings += 1,
                    other => panic!("broker received {other:?} during the idle wait"),
                }
                if pings == 3 {
                    peer.send(Message::Binary(b"after-idle".to_vec().into()))
                        .unwrap();
                    break;
                }
            }
            // Keep the socket open until the client has read the record.
            let _ = peer.read();
            pings
        });
        let cancellation = Cancellation::default();
        let mut records = fixture_connect_cancellable(address, &cancellation).unwrap();
        // Three 200 ms idle slices: the production 30 s interval would make this
        // fixture slow without changing what it proves. The budget stays at the
        // production value so loopback scheduling cannot fail a healthy probe.
        records.set_keepalive(Duration::from_millis(200), KEEPALIVE_BUDGET);
        let started = Instant::now();
        let record = records.receive_idle().unwrap();
        let elapsed = started.elapsed();
        assert_eq!(record, b"after-idle");
        drop(records);
        assert_eq!(
            broker.join().unwrap(),
            3,
            "broker saw a different probe count"
        );
        // Discriminating bound: three idle slices precede the record. Far below
        // the production interval, so a wait that never probed cannot pass.
        assert!(
            elapsed >= Duration::from_millis(600) && elapsed < KEEPALIVE_INTERVAL,
            "idle wait did not pace by the keepalive interval: {elapsed:?}"
        );
    }

    /// A broker that holds the TCP connection open but never answers is dead
    /// from the endpoint's point of view: the idle wait fails once a probe's
    /// budget expires, and the failure class names the unresponsive peer.
    #[test]
    fn idle_wait_fails_within_the_dead_peer_budget_when_keepalives_go_unanswered() {
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, released) = mpsc::channel::<()>();
        let broker = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let peer = tungstenite::accept(stream).unwrap();
            // Never read again: the queued pong is never produced, while the
            // TCP connection stays open until the endpoint has failed.
            let _ = released.recv_timeout(Duration::from_secs(30));
            drop(peer);
        });
        let cancellation = Cancellation::default();
        let mut records = fixture_connect_cancellable(address, &cancellation).unwrap();
        // The budget is the timeout under test. The broker never answers, so
        // this is not a race against scheduling; 500 ms keeps the fixture fast.
        records.set_keepalive(Duration::from_millis(200), Duration::from_millis(500));
        let started = Instant::now();
        let error = records.receive_idle().unwrap_err();
        let elapsed = started.elapsed();
        release.send(()).unwrap();
        broker.join().unwrap();
        assert_eq!(error.to_string(), "relay peer unresponsive", "{elapsed:?}");
        // Interval plus budget precede the failure; the upper bound is a hang
        // guard far above anything load produces, not a promptness claim.
        assert!(
            elapsed >= Duration::from_millis(700) && elapsed < Duration::from_secs(20),
            "dead-peer detection outside its budget: {elapsed:?}"
        );
    }

    #[test]
    fn cancellation_interrupts_backpressured_socket_write() {
        use std::sync::mpsc;
        use std::time::Duration;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        let cancellation = Cancellation::default();
        let attempt = cancellation.begin().unwrap();
        attempt.register(&socket).unwrap();
        let mut stream =
            DeadlineStream::new(socket, Instant::now() + Duration::from_secs(120), &attempt)
                .unwrap();
        let (events, observed) = mpsc::channel();
        stream.read_probe = Some(ReadProbe {
            events,
            resume: None,
        });
        let (done, completed) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let bytes = [0_u8; 65536];
            let result = (|| -> io::Result<()> {
                // Bound fixture traffic; the idle peer must backpressure before this cap.
                for _ in 0..1024 {
                    stream.write_all(&bytes)?;
                }
                Err(io::Error::other("fixture did not reach write backpressure"))
            })();
            let _ = done.send(result);
        });
        let waiting = observed.recv_timeout(Duration::from_secs(30));
        let shutdown = cancellation.cancel_observed();
        let outcome = completed.recv_timeout(Duration::from_secs(30));
        let _ = peer.shutdown(std::net::Shutdown::Both);
        drop(peer);
        let joined = worker.join();
        assert!(
            waiting.is_ok(),
            "no write readiness wait: {waiting:?}; outcome={outcome:?}"
        );
        assert!(joined.is_ok(), "write worker panicked: {joined:?}");
        assert!(matches!(&outcome, Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionAborted), "write did not observe cancellation before peer cleanup: {outcome:?}; shutdown={shutdown:?}");
    }

    #[test]
    fn idle_nonblocking_read_expires_at_its_absolute_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        let cancellation = Cancellation::default();
        let attempt = cancellation.begin().unwrap();
        attempt.register(&socket).unwrap();
        // This is the timeout under test, not a sequencing or promptness bound.
        let deadline = Instant::now() + std::time::Duration::from_millis(50);
        let mut stream = DeadlineStream::new(socket, deadline, &attempt).unwrap();
        let error = stream.read(&mut [0; 1]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
        assert_eq!(
            stream.deadline, deadline,
            "read reset its absolute deadline"
        );
    }

    #[test]
    fn cancellation_interrupts_stalled_production_tls_handshake() {
        use std::net::TcpListener;
        use std::sync::mpsc;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let cancellation = Cancellation::default();
        let worker_token = cancellation.clone();
        let (done, completed) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let endpoint =
                RelayEndpoint::parse(&format!("wss://localhost:{}/ws", address.port())).unwrap();
            let result = connect_cancellable(
                &endpoint,
                address,
                Role::Host,
                &[1; 32],
                &[2; 32],
                Instant::now() + Duration::from_secs(120),
                &worker_token,
            );
            done.send(result.is_err()).unwrap();
        });
        let (mut broker, _) = listener.accept().unwrap();
        broker
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        // Reading a TLS byte proves registration and handshake I/O have begun.
        // The broker deliberately never responds and stays open until completion.
        broker.read_exact(&mut [0; 1]).unwrap();
        cancellation.cancel();
        // A generous hang guard, well below the explicit 120-second I/O deadline.
        assert!(completed
            .recv_timeout(Duration::from_secs(30))
            .expect("cancelled TLS worker did not finish"));
        worker.join().unwrap();
        drop(broker);
        assert!(cancellation.begin().is_err());
    }

    #[test]
    fn pre_cancelled_attempt_does_not_open_a_connection() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint =
            RelayEndpoint::parse(&format!("wss://localhost:{}/ws", address.port())).unwrap();
        let cancellation = Cancellation::default();
        cancellation.cancel();
        assert!(connect_cancellable(
            &endpoint,
            address,
            Role::Host,
            &[1; 32],
            &[2; 32],
            Instant::now() + std::time::Duration::from_secs(30),
            &cancellation
        )
        .is_err());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn production_client_rejects_untrusted_broker_before_sending_credentials() {
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::time::Duration;

        let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let config =
            rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                .with_no_client_auth()
                .with_single_cert(
                    vec![certificate.cert.der().clone()],
                    rustls::pki_types::PrivatePkcs8KeyDer::from(
                        certificate.signing_key.serialize_der(),
                    )
                    .into(),
                )
                .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let broker = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            // Hang guards only; certificate rejection, not timing, proves the boundary.
            socket
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let connection = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket);
            let mut request = [0_u8; 4096];
            match stream.read(&mut request) {
                Err(_) | Ok(0) => {}
                Ok(count) => panic!("untrusted broker received {count} application bytes"),
            }
        });
        let endpoint =
            RelayEndpoint::parse(&format!("wss://localhost:{}/ws", address.port())).unwrap();
        let result = connect(
            &endpoint,
            address,
            Role::Client,
            &[7; 32],
            &[9; 32],
            Instant::now() + Duration::from_secs(30),
        );
        broker.join().unwrap();
        assert!(result.is_err(), "accepted an untrusted broker certificate");
    }

    #[test]
    fn only_explicit_secure_endpoints_are_accepted() {
        for value in [
            "ws://example.test/ws",
            "https://example.test/ws",
            "wss://user:password@example.test/ws",
            "wss://example.test/ws?room=foo",
            "wss://example.test/ws#fragment",
            "wss://example.test/",
            "wss://example.test:0/ws",
        ] {
            assert!(RelayEndpoint::parse(value).is_err(), "accepted {value}");
        }
        assert!(RelayEndpoint::parse("wss://example.test/ws").is_ok());
        assert!(RelayEndpoint::parse("wss://192.168.1.20:8443/ws").is_ok());
    }
}
