use crate::timestamp::Rfc3339;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::timestamp::UtcTime;
use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde::Serialize;
use uuid::Uuid;

use super::assurance::{
    AssuranceChallengeStore, AssuranceContextMode, AssuranceProofInput, PresentedAssuranceProof,
    RequestedAssurance,
};
use super::audit::{append_event, MobileAuditEvent};
use super::auth::{AssuranceAttempt, MobileAuthError, MobileAuthenticator, MobileRequestAuth};
use super::config::{load_mobile_config, load_mobile_config_unvalidated, MobileGatewayConfig};
use super::contract::{
    MobileAssuranceChallenge, MobileAttestationMetadata, MobileCapabilities, MobileContentFormat,
    MobileEnvelope, MobileErrorCode, MobileMemoryCapabilities, MobileMemoryDetail,
    MobileMemoryPrivacyDetail, MobileMemoryPrivacySummary, MobileMemorySource, MobileMemorySummary,
    MobileMemoryVerificationDetail, MobileMemoryVerificationSummary, MobileOverview,
    MobileOverviewTotals, MobileOverviewVerification, MobileSupersession, MobileVerificationState,
};
use super::identity::load_or_create_host_identity;
use super::pairing::{PairingError, PairingLifecycleState, PairingManager, PairingProgress};
use super::registry::DeviceRegistry;
use super::{MAX_MOBILE_REQUEST_BYTES, MAX_MOBILE_RESPONSE_BYTES};

mod direct_transport;
pub(crate) mod process;
mod relay_runtime;

const MOBILE_IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEADER_LINE_BYTES: usize = 4 * 1024;
const MAX_HEADER_COUNT: usize = 32;
const MAX_INFLIGHT_CONNECTIONS: usize = 32;
const PAIRING_LIFETIME: jiff::SignedDuration = jiff::SignedDuration::from_mins(5);

static ACTIVE_GATEWAY: LazyLock<Mutex<Option<Weak<MobileGatewayState>>>> =
    LazyLock::new(|| Mutex::new(None));
static PAIRING_CANCELLATION_AUDIT_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MobileRoute {
    Capabilities,
    Pairings,
    PairingConfirmation,
    AssuranceChallenge,
    TransportBootstrap,
    MemoryOverview,
    MemoryList,
    MemoryDetail,
    DeviceRead,
    DeviceDelete,
    Introductions,
    IntroductionApproval,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    Route(MobileRoute),
    MethodNotAllowed(&'static str),
    NotFound,
}

pub fn route_request(method: &str, path: &str) -> RouteDecision {
    match path {
        "/api/v1/mobile/capabilities" => {
            return method_route(method, "GET", MobileRoute::Capabilities)
        }
        "/api/v1/mobile/pairings" => return method_route(method, "POST", MobileRoute::Pairings),
        "/api/v1/mobile/transport/bootstrap" => {
            return method_route(method, "POST", MobileRoute::TransportBootstrap)
        }
        "/api/v1/mobile/assurance/challenge" => {
            return method_route(method, "POST", MobileRoute::AssuranceChallenge)
        }
        "/api/v1/mobile/memory/overview" => {
            return method_route(method, "GET", MobileRoute::MemoryOverview)
        }
        "/api/v1/mobile/memory" => return method_route(method, "GET", MobileRoute::MemoryList),
        "/api/v1/mobile/introductions" => {
            return method_route(method, "GET", MobileRoute::Introductions)
        }
        "/api/v1/mobile/device" => {
            return match method {
                "GET" => RouteDecision::Route(MobileRoute::DeviceRead),
                "DELETE" => RouteDecision::Route(MobileRoute::DeviceDelete),
                _ => RouteDecision::MethodNotAllowed("GET, DELETE"),
            }
        }
        _ => {}
    }
    if let Some(id) = path.strip_prefix("/api/v1/mobile/pairings/") {
        if id
            .strip_suffix("/confirm")
            .is_some_and(|id| Uuid::parse_str(id).is_ok())
        {
            return method_route(method, "POST", MobileRoute::PairingConfirmation);
        }
    }
    if path
        .strip_prefix("/api/v1/mobile/introductions/")
        .and_then(|rest| rest.strip_suffix("/approve"))
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
    {
        return method_route(method, "POST", MobileRoute::IntroductionApproval);
    }
    if path
        .strip_prefix("/api/v1/mobile/memory/")
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
    {
        return method_route(method, "GET", MobileRoute::MemoryDetail);
    }
    RouteDecision::NotFound
}

fn method_route(method: &str, allowed: &'static str, route: MobileRoute) -> RouteDecision {
    if method == allowed {
        RouteDecision::Route(route)
    } else {
        RouteDecision::MethodNotAllowed(allowed)
    }
}

pub fn mobile_list(coven_home: &Path) -> Result<Vec<MobileMemorySummary>> {
    crate::cockpit_sources::scan_memory(coven_home)?
        .into_iter()
        .map(convert_summary)
        .collect()
}

pub fn mobile_overview(coven_home: &Path) -> Result<MobileOverview> {
    let source = crate::cockpit_sources::memory_overview(coven_home)?;
    Ok(MobileOverview {
        generated_at: parse_timestamp(&source.generated_at)?,
        totals: MobileOverviewTotals {
            entries: source.totals.entries,
            familiars: source.totals.familiars,
            verified: source.totals.verified,
            needs_review: source.totals.needs_review,
            unknown: source.totals.unknown,
        },
        last_updated_at: source
            .last_updated_at
            .as_deref()
            .map(parse_timestamp)
            .transpose()?,
        capabilities: MobileMemoryCapabilities {
            detail: source.capabilities.detail,
            verification: source.capabilities.verification,
            attestation_metadata: source.capabilities.attestation_metadata,
            supersession_history: source.capabilities.supersession_history,
            mutations: false,
        },
        verification: MobileOverviewVerification {
            state: verification_state(&source.verification.state)?,
            checked_at: parse_timestamp(&source.verification.checked_at)?,
            manifest: source
                .verification
                .manifest
                .unwrap_or_else(|| "unavailable".to_owned()),
            index: source
                .verification
                .index
                .unwrap_or_else(|| "unavailable".to_owned()),
            issues: source
                .verification
                .issues
                .into_iter()
                .map(|issue| bounded(issue, 512, "verification issue"))
                .collect::<Result<Vec<_>>>()?,
        },
    })
}

pub fn mobile_detail(coven_home: &Path, id: &str) -> Result<Option<MobileMemoryDetail>> {
    crate::cockpit_sources::read_memory_detail(coven_home, id)?
        .map(convert_detail)
        .transpose()
}

fn convert_summary(source: crate::cockpit_sources::MemoryFileDto) -> Result<MobileMemorySummary> {
    Ok(MobileMemorySummary {
        id: Uuid::parse_str(&source.id).context("memory summary id is not a UUID")?,
        familiar_id: bounded(source.familiar_id, 128, "familiar id")?,
        title: bounded(source.title, 512, "title")?,
        updated_at: parse_timestamp(&source.updated_at_iso)?,
        relative_updated_at: bounded(source.updated_at, 128, "relative timestamp")?,
        excerpt: bounded(source.excerpt, 1_024, "excerpt")?,
        source: MobileMemorySource {
            kind: bounded(source.source.kind, 64, "source kind")?,
            label: bounded(source.source.label, 128, "source label")?,
        },
        privacy: MobileMemoryPrivacySummary {
            classification: source
                .privacy_classification
                .map(|value| bounded(value, 128, "privacy classification"))
                .transpose()?,
            reveal_required: source.reveal_required,
        },
        verification: MobileMemoryVerificationSummary {
            state: verification_state(&source.verification_state)?,
        },
    })
}

fn convert_detail(source: crate::cockpit_sources::MemoryDetailDto) -> Result<MobileMemoryDetail> {
    let attestation_metadata = match source.attestation {
        None => None,
        Some(serde_json::Value::Object(fields)) => Some(MobileAttestationMetadata {
            field_count: fields.len(),
        }),
        Some(_) => bail!("memory attestation metadata is not an object"),
    };
    if source.content_format != "markdown" {
        bail!("unsupported memory content format");
    }
    Ok(MobileMemoryDetail {
        id: Uuid::parse_str(&source.id).context("memory detail id is not a UUID")?,
        familiar_id: bounded(source.familiar_id, 128, "familiar id")?,
        title: bounded(source.title, 512, "title")?,
        updated_at: parse_timestamp(&source.updated_at)?,
        source: MobileMemorySource {
            kind: bounded(source.source.kind, 64, "source kind")?,
            label: bounded(source.source.label, 128, "source label")?,
        },
        content: bounded(source.content, super::MAX_MOBILE_RESPONSE_BYTES, "content")?,
        content_format: MobileContentFormat::Markdown,
        privacy: MobileMemoryPrivacyDetail {
            classification: source
                .privacy
                .classification
                .map(|value| bounded(value, 128, "privacy classification"))
                .transpose()?,
            reveal_required: source.privacy.reveal_required,
            reason: bounded(source.privacy.reason, 512, "privacy reason")?,
        },
        verification: MobileMemoryVerificationDetail {
            state: verification_state(&source.verification.state)?,
            reason: bounded(source.verification.reason, 512, "verification reason")?,
        },
        attestation_metadata,
        supersession: MobileSupersession {
            supersedes: source
                .supersession
                .supersedes
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .context("supersedes id is not a UUID")?,
            superseded_by: source
                .supersession
                .superseded_by
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .context("superseded-by id is not a UUID")?,
        },
    })
}

fn bounded(value: String, max_bytes: usize, field: &str) -> Result<String> {
    if value.len() > max_bytes {
        bail!("mobile {field} exceeds its response bound");
    }
    Ok(value)
}

fn parse_timestamp(value: &str) -> Result<UtcTime> {
    UtcTime::parse_wire(value).context("invalid mobile timestamp in domain response")
}

fn verification_state(value: &str) -> Result<MobileVerificationState> {
    match value {
        "verified" => Ok(MobileVerificationState::Verified),
        "needs-review" => Ok(MobileVerificationState::NeedsReview),
        "unknown" | "unavailable" => Ok(MobileVerificationState::Unknown),
        _ => bail!("unknown memory verification state"),
    }
}

pub struct MobileGatewayHandle {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    state: Arc<MobileGatewayState>,
}

pub use process::Handle as MobileRuntimeHandle;

pub fn start_mobile_gateway_for_daemon(coven_home: &Path) -> Result<Option<MobileRuntimeHandle>> {
    process::start(coven_home)
}

pub(crate) fn handle_local_control(
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Option<Result<crate::api::ApiResponse>> {
    if let Some(response) = process::proxy(method, path, body) {
        return Some(response);
    }
    handle_local_control_native(method, path, body)
}

/// Stop relay workers before dropping the HTTPS listener and shared authority.
pub struct NativeMobileRuntimeHandle {
    _relay: Option<relay_runtime::RelayHandle>,
    _direct: Option<MobileGatewayHandle>,
}

impl MobileGatewayHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }
}

impl Drop for MobileGatewayHandle {
    fn drop(&mut self) {
        self.state.storage_runtime.cancel();
        self.shutdown.store(true, Ordering::Release);
        self.state.stop_network_connections();
        self.state.registry.cancel_pending_operations();
        let _ = TcpStream::connect_timeout(&self.local_addr, Duration::from_millis(100));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct NetworkConnections {
    stopping: bool,
    live: Vec<Weak<super::transport::cancellation::Cancellation>>,
}

struct MobileGatewayState {
    storage_runtime: super::store_lock::Runtime,
    network: Mutex<NetworkConnections>,
    connections: super::transport::connection::Connections,
    coven_home: PathBuf,
    host_fingerprint: [u8; 32],
    registry: Arc<DeviceRegistry>,
    pairing: PairingManager,
    authenticator: MobileAuthenticator,
    advertised_endpoint: Option<String>,
    introductions: super::enrollment::IntroductionLedger,
}

impl MobileGatewayState {
    fn register_network_connection(
        &self,
        socket: &TcpStream,
    ) -> Result<(
        Arc<super::transport::cancellation::Cancellation>,
        super::transport::cancellation::Attempt,
    )> {
        let cancellation = Arc::new(super::transport::cancellation::Cancellation::default());
        let attempt = cancellation.begin()?;
        attempt.register(socket)?;
        let mut network = self
            .network
            .lock()
            .map_err(|_| anyhow::anyhow!("mobile network state unavailable"))?;
        if network.stopping {
            cancellation.cancel();
            bail!("mobile network runtime stopped");
        }
        network.live.retain(|entry| entry.strong_count() > 0);
        network.live.push(Arc::downgrade(&cancellation));
        Ok((cancellation, attempt))
    }

    fn stop_network_connections(&self) {
        let mut network = self
            .network
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        network.stopping = true;
        for cancellation in network.live.iter().filter_map(Weak::upgrade) {
            cancellation.cancel();
        }
    }
}

pub fn start_mobile_gateway(coven_home: &Path) -> Result<Option<MobileGatewayHandle>> {
    let Some(config) = load_mobile_config(coven_home)? else {
        return Ok(None);
    };
    if !config.enabled {
        return Ok(None);
    }
    start_mobile_gateway_with_config(coven_home, &config).map(Some)
}

/// Start the optional listener for the daemon. An unreadable or malformed
/// optional config is quarantined to the mobile surface so the owner-only
/// local daemon remains available; a valid enabled config that cannot bind or
/// initialize still fails startup instead of silently disabling remote access.
pub fn start_mobile_gateway_native_for_daemon(
    coven_home: &Path,
) -> Result<Option<NativeMobileRuntimeHandle>> {
    super::store_lock::during_startup(|| start_mobile_gateway_native_for_daemon_inner(coven_home))
}

fn start_mobile_gateway_native_for_daemon_inner(
    coven_home: &Path,
) -> Result<Option<NativeMobileRuntimeHandle>> {
    let config = match load_mobile_config_unvalidated(coven_home) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("coven mobile gateway disabled: invalid private configuration: {error:#}");
            return Ok(None);
        }
    };
    let relay = match super::transport::storage::RelayConfig::load(coven_home) {
        Ok(config) => config.filter(|config| config.enabled),
        Err(_) => {
            eprintln!("coven mobile relay disabled: invalid private configuration");
            None
        }
    };
    if !config.as_ref().is_some_and(|config| config.enabled) && relay.is_none() {
        return Ok(None);
    }
    let direct = config
        .as_ref()
        .filter(|config| config.enabled)
        .map(|config| start_mobile_gateway_with_config(coven_home, config))
        .transpose()?;
    let relay = if relay.is_some() {
        use p256::pkcs8::DecodePrivateKey;
        let identity = super::identity::load_existing_host_identity(coven_home)?;
        let state = match &direct {
            Some(handle) => Arc::clone(&handle.state),
            None => create_gateway_state(coven_home, None, identity.public_key_fingerprint)?,
        };
        anyhow::ensure!(
            state.host_fingerprint == identity.public_key_fingerprint,
            "mobile host identity changed during startup"
        );
        let signer = p256::ecdsa::SigningKey::from_pkcs8_der(&identity.private_key_der)?;
        let relay = relay_runtime::RelayHandle::start(Arc::clone(&state), Arc::new(signer))?;
        // Owner-socket controls belong to the runtime, including relay-only mode.
        *ACTIVE_GATEWAY
            .lock()
            .map_err(|_| anyhow::anyhow!("mobile gateway control lock was poisoned"))? =
            Some(Arc::downgrade(&state));
        Some(relay)
    } else {
        None
    };
    Ok(Some(NativeMobileRuntimeHandle {
        _relay: relay,
        _direct: direct,
    }))
}

fn create_gateway_state(
    coven_home: &Path,
    config: Option<&MobileGatewayConfig>,
    host_fingerprint: [u8; 32],
) -> Result<Arc<MobileGatewayState>> {
    // Validate/admit the non-mutating challenge store first, so a later wait
    // cannot leave a published registry migration behind a failed startup.
    // Its locks are released before entering the registry -> key lock order.
    let challenges = Arc::new(AssuranceChallengeStore::load(coven_home)?);
    let registry = Arc::new(DeviceRegistry::load(coven_home)?);
    Ok(Arc::new(MobileGatewayState {
        storage_runtime: crate::mobile_memory::store_lock::Runtime::current(),
        connections: Default::default(),
        network: Default::default(),
        coven_home: coven_home.to_path_buf(),
        host_fingerprint,
        pairing: PairingManager::new(Arc::clone(&registry)),
        authenticator: MobileAuthenticator::with_assurance(
            Arc::clone(&registry),
            Arc::clone(&challenges),
        ),
        registry: Arc::clone(&registry),
        advertised_endpoint: config.map(|config| config.advertised_endpoint.clone()),
        introductions: super::enrollment::IntroductionLedger::with_stores(
            coven_home,
            host_fingerprint,
            registry,
            challenges,
        ),
    }))
}

fn start_mobile_gateway_with_config(
    coven_home: &Path,
    config: &MobileGatewayConfig,
) -> Result<MobileGatewayHandle> {
    super::store_lock::during_startup(|| start_mobile_gateway_with_config_inner(coven_home, config))
}

fn start_mobile_gateway_with_config_inner(
    coven_home: &Path,
    config: &MobileGatewayConfig,
) -> Result<MobileGatewayHandle> {
    super::config::validate_mobile_config(config)
        .context(super::config::MobileConfigValidationFailure)?;
    let endpoint = url::Url::parse(&config.advertised_endpoint)?;
    let identity = load_or_create_host_identity(
        coven_home,
        endpoint
            .host_str()
            .context("mobile endpoint omitted host")?,
    )?;
    let tls_config =
        tls_server_config(identity.certificate_der, identity.private_key_der.to_vec())?;
    let listener = TcpListener::bind(config.bind)
        .with_context(|| format!("failed to bind mobile gateway {}", config.bind))?;
    listener
        .set_nonblocking(true)
        .context("failed to configure mobile gateway listener")?;
    let local_addr = listener.local_addr()?;
    let state = create_gateway_state(coven_home, Some(config), identity.public_key_fingerprint)?;
    *ACTIVE_GATEWAY
        .lock()
        .map_err(|_| anyhow::anyhow!("mobile gateway control lock was poisoned"))? =
        Some(Arc::downgrade(&state));
    let shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = Arc::clone(&shutdown);
    let thread_home = coven_home.to_path_buf();
    let inflight = Arc::new(AtomicUsize::new(0));
    let handle_state = Arc::clone(&state);
    let thread = std::thread::Builder::new()
        .name("coven-mobile-memory".to_owned())
        .spawn(move || {
            let _storage_scope = state.storage_runtime.enter();
            let _ = append_event(
                &thread_home,
                UtcTime::now(),
                MobileAuditEvent::GatewayStarted,
                None,
            );
            let mut workers: Vec<JoinHandle<()>> = Vec::new();
            while !thread_shutdown.load(Ordering::Acquire) {
                let mut index = 0;
                while index < workers.len() {
                    if workers[index].is_finished() {
                        let _ = workers.swap_remove(index).join();
                    } else {
                        index += 1;
                    }
                }
                let (stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                    Err(error) => {
                        eprintln!("coven mobile gateway accept error: {error}");
                        continue;
                    }
                };
                if let Err(error) = stream.set_nonblocking(false) {
                    eprintln!("coven mobile gateway connection rejected: {error}");
                    continue;
                }
                if thread_shutdown.load(Ordering::Acquire) {
                    break;
                }
                if inflight.load(Ordering::Relaxed) >= MAX_INFLIGHT_CONNECTIONS {
                    // Refuse excess sockets instead of running a persistent
                    // connection synchronously on the listener thread.
                    drop(stream);
                    continue;
                }
                inflight.fetch_add(1, Ordering::Relaxed);
                let config = Arc::clone(&tls_config);
                let state = Arc::clone(&state);
                let connection_inflight = Arc::clone(&inflight);
                let spawn = std::thread::Builder::new()
                    .name("coven-mobile-request".to_owned())
                    .spawn(move || {
                        if let Err(error) = serve_tls_connection(stream, config, &state) {
                            eprintln!("coven mobile gateway connection rejected: {error}");
                        }
                        connection_inflight.fetch_sub(1, Ordering::Relaxed);
                    });
                match spawn {
                    Ok(worker) => workers.push(worker),
                    Err(error) => {
                        inflight.fetch_sub(1, Ordering::Relaxed);
                        eprintln!("coven mobile gateway request thread rejected: {error}");
                    }
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
            let _ = append_event(
                &thread_home,
                UtcTime::now(),
                MobileAuditEvent::GatewayStopped,
                None,
            );
        })
        .context("failed to spawn mobile gateway thread")?;
    Ok(MobileGatewayHandle {
        local_addr,
        shutdown,
        thread: Some(thread),
        state: handle_state,
    })
}

pub(super) fn tls_server_config(
    certificate: Vec<u8>,
    private_key: Vec<u8>,
) -> Result<Arc<ServerConfig>> {
    let config = ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certificate)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(private_key)),
        )
        .context("failed to configure mobile TLS identity")?;
    Ok(Arc::new(config))
}

fn serve_tls_connection(
    stream: TcpStream,
    config: Arc<ServerConfig>,
    state: &MobileGatewayState,
) -> Result<()> {
    let _storage_scope = state.storage_runtime.enter();
    let (_socket_lifetime, attempt) = state.register_network_connection(&stream)?;
    stream.set_read_timeout(Some(MOBILE_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(MOBILE_IO_TIMEOUT))?;
    let connection = ServerConnection::new(config).context("failed to create TLS connection")?;
    let mut tls = StreamOwned::new(connection, stream);
    let request = {
        let mut reader = BufReader::new(&mut tls);
        let request = read_mobile_request_buffered(&mut reader)?;
        if direct_transport::claims(&request) && !reader.buffer().is_empty() {
            bail!("unexpected early direct transport data");
        }
        request
    };
    if direct_transport::claims(&request) {
        return direct_transport::serve(tls, state, request, attempt);
    }
    let response = handle_mobile_request(state, request);
    tls.write_all(&response.to_http())?;
    tls.flush()?;
    Ok(())
}

struct MobileHttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[cfg(test)]
fn read_mobile_request(stream: &mut impl Read) -> Result<MobileHttpRequest> {
    let mut reader = BufReader::new(stream);
    read_mobile_request_buffered(&mut reader)
}

fn read_mobile_request_buffered(reader: &mut impl BufRead) -> Result<MobileHttpRequest> {
    let mut request_line = String::new();
    reader
        .by_ref()
        .take(MAX_HEADER_LINE_BYTES as u64)
        .read_line(&mut request_line)?;
    if request_line.len() >= MAX_HEADER_LINE_BYTES && !request_line.ends_with('\n') {
        bail!("mobile HTTP request line exceeds limit");
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().context("request omitted method")?.to_owned();
    let target = parts.next().context("request omitted target")?.to_owned();
    if parts.next() != Some("HTTP/1.1") || parts.next().is_some() {
        bail!("invalid mobile HTTP request line");
    }
    let mut headers = HashMap::new();
    for _ in 0..MAX_HEADER_COUNT {
        let mut line = String::new();
        reader
            .by_ref()
            .take(MAX_HEADER_LINE_BYTES as u64)
            .read_line(&mut line)?;
        if line.len() >= MAX_HEADER_LINE_BYTES && !line.ends_with('\n') {
            bail!("mobile HTTP header line exceeds limit");
        }
        if line == "\r\n" {
            if headers.contains_key("transfer-encoding") {
                bail!("mobile gateway does not accept transfer encoding");
            }
            let content_length = headers
                .get("content-length")
                .map(|value: &String| value.parse::<usize>())
                .transpose()?
                .unwrap_or(0);
            if content_length > MAX_MOBILE_REQUEST_BYTES {
                bail!("mobile request body exceeds limit");
            }
            let mut body = vec![0; content_length];
            reader.read_exact(&mut body)?;
            return Ok(MobileHttpRequest {
                method,
                target,
                headers,
                body,
            });
        }
        if line.is_empty() {
            bail!("mobile request headers ended unexpectedly");
        }
        let (name, value) = line
            .trim_end_matches(['\r', '\n'])
            .split_once(':')
            .context("invalid mobile HTTP header")?;
        if headers
            .insert(name.to_ascii_lowercase(), value.trim().to_owned())
            .is_some()
        {
            bail!("duplicate mobile HTTP header");
        }
    }
    bail!("too many mobile HTTP headers")
}

struct MobileHttpResponse {
    status: u16,
    allow: Option<&'static str>,
    body: String,
}

impl MobileHttpResponse {
    fn to_http(&self) -> Vec<u8> {
        let allow = self
            .allow
            .map(|value| format!("Allow: {value}\r\n"))
            .unwrap_or_default();
        format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.status,
            reason(self.status),
            allow,
            self.body.len(),
            self.body
        )
        .into_bytes()
    }
}

fn handle_mobile_request(
    state: &MobileGatewayState,
    request: MobileHttpRequest,
) -> MobileHttpResponse {
    let _storage_scope = state.storage_runtime.enter();
    // No mobile route takes a query string. Encrypted transport ingress
    // rejects the same targets in `handle_transport_message`.
    if request.target.contains('?') {
        return error_response(404, MobileErrorCode::InvalidRequest);
    }
    let path = request.target.clone();
    let decision = route_request(&request.method, &path);
    let bootstrap = matches!(
        &decision,
        RouteDecision::Route(MobileRoute::TransportBootstrap)
    );
    let known = matches!(&decision, RouteDecision::Route(_));
    let dispatch = || match decision {
        RouteDecision::NotFound => error_response(404, MobileErrorCode::InvalidRequest),
        RouteDecision::MethodNotAllowed(allow) => MobileHttpResponse {
            status: 405,
            allow: Some(allow),
            body: envelope_error(MobileErrorCode::InvalidRequest),
        },
        RouteDecision::Route(MobileRoute::Capabilities) => success_response(
            200,
            MobileCapabilities {
                minimum_protocol_version: 1,
                current_protocol_version: 1,
                maximum_protocol_version: 1,
            },
        ),
        RouteDecision::Route(MobileRoute::Pairings) => handle_pairing_enrollment(state, request),
        RouteDecision::Route(MobileRoute::PairingConfirmation) => {
            handle_pairing_confirmation(state, &path, request)
        }
        RouteDecision::Route(route) => handle_protected_route(state, route, &path, request, true),
    };
    use super::transport::storage::v2;
    if !known {
        return dispatch();
    }
    if bootstrap {
        if v2::restore::check_installation(&state.coven_home).is_err() {
            return error_response(503, MobileErrorCode::DaemonUnavailable);
        }
        return dispatch();
    }
    v2::with_installation_lock(&state.coven_home, &state.registry, || {
        v2::restore::check_installation(&state.coven_home)?;
        Ok(dispatch())
    })
    .unwrap_or_else(|_| error_response(503, MobileErrorCode::DaemonUnavailable))
}

fn handle_pairing_enrollment(
    state: &MobileGatewayState,
    request: MobileHttpRequest,
) -> MobileHttpResponse {
    let parsed: super::contract::MobilePairingRequest = match serde_json::from_slice(&request.body)
    {
        Ok(parsed) => parsed,
        Err(_) => return error_response(400, MobileErrorCode::InvalidRequest),
    };
    let nonce = match URL_SAFE_NO_PAD
        .decode(&parsed.pairing_nonce)
        .ok()
        .and_then(|nonce| <[u8; 32]>::try_from(nonce).ok())
    {
        Some(nonce) => nonce,
        None => return error_response(400, MobileErrorCode::InvalidRequest),
    };
    match state
        .pairing
        .enroll_by_nonce(nonce, parsed, state.host_fingerprint, UtcTime::now())
    {
        Ok(enrolled) => success_response(202, enrolled),
        Err(error) => {
            let _ = append_event(
                &state.coven_home,
                UtcTime::now(),
                MobileAuditEvent::PairingRejected,
                None,
            );
            pairing_error_response(error)
        }
    }
}

fn handle_pairing_confirmation(
    state: &MobileGatewayState,
    path: &str,
    request: MobileHttpRequest,
) -> MobileHttpResponse {
    let id = path
        .strip_prefix("/api/v1/mobile/pairings/")
        .and_then(|path| path.strip_suffix("/confirm"))
        .and_then(|id| Uuid::parse_str(id).ok());
    let confirmation: super::contract::MobilePairingConfirmation =
        match serde_json::from_slice(&request.body) {
            Ok(value) => value,
            Err(_) => return error_response(400, MobileErrorCode::InvalidRequest),
        };
    let Some(id) = id else {
        return error_response(404, MobileErrorCode::InvalidRequest);
    };
    match state
        .pairing
        .confirm_device(id, &confirmation.phrase, UtcTime::now())
    {
        Ok(PairingProgress::Pending) => {
            error_response(409, MobileErrorCode::PairingConfirmationRequired)
        }
        Ok(PairingProgress::Complete { device, replayed }) => {
            // The completing confirmation is whichever side confirms second, so
            // the device path audits completion too; `replayed` keeps cached
            // retries from emitting a second event for the same transition.
            if !replayed {
                let _ = append_event(
                    &state.coven_home,
                    UtcTime::now(),
                    MobileAuditEvent::PairingCompleted,
                    Some(device.id),
                );
            }
            success_response(if replayed { 200 } else { 201 }, device)
        }
        Err(PairingError::CommitUncertain) => pairing_error_response(PairingError::CommitUncertain),
        Err(error) => {
            let _ = append_event(
                &state.coven_home,
                UtcTime::now(),
                MobileAuditEvent::PairingRejected,
                None,
            );
            pairing_error_response(error)
        }
    }
}

/// Admit one logical request from an already-authenticated endpoint channel.
/// The same authenticator instance services TLS and relay traffic, sharing nonce
/// replay/rate state and retaining per-request signatures and assurance checks.
pub fn serve_authenticated_transport<R: super::transport::Records>(
    channel: &mut super::transport::Channel<R>,
) -> Result<()> {
    let result = serve_authenticated_transport_inner(channel);
    if result.is_err() {
        channel.close();
    }
    result
}

fn serve_authenticated_transport_inner<R: super::transport::Records>(
    channel: &mut super::transport::Channel<R>,
) -> Result<()> {
    let state = active_gateway()?;
    serve_transport_with_state(&state, channel)
}

/// Serve one request on an authenticated channel. The wait for the next
/// request is an idle wait with no request deadline: the transport keeps the
/// channel alive and detects a dead peer within its documented budget, and the
/// manager's cancellation (policy change, disable, stop) interrupts it. Once a
/// request starts, its remaining fragments and the response are bounded by
/// `MOBILE_IO_TIMEOUT`, the same mid-request budget as direct HTTPS (#1609).
fn serve_transport_with_state<R: super::transport::Records>(
    state: &MobileGatewayState,
    channel: &mut super::transport::Channel<R>,
) -> Result<()> {
    let encoded = channel.receive_message_idle(
        MAX_MOBILE_REQUEST_BYTES + MAX_HEADER_LINE_BYTES * (MAX_HEADER_COUNT + 1),
        MOBILE_IO_TIMEOUT,
    )?;
    let deadline = std::time::Instant::now() + MOBILE_IO_TIMEOUT;
    let (response, close) = handle_transport_message_with_generation(
        state,
        channel.pairing(),
        channel.is_direct(),
        channel.routing_generation(),
        &encoded,
    )?;
    channel.send_message(
        &response.to_http(),
        MAX_MOBILE_RESPONSE_BYTES + MAX_HEADER_LINE_BYTES,
        deadline,
    )?;
    if close {
        channel.close();
    }
    Ok(())
}

#[cfg(test)]
fn handle_transport_message(
    state: &MobileGatewayState,
    pairing: &super::transport::Pairing,
    direct: bool,
    encoded: &[u8],
) -> Result<(MobileHttpResponse, bool)> {
    handle_transport_message_with_generation(state, pairing, direct, None, encoded)
}

#[cfg(test)]
thread_local! {
    static AFTER_ROUTING_ADMISSION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_ROUTING_DISPATCH: std::cell::RefCell<Option<RoutingResponseHook>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
type RoutingResponseHook = Box<dyn FnOnce(&MobileHttpResponse)>;

fn handle_transport_message_with_generation(
    state: &MobileGatewayState,
    pairing: &super::transport::Pairing,
    direct: bool,
    generation: Option<u64>,
    encoded: &[u8],
) -> Result<(MobileHttpResponse, bool)> {
    let _storage_scope = state.storage_runtime.enter();
    super::transport::authority::check_current(&state.registry, pairing, direct, UtcTime::now())?;
    let mut reader = BufReader::new(std::io::Cursor::new(encoded));
    let request = read_mobile_request_buffered(&mut reader)?;
    if !reader.fill_buf()?.is_empty() {
        bail!("trailing transport request data");
    }
    // Match direct ingress: a query string is rejected before routing or
    // verification, never stripped, so it closes the channel undispatched.
    if request.target.contains('?') {
        bail!("transport request target has a query string");
    }
    let auth = parse_auth_headers(&request.headers)
        .map_err(|_| anyhow::anyhow!("invalid signed transport request"))?;
    if auth.device_id != pairing.device_id {
        bail!("request identity differs from channel identity");
    }
    let path = request.target.clone();
    let RouteDecision::Route(route) = route_request(&request.method, &path) else {
        bail!("unsupported transport route");
    };
    if matches!(
        route,
        MobileRoute::Capabilities | MobileRoute::Pairings | MobileRoute::PairingConfirmation
    ) {
        bail!("transport requires a protected route");
    }
    let direct_control =
        direct && route == MobileRoute::TransportBootstrap && !request.body.is_empty();
    let transport = if direct {
        super::transport::routing::Transport::Direct
    } else {
        super::transport::routing::Transport::Relay
    };
    if !direct_control {
        super::transport::storage::v2::check_channel(
            &state.coven_home,
            &state.registry,
            pairing,
            transport,
            generation,
        )?;
    }
    #[cfg(test)]
    if let Some(hook) = AFTER_ROUTING_ADMISSION.with(|slot| slot.borrow_mut().take()) {
        hook();
    }
    // Bootstrap storage operations acquire the same transport lock themselves.
    // Application effects must retain it from current-generation validation
    // through dispatch so an authenticated handover cannot race admission.
    let response = if route == MobileRoute::TransportBootstrap {
        handle_protected_route(state, route, &path, request, direct)
    } else {
        super::transport::storage::v2::with_channel_current(
            &state.coven_home,
            &state.registry,
            pairing,
            transport,
            generation,
            || Ok(handle_protected_route(state, route, &path, request, direct)),
        )?
    };
    #[cfg(test)]
    if let Some(hook) = AFTER_ROUTING_DISPATCH.with(|slot| slot.borrow_mut().take()) {
        hook(&response);
    }
    // Device deletion already revokes the channel's identity. Return its signed-
    // request result once; the scheduler must close that channel afterward.
    if route != MobileRoute::DeviceDelete {
        super::transport::authority::check_current(
            &state.registry,
            pairing,
            direct,
            UtcTime::now(),
        )?;
        if !direct_control {
            super::transport::storage::v2::check_channel(
                &state.coven_home,
                &state.registry,
                pairing,
                transport,
                generation,
            )?;
        }
    }
    Ok((response, route == MobileRoute::DeviceDelete))
}

/// The ingress is supplied by Rust's TLS/channel dispatcher, never a request
/// header or body field. Routing control remains direct-channel only.
#[derive(serde::Deserialize)]
#[serde(tag = "operation", rename_all = "camelCase", deny_unknown_fields)]
enum RoutingControl {
    Prepare {
        version: u16,
    },
    Recover {
        version: u16,
        #[serde(default, rename = "knownGeneration")]
        known_generation: Option<u64>,
    },
    Acknowledge {
        version: u16,
        generation: u64,
        #[serde(rename = "seedDigest")]
        seed_digest: [u8; 32],
    },
    Resync {
        version: u16,
        transport: super::transport::routing::Transport,
        generation: u64,
        next: u64,
    },
}
impl RoutingControl {
    fn version(&self) -> u16 {
        match self {
            Self::Prepare { version }
            | Self::Recover { version, .. }
            | Self::Acknowledge { version, .. }
            | Self::Resync { version, .. } => *version,
        }
    }
}

fn handle_protected_route(
    state: &MobileGatewayState,
    route: MobileRoute,
    path: &str,
    request: MobileHttpRequest,
    direct: bool,
) -> MobileHttpResponse {
    if request.headers.get("x-coven-protocol").map(String::as_str) != Some("1") {
        return error_response(400, MobileErrorCode::ProtocolUnsupported);
    }
    let auth = match parse_auth_headers(&request.headers) {
        Ok(auth) => auth,
        Err(error) => {
            let _ = append_event(
                &state.coven_home,
                UtcTime::now(),
                MobileAuditEvent::AuthenticationRejected,
                None,
            );
            return auth_error_response(error);
        }
    };
    let assurance = parse_assurance_headers(&request.headers);
    let verified = match state.authenticator.verify_with_assurance(
        &request.method,
        &request.target,
        &request.body,
        &auth,
        assurance,
        UtcTime::now(),
    ) {
        Ok(verified) => verified,
        Err(error) => {
            let event = match error {
                MobileAuthError::RateLimited => MobileAuditEvent::RateLimited,
                MobileAuthError::AssuranceRequired => MobileAuditEvent::StepUpRejected,
                _ => MobileAuditEvent::AuthenticationRejected,
            };
            let _ = append_event(
                &state.coven_home,
                UtcTime::now(),
                event,
                Some(auth.device_id),
            );
            return auth_error_response(error);
        }
    };
    let restore_admitted = if route == MobileRoute::TransportBootstrap {
        super::transport::storage::v2::restore::check_installation(&state.coven_home)
    } else {
        super::transport::storage::v2::restore::check_application(
            &state.coven_home,
            &state.registry,
            verified.device_id,
        )
    };
    if restore_admitted.is_err() {
        return error_response(503, MobileErrorCode::DaemonUnavailable);
    }
    match verified.assurance_attempt {
        AssuranceAttempt::Absent => {}
        AssuranceAttempt::Rejected => {
            let _ = append_event(
                &state.coven_home,
                UtcTime::now(),
                MobileAuditEvent::StepUpRejected,
                Some(verified.device_id),
            );
        }
        AssuranceAttempt::Verified => {
            let _ = append_event(
                &state.coven_home,
                UtcTime::now(),
                MobileAuditEvent::StepUpVerified,
                Some(verified.device_id),
            );
        }
    }
    let routing_control = if route == MobileRoute::TransportBootstrap && !request.body.is_empty() {
        if !direct {
            return error_response(403, MobileErrorCode::CapabilityUnavailable);
        }
        let control: RoutingControl = match serde_json::from_slice(&request.body) {
            Ok(control) => control,
            Err(_) => return error_response(400, MobileErrorCode::InvalidRequest),
        };
        if control.version() != 2 {
            return error_response(400, MobileErrorCode::ProtocolUnsupported);
        }
        Some(control)
    } else {
        None
    };
    let result: Result<serde_json::Value> = match route {
        MobileRoute::AssuranceChallenge => {
            match state
                .authenticator
                .issue_assurance_challenge(&verified, UtcTime::now())
            {
                Ok(challenge) => json_value(MobileAssuranceChallenge {
                    challenge: URL_SAFE_NO_PAD.encode(challenge.challenge),
                    expires_at: challenge.expires_at,
                }),
                Err(error) => return auth_error_response(error),
            }
        }
        MobileRoute::TransportBootstrap => {
            use p256::pkcs8::DecodePrivateKey;
            (|| -> Result<serde_json::Value> {
                let identity = super::identity::load_existing_host_identity(&state.coven_home)?;
                if identity.public_key_fingerprint != state.host_fingerprint {
                    bail!("host identity changed");
                }
                let host = p256::ecdsa::SigningKey::from_pkcs8_der(&identity.private_key_der)?;
                if let Some(control) = routing_control {
                    use super::transport::storage::{self, v2};
                    return match control {
                        control @ (RoutingControl::Prepare { .. }
                        | RoutingControl::Recover { .. }) => {
                            let mut handover = if let RoutingControl::Recover {
                                known_generation,
                                ..
                            } = control
                            {
                                v2::recover_direct(
                                    &state.coven_home,
                                    &state.registry,
                                    &host,
                                    verified.device_id,
                                    known_generation,
                                )?
                            } else {
                                v2::prepare_direct(
                                    &state.coven_home,
                                    &state.registry,
                                    &host,
                                    verified.device_id,
                                )?
                            };
                            let device_key =
                                p256::ecdsa::VerifyingKey::from_sec1_bytes(&handover.device_key)?;
                            let pairing = handover.verify(
                                host.verifying_key(),
                                verified.device_id,
                                &device_key,
                            )?;
                            let relay_admitted = super::transport::authority::check_current(
                                &state.registry,
                                &pairing,
                                false,
                                UtcTime::now(),
                            )
                            .is_ok();
                            if let Some(config) = storage::RelayConfig::load(&state.coven_home)?
                                .filter(|config| relay_admitted && config.enabled)
                            {
                                handover.relay_endpoints = config.endpoints;
                            }
                            json_value(handover)
                        }
                        RoutingControl::Acknowledge {
                            version,
                            generation,
                            seed_digest,
                        } => {
                            let ack = v2::Acknowledgment {
                                version,
                                generation,
                                seed_digest,
                            };
                            v2::acknowledge_direct(
                                &state.coven_home,
                                &state.registry,
                                &host,
                                verified.device_id,
                                &ack,
                            )?;
                            Ok(
                                serde_json::json!({"version":2,"generation":generation,"committed":true}),
                            )
                        }
                        RoutingControl::Resync {
                            transport,
                            generation,
                            next,
                            ..
                        } => json_value(v2::resync_direct(
                            &state.coven_home,
                            &state.registry,
                            &host,
                            verified.device_id,
                            transport,
                            generation,
                            next,
                        )?),
                    };
                }
                let material = super::transport::storage::load_or_provision(
                    &state.coven_home,
                    &state.registry,
                    &host,
                    verified.device_id,
                )?;
                let mut provisioning = material.provisioning(&host)?;
                // Provisioning admits the direct channel; relay endpoints and
                // their CA material go only to a grant the relay worker would
                // admit, so DirectOnly devices never learn them (#1614).
                let relay_admitted = super::transport::authority::check_current(
                    &state.registry,
                    &material.pairing,
                    false,
                    UtcTime::now(),
                )
                .is_ok();
                if let Some(config) =
                    super::transport::storage::RelayConfig::load(&state.coven_home)?
                        .filter(|config| relay_admitted && config.enabled)
                {
                    provisioning.relay_endpoints = config.endpoints;
                }
                json_value(provisioning)
            })()
        }
        MobileRoute::MemoryOverview => mobile_overview(&state.coven_home).and_then(json_value),
        MobileRoute::MemoryList => mobile_list(&state.coven_home).and_then(json_value),
        MobileRoute::MemoryDetail => {
            let id = path.trim_start_matches("/api/v1/mobile/memory/");
            match mobile_detail(&state.coven_home, id) {
                Ok(Some(value)) => json_value(value),
                Ok(None) => return error_response(404, MobileErrorCode::MemoryNotFound),
                Err(error) => return memory_detail_error_response(&error),
            }
        }
        MobileRoute::DeviceRead => state.registry.list_redacted().and_then(|devices| {
            devices
                .into_iter()
                .find(|device| device.id == verified.device_id)
                .context("authenticated device disappeared")
                .and_then(json_value)
        }),
        MobileRoute::DeviceDelete => {
            if state
                .registry
                .revoke(verified.device_id, UtcTime::now())
                .is_err()
            {
                return error_response(503, MobileErrorCode::DaemonUnavailable);
            }
            let _ = append_event(
                &state.coven_home,
                UtcTime::now(),
                MobileAuditEvent::DeviceRevoked,
                Some(verified.device_id),
            );
            Ok(serde_json::Value::Null)
        }
        // Visible only to the named introducer; authority is checked again,
        // with its own step-up, when the approval is submitted.
        MobileRoute::Introductions => state
            .introductions
            .pending_for(verified.device_id, UtcTime::now())
            .and_then(json_value),
        MobileRoute::IntroductionApproval => {
            let id = path
                .strip_prefix("/api/v1/mobile/introductions/")
                .and_then(|rest| rest.strip_suffix("/approve"))
                .and_then(|id| Uuid::parse_str(id).ok());
            let approval: Option<super::enrollment::MobileIntroductionApproval> =
                serde_json::from_slice(&request.body).ok();
            let (Some(id), Some(approval)) = (id, approval) else {
                return error_response(400, MobileErrorCode::InvalidRequest);
            };
            match state
                .introductions
                .approve(id, verified.device_id, approval, UtcTime::now())
            {
                Ok(status) => json_value(status),
                Err(_) => return error_response(409, MobileErrorCode::AssuranceRequired),
            }
        }
        _ => return error_response(404, MobileErrorCode::InvalidRequest),
    };
    if route != MobileRoute::DeviceDelete {
        if let Err(error) = state.authenticator.ensure_still_active(&verified) {
            return auth_error_response(error);
        }
    }
    match result {
        Ok(value) => success_response(200, value),
        Err(_) => error_response(500, MobileErrorCode::ResponseInvalid),
    }
}

fn memory_detail_error_response(error: &anyhow::Error) -> MobileHttpResponse {
    match error.downcast_ref::<crate::cockpit_sources::MemoryContentError>() {
        Some(crate::cockpit_sources::MemoryContentError::TooLarge { .. }) => {
            error_response(413, MobileErrorCode::MemoryContentTooLarge)
        }
        Some(crate::cockpit_sources::MemoryContentError::InvalidUtf8) => {
            error_response(422, MobileErrorCode::MemoryContentInvalid)
        }
        Some(crate::cockpit_sources::MemoryContentError::MissingOrUnsafe) => {
            error_response(404, MobileErrorCode::MemoryNotFound)
        }
        Some(crate::cockpit_sources::MemoryContentError::Unavailable(_)) | None => {
            error_response(503, MobileErrorCode::MemoryContentUnavailable)
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalPairingInvitation {
    id: Uuid,
    terminal_output: String,
    expires_at: UtcTime,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalPairingStatus {
    state: PairingLifecycleState,
    phrase: Option<[String; 6]>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalPairingCancellation {
    state: PairingLifecycleState,
    replayed: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct LocalPairingConfirmation {
    phrase: [String; 6],
}

fn active_gateway() -> Result<Arc<MobileGatewayState>> {
    ACTIVE_GATEWAY
        .lock()
        .map_err(|_| anyhow::anyhow!("mobile gateway control lock was poisoned"))?
        .as_ref()
        .and_then(Weak::upgrade)
        .context("mobile gateway is not running")
}

pub(super) const LOCAL_CONNECTION_PATH: &str = "/api/v1/internal/mobile/connections";

const LOCAL_CONTROL_ROOT: &str = "/api/v1/internal/mobile/pairings";

/// Whether [`handle_local_control`] owns this path.
///
/// The daemon needs this answer *before* calling it, to decide whether a
/// request bypasses the API handler and therefore needs the chat-context gate
/// applied earlier. Keeping the predicate here, and having
/// `handle_local_control` refuse anything it rejects, stops the two from
/// drifting apart.
pub(crate) fn claims_local_control(path: &str) -> bool {
    if path == LOCAL_CONNECTION_PATH {
        return true;
    }
    [
        LOCAL_CONTROL_ROOT,
        super::enrollment::LOCAL_INTRODUCTION_ROOT,
    ]
    .iter()
    .any(|root| {
        path == *root
            || path
                .strip_prefix(root)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

pub(crate) fn handle_local_control_native(
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Option<Result<crate::api::ApiResponse>> {
    let state = active_gateway().ok();
    let _storage_scope = state.as_ref().map(|state| state.storage_runtime.enter());
    match handle_local_control_inner(method, path, body) {
        Some(Err(error))
            if error.downcast_ref::<PairingError>() == Some(&PairingError::CommitUncertain) =>
        {
            Some(local_pairing_uncertain_response())
        }
        response => response,
    }
}

fn local_pairing_uncertain_response() -> Result<crate::api::ApiResponse> {
    crate::api::api_error(
        503,
        "daemon_unavailable",
        "Pairing authority may have committed; reconcile enrolled devices before retrying.",
        Some(serde_json::json!({ "outcome": "unknown", "retrySafe": false })),
    )
}

fn handle_local_control_inner(
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Option<Result<crate::api::ApiResponse>> {
    if path == LOCAL_CONNECTION_PATH {
        return Some((|| {
            if method != "POST" {
                return crate::api::api_error(
                    405,
                    "method_not_allowed",
                    "Method not allowed.",
                    None,
                );
            }
            use super::transport::connection::{ConnectionState, ConnectionStatus, Transport};
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Query {
                #[serde(default = "legacy_relay")]
                transport: Transport,
            }
            fn legacy_relay() -> Transport {
                Transport::Relay
            }
            let query = match serde_json::from_str::<serde_json::Value>(body.unwrap_or("{}"))
                .ok()
                .filter(serde_json::Value::is_object)
                .and_then(|query| serde_json::from_value::<Query>(query).ok())
            {
                Some(query) => query,
                None => {
                    return crate::api::api_error(
                        400,
                        "invalid_request",
                        "Invalid connection observation query.",
                        None,
                    )
                }
            };
            let transport = query.transport;
            let state = ACTIVE_GATEWAY
                .lock()
                .map_err(|_| anyhow::anyhow!("mobile connection status unavailable"))?
                .as_ref()
                .and_then(Weak::upgrade);
            let status = match state {
                Some(state) => state.connections.snapshot(transport)?,
                None => ConnectionStatus {
                    state: ConnectionState::Offline,
                    transport,
                },
            };
            crate::api::json_response(200, &status)
        })());
    }
    const ROOT: &str = LOCAL_CONTROL_ROOT;
    if !claims_local_control(path) {
        return None;
    }
    if !(path == ROOT || path.starts_with(&(ROOT.to_owned() + "/"))) {
        return Some(handle_local_introduction(method, path, body));
    }
    if path == ROOT {
        if method != "POST" {
            return Some(crate::api::api_error(
                405,
                "method_not_allowed",
                "Method not allowed.",
                None,
            ));
        }
        return Some((|| {
            let state = active_gateway()?;
            let endpoint = state
                .advertised_endpoint
                .as_deref()
                .context("private mobile listener is not running")?;
            let invitation = state
                .pairing
                .begin_pairing(rand::random(), UtcTime::now() + PAIRING_LIFETIME)?;
            let url =
                super::pairing::build_pairing_url(&invitation, endpoint, state.host_fingerprint)?;
            let terminal_output =
                super::pairing::render_pairing_invitation(&url, invitation.expires_at)?;
            append_event(
                &state.coven_home,
                UtcTime::now(),
                MobileAuditEvent::PairingCreated,
                None,
            )?;
            crate::api::json_response(
                201,
                &LocalPairingInvitation {
                    id: invitation.id,
                    terminal_output,
                    expires_at: invitation.expires_at,
                },
            )
        })());
    }
    let suffix = path.strip_prefix(&(ROOT.to_owned() + "/"))?;
    let Some((id, action)) = suffix.split_once('/') else {
        return Some(crate::api::api_error(
            404,
            "not_found",
            "Route not found.",
            None,
        ));
    };
    let id = match Uuid::parse_str(id) {
        Ok(id) => id,
        Err(_) => {
            return Some(crate::api::api_error(
                400,
                "invalid_request",
                "Pairing id must be a UUID.",
                None,
            ))
        }
    };
    Some((|| {
        let state = active_gateway()?;
        match (method, action) {
            ("POST", "status") => {
                let status = state.pairing.status(id, UtcTime::now())?;
                crate::api::json_response(
                    200,
                    &LocalPairingStatus {
                        state: status.state,
                        phrase: status.phrase,
                    },
                )
            }
            ("POST", "cancel") => {
                let _audit_guard = super::store_lock::process(&PAIRING_CANCELLATION_AUDIT_LOCK)
                    .context("pairing cancellation audit lock unavailable")?;
                let cancellation = state.pairing.cancel(id, UtcTime::now())?;
                if cancellation.audit_required() {
                    append_event(
                        &state.coven_home,
                        UtcTime::now(),
                        MobileAuditEvent::PairingCancelled,
                        None,
                    )?;
                    state.pairing.mark_cancellation_audited(id)?;
                }
                crate::api::json_response(
                    200,
                    &LocalPairingCancellation {
                        state: cancellation.state(),
                        replayed: cancellation.replayed(),
                    },
                )
            }
            ("POST", "confirm") => {
                let confirmation: LocalPairingConfirmation =
                    serde_json::from_str(body.context("pairing confirmation omitted body")?)?;
                match state
                    .pairing
                    .confirm_host(id, &confirmation.phrase, UtcTime::now())?
                {
                    PairingProgress::Complete { device, replayed } => {
                        if !replayed {
                            append_event(
                                &state.coven_home,
                                UtcTime::now(),
                                MobileAuditEvent::PairingCompleted,
                                Some(device.id),
                            )?;
                        }
                        crate::api::json_response(200, &device)
                    }
                    PairingProgress::Pending => crate::api::api_error(
                        409,
                        "pairing_confirmation_required",
                        "The device must also confirm the pairing phrase.",
                        None,
                    ),
                }
            }
            _ => crate::api::api_error(404, "not_found", "Route not found.", None),
        }
    })())
}

/// Owner-socket introduction control. Admission happens only here, so a
/// relay or account service cannot place a request in front of an introducer.
fn handle_local_introduction(
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<crate::api::ApiResponse> {
    use super::enrollment::{IntroductionEnvelope, LOCAL_INTRODUCTION_ROOT as ROOT};
    if method != "POST" {
        return crate::api::api_error(405, "method_not_allowed", "Method not allowed.", None);
    }
    let state = active_gateway()?;
    let now = UtcTime::now();
    if path == ROOT {
        let envelope: IntroductionEnvelope =
            match serde_json::from_str(body.context("introduction omitted body")?) {
                Ok(envelope) => envelope,
                Err(_) => {
                    return crate::api::api_error(
                        400,
                        "invalid_request",
                        "Introduction envelope is malformed.",
                        None,
                    )
                }
            };
        return match state.introductions.admit(envelope, now) {
            Ok(status) => crate::api::json_response(201, &status),
            Err(error) => crate::api::api_error(
                409,
                "introduction_rejected",
                &format!("Introduction was not admitted: {error}"),
                None,
            ),
        };
    }
    let Some((id, action)) = path
        .strip_prefix(&(ROOT.to_owned() + "/"))
        .and_then(|rest| rest.split_once('/'))
    else {
        return crate::api::api_error(404, "not_found", "Route not found.", None);
    };
    let Ok(id) = Uuid::parse_str(id) else {
        return crate::api::api_error(
            400,
            "invalid_request",
            "Introduction id must be a UUID.",
            None,
        );
    };
    let result = match action {
        "status" => state.introductions.status(id, now),
        "cancel" => state.introductions.cancel(id, now),
        _ => return crate::api::api_error(404, "not_found", "Route not found.", None),
    };
    match result {
        Ok(status) => crate::api::json_response(200, &status),
        Err(_) => crate::api::api_error(404, "not_found", "Introduction not found.", None),
    }
}

fn json_value(value: impl Serialize) -> Result<serde_json::Value> {
    serde_json::to_value(value).context("failed to serialize mobile response")
}

fn parse_auth_headers(
    headers: &HashMap<String, String>,
) -> std::result::Result<MobileRequestAuth, MobileAuthError> {
    let get = |name: &str| headers.get(name).ok_or(MobileAuthError::InvalidEncoding);
    Ok(MobileRequestAuth {
        device_id: get("x-coven-device")?
            .parse()
            .map_err(|_| MobileAuthError::InvalidEncoding)?,
        timestamp: get("x-coven-timestamp")?
            .parse()
            .map_err(|_| MobileAuthError::InvalidEncoding)?,
        nonce: get("x-coven-nonce")?.clone(),
        body_digest: get("x-coven-body-sha256")?.clone(),
        signature: get("x-coven-signature")?.clone(),
    })
}

fn parse_assurance_headers(headers: &HashMap<String, String>) -> AssuranceProofInput {
    const NAMES: [&str; 6] = [
        "x-coven-assurance-context",
        "x-coven-assurance-challenge",
        "x-coven-assurance-issued-at",
        "x-coven-assurance-expires-at",
        "x-coven-assurance-level",
        "x-coven-assurance-signature",
    ];
    let present = NAMES
        .iter()
        .filter(|name| headers.contains_key(**name))
        .count();
    if present == 0 {
        return AssuranceProofInput::Absent;
    }
    if present != NAMES.len() {
        return AssuranceProofInput::Invalid;
    }
    let context_mode = match headers["x-coven-assurance-context"].as_str() {
        "request" => AssuranceContextMode::Request,
        "action" => AssuranceContextMode::Action,
        _ => return AssuranceProofInput::Invalid,
    };
    let challenge = match URL_SAFE_NO_PAD
        .decode(&headers["x-coven-assurance-challenge"])
        .ok()
        .and_then(|value| <[u8; 32]>::try_from(value).ok())
    {
        Some(challenge)
            if URL_SAFE_NO_PAD.encode(challenge) == headers["x-coven-assurance-challenge"] =>
        {
            challenge
        }
        _ => return AssuranceProofInput::Invalid,
    };
    let parse_timestamp = |name: &str| {
        let raw = &headers[name];
        raw.parse::<UtcTime>()
            .ok()
            .filter(|timestamp| timestamp.millis_z() == *raw)
    };
    let Some(issued_at) = parse_timestamp("x-coven-assurance-issued-at") else {
        return AssuranceProofInput::Invalid;
    };
    let Some(expires_at) = parse_timestamp("x-coven-assurance-expires-at") else {
        return AssuranceProofInput::Invalid;
    };
    let requested_assurance = match headers["x-coven-assurance-level"].as_str() {
        "fresh_user_verification" => RequestedAssurance::FreshUserVerification,
        "fresh_biometric" => RequestedAssurance::FreshBiometric,
        _ => return AssuranceProofInput::Invalid,
    };
    let signature = &headers["x-coven-assurance-signature"];
    let _signature_bytes = match URL_SAFE_NO_PAD.decode(signature) {
        Ok(signature_bytes)
            if !signature_bytes.is_empty()
                && signature.len() <= 128
                && URL_SAFE_NO_PAD.encode(&signature_bytes) == *signature =>
        {
            signature_bytes
        }
        _ => return AssuranceProofInput::Invalid,
    };
    AssuranceProofInput::Presented(PresentedAssuranceProof {
        context_mode,
        challenge,
        issued_at,
        expires_at,
        requested_assurance,
        signature: signature.clone(),
    })
}

fn success_response<T: Serialize>(status: u16, data: T) -> MobileHttpResponse {
    let envelope = MobileEnvelope::success(request_id(), data);
    let body = match serde_json::to_string(&envelope) {
        Ok(body) => body,
        Err(_) => return error_response(500, MobileErrorCode::ResponseInvalid),
    };
    if body.len() > MAX_MOBILE_RESPONSE_BYTES {
        return error_response(413, MobileErrorCode::MemoryContentTooLarge);
    }
    MobileHttpResponse {
        status,
        allow: None,
        body,
    }
}

fn error_response(status: u16, code: MobileErrorCode) -> MobileHttpResponse {
    MobileHttpResponse {
        status,
        allow: None,
        body: envelope_error(code),
    }
}

fn envelope_error(code: MobileErrorCode) -> String {
    serde_json::to_string(&MobileEnvelope::<()>::error(request_id(), code))
        .expect("mobile error envelope is serializable")
}

fn auth_error_response(error: MobileAuthError) -> MobileHttpResponse {
    let (status, code) = match error {
        MobileAuthError::DeviceUnknown => (401, MobileErrorCode::DeviceUnknown),
        MobileAuthError::DeviceRevoked => (403, MobileErrorCode::DeviceRevoked),
        // Distinct from `DeviceRevoked` so a client can say "temporarily
        // disabled" rather than sending the owner back through pairing. This
        // reveals no more than the existing codes do: `lookup_device` runs
        // before signature verification, so unknown/revoked are already
        // distinguishable to anyone holding a device id, and that id is a UUID.
        MobileAuthError::DeviceSuspended => (403, MobileErrorCode::DeviceSuspended),
        MobileAuthError::RequestExpired => (401, MobileErrorCode::RequestExpired),
        MobileAuthError::RequestReplayed => (409, MobileErrorCode::RequestReplayed),
        MobileAuthError::RateLimited => (429, MobileErrorCode::RateLimited),
        MobileAuthError::AssuranceRequired => (403, MobileErrorCode::AssuranceRequired),
        MobileAuthError::SignatureInvalid => (401, MobileErrorCode::SignatureInvalid),
        _ => (400, MobileErrorCode::InvalidRequest),
    };
    error_response(status, code)
}

fn pairing_error_response(error: PairingError) -> MobileHttpResponse {
    let (status, code) = match error {
        PairingError::PairingExpired | PairingError::PairingConsumed => {
            (410, MobileErrorCode::PairingExpired)
        }
        PairingError::PairingConfirmationRequired => {
            (409, MobileErrorCode::PairingConfirmationRequired)
        }
        PairingError::PairingPhraseMismatch => (400, MobileErrorCode::PairingPhraseMismatch),
        PairingError::InvalidRequest => (400, MobileErrorCode::InvalidRequest),
        PairingError::CommitUncertain => {
            let mut envelope =
                MobileEnvelope::<()>::error(request_id(), MobileErrorCode::DaemonUnavailable);
            envelope.error.as_mut().expect("error envelope").retryable = false;
            return MobileHttpResponse {
                status: 503,
                allow: None,
                body: serde_json::to_string(&envelope)
                    .expect("mobile error envelope is serializable"),
            };
        }
    };
    error_response(status, code)
}

fn request_id() -> String {
    const ALPHABET: [[u8; 8]; 4] = [*b"01234567", *b"89ABCDEF", *b"GHJKMNPQ", *b"RSTVWXYZ"];
    let mut bytes = [0_u8; 16];
    let milliseconds = UtcTime::now().timestamp_millis().max(0) as u64;
    bytes[..6].copy_from_slice(&milliseconds.to_be_bytes()[2..]);
    bytes[6..].copy_from_slice(&Uuid::new_v4().as_bytes()[6..]);
    let mut value = u128::from_be_bytes(bytes);
    let mut encoded = [b'0'; 26];
    for character in encoded.iter_mut().rev() {
        let index = (value & 31) as usize;
        *character = ALPHABET[index / 8][index % 8];
        value >>= 5;
    }
    String::from_utf8(encoded.to_vec()).expect("ULID alphabet is UTF-8")
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

#[cfg(test)]
mod transport_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::{Signature, SigningKey};
    use p256::elliptic_curve::sec1::ToSec1Point;
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection, RootCertStore};
    use sha2::Digest;
    use std::collections::HashMap;
    use std::net::{IpAddr, UdpSocket};
    use std::sync::Barrier;

    /// Serialises the tests that start a mobile gateway, which share the
    /// process-wide `ACTIVE_GATEWAY` slot. Take it with
    /// [`TestGatewayLock::lock`]. Outside this module the inner mutex is not
    /// reachable, so `.lock().unwrap()` cannot come back there.
    pub(super) static TEST_GATEWAY_LOCK: TestGatewayLock = TestGatewayLock::new();

    pub(super) struct TestGatewayLock(Mutex<()>);

    impl TestGatewayLock {
        const fn new() -> Self {
            Self(Mutex::new(()))
        }

        /// Poisoning only records that an earlier holder panicked. The lock
        /// guards no data, so the next test takes it and runs on its own
        /// merits; the test that panicked still fails with its own message.
        pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
    }

    /// coven#1917: a test that panics while holding the gateway lock must fail
    /// alone, with its own message, and must not fail every later test with
    /// `PoisonError`. Each test runs on its own thread, as here.
    #[test]
    fn a_panicking_gateway_test_fails_alone_and_the_next_test_still_runs() {
        static LOCK: TestGatewayLock = TestGatewayLock::new();
        const FIRST_FAILURE: &str = "first failure: a startup deadline expired under load";

        let first = std::thread::spawn(|| {
            let _guard = LOCK.lock();
            panic!("{FIRST_FAILURE}");
        })
        .join();
        let payload = first.expect_err("the test that panicked must still fail");
        let message = payload
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| payload.downcast_ref::<&str>().copied());
        assert_eq!(
            message,
            Some(FIRST_FAILURE),
            "the first failure must keep its own message"
        );

        let next = std::thread::spawn(|| {
            let _guard = LOCK.lock();
            "ran on its own merits"
        })
        .join();
        assert_eq!(
            next.ok(),
            Some("ran on its own merits"),
            "the next gateway test failed only because an earlier one panicked"
        );
    }

    #[test]
    fn mobile_route_table_never_forwards_local_api_paths() {
        for path in [
            "/api/v1/sessions",
            "/api/v1/ward",
            "/api/v1/hub",
            "/api/v1/familiars",
            "/api/v1/skills",
            "/api/v1/store",
            "/health",
        ] {
            assert_eq!(route_request("GET", path), RouteDecision::NotFound);
        }
    }

    #[test]
    fn unsupported_methods_have_exact_allow_values() {
        assert_eq!(
            route_request("POST", "/api/v1/mobile/memory"),
            RouteDecision::MethodNotAllowed("GET")
        );
        assert_eq!(
            route_request("PATCH", "/api/v1/mobile/device"),
            RouteDecision::MethodNotAllowed("GET, DELETE")
        );
    }

    #[test]
    fn assurance_challenge_route_is_explicit_and_possession_protected() {
        assert_eq!(
            route_request("POST", "/api/v1/mobile/assurance/challenge"),
            RouteDecision::Route(MobileRoute::AssuranceChallenge)
        );
        assert_eq!(
            route_request("GET", "/api/v1/mobile/assurance/challenge"),
            RouteDecision::MethodNotAllowed("POST")
        );
    }

    #[test]
    fn assurance_headers_require_a_complete_canonical_set() {
        let mut headers = HashMap::new();
        assert_eq!(
            parse_assurance_headers(&headers),
            super::super::assurance::AssuranceProofInput::Absent
        );
        headers.insert("x-coven-assurance-context".to_owned(), "request".to_owned());
        assert_eq!(
            parse_assurance_headers(&headers),
            super::super::assurance::AssuranceProofInput::Invalid
        );
        headers.insert(
            "x-coven-assurance-challenge".to_owned(),
            URL_SAFE_NO_PAD.encode([7; 32]),
        );
        headers.insert(
            "x-coven-assurance-issued-at".to_owned(),
            "2026-07-29T12:00:00.000Z".to_owned(),
        );
        headers.insert(
            "x-coven-assurance-expires-at".to_owned(),
            "2026-07-29T12:01:00.000Z".to_owned(),
        );
        headers.insert(
            "x-coven-assurance-level".to_owned(),
            "fresh_biometric".to_owned(),
        );
        headers.insert(
            "x-coven-assurance-signature".to_owned(),
            URL_SAFE_NO_PAD.encode([8; 64]),
        );
        assert!(matches!(
            parse_assurance_headers(&headers),
            super::super::assurance::AssuranceProofInput::Presented(_)
        ));

        headers.insert(
            "x-coven-assurance-issued-at".to_owned(),
            "2026-07-29T07:00:00.000-05:00".to_owned(),
        );
        assert_eq!(
            parse_assurance_headers(&headers),
            super::super::assurance::AssuranceProofInput::Invalid
        );
    }

    #[test]
    fn challenge_endpoint_remains_possession_authenticated_for_step_up_grants() {
        let temp = tempfile::tempdir().unwrap();
        let registry = Arc::new(DeviceRegistry::load(temp.path()).unwrap());
        let now = UtcTime::now();
        let device_id = Uuid::from_u128(1);
        let possession_key = SigningKey::from_slice(&[1; 32]).unwrap();
        let authorization_key = SigningKey::from_slice(&[2; 32]).unwrap();
        let public_key_x963 = URL_SAFE_NO_PAD.encode(
            possession_key
                .verifying_key()
                .to_sec1_point(false)
                .as_bytes(),
        );
        let record = super::super::registry::DeviceRecord {
            id: device_id,
            display_name: "Synthetic phone".to_owned(),
            public_key_x963: public_key_x963.clone(),
            paired_at: now,
            revoked_at: None,
            suspended_at: None,
            scopes: vec![super::super::grant::DeviceScope::MemoryRead],
        };
        let mut grant = super::super::grant::DeviceGrant::for_device(
            device_id,
            &public_key_x963,
            record.scopes.clone(),
            now,
        )
        .unwrap();
        grant.minimum_assurance = super::super::grant::AssuranceLevel::FreshBiometric;
        registry
            .register_with_grant_and_authorization(
                record,
                grant,
                Some(super::super::assurance::NewAuthorizationKey {
                    public_key_x963: URL_SAFE_NO_PAD.encode(
                        authorization_key
                            .verifying_key()
                            .to_sec1_point(false)
                            .as_bytes(),
                    ),
                    assurance_class: super::super::assurance::AssuranceClass::BiometricOnly,
                    enrolled_at: now,
                }),
            )
            .unwrap();
        let state = MobileGatewayState {
            storage_runtime: crate::mobile_memory::store_lock::Runtime::current(),
            connections: Default::default(),
            network: Default::default(),
            coven_home: temp.path().to_path_buf(),
            host_fingerprint: [3; 32],
            pairing: PairingManager::new(Arc::clone(&registry)),
            authenticator: MobileAuthenticator::with_assurance(
                Arc::clone(&registry),
                AssuranceChallengeStore::load(temp.path()).unwrap(),
            ),
            registry,
            advertised_endpoint: Some("https://192.0.2.1:7443".to_owned()),
            introductions: super::super::enrollment::IntroductionLedger::new(temp.path(), [3; 32]),
        };
        let path = "/api/v1/mobile/assurance/challenge";
        let nonce = URL_SAFE_NO_PAD.encode([7; 32]);
        let body_digest = URL_SAFE_NO_PAD.encode(sha2::Sha256::digest([]));
        let canonical = super::super::auth::canonical_request(
            "POST",
            path,
            now.timestamp(),
            &nonce,
            &body_digest,
        )
        .unwrap();
        let signature: Signature = possession_key.sign(&canonical);
        let headers = HashMap::from([
            ("x-coven-protocol".to_owned(), "1".to_owned()),
            ("x-coven-device".to_owned(), device_id.to_string()),
            ("x-coven-timestamp".to_owned(), now.timestamp().to_string()),
            ("x-coven-nonce".to_owned(), nonce),
            ("x-coven-body-sha256".to_owned(), body_digest),
            (
                "x-coven-signature".to_owned(),
                URL_SAFE_NO_PAD.encode(signature.to_der().as_bytes()),
            ),
        ]);
        let response = handle_mobile_request(
            &state,
            MobileHttpRequest {
                method: "POST".to_owned(),
                target: path.to_owned(),
                headers,
                body: Vec::new(),
            },
        );
        assert_eq!(response.status, 200);
        let data = envelope_data(&response.body);
        assert_eq!(
            URL_SAFE_NO_PAD
                .decode(data["challenge"].as_str().unwrap())
                .unwrap()
                .len(),
            32
        );
        assert!(temp
            .path()
            .join("mobile/assurance-challenges.json")
            .exists());
    }

    #[test]
    fn mobile_conversion_omits_local_paths() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("memory/sage")).unwrap();
        std::fs::write(
            temp.path().join("memory/sage/synthetic.md"),
            "# Synthetic note\n\nSynthetic content.",
        )
        .unwrap();
        let encoded = serde_json::to_value(mobile_list(temp.path()).unwrap()).unwrap();
        assert!(encoded[0].get("path").is_none());
    }

    #[test]
    fn disabled_config_starts_no_mobile_listener() {
        let temp = tempfile::tempdir().unwrap();
        assert!(start_mobile_gateway(temp.path()).unwrap().is_none());
    }

    #[test]
    fn mobile_listener_requires_pinned_tls13() {
        let _guard = TEST_GATEWAY_LOCK.lock();
        let Some((temp, config, certificate)) = test_listener_config() else {
            return;
        };
        let gateway = start_mobile_gateway_with_config(temp.path(), &config).unwrap();

        let unpinned = tls_client(gateway.local_addr(), config.bind.ip(), None, true);
        assert!(unpinned.is_err(), "an unpinned certificate must fail");

        let tls12 = tls_client(
            gateway.local_addr(),
            config.bind.ip(),
            Some(certificate.clone()),
            false,
        );
        assert!(tls12.is_err(), "TLS 1.2 negotiation must fail");

        let response = tls_client(
            gateway.local_addr(),
            config.bind.ip(),
            Some(certificate),
            true,
        )
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"currentProtocolVersion\":1"));
    }

    #[test]
    fn local_control_creates_memory_only_pairing() {
        let _guard = TEST_GATEWAY_LOCK.lock();
        let Some((temp, config, _)) = test_listener_config() else {
            return;
        };
        let _gateway = start_mobile_gateway_with_config(temp.path(), &config).unwrap();

        let response =
            handle_local_control_native("POST", "/api/v1/internal/mobile/pairings", Some("{}"))
                .unwrap()
                .unwrap();
        assert_eq!(response.status, 201);
        let invitation: serde_json::Value = serde_json::from_str(&response.body).unwrap();
        let id = invitation["id"].as_str().unwrap();
        assert_eq!(
            invitation["terminalOutput"]
                .as_str()
                .unwrap()
                .matches("coven-memory://pair")
                .count(),
            1
        );
        let status = handle_local_control_native(
            "POST",
            &format!("/api/v1/internal/mobile/pairings/{id}/status"),
            Some("{}"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(status.status, 200);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&status.body).unwrap()["phrase"],
            serde_json::Value::Null
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&status.body).unwrap()["state"],
            "waiting_for_device"
        );
        assert!(!temp.path().join("mobile/pairings.json").exists());
    }

    #[test]
    fn local_control_cancels_pairing_once_and_reports_terminal_status() {
        let _guard = TEST_GATEWAY_LOCK.lock();
        let Some((temp, config, _)) = test_listener_config() else {
            return;
        };
        let _gateway = start_mobile_gateway_with_config(temp.path(), &config).unwrap();

        let invitation =
            handle_local_control_native("POST", "/api/v1/internal/mobile/pairings", Some("{}"))
                .unwrap()
                .unwrap();
        let invitation: serde_json::Value = serde_json::from_str(&invitation.body).unwrap();
        let id = invitation["id"].as_str().unwrap();
        let cancel_path = format!("/api/v1/internal/mobile/pairings/{id}/cancel");

        let first = handle_local_control_native("POST", &cancel_path, Some("{}"))
            .unwrap()
            .unwrap();
        let replay = handle_local_control_native("POST", &cancel_path, Some("{}"))
            .unwrap()
            .unwrap();
        assert_eq!(first.status, 200);
        assert_eq!(replay.status, 200);
        let first: serde_json::Value = serde_json::from_str(&first.body).unwrap();
        let replay: serde_json::Value = serde_json::from_str(&replay.body).unwrap();
        assert_eq!(first["state"], "cancelled");
        assert_eq!(first["replayed"], false);
        assert_eq!(replay["state"], "cancelled");
        assert_eq!(replay["replayed"], true);

        let status = handle_local_control_native(
            "POST",
            &format!("/api/v1/internal/mobile/pairings/{id}/status"),
            Some("{}"),
        )
        .unwrap()
        .unwrap();
        let status: serde_json::Value = serde_json::from_str(&status.body).unwrap();
        assert_eq!(status["state"], "cancelled");
        assert_eq!(status["phrase"], serde_json::Value::Null);

        let audit = std::fs::read_to_string(temp.path().join("mobile/audit.jsonl")).unwrap();
        assert_eq!(audit.matches("\"event\":\"pairing_cancelled\"").count(), 1);
        assert!(!audit.contains(id));
    }

    #[test]
    fn concurrent_local_cancellation_emits_one_audit_record() {
        let _guard = TEST_GATEWAY_LOCK.lock();
        let Some((temp, config, _)) = test_listener_config() else {
            return;
        };
        let _gateway = start_mobile_gateway_with_config(temp.path(), &config).unwrap();

        let invitation =
            handle_local_control_native("POST", "/api/v1/internal/mobile/pairings", Some("{}"))
                .unwrap()
                .unwrap();
        let invitation: serde_json::Value = serde_json::from_str(&invitation.body).unwrap();
        let id = invitation["id"].as_str().unwrap();
        let cancel_path = Arc::new(format!("/api/v1/internal/mobile/pairings/{id}/cancel"));
        let barrier = Arc::new(Barrier::new(3));
        let workers = (0..2)
            .map(|_| {
                let cancel_path = Arc::clone(&cancel_path);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    handle_local_control_native("POST", &cancel_path, Some("{}"))
                        .unwrap()
                        .unwrap()
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        let responses = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();

        assert!(responses.iter().all(|response| response.status == 200));
        let mut replayed = responses
            .iter()
            .map(|response| {
                serde_json::from_str::<serde_json::Value>(&response.body).unwrap()["replayed"]
                    .as_bool()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        replayed.sort_unstable();
        assert_eq!(replayed, [false, true]);
        let audit = std::fs::read_to_string(temp.path().join("mobile/audit.jsonl")).unwrap();
        assert_eq!(audit.matches("\"event\":\"pairing_cancelled\"").count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn cancellation_audit_is_retried_after_an_append_failure() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = TEST_GATEWAY_LOCK.lock();
        let Some((temp, config, _)) = test_listener_config() else {
            return;
        };
        let _gateway = start_mobile_gateway_with_config(temp.path(), &config).unwrap();

        let invitation =
            handle_local_control_native("POST", "/api/v1/internal/mobile/pairings", Some("{}"))
                .unwrap()
                .unwrap();
        let invitation: serde_json::Value = serde_json::from_str(&invitation.body).unwrap();
        let id = invitation["id"].as_str().unwrap();
        let cancel_path = format!("/api/v1/internal/mobile/pairings/{id}/cancel");
        let audit_path = temp.path().join("mobile/audit.jsonl");
        std::fs::set_permissions(&audit_path, std::fs::Permissions::from_mode(0o400)).unwrap();

        assert!(
            handle_local_control_native("POST", &cancel_path, Some("{}"))
                .unwrap()
                .is_err()
        );

        std::fs::set_permissions(&audit_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let replay = handle_local_control_native("POST", &cancel_path, Some("{}"))
            .unwrap()
            .unwrap();
        assert_eq!(replay.status, 200);
        let replay: serde_json::Value = serde_json::from_str(&replay.body).unwrap();
        assert_eq!(replay["state"], "cancelled");
        assert_eq!(replay["replayed"], true);

        let audit = std::fs::read_to_string(audit_path).unwrap();
        assert_eq!(audit.matches("\"event\":\"pairing_cancelled\"").count(), 1);
    }

    #[test]
    fn expired_and_consumed_pairings_have_the_same_remote_response() {
        let expired = pairing_error_response(PairingError::PairingExpired);
        let consumed = pairing_error_response(PairingError::PairingConsumed);
        assert_eq!(expired.status, consumed.status);
        let expired: serde_json::Value = serde_json::from_str(&expired.body).unwrap();
        let consumed: serde_json::Value = serde_json::from_str(&consumed.body).unwrap();
        assert_eq!(expired["error"]["code"], consumed["error"]["code"]);
        assert_eq!(
            expired["error"]["retryable"],
            consumed["error"]["retryable"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn malformed_mobile_config_does_not_disable_local_daemon_startup() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let mobile = temp.path().join("mobile");
        std::fs::create_dir(&mobile).unwrap();
        std::fs::set_permissions(&mobile, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = mobile.join(super::super::config::GATEWAY_CONFIG_FILE);
        std::fs::write(&config, b"{not-json").unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();

        assert!(start_mobile_gateway_native_for_daemon(temp.path())
            .unwrap()
            .is_none());
    }

    fn introduction_gateway(
        fixture: &super::super::enrollment::tests::Fixture,
    ) -> MobileGatewayState {
        let home = fixture.home.path();
        let registry = Arc::new(DeviceRegistry::load(home).unwrap());
        let challenges = Arc::new(AssuranceChallengeStore::load(home).unwrap());
        MobileGatewayState {
            storage_runtime: crate::mobile_memory::store_lock::Runtime::current(),
            connections: Default::default(),
            network: Default::default(),
            coven_home: home.to_path_buf(),
            host_fingerprint: [7; 32],
            pairing: PairingManager::new(Arc::clone(&registry)),
            authenticator: MobileAuthenticator::with_assurance(
                Arc::clone(&registry),
                Arc::clone(&challenges),
            ),
            registry: Arc::clone(&registry),
            advertised_endpoint: Some("https://192.0.2.1:7443".to_owned()),
            introductions: super::super::enrollment::IntroductionLedger::with_stores(
                home, [7; 32], registry, challenges,
            ),
        }
    }

    fn signed_device_request(
        key: &SigningKey,
        device_id: Uuid,
        method: &str,
        path: &str,
        body: Vec<u8>,
    ) -> MobileHttpRequest {
        let now = UtcTime::now();
        let nonce = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        let body_digest = URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(&body));
        let canonical = super::super::auth::canonical_request(
            method,
            path,
            now.timestamp(),
            &nonce,
            &body_digest,
        )
        .unwrap();
        let signature: Signature = key.sign(&canonical);
        MobileHttpRequest {
            method: method.to_owned(),
            target: path.to_owned(),
            headers: HashMap::from([
                ("x-coven-protocol".to_owned(), "1".to_owned()),
                ("x-coven-device".to_owned(), device_id.to_string()),
                ("x-coven-timestamp".to_owned(), now.timestamp().to_string()),
                ("x-coven-nonce".to_owned(), nonce),
                ("x-coven-body-sha256".to_owned(), body_digest),
                (
                    "x-coven-signature".to_owned(),
                    URL_SAFE_NO_PAD.encode(signature.to_der().as_bytes()),
                ),
            ]),
            body,
        }
    }

    #[test]
    fn relay_only_runtime_exposes_owner_introduction_controls_without_qr_listener() {
        let _guard = TEST_GATEWAY_LOCK.lock();
        for disabled_config in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let identity = load_or_create_host_identity(home.path(), "192.168.50.1").unwrap();
            if disabled_config {
                super::super::config::save_mobile_config(
                    home.path(),
                    &MobileGatewayConfig {
                        enabled: false,
                        bind: "192.168.50.1:7443".parse().unwrap(),
                        advertised_endpoint: "https://192.168.50.1:7443".into(),
                    },
                )
                .unwrap();
            }
            super::super::transport::storage::RelayConfig {
                listener_limit: crate::mobile_memory::transport::storage::MAX_LISTENERS,
                version: 1,
                enabled: true,
                endpoints: vec![super::super::transport::websocket::EndpointConfig {
                    url: "wss://relay.example.test/ws".into(),
                    ca_certificates: vec![],
                }],
            }
            .save(home.path())
            .unwrap();
            // No enrolled peers: the manager must not attempt any network connection.
            let runtime = start_mobile_gateway_native_for_daemon(home.path())
                .unwrap()
                .unwrap();
            let state = active_gateway().expect("relay-only owner controls have no active state");
            assert_eq!(state.host_fingerprint, identity.public_key_fingerprint);
            assert!(
                state.advertised_endpoint.is_none(),
                "disabled listener advertised a QR endpoint"
            );
            let response = handle_local_control_native(
                "POST",
                "/api/v1/internal/mobile/introductions",
                Some("{}"),
            )
            .unwrap()
            .unwrap();
            assert_eq!(response.status, 400);
            assert!(
                handle_local_control_native("POST", LOCAL_CONTROL_ROOT, None)
                    .unwrap()
                    .is_err()
            );
            drop(state);
            drop(runtime);
            assert!(
                active_gateway().is_err(),
                "stopped relay retained owner control state"
            );
        }
    }

    #[test]
    fn introduction_approval_observes_runtime_registry_cancellation() {
        let fixture = super::super::enrollment::tests::Fixture::new_at(UtcTime::now());
        let state = introduction_gateway(&fixture);
        let admitted = state
            .introductions
            .admit(fixture.envelope.clone(), fixture.now)
            .unwrap();
        let approval = fixture.approval();
        // Model shutdown after request authentication, before approval dispatch.
        state.registry.cancel_pending_operations();
        let result =
            state
                .introductions
                .approve(admitted.id, fixture.introducer(), approval, fixture.now);
        assert!(
            result.is_err(),
            "approval ignored runtime shutdown and enrolled a device"
        );
        let fresh = DeviceRegistry::load(fixture.home.path()).unwrap();
        assert!(fresh
            .device(fixture.envelope.request.destination_id())
            .unwrap()
            .is_none());
    }

    #[test]
    fn owner_socket_introduction_admission_fails_closed() {
        let _guard = TEST_GATEWAY_LOCK.lock();
        let Some((temp, config, _)) = test_listener_config() else {
            return;
        };
        let _gateway = start_mobile_gateway_with_config(temp.path(), &config).unwrap();
        let root = "/api/v1/internal/mobile/introductions";
        let call = |method: &str, path: &str, body: &str| {
            handle_local_control_native(method, path, Some(body))
                .unwrap()
                .unwrap()
        };
        assert_eq!(call("GET", root, "{}").status, 405);
        assert_eq!(call("POST", root, "{\"request\":{}}").status, 400);

        // A well-formed envelope is still refused with no installed policy.
        let fixture = super::super::enrollment::tests::Fixture::new_at(UtcTime::now());
        let envelope = serde_json::to_string(&fixture.envelope).unwrap();
        let refused = call("POST", root, &envelope);
        assert_eq!(refused.status, 409);
        assert!(refused.body.contains("introduction_rejected"));

        let unknown = format!("{root}/00000000-0000-0000-0000-000000000009/status");
        assert_eq!(call("POST", &unknown, "{}").status, 404);
        assert_eq!(
            call("POST", &format!("{root}/nope/status"), "{}").status,
            400
        );
        assert!(!temp.path().join("mobile/introduction-policy.json").exists());
    }

    #[test]
    fn introduction_routes_are_claimed_and_mapped() {
        assert!(claims_local_control(
            "/api/v1/internal/mobile/introductions"
        ));
        assert!(claims_local_control(
            "/api/v1/internal/mobile/introductions/00000000-0000-0000-0000-000000000001/status"
        ));
        assert!(!claims_local_control(
            "/api/v1/internal/mobile/introductionsx"
        ));
        assert_eq!(
            route_request("GET", "/api/v1/mobile/introductions"),
            RouteDecision::Route(MobileRoute::Introductions)
        );
        assert_eq!(
            route_request(
                "POST",
                "/api/v1/mobile/introductions/00000000-0000-0000-0000-000000000001/approve"
            ),
            RouteDecision::Route(MobileRoute::IntroductionApproval)
        );
        assert_eq!(
            route_request("POST", "/api/v1/mobile/introductions/not-a-uuid/approve"),
            RouteDecision::NotFound
        );
        // Admission is owner-socket only: the TLS gateway has no admit route.
        assert_eq!(
            route_request("POST", "/api/v1/mobile/introductions"),
            RouteDecision::MethodNotAllowed("GET")
        );
    }

    #[test]
    fn introducer_lists_and_approves_over_the_authenticated_gateway() {
        // The fixture's synthetic clock is fixed; the gateway checks request
        // freshness against wall time, so re-anchor the fixture to now.
        let fixture = super::super::enrollment::tests::Fixture::new_at(UtcTime::now());
        let state = introduction_gateway(&fixture);
        let admitted = state
            .introductions
            .admit(fixture.envelope.clone(), fixture.now)
            .unwrap();

        let list = handle_mobile_request(
            &state,
            signed_device_request(
                &fixture.source,
                fixture.introducer(),
                "GET",
                "/api/v1/mobile/introductions",
                Vec::new(),
            ),
        );
        assert_eq!(list.status, 200, "{}", list.body);
        let data = envelope_data(&list.body);
        assert_eq!(data[0]["id"], admitted.id.to_string());
        assert_eq!(
            data[0]["action"]["operation"],
            "devices.introduction.approve"
        );

        // A different enrolled device sees nothing and cannot approve.
        let outsider = SigningKey::from_slice(&[44; 32]).unwrap();
        let outsider_id = fixture.enroll_outsider(&outsider);
        let hidden = handle_mobile_request(
            &state,
            signed_device_request(
                &outsider,
                outsider_id,
                "GET",
                "/api/v1/mobile/introductions",
                Vec::new(),
            ),
        );
        assert_eq!(hidden.status, 200);
        assert_eq!(envelope_data(&hidden.body), serde_json::json!([]));
        let path = format!("/api/v1/mobile/introductions/{}/approve", admitted.id);
        let body = serde_json::to_vec(&fixture.approval()).unwrap();
        let refused = handle_mobile_request(
            &state,
            signed_device_request(&outsider, outsider_id, "POST", &path, body),
        );
        assert_eq!(refused.status, 409);
        assert_eq!(
            state
                .introductions
                .status(admitted.id, fixture.now)
                .unwrap()
                .state,
            super::super::enrollment::IntroductionState::AwaitingApproval
        );

        let body = serde_json::to_vec(&fixture.approval()).unwrap();
        let approved = handle_mobile_request(
            &state,
            signed_device_request(&fixture.source, fixture.introducer(), "POST", &path, body),
        );
        assert_eq!(approved.status, 200, "{}", approved.body);
        assert_eq!(envelope_data(&approved.body)["state"], "introduced");
        assert!(state
            .registry
            .device(fixture.envelope.request.destination_id())
            .unwrap()
            .is_some());
    }

    fn test_listener_config() -> Option<(tempfile::TempDir, MobileGatewayConfig, Vec<u8>)> {
        let ip = [
            "100.100.100.100:9",
            "10.0.0.1:9",
            "192.168.1.1:9",
            "172.16.0.1:9",
            "1.1.1.1:9",
        ]
        .into_iter()
        .find_map(|destination| {
            let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
            socket.connect(destination).ok()?;
            let ip = socket.local_addr().ok()?.ip();
            if !matches!(ip, IpAddr::V4(_))
                || !super::super::config::is_private_mobile_address_for_test(ip)
            {
                return None;
            }
            let probe = TcpListener::bind(SocketAddr::new(ip, 0)).ok()?;
            probe.set_nonblocking(true).ok()?;
            let address = probe.local_addr().ok()?;
            let deadline = std::time::Instant::now() + Duration::from_millis(200);
            let remaining = deadline.checked_duration_since(std::time::Instant::now())?;
            if remaining.is_zero() {
                return None;
            }
            let _client = TcpStream::connect_timeout(&address, remaining).ok()?;
            loop {
                let remaining = deadline.checked_duration_since(std::time::Instant::now())?;
                if remaining.is_zero() {
                    return None;
                }
                match probe.accept() {
                    Ok(_) => return Some(ip),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(remaining.min(Duration::from_millis(5)));
                    }
                    Err(_) => return None,
                }
            }
        })?;
        let reserved = TcpListener::bind(SocketAddr::new(ip, 0)).ok()?;
        let port = reserved.local_addr().ok()?.port();
        drop(reserved);
        let temp = tempfile::tempdir().ok()?;
        let config = MobileGatewayConfig {
            enabled: true,
            bind: SocketAddr::new(ip, port),
            advertised_endpoint: format!("https://{ip}:{port}"),
        };
        if super::super::config::validate_mobile_config(&config).is_err() {
            return None;
        }
        let identity = load_or_create_host_identity(temp.path(), &ip.to_string()).ok()?;
        Some((temp, config, identity.certificate_der))
    }

    fn tls_client(
        address: SocketAddr,
        server_ip: IpAddr,
        certificate: Option<Vec<u8>>,
        tls13: bool,
    ) -> Result<String> {
        let mut roots = RootCertStore::empty();
        if let Some(certificate) = certificate {
            roots.add(CertificateDer::from(certificate))?;
        }
        let versions = if tls13 {
            &[&rustls::version::TLS13][..]
        } else {
            &[&rustls::version::TLS12][..]
        };
        let config = ClientConfig::builder_with_protocol_versions(versions)
            .with_root_certificates(roots)
            .with_no_client_auth();
        let server_name = ServerName::try_from(server_ip.to_string())?.to_owned();
        let connection = ClientConnection::new(Arc::new(config), server_name)?;
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(10))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut tls = StreamOwned::new(connection, stream);
        tls.write_all(b"GET /api/v1/mobile/capabilities HTTP/1.1\r\nHost: coven-memory\r\n\r\n")?;
        let mut response = String::new();
        if let Err(error) = tls.read_to_string(&mut response) {
            if response.is_empty()
                || !matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::UnexpectedEof
                )
            {
                return Err(error.into());
            }
        }
        Ok(response)
    }

    fn sample_pairing_request(nonce: [u8; 32]) -> super::super::contract::MobilePairingRequest {
        let signing_key = p256::SecretKey::from_slice(&[1; 32]).unwrap();
        let public_key = signing_key.public_key().to_sec1_point(false);
        super::super::contract::MobilePairingRequest {
            protocol_version: super::super::MOBILE_PROTOCOL_VERSION,
            pairing_nonce: URL_SAFE_NO_PAD.encode(nonce),
            device_name: "Synthetic phone".to_owned(),
            device_public_key: URL_SAFE_NO_PAD.encode(public_key.as_bytes()),
            app_version: "1.0.0".to_owned(),
            supported_protocol: super::super::contract::MobileProtocolRange {
                minimum: 1,
                maximum: 1,
            },
            step_up_authorization: None,
        }
    }

    fn envelope_data(body: &str) -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(body).unwrap()["data"].clone()
    }

    #[test]
    fn device_confirmation_replay_returns_same_envelope_data() {
        let _guard = TEST_GATEWAY_LOCK.lock();
        let Some((temp, config, _)) = test_listener_config() else {
            return;
        };
        let _gateway = start_mobile_gateway_with_config(temp.path(), &config).unwrap();
        let state = active_gateway().unwrap();
        let now = UtcTime::now();
        let invitation = state
            .pairing
            .begin_pairing(rand::random::<[u8; 32]>(), now + PAIRING_LIFETIME)
            .unwrap();
        let enrolled = state
            .pairing
            .enroll(
                invitation.id,
                invitation.nonce,
                sample_pairing_request(invitation.nonce),
                state.host_fingerprint,
                now,
            )
            .unwrap();
        assert_eq!(
            state
                .pairing
                .confirm_host(invitation.id, &enrolled.phrase, now)
                .unwrap(),
            PairingProgress::Pending
        );

        let path = format!("/api/v1/mobile/pairings/{}/confirm", invitation.id);
        let body = serde_json::json!({ "phrase": enrolled.phrase })
            .to_string()
            .into_bytes();

        let first = handle_pairing_confirmation(
            &state,
            &path,
            MobileHttpRequest {
                method: "POST".to_owned(),
                target: path.clone(),
                headers: HashMap::new(),
                body: body.clone(),
            },
        );
        let replay = handle_pairing_confirmation(
            &state,
            &path,
            MobileHttpRequest {
                method: "POST".to_owned(),
                target: path.clone(),
                headers: HashMap::new(),
                body,
            },
        );

        assert_eq!(first.status, 201);
        assert_eq!(replay.status, 200);
        assert_eq!(envelope_data(&replay.body), envelope_data(&first.body));
    }

    #[test]
    fn local_control_replay_does_not_duplicate_pairing_completed_audit() {
        let _guard = TEST_GATEWAY_LOCK.lock();
        let Some((temp, config, _)) = test_listener_config() else {
            return;
        };
        let _gateway = start_mobile_gateway_with_config(temp.path(), &config).unwrap();
        let state = active_gateway().unwrap();
        let now = UtcTime::now();
        let invitation = state
            .pairing
            .begin_pairing(rand::random(), now + PAIRING_LIFETIME)
            .unwrap();
        let enrolled = state
            .pairing
            .enroll(
                invitation.id,
                invitation.nonce,
                sample_pairing_request(invitation.nonce),
                state.host_fingerprint,
                now,
            )
            .unwrap();
        assert_eq!(
            state
                .pairing
                .confirm_device(invitation.id, &enrolled.phrase, now)
                .unwrap(),
            PairingProgress::Pending
        );

        let path = format!("/api/v1/internal/mobile/pairings/{}/confirm", invitation.id);
        let body = serde_json::json!({ "phrase": enrolled.phrase }).to_string();

        let first = handle_local_control_native("POST", &path, Some(&body))
            .unwrap()
            .unwrap();
        let replay = handle_local_control_native("POST", &path, Some(&body))
            .unwrap()
            .unwrap();

        assert_eq!(first.status, 200);
        assert_eq!(replay.status, 200);
        assert_eq!(replay.body, first.body);

        let audit = std::fs::read_to_string(temp.path().join("mobile/audit.jsonl")).unwrap();
        assert_eq!(audit.matches("\"event\":\"pairing_completed\"").count(), 1);
    }

    #[test]
    fn device_completion_audits_once_when_the_host_confirmed_first() {
        let _guard = TEST_GATEWAY_LOCK.lock();
        let Some((temp, config, _)) = test_listener_config() else {
            return;
        };
        let _gateway = start_mobile_gateway_with_config(temp.path(), &config).unwrap();
        let state = active_gateway().unwrap();
        let now = UtcTime::now();
        let pairing_nonce_seed: [u8; 32] = rand::random();
        let invitation = state
            .pairing
            .begin_pairing(pairing_nonce_seed, now + PAIRING_LIFETIME)
            .unwrap();
        let enrolled = state
            .pairing
            .enroll(
                invitation.id,
                invitation.nonce,
                sample_pairing_request(invitation.nonce),
                state.host_fingerprint,
                now,
            )
            .unwrap();
        let host_path = format!("/api/v1/internal/mobile/pairings/{}/confirm", invitation.id);
        let host_body = serde_json::json!({ "phrase": enrolled.phrase }).to_string();
        assert_eq!(
            handle_local_control_native("POST", &host_path, Some(&host_body))
                .unwrap()
                .unwrap()
                .status,
            409
        );

        let device_path = format!("/api/v1/mobile/pairings/{}/confirm", invitation.id);
        let device_body = serde_json::json!({ "phrase": enrolled.phrase })
            .to_string()
            .into_bytes();
        let device_request = || MobileHttpRequest {
            method: "POST".to_owned(),
            target: device_path.clone(),
            headers: HashMap::new(),
            body: device_body.clone(),
        };

        let completion = handle_pairing_confirmation(&state, &device_path, device_request());
        assert_eq!(completion.status, 201);
        let audit_path = temp.path().join("mobile/audit.jsonl");
        let completions = |label: &str| {
            std::fs::read_to_string(&audit_path)
                .unwrap_or_else(|error| panic!("{label}: {error}"))
                .matches("\"event\":\"pairing_completed\"")
                .count()
        };
        assert_eq!(completions("device completion"), 1);

        assert_eq!(
            handle_pairing_confirmation(&state, &device_path, device_request()).status,
            200
        );
        assert_eq!(
            handle_local_control_native("POST", &host_path, Some(&host_body))
                .unwrap()
                .unwrap()
                .status,
            200
        );
        assert_eq!(completions("replays"), 1);
    }
}

#[cfg(test)]
mod initial_enrollment_uncertainty_tests {
    use super::*;
    #[test]
    fn uncertain_pairing_responses_never_instruct_safe_retry() {
        let remote = pairing_error_response(PairingError::CommitUncertain);
        assert_eq!(remote.status, 503);
        let body: serde_json::Value = serde_json::from_str(&remote.body).unwrap();
        assert_eq!(body["error"]["code"], "daemon_unavailable");
        assert_eq!(body["error"]["retryable"], false);
        let owner = local_pairing_uncertain_response().unwrap();
        assert_eq!(owner.status, 503);
        let body: serde_json::Value = serde_json::from_str(&owner.body).unwrap();
        assert_eq!(body["error"]["code"], "daemon_unavailable");
        assert_eq!(body["error"]["details"]["outcome"], "unknown");
        assert_eq!(body["error"]["details"]["retrySafe"], false);
    }
}
