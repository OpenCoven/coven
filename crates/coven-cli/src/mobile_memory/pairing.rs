use crate::timestamp::Rfc3339;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::timestamp::UtcTime;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use qrcode::render::unicode::Dense1x2;
use qrcode::QrCode;
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use super::assurance::{NewAuthorizationKey, StepUpAuthorizationEnrollment};
use super::contract::{
    AssuranceClass, MobileDeviceScope, MobilePairedDevice, MobilePairingRequest,
};
use super::registry::{DeviceRecord, DeviceRegistry, DeviceScope};
use super::MOBILE_PROTOCOL_VERSION;

const PAIRING_WORDS: &str = include_str!("pairing_words.txt");
pub const PAIRING_PROTOCOL_MINIMUM_VERSION: u16 = 1;
pub const PAIRING_PROTOCOL_VERSION: u16 = 2;
const PAIRING_SCOPE_MEMORY_READ: &str = "memory_read";
const PAIRING_TRANSCRIPT_V2_DOMAIN: &[u8] = b"COVEN-PAIR/2";
const PAIRING_OFFER_V2_DOMAIN: &[u8] = b"COVEN-PAIR-OFFER/2";

#[derive(Debug, Clone)]
pub struct PendingPairing {
    pub id: Uuid,
    pub nonce_hash: [u8; 32],
    pub expires_at: UtcTime,
    pub transcript_hash: Option<[u8; 32]>,
    pub device: Option<PendingDevice>,
    pub host_confirmed: bool,
    pub device_confirmed: bool,
    pub consumed: bool,
    pub cancelled: bool,
    pub expired: bool,
    pub cancellation_audited: bool,
    pub commit_uncertain: bool,
    pub completed: Option<MobilePairedDevice>,
}

#[derive(Debug, Clone)]
pub struct PendingDevice {
    pub display_name: String,
    pub public_key_x963: String,
    pub app_version: String,
    pub scopes: Vec<DeviceScope>,
    pub step_up_authorization: Option<PendingAuthorizationKey>,
}

#[derive(Debug, Clone)]
pub struct PendingAuthorizationKey {
    pub public_key_x963: String,
    pub assurance_class: AssuranceClass,
}

#[derive(Debug, Clone)]
pub struct PairingInvitation {
    pub id: Uuid,
    pub nonce: [u8; 32],
    pub expires_at: UtcTime,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrolledPairing {
    pub id: Uuid,
    pub phrase: [String; 6],
    pub expires_at: UtcTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingProgress {
    Pending,
    Complete {
        device: MobilePairedDevice,
        replayed: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingLifecycleState {
    WaitingForDevice,
    WaitingForConfirmation,
    Completed,
    Cancelled,
    Expired,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingStatus {
    pub state: PairingLifecycleState,
    pub phrase: Option<[String; 6]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingCancellation {
    Cancelled {
        replayed: bool,
        audit_required: bool,
    },
    Completed,
    Expired,
}

impl PairingCancellation {
    pub const fn state(self) -> PairingLifecycleState {
        match self {
            Self::Cancelled { .. } => PairingLifecycleState::Cancelled,
            Self::Completed => PairingLifecycleState::Completed,
            Self::Expired => PairingLifecycleState::Expired,
        }
    }

    pub const fn replayed(self) -> bool {
        match self {
            Self::Cancelled { replayed, .. } => replayed,
            Self::Completed | Self::Expired => true,
        }
    }

    pub const fn audit_required(self) -> bool {
        matches!(
            self,
            Self::Cancelled {
                audit_required: true,
                ..
            }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingError {
    PairingExpired,
    PairingConsumed,
    PairingConfirmationRequired,
    PairingPhraseMismatch,
    InvalidRequest,
    CommitUncertain,
}

impl fmt::Display for PairingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::PairingExpired => "pairing expired",
            Self::PairingConsumed => "pairing nonce was already consumed",
            Self::PairingConfirmationRequired => "pairing confirmation is required",
            Self::PairingPhraseMismatch => "pairing phrase did not match",
            Self::InvalidRequest => "pairing request is invalid",
            Self::CommitUncertain => {
                "pairing outcome is unknown; reconcile enrolled devices before retrying"
            }
        })
    }
}

impl std::error::Error for PairingError {}

pub struct PairingManager {
    registry: Arc<DeviceRegistry>,
    pending: Mutex<HashMap<Uuid, PendingPairing>>,
}

impl PairingManager {
    pub fn new(registry: Arc<DeviceRegistry>) -> Self {
        Self {
            registry,
            pending: Mutex::new(HashMap::new()),
        }
    }

    pub fn begin_pairing(
        &self,
        nonce: [u8; 32],
        expires_at: UtcTime,
    ) -> Result<PairingInvitation, PairingError> {
        self.insert_pairing(Uuid::new_v4(), nonce, expires_at, Some(UtcTime::now()))
    }

    #[cfg(test)]
    fn begin_pairing_with_id(
        &self,
        id: Uuid,
        nonce: [u8; 32],
        expires_at: UtcTime,
    ) -> Result<PairingInvitation, PairingError> {
        self.insert_pairing(id, nonce, expires_at, None)
    }

    fn insert_pairing(
        &self,
        id: Uuid,
        nonce: [u8; 32],
        expires_at: UtcTime,
        prune_before_insert: Option<UtcTime>,
    ) -> Result<PairingInvitation, PairingError> {
        let pairing = PendingPairing {
            id,
            nonce_hash: Sha256::digest(nonce).into(),
            expires_at,
            transcript_hash: None,
            device: None,
            host_confirmed: false,
            device_confirmed: false,
            consumed: false,
            cancelled: false,
            expired: false,
            cancellation_audited: false,
            commit_uncertain: false,
            completed: None,
        };
        let mut pending =
            super::store_lock::process(&self.pending).map_err(|_| PairingError::InvalidRequest)?;
        if let Some(now) = prune_before_insert {
            Self::prune_expired(&mut pending, now, |_| false);
        }
        pending.insert(id, pairing);
        Ok(PairingInvitation {
            id,
            nonce,
            expires_at,
        })
    }

    fn prune_expired<F>(
        pending: &mut HashMap<Uuid, PendingPairing>,
        now: UtcTime,
        mut retain_expired: F,
    ) where
        F: FnMut(&PendingPairing) -> bool,
    {
        pending.retain(|_, pairing| pairing.expires_at > now || retain_expired(pairing));
    }

    /// Take the pending map, dropping every expired pairing except `addressed`.
    ///
    /// Completed pairings are held until their invitation expires so either
    /// confirmer can retry, so nothing else would evict them once both sides
    /// stop calling; sweeping on each operation bounds the map without a timer.
    /// The addressed pairing survives the sweep so the caller still reports its
    /// own expiry as `PairingExpired` rather than `PairingConsumed`.
    fn lock_pending(
        &self,
        now: UtcTime,
        addressed: Uuid,
    ) -> Result<MutexGuard<'_, HashMap<Uuid, PendingPairing>>, PairingError> {
        let mut pending =
            super::store_lock::process(&self.pending).map_err(|_| PairingError::InvalidRequest)?;
        Self::prune_expired(&mut pending, now, |pairing| pairing.id == addressed);
        Ok(pending)
    }

    pub fn enroll(
        &self,
        pairing_id: Uuid,
        nonce: [u8; 32],
        request: MobilePairingRequest,
        host_fingerprint: [u8; 32],
        now: UtcTime,
    ) -> Result<EnrolledPairing, PairingError> {
        let mut pending = self.lock_pending(now, pairing_id)?;
        let pairing = pending
            .get_mut(&pairing_id)
            .ok_or(PairingError::PairingConsumed)?;
        if now >= pairing.expires_at {
            pairing.expire_pending_material();
            return Err(PairingError::PairingExpired);
        }
        if pairing.cancelled || pairing.expired || pairing.consumed {
            return Err(PairingError::PairingConsumed);
        }
        pairing.consumed = true;
        if Sha256::digest(nonce).as_slice() != pairing.nonce_hash {
            return Err(PairingError::PairingPhraseMismatch);
        }
        validate_pairing_request(&request)?;
        let public_key = URL_SAFE_NO_PAD
            .decode(&request.device_public_key)
            .map_err(|_| PairingError::InvalidRequest)?;
        let transcript = PairingTranscript::for_request(
            &request,
            PairingOfferV2 {
                host_fingerprint,
                pairing_id,
                nonce,
                expires_at: pairing.expires_at,
            },
            public_key,
        );
        let transcript_hash = transcript.hash();
        if let Some(step_up) = &request.step_up_authorization {
            verify_step_up_enrollment(step_up, transcript_hash)?;
        }
        let phrase = derive_pairing_phrase(&transcript);
        pairing.transcript_hash = Some(transcript_hash);
        pairing.device = Some(PendingDevice {
            display_name: request.device_name,
            public_key_x963: request.device_public_key,
            app_version: request.app_version,
            scopes: vec![DeviceScope::MemoryRead],
            step_up_authorization: request.step_up_authorization.map(|step_up| {
                PendingAuthorizationKey {
                    public_key_x963: step_up.public_key,
                    assurance_class: step_up.assurance_class,
                }
            }),
        });
        Ok(EnrolledPairing {
            id: pairing_id,
            phrase,
            expires_at: pairing.expires_at,
        })
    }

    pub fn enroll_by_nonce(
        &self,
        nonce: [u8; 32],
        request: MobilePairingRequest,
        host_fingerprint: [u8; 32],
        now: UtcTime,
    ) -> Result<EnrolledPairing, PairingError> {
        let nonce_hash: [u8; 32] = Sha256::digest(nonce).into();
        let pairing_id = {
            let mut pending = super::store_lock::process(&self.pending)
                .map_err(|_| PairingError::InvalidRequest)?;
            Self::prune_expired(&mut pending, now, |pairing| {
                pairing.nonce_hash == nonce_hash
            });
            pending
                .values()
                .find(|pairing| pairing.nonce_hash == nonce_hash)
                .map(|pairing| pairing.id)
                .ok_or(PairingError::PairingConsumed)?
        };
        self.enroll(pairing_id, nonce, request, host_fingerprint, now)
    }

    pub fn confirm_host(
        &self,
        pairing_id: Uuid,
        phrase: &[String],
        now: UtcTime,
    ) -> Result<PairingProgress, PairingError> {
        self.confirm(pairing_id, phrase, now, true)
    }

    pub fn confirm_device(
        &self,
        pairing_id: Uuid,
        phrase: &[String],
        now: UtcTime,
    ) -> Result<PairingProgress, PairingError> {
        self.confirm(pairing_id, phrase, now, false)
    }

    pub fn status(&self, pairing_id: Uuid, now: UtcTime) -> Result<PairingStatus, PairingError> {
        let mut pending = self.lock_pending(now, pairing_id)?;
        let pairing = pending
            .get_mut(&pairing_id)
            .ok_or(PairingError::PairingConsumed)?;
        if now >= pairing.expires_at
            && pairing.completed.is_none()
            && !pairing.cancelled
            && !pairing.expired
        {
            pairing.expire_pending_material();
        }
        let state = pairing.lifecycle_state();
        Ok(PairingStatus {
            state,
            phrase: (state == PairingLifecycleState::WaitingForConfirmation)
                .then(|| phrase_for_hash(pairing.transcript_hash.expect("state has transcript"))),
        })
    }

    pub fn phrase(
        &self,
        pairing_id: Uuid,
        now: UtcTime,
    ) -> Result<Option<[String; 6]>, PairingError> {
        Ok(self.status(pairing_id, now)?.phrase)
    }

    pub fn cancel(
        &self,
        pairing_id: Uuid,
        now: UtcTime,
    ) -> Result<PairingCancellation, PairingError> {
        let mut pending = self.lock_pending(now, pairing_id)?;
        let Some(pairing) = pending.get_mut(&pairing_id) else {
            return Ok(PairingCancellation::Expired);
        };
        if pairing.commit_uncertain {
            return Err(PairingError::CommitUncertain);
        }
        if pairing.completed.is_some() {
            return Ok(PairingCancellation::Completed);
        }
        if pairing.cancelled {
            return Ok(PairingCancellation::Cancelled {
                replayed: true,
                audit_required: !pairing.cancellation_audited,
            });
        }
        if pairing.expired || now >= pairing.expires_at {
            pairing.expire_pending_material();
            return Ok(PairingCancellation::Expired);
        }
        pairing.clear_pending_material();
        pairing.cancelled = true;
        Ok(PairingCancellation::Cancelled {
            replayed: false,
            audit_required: true,
        })
    }

    pub fn mark_cancellation_audited(&self, pairing_id: Uuid) -> Result<(), PairingError> {
        let mut pending =
            super::store_lock::process(&self.pending).map_err(|_| PairingError::InvalidRequest)?;
        let pairing = pending
            .get_mut(&pairing_id)
            .ok_or(PairingError::PairingConsumed)?;
        if !pairing.cancelled {
            return Err(PairingError::InvalidRequest);
        }
        pairing.cancellation_audited = true;
        Ok(())
    }

    fn confirm(
        &self,
        pairing_id: Uuid,
        phrase: &[String],
        now: UtcTime,
        host: bool,
    ) -> Result<PairingProgress, PairingError> {
        let mut pending = self.lock_pending(now, pairing_id)?;
        let pairing = pending
            .get_mut(&pairing_id)
            .ok_or(PairingError::PairingConsumed)?;
        if pairing.commit_uncertain {
            return Err(PairingError::CommitUncertain);
        }
        if now >= pairing.expires_at {
            if pairing.completed.is_none() {
                pairing.expire_pending_material();
            }
            return Err(PairingError::PairingExpired);
        }
        if pairing.cancelled || pairing.expired {
            return Err(PairingError::PairingConsumed);
        }
        let transcript_hash = pairing
            .transcript_hash
            .ok_or(PairingError::PairingConfirmationRequired)?;
        let expected = phrase_for_hash(transcript_hash);
        if phrase != expected {
            if pairing.completed.is_none() {
                pending.remove(&pairing_id);
            }
            return Err(PairingError::PairingPhraseMismatch);
        }
        if let Some(device) = &pairing.completed {
            return Ok(PairingProgress::Complete {
                device: device.clone(),
                replayed: true,
            });
        }
        if host {
            pairing.host_confirmed = true;
        } else {
            pairing.device_confirmed = true;
        }
        if !pairing.host_confirmed || !pairing.device_confirmed {
            return Ok(PairingProgress::Pending);
        }
        let device = pairing
            .device
            .clone()
            .ok_or(PairingError::PairingConfirmationRequired)?;
        let record = DeviceRecord {
            id: Uuid::new_v4(),
            display_name: device.display_name,
            public_key_x963: device.public_key_x963,
            paired_at: now,
            revoked_at: None,
            suspended_at: None,
            scopes: device.scopes,
        };
        let grant = super::grant::DeviceGrant::for_device(
            record.id,
            &record.public_key_x963,
            record.scopes.clone(),
            record.paired_at,
        )
        .map_err(|_| PairingError::InvalidRequest)?;
        let authorization_key = device
            .step_up_authorization
            .map(|step_up| NewAuthorizationKey {
                public_key_x963: step_up.public_key_x963,
                assurance_class: step_up.assurance_class,
                enrolled_at: now,
            });
        if let Err(error) = self.registry.register_with_grant_and_authorization(
            record.clone(),
            grant,
            authorization_key,
        ) {
            if error.is::<super::registry::InitialEnrollmentUncertain>() {
                pairing.clear_pending_material();
                pairing.commit_uncertain = true;
                return Err(PairingError::CommitUncertain);
            }
            return Err(PairingError::InvalidRequest);
        }
        let completed = MobilePairedDevice {
            id: record.id,
            display_name: record.display_name,
            paired_at: record.paired_at,
            scopes: record
                .scopes
                .iter()
                .filter_map(|scope| match scope {
                    DeviceScope::MemoryRead => Some(MobileDeviceScope::MemoryRead),
                    _ => None,
                })
                .collect(),
        };
        pairing.device = None;
        pairing.completed = Some(completed.clone());
        Ok(PairingProgress::Complete {
            device: completed,
            replayed: false,
        })
    }
}

impl PendingPairing {
    fn lifecycle_state(&self) -> PairingLifecycleState {
        if self.commit_uncertain {
            PairingLifecycleState::Unavailable
        } else if self.completed.is_some() {
            PairingLifecycleState::Completed
        } else if self.cancelled {
            PairingLifecycleState::Cancelled
        } else if self.expired {
            PairingLifecycleState::Expired
        } else if self.transcript_hash.is_some() {
            PairingLifecycleState::WaitingForConfirmation
        } else if self.consumed {
            PairingLifecycleState::Unavailable
        } else {
            PairingLifecycleState::WaitingForDevice
        }
    }

    fn clear_pending_material(&mut self) {
        self.nonce_hash = [0; 32];
        self.transcript_hash = None;
        self.device = None;
        self.host_confirmed = false;
        self.device_confirmed = false;
        self.consumed = true;
    }

    fn expire_pending_material(&mut self) {
        self.clear_pending_material();
        self.expired = true;
    }
}

#[derive(Debug, Clone)]
enum PairingTranscript {
    V1 {
        protocol_version: u16,
        host_fingerprint: [u8; 32],
        pairing_id: Uuid,
        device_public_key: Vec<u8>,
        nonce: [u8; 32],
    },
    V2 {
        offer_digest: [u8; 32],
        protocol_version: u16,
        supported_minimum: u16,
        supported_maximum: u16,
        device_public_key: Vec<u8>,
        device_name: String,
        app_version: String,
        step_up_authorization: Option<(Vec<u8>, AssuranceClass)>,
    },
}

impl PairingTranscript {
    fn for_request(
        request: &MobilePairingRequest,
        offer: PairingOfferV2,
        device_public_key: Vec<u8>,
    ) -> Self {
        if request.protocol_version == MOBILE_PROTOCOL_VERSION {
            Self::V1 {
                protocol_version: request.protocol_version,
                host_fingerprint: offer.host_fingerprint,
                pairing_id: offer.pairing_id,
                device_public_key,
                nonce: offer.nonce,
            }
        } else {
            Self::V2 {
                offer_digest: offer.hash(),
                protocol_version: request.protocol_version,
                supported_minimum: request.supported_protocol.minimum,
                supported_maximum: request.supported_protocol.maximum,
                device_public_key,
                device_name: request.device_name.clone(),
                app_version: request.app_version.clone(),
                step_up_authorization: request.step_up_authorization.as_ref().map(|step_up| {
                    (
                        URL_SAFE_NO_PAD
                            .decode(&step_up.public_key)
                            .expect("validated step-up key"),
                        step_up.assurance_class,
                    )
                }),
            }
        }
    }

    fn hash(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        match self {
            Self::V1 {
                protocol_version,
                host_fingerprint,
                pairing_id,
                device_public_key,
                nonce,
            } => {
                let protocol_version = protocol_version.to_be_bytes();
                for field in [
                    protocol_version.as_slice(),
                    host_fingerprint.as_slice(),
                    pairing_id.as_bytes(),
                    device_public_key.as_slice(),
                    nonce.as_slice(),
                ] {
                    update_length_prefixed(&mut digest, field);
                }
            }
            Self::V2 {
                offer_digest,
                protocol_version,
                supported_minimum,
                supported_maximum,
                device_public_key,
                device_name,
                app_version,
                step_up_authorization,
            } => {
                let protocol_version = protocol_version.to_be_bytes();
                let supported_minimum = supported_minimum.to_be_bytes();
                let supported_maximum = supported_maximum.to_be_bytes();
                for field in [
                    PAIRING_TRANSCRIPT_V2_DOMAIN,
                    offer_digest.as_slice(),
                    protocol_version.as_slice(),
                    supported_minimum.as_slice(),
                    supported_maximum.as_slice(),
                    device_public_key.as_slice(),
                    device_name.as_bytes(),
                    app_version.as_bytes(),
                ] {
                    update_length_prefixed(&mut digest, field);
                }
                if let Some((public_key, assurance_class)) = step_up_authorization {
                    update_length_prefixed(&mut digest, public_key);
                    update_length_prefixed(&mut digest, assurance_class.as_str().as_bytes());
                }
            }
        }
        digest.finalize().into()
    }
}

#[derive(Debug, Clone, Copy)]
struct PairingOfferV2 {
    host_fingerprint: [u8; 32],
    pairing_id: Uuid,
    nonce: [u8; 32],
    expires_at: UtcTime,
}

impl PairingOfferV2 {
    fn hash(&self) -> [u8; 32] {
        let minimum_version = PAIRING_PROTOCOL_MINIMUM_VERSION.to_be_bytes();
        let maximum_version = PAIRING_PROTOCOL_VERSION.to_be_bytes();
        let expires_at = self.expires_at.timestamp().to_be_bytes();
        let mut digest = Sha256::new();
        for field in [
            PAIRING_OFFER_V2_DOMAIN,
            minimum_version.as_slice(),
            maximum_version.as_slice(),
            self.host_fingerprint.as_slice(),
            self.pairing_id.as_bytes(),
            self.nonce.as_slice(),
            expires_at.as_slice(),
            PAIRING_SCOPE_MEMORY_READ.as_bytes(),
        ] {
            update_length_prefixed(&mut digest, field);
        }
        digest.finalize().into()
    }
}

fn update_length_prefixed(digest: &mut Sha256, field: &[u8]) {
    digest.update((field.len() as u32).to_be_bytes());
    digest.update(field);
}

fn validate_pairing_request(request: &MobilePairingRequest) -> Result<(), PairingError> {
    let selected_version_supported = request.supported_protocol.minimum <= request.protocol_version
        && request.supported_protocol.maximum >= request.protocol_version;
    let supported_version = matches!(
        request.protocol_version,
        MOBILE_PROTOCOL_VERSION | PAIRING_PROTOCOL_VERSION
    );
    if !supported_version
        || !selected_version_supported
        || request.supported_protocol.minimum > request.supported_protocol.maximum
        || request.device_name.is_empty()
        || request.device_name.trim() != request.device_name
        || request.device_name.chars().count() > 80
        || request.device_name.chars().any(char::is_control)
        || request.app_version.is_empty()
        || request.app_version.len() > 64
        || !request.app_version.is_ascii()
        || request.app_version.chars().any(char::is_control)
    {
        return Err(PairingError::InvalidRequest);
    }
    let key = URL_SAFE_NO_PAD
        .decode(&request.device_public_key)
        .map_err(|_| PairingError::InvalidRequest)?;
    if key.len() != 65
        || key.first() != Some(&4)
        || URL_SAFE_NO_PAD.encode(&key) != request.device_public_key
        || p256::PublicKey::from_sec1_bytes(&key).is_err()
    {
        return Err(PairingError::InvalidRequest);
    }
    if let Some(step_up) = &request.step_up_authorization {
        if request.protocol_version != PAIRING_PROTOCOL_VERSION
            || step_up.public_key == request.device_public_key
            || super::assurance::validate_public_key(&step_up.public_key).is_err()
        {
            return Err(PairingError::InvalidRequest);
        }
    }
    Ok(())
}

fn verify_step_up_enrollment(
    enrollment: &StepUpAuthorizationEnrollment,
    transcript_hash: [u8; 32],
) -> Result<(), PairingError> {
    use p256::ecdsa::signature::Verifier;
    use p256::ecdsa::{Signature, VerifyingKey};

    let public_key = super::assurance::validate_public_key(&enrollment.public_key)
        .map_err(|_| PairingError::InvalidRequest)?;
    let verifying_key =
        VerifyingKey::from_sec1_bytes(&public_key).map_err(|_| PairingError::InvalidRequest)?;
    let signature = URL_SAFE_NO_PAD
        .decode(&enrollment.enrollment_signature)
        .map_err(|_| PairingError::InvalidRequest)?;
    if URL_SAFE_NO_PAD.encode(&signature) != enrollment.enrollment_signature {
        return Err(PairingError::InvalidRequest);
    }
    let signature = Signature::from_der(&signature).map_err(|_| PairingError::InvalidRequest)?;
    let mut message = b"COVEN-STEPUP-ENROLL/1\0".to_vec();
    message.extend_from_slice(&transcript_hash);
    verifying_key
        .verify(&message, &signature)
        .map_err(|_| PairingError::InvalidRequest)
}

fn derive_pairing_phrase(transcript: &PairingTranscript) -> [String; 6] {
    phrase_for_hash(transcript.hash())
}

fn phrase_for_hash(hash: [u8; 32]) -> [String; 6] {
    let words = pairing_words();
    std::array::from_fn(|word_index| {
        let mut index = 0_usize;
        for bit_offset in 0..11 {
            let bit = word_index * 11 + bit_offset;
            index = (index << 1) | usize::from((hash[bit / 8] >> (7 - bit % 8)) & 1);
        }
        words[index].to_owned()
    })
}

fn pairing_words() -> Vec<&'static str> {
    PAIRING_WORDS.lines().collect()
}

pub fn build_pairing_url(
    invitation: &PairingInvitation,
    endpoint: &str,
    host_fingerprint: [u8; 32],
) -> Result<String, PairingError> {
    let endpoint = validate_pairing_endpoint(endpoint)?;
    let offer = PairingOfferV2 {
        host_fingerprint,
        pairing_id: invitation.id,
        nonce: invitation.nonce,
        expires_at: invitation.expires_at,
    };
    let mut url = Url::parse("coven-memory://pair").map_err(|_| PairingError::InvalidRequest)?;
    url.query_pairs_mut()
        .append_pair("version", &PAIRING_PROTOCOL_VERSION.to_string())
        .append_pair(
            "minimumVersion",
            &PAIRING_PROTOCOL_MINIMUM_VERSION.to_string(),
        )
        .append_pair("maximumVersion", &PAIRING_PROTOCOL_VERSION.to_string())
        .append_pair("pairingId", &invitation.id.to_string())
        .append_pair("endpoint", endpoint.as_str())
        .append_pair("fingerprint", &URL_SAFE_NO_PAD.encode(host_fingerprint))
        .append_pair("nonce", &URL_SAFE_NO_PAD.encode(invitation.nonce))
        .append_pair("expires", &invitation.expires_at.timestamp().to_string())
        .append_pair("scope", PAIRING_SCOPE_MEMORY_READ)
        .append_pair("offerDigest", &URL_SAFE_NO_PAD.encode(offer.hash()));
    Ok(url.into())
}

fn validate_pairing_endpoint(endpoint: &str) -> Result<Url, PairingError> {
    let mut endpoint = Url::parse(endpoint).map_err(|_| PairingError::InvalidRequest)?;
    if endpoint.scheme() != "https"
        || endpoint.host_str().is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.path() != "/"
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(PairingError::InvalidRequest);
    }
    endpoint.set_fragment(None);
    Ok(endpoint)
}

pub fn render_pairing_invitation(
    pairing_url: &str,
    expires_at: UtcTime,
) -> Result<String, PairingError> {
    let qr = QrCode::new(pairing_url.as_bytes())
        .map_err(|_| PairingError::InvalidRequest)?
        .render::<Dense1x2>()
        .build();
    Ok(format!(
        "{qr}\n{pairing_url}\nExpires: {}\nWaiting for device…\nPress Ctrl-C to cancel pairing.",
        expires_at.rfc3339_offset()
    ))
}

#[cfg(test)]
impl PairingManager {
    pub(super) fn prepare_native_initial_enrollment_fixture(
        &self,
        host_fingerprint: [u8; 32],
    ) -> anyhow::Result<(Uuid, [String; 6])> {
        use p256::ecdsa::{signature::Signer, Signature, SigningKey};
        let now = UtcTime::now();
        let nonce: [u8; 32] = rand::random();
        let invitation = self.begin_pairing(nonce, now + jiff::SignedDuration::from_mins(5))?;
        let possession = SigningKey::from_slice(&[0x62; 32])?;
        let authorization = SigningKey::from_slice(&[0x63; 32])?;
        let public = possession.verifying_key().to_sec1_point(false);
        let mut request = MobilePairingRequest {
            protocol_version: PAIRING_PROTOCOL_VERSION,
            pairing_nonce: URL_SAFE_NO_PAD.encode(nonce),
            device_name: "Native crash-recovery enrollment".into(),
            device_public_key: URL_SAFE_NO_PAD.encode(public.as_bytes()),
            app_version: "1.0.0".into(),
            supported_protocol: super::contract::MobileProtocolRange {
                minimum: PAIRING_PROTOCOL_MINIMUM_VERSION,
                maximum: PAIRING_PROTOCOL_VERSION,
            },
            step_up_authorization: Some(StepUpAuthorizationEnrollment {
                public_key: URL_SAFE_NO_PAD.encode(
                    authorization
                        .verifying_key()
                        .to_sec1_point(false)
                        .as_bytes(),
                ),
                assurance_class: AssuranceClass::BiometricOnly,
                enrollment_signature: String::new(),
            }),
        };
        let transcript = PairingTranscript::for_request(
            &request,
            PairingOfferV2 {
                host_fingerprint,
                pairing_id: invitation.id,
                nonce,
                expires_at: invitation.expires_at,
            },
            public.as_bytes().to_vec(),
        );
        let mut message = b"COVEN-STEPUP-ENROLL/1\0".to_vec();
        message.extend_from_slice(&transcript.hash());
        let signature: Signature = authorization.sign(&message);
        request
            .step_up_authorization
            .as_mut()
            .unwrap()
            .enrollment_signature = URL_SAFE_NO_PAD.encode(signature.to_der().as_bytes());
        let enrolled = self.enroll(invitation.id, nonce, request, host_fingerprint, now)?;
        anyhow::ensure!(
            matches!(
                self.confirm_device(invitation.id, &enrolled.phrase, now)?,
                PairingProgress::Pending
            ),
            "fixture unexpectedly committed before parent confirmation"
        );
        Ok((invitation.id, enrolled.phrase))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::SignedDuration;
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::{Signature, SigningKey};
    use p256::elliptic_curve::sec1::ToSec1Point;
    use rand::random;
    use std::collections::HashSet;

    fn assert_complete(progress: PairingProgress, replayed: bool) -> MobilePairedDevice {
        match progress {
            PairingProgress::Complete {
                device,
                replayed: actual,
            } => {
                assert_eq!(actual, replayed);
                device
            }
            PairingProgress::Pending => panic!("expected pairing completion"),
        }
    }

    struct PairingHarness {
        _temp: tempfile::TempDir,
        manager: PairingManager,
        pairing_id: Uuid,
        now: UtcTime,
        pairing_nonce: [u8; 32],
        request: MobilePairingRequest,
    }

    impl PairingHarness {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let registry = Arc::new(DeviceRegistry::load(temp.path()).unwrap());
            let manager = PairingManager::new(registry);
            let pairing_id = Uuid::from_u128(1);
            let now = UtcTime::from_timestamp(1_785_326_400, 0).unwrap();
            let pairing_nonce = random::<[u8; 32]>();
            manager
                .begin_pairing_with_id(
                    pairing_id,
                    pairing_nonce,
                    now + SignedDuration::from_mins(5),
                )
                .unwrap();
            let signing_key = p256::SecretKey::from_slice(&[1; 32]).unwrap();
            let public_key = signing_key.public_key().to_sec1_point(false);
            Self {
                _temp: temp,
                manager,
                pairing_id,
                now,
                pairing_nonce,
                request: MobilePairingRequest {
                    protocol_version: MOBILE_PROTOCOL_VERSION,
                    pairing_nonce: URL_SAFE_NO_PAD.encode(pairing_nonce),
                    device_name: "Synthetic phone".to_owned(),
                    device_public_key: URL_SAFE_NO_PAD.encode(public_key.as_bytes()),
                    app_version: "1.0.0".to_owned(),
                    supported_protocol: super::super::contract::MobileProtocolRange {
                        minimum: 1,
                        maximum: 1,
                    },
                    step_up_authorization: None,
                },
            }
        }

        fn use_v2(&mut self) {
            self.request.protocol_version = PAIRING_PROTOCOL_VERSION;
            self.request.supported_protocol.minimum = PAIRING_PROTOCOL_MINIMUM_VERSION;
            self.request.supported_protocol.maximum = PAIRING_PROTOCOL_VERSION;
        }

        fn enroll_step_up(&mut self, seed: u8, assurance_class: AssuranceClass) {
            self.use_v2();
            let signing_key = SigningKey::from_slice(&[seed; 32]).unwrap();
            self.request.step_up_authorization = Some(StepUpAuthorizationEnrollment {
                public_key: URL_SAFE_NO_PAD
                    .encode(signing_key.verifying_key().to_sec1_point(false).as_bytes()),
                assurance_class,
                enrollment_signature: String::new(),
            });
            let device_public_key = URL_SAFE_NO_PAD
                .decode(&self.request.device_public_key)
                .unwrap();
            let transcript = PairingTranscript::for_request(
                &self.request,
                PairingOfferV2 {
                    host_fingerprint: [3; 32],
                    pairing_id: self.pairing_id,
                    nonce: self.pairing_nonce,
                    expires_at: self.now + SignedDuration::from_mins(5),
                },
                device_public_key,
            );
            let mut enrollment = b"COVEN-STEPUP-ENROLL/1\0".to_vec();
            enrollment.extend_from_slice(&transcript.hash());
            let signature: Signature = signing_key.sign(&enrollment);
            self.request
                .step_up_authorization
                .as_mut()
                .unwrap()
                .enrollment_signature = URL_SAFE_NO_PAD.encode(signature.to_der().as_bytes());
        }

        fn enroll(&self) -> EnrolledPairing {
            self.enroll_with_nonce(self.pairing_nonce).unwrap()
        }

        fn enroll_with_nonce(&self, nonce: [u8; 32]) -> Result<EnrolledPairing, PairingError> {
            self.manager.enroll(
                self.pairing_id,
                nonce,
                self.request.clone(),
                [3; 32],
                self.now,
            )
        }

        fn enroll_after_expiry(&self) -> Result<EnrolledPairing, PairingError> {
            let nonce = random::<[u8; 32]>();
            self.manager.enroll(
                self.pairing_id,
                nonce,
                self.request.clone(),
                [3; 32],
                self.now + SignedDuration::from_mins(6),
            )
        }

        fn confirm_host(&self, phrase: &[String]) -> PairingProgress {
            self.manager
                .confirm_host(self.pairing_id, phrase, self.now)
                .unwrap()
        }

        fn confirm_device(&self, phrase: &[String]) -> PairingProgress {
            self.manager
                .confirm_device(self.pairing_id, phrase, self.now)
                .unwrap()
        }

        fn devices(&self) -> Vec<super::super::registry::DeviceStatusRecord> {
            self.manager.registry.list_status().unwrap()
        }
    }

    fn synthetic_transcript() -> PairingTranscript {
        PairingTranscript::V1 {
            protocol_version: 1,
            host_fingerprint: [3; 32],
            pairing_id: Uuid::from_u128(1),
            device_public_key: vec![4; 65],
            nonce: [7; 32],
        }
    }

    fn synthetic_v2_transcript() -> PairingTranscript {
        PairingTranscript::V2 {
            offer_digest: [2; 32],
            protocol_version: 2,
            supported_minimum: 1,
            supported_maximum: 2,
            device_public_key: vec![4; 65],
            device_name: "Synthetic phone".to_owned(),
            app_version: "1.0.0".to_owned(),
            step_up_authorization: None,
        }
    }

    fn decode_hex(value: &str) -> Vec<u8> {
        assert_eq!(value.len() % 2, 0);
        value
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                let high = char::from(pair[0]).to_digit(16).unwrap();
                let low = char::from(pair[1]).to_digit(16).unwrap();
                ((high << 4) | low) as u8
            })
            .collect()
    }

    fn encode_hex(value: &[u8]) -> String {
        value.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn pairing_requires_host_and_device_confirmation() {
        let harness = PairingHarness::new();
        let pending = harness.enroll();
        assert_eq!(
            harness.confirm_host(&pending.phrase),
            PairingProgress::Pending
        );
        assert_eq!(
            assert_complete(harness.confirm_device(&pending.phrase), false),
            MobilePairedDevice {
                id: harness.devices()[0].id,
                display_name: "Synthetic phone".to_owned(),
                paired_at: harness.now,
                scopes: vec![MobileDeviceScope::MemoryRead],
            }
        );
    }

    #[test]
    fn pairing_v2_requires_host_and_device_confirmation() {
        let mut harness = PairingHarness::new();
        harness.use_v2();
        let pending = harness.enroll();
        assert_eq!(
            harness.confirm_device(&pending.phrase),
            PairingProgress::Pending
        );
        let device = assert_complete(harness.confirm_host(&pending.phrase), false);
        assert_eq!(device.scopes, [MobileDeviceScope::MemoryRead]);
    }

    #[test]
    fn rejected_enrollment_never_reports_a_usable_waiting_state() {
        for failure in ["nonce", "protocol", "public_key", "step_up"] {
            let mut harness = PairingHarness::new();
            let mut nonce = harness.pairing_nonce;
            match failure {
                "nonce" => nonce[0] ^= 1,
                "protocol" => harness.request.protocol_version = 99,
                "public_key" => harness.request.device_public_key = "invalid".to_owned(),
                "step_up" => {
                    harness.enroll_step_up(2, AssuranceClass::BiometricOnly);
                    harness
                        .request
                        .step_up_authorization
                        .as_mut()
                        .unwrap()
                        .enrollment_signature
                        .clear();
                }
                _ => unreachable!(),
            }
            assert!(harness.enroll_with_nonce(nonce).is_err());
            let status = harness
                .manager
                .status(harness.pairing_id, harness.now)
                .unwrap();
            assert_eq!(
                serde_json::to_value(status.state).unwrap(),
                "unavailable",
                "rejected {failure} enrollment must be terminal"
            );
            assert!(status.phrase.is_none());
            assert_eq!(
                harness
                    .enroll_with_nonce(harness.pairing_nonce)
                    .unwrap_err(),
                PairingError::PairingConsumed
            );
            assert!(harness.devices().is_empty());
        }
    }

    #[test]
    fn cancellation_before_enrollment_is_idempotent_and_erases_invitation_material() {
        let harness = PairingHarness::new();

        assert_eq!(
            harness
                .manager
                .cancel(harness.pairing_id, harness.now)
                .unwrap(),
            PairingCancellation::Cancelled {
                replayed: false,
                audit_required: true,
            }
        );
        harness
            .manager
            .mark_cancellation_audited(harness.pairing_id)
            .unwrap();
        assert_eq!(
            harness
                .manager
                .cancel(harness.pairing_id, harness.now)
                .unwrap(),
            PairingCancellation::Cancelled {
                replayed: true,
                audit_required: false,
            }
        );
        assert_eq!(
            harness
                .manager
                .cancel(Uuid::from_u128(99), harness.now)
                .unwrap(),
            PairingCancellation::Expired
        );
        assert_eq!(
            harness
                .manager
                .status(harness.pairing_id, harness.now)
                .unwrap(),
            PairingStatus {
                state: PairingLifecycleState::Cancelled,
                phrase: None,
            }
        );
        let pending = harness.manager.pending.lock().unwrap();
        let cancelled = pending.get(&harness.pairing_id).unwrap();
        assert_eq!(cancelled.nonce_hash, [0; 32]);
        assert!(cancelled.transcript_hash.is_none());
        assert!(cancelled.device.is_none());
        drop(pending);
        assert_eq!(
            harness
                .enroll_with_nonce(harness.pairing_nonce)
                .unwrap_err(),
            PairingError::PairingConsumed
        );
        assert!(harness.devices().is_empty());
    }

    #[test]
    fn cancellation_after_enrollment_or_one_confirmation_never_registers_a_device() {
        for confirmation in [None, Some(true), Some(false)] {
            let harness = PairingHarness::new();
            let enrolled = harness.enroll();
            match confirmation {
                Some(true) => assert_eq!(
                    harness.confirm_host(&enrolled.phrase),
                    PairingProgress::Pending
                ),
                Some(false) => assert_eq!(
                    harness.confirm_device(&enrolled.phrase),
                    PairingProgress::Pending
                ),
                None => {}
            }

            assert_eq!(
                harness
                    .manager
                    .cancel(harness.pairing_id, harness.now)
                    .unwrap(),
                PairingCancellation::Cancelled {
                    replayed: false,
                    audit_required: true,
                }
            );
            assert_eq!(
                harness
                    .manager
                    .confirm_host(harness.pairing_id, &enrolled.phrase, harness.now)
                    .unwrap_err(),
                PairingError::PairingConsumed
            );
            assert_eq!(
                harness
                    .manager
                    .confirm_device(harness.pairing_id, &enrolled.phrase, harness.now)
                    .unwrap_err(),
                PairingError::PairingConsumed
            );
            assert!(harness.devices().is_empty());
        }
    }

    #[test]
    fn cancellation_after_completion_preserves_the_registered_device() {
        let harness = PairingHarness::new();
        let enrolled = harness.enroll();
        assert_eq!(
            harness.confirm_host(&enrolled.phrase),
            PairingProgress::Pending
        );
        let device = assert_complete(harness.confirm_device(&enrolled.phrase), false);

        assert_eq!(
            harness
                .manager
                .cancel(harness.pairing_id, harness.now)
                .unwrap(),
            PairingCancellation::Completed
        );
        assert_eq!(
            harness
                .manager
                .status(harness.pairing_id, harness.now)
                .unwrap(),
            PairingStatus {
                state: PairingLifecycleState::Completed,
                phrase: None,
            }
        );
        assert_eq!(
            assert_complete(harness.confirm_host(&enrolled.phrase), true),
            device
        );
        assert_eq!(harness.devices().len(), 1);
    }

    #[test]
    fn expired_pairing_status_erases_pending_material_without_becoming_cancelled() {
        let harness = PairingHarness::new();
        let status = harness
            .manager
            .status(
                harness.pairing_id,
                harness.now + SignedDuration::from_mins(6),
            )
            .unwrap();
        assert_eq!(status.state, PairingLifecycleState::Expired);
        assert!(status.phrase.is_none());
        assert_eq!(
            harness
                .manager
                .cancel(
                    harness.pairing_id,
                    harness.now + SignedDuration::from_mins(6),
                )
                .unwrap(),
            PairingCancellation::Expired
        );
        assert!(harness.devices().is_empty());
    }

    #[test]
    fn pairing_v2_step_up_is_transcript_bound_and_persisted_after_confirmation() {
        let mut baseline = PairingHarness::new();
        baseline.use_v2();
        let baseline_phrase = baseline.enroll().phrase;

        let mut enrolled = PairingHarness::new();
        enrolled.enroll_step_up(2, AssuranceClass::BiometricOnly);
        let pending = enrolled.enroll();
        assert_ne!(pending.phrase, baseline_phrase);
        assert_eq!(
            enrolled.confirm_host(&pending.phrase),
            PairingProgress::Pending
        );
        let device = assert_complete(enrolled.confirm_device(&pending.phrase), false);
        let key = enrolled
            .manager
            .registry
            .authorization_key(device.id)
            .unwrap()
            .unwrap();
        assert_eq!(key.assurance_class, AssuranceClass::BiometricOnly);
        assert_eq!(key.key_epoch, 1);
    }

    #[test]
    fn pairing_rejects_step_up_on_v1_same_key_and_invalid_possession_proof() {
        let mut v1 = PairingHarness::new();
        v1.enroll_step_up(2, AssuranceClass::UserVerification);
        v1.request.protocol_version = MOBILE_PROTOCOL_VERSION;
        assert_eq!(
            v1.enroll_with_nonce(v1.pairing_nonce).unwrap_err(),
            PairingError::InvalidRequest
        );

        let mut same_key = PairingHarness::new();
        same_key.enroll_step_up(1, AssuranceClass::BiometricOnly);
        assert_eq!(
            same_key
                .enroll_with_nonce(same_key.pairing_nonce)
                .unwrap_err(),
            PairingError::InvalidRequest
        );

        let mut invalid_signature = PairingHarness::new();
        invalid_signature.enroll_step_up(2, AssuranceClass::DeviceCredential);
        invalid_signature
            .request
            .step_up_authorization
            .as_mut()
            .unwrap()
            .enrollment_signature = URL_SAFE_NO_PAD.encode([7; 64]);
        assert_eq!(
            invalid_signature
                .enroll_with_nonce(invalid_signature.pairing_nonce)
                .unwrap_err(),
            PairingError::InvalidRequest
        );
    }

    #[test]
    fn pairing_nonce_is_consumed_on_first_enrollment_attempt() {
        let harness = PairingHarness::new();

        let mut wrong_nonce = harness.pairing_nonce;
        wrong_nonce[0] ^= 0x01;

        assert_eq!(
            harness.enroll_with_nonce(wrong_nonce).unwrap_err(),
            PairingError::PairingPhraseMismatch
        );

        let mut second_attempt_nonce = harness.pairing_nonce;
        second_attempt_nonce[0] ^= 0x01;

        assert_eq!(
            harness.enroll_with_nonce(second_attempt_nonce).unwrap_err(),
            PairingError::PairingConsumed
        );
    }

    #[test]
    fn unsupported_pairing_protocol_is_rejected() {
        let mut harness = PairingHarness::new();
        harness.request.protocol_version = 3;
        harness.request.supported_protocol.maximum = 3;
        assert_eq!(
            harness
                .enroll_with_nonce(harness.pairing_nonce)
                .unwrap_err(),
            PairingError::InvalidRequest
        );
        assert!(harness.devices().is_empty());
    }

    #[test]
    fn incomplete_pairing_mismatch_invalidates_the_retry_window() {
        let harness = PairingHarness::new();
        let pending = harness.enroll();
        let mut wrong_phrase = pending.phrase.clone();
        wrong_phrase[0].push_str("-mismatch");

        assert_eq!(
            harness
                .manager
                .confirm_host(harness.pairing_id, &wrong_phrase, harness.now)
                .unwrap_err(),
            PairingError::PairingPhraseMismatch
        );
        assert_eq!(
            harness
                .manager
                .confirm_host(harness.pairing_id, &pending.phrase, harness.now)
                .unwrap_err(),
            PairingError::PairingConsumed
        );
        assert!(harness.devices().is_empty());
    }

    #[test]
    fn device_confirmation_retry_reuses_completed_device() {
        let harness = PairingHarness::new();
        let pending = harness.enroll();

        assert_eq!(
            harness.confirm_device(&pending.phrase),
            PairingProgress::Pending
        );
        let device = assert_complete(harness.confirm_host(&pending.phrase), false);
        let replay = assert_complete(harness.confirm_device(&pending.phrase), true);

        assert_eq!(replay, device);
        assert_eq!(harness.devices().len(), 1);
    }

    #[test]
    fn host_confirmation_retry_reuses_completed_device() {
        let harness = PairingHarness::new();
        let pending = harness.enroll();

        assert_eq!(
            harness.confirm_host(&pending.phrase),
            PairingProgress::Pending
        );
        let device = assert_complete(harness.confirm_device(&pending.phrase), false);
        let replay = assert_complete(harness.confirm_host(&pending.phrase), true);

        assert_eq!(replay, device);
        assert_eq!(harness.devices().len(), 1);
    }

    #[test]
    fn completed_pairing_rejects_wrong_phrase_but_keeps_retry_window() {
        let harness = PairingHarness::new();
        let pending = harness.enroll();

        assert_eq!(
            harness.confirm_host(&pending.phrase),
            PairingProgress::Pending
        );
        let device = assert_complete(harness.confirm_device(&pending.phrase), false);
        let mut wrong_phrase = pending.phrase.clone();
        wrong_phrase[0].push_str("-mismatch");

        assert_eq!(
            harness
                .manager
                .confirm_host(harness.pairing_id, &wrong_phrase, harness.now)
                .unwrap_err(),
            PairingError::PairingPhraseMismatch
        );
        assert_eq!(
            assert_complete(harness.confirm_host(&pending.phrase), true),
            device
        );
        assert_eq!(harness.devices().len(), 1);
    }

    #[test]
    fn completed_pairing_retry_expires_on_original_deadline() {
        let harness = PairingHarness::new();
        let pending = harness.enroll();

        assert_eq!(
            harness.confirm_host(&pending.phrase),
            PairingProgress::Pending
        );
        let device = assert_complete(harness.confirm_device(&pending.phrase), false);
        assert_eq!(
            assert_complete(harness.confirm_host(&pending.phrase), true),
            device
        );

        assert_eq!(
            harness
                .manager
                .confirm_device(
                    harness.pairing_id,
                    &pending.phrase,
                    harness.now + SignedDuration::from_mins(6),
                )
                .unwrap_err(),
            PairingError::PairingExpired
        );
        assert_eq!(harness.devices().len(), 1);
    }

    #[test]
    fn later_pairing_operations_prune_expired_completed_entries() {
        let temp = tempfile::tempdir().unwrap();
        let registry = Arc::new(DeviceRegistry::load(temp.path()).unwrap());
        let manager = PairingManager::new(registry);
        let pairing_id = Uuid::from_u128(1);
        let expired_now = UtcTime::now() - SignedDuration::from_mins(6);
        let pairing_nonce = rand::random::<[u8; 32]>();
        let signing_key = p256::SecretKey::from_slice(&[1; 32]).unwrap();
        let public_key = signing_key.public_key().to_sec1_point(false);
        let request = MobilePairingRequest {
            protocol_version: MOBILE_PROTOCOL_VERSION,
            pairing_nonce: URL_SAFE_NO_PAD.encode(pairing_nonce),
            device_name: "Synthetic phone".to_owned(),
            device_public_key: URL_SAFE_NO_PAD.encode(public_key.as_bytes()),
            app_version: "1.0.0".to_owned(),
            supported_protocol: super::super::contract::MobileProtocolRange {
                minimum: 1,
                maximum: 1,
            },
            step_up_authorization: None,
        };
        manager
            .begin_pairing_with_id(
                pairing_id,
                pairing_nonce,
                expired_now + SignedDuration::from_mins(5),
            )
            .unwrap();
        let enrolled = manager
            .enroll(pairing_id, pairing_nonce, request, [3; 32], expired_now)
            .unwrap();
        assert_eq!(
            manager
                .confirm_host(pairing_id, &enrolled.phrase, expired_now)
                .unwrap(),
            PairingProgress::Pending
        );
        assert!(matches!(
            manager
                .confirm_device(pairing_id, &enrolled.phrase, expired_now)
                .unwrap(),
            PairingProgress::Complete {
                replayed: false,
                ..
            }
        ));
        assert_eq!(manager.pending.lock().unwrap().len(), 1);

        let next = manager
            .begin_pairing(
                random::<[u8; 32]>(),
                UtcTime::now() + SignedDuration::from_mins(5),
            )
            .unwrap();

        assert_eq!(manager.pending.lock().unwrap().len(), 1);
        assert!(manager.pending.lock().unwrap().contains_key(&next.id));
        assert!(!manager.pending.lock().unwrap().contains_key(&pairing_id));
        assert_eq!(manager.registry.list_status().unwrap().len(), 1);
    }

    #[test]
    fn any_pairing_operation_prunes_other_expired_entries() {
        for prune_via in ["phrase", "confirm", "enroll"] {
            let harness = PairingHarness::new();
            let pending = harness.enroll();
            harness.confirm_host(&pending.phrase);
            assert_complete(harness.confirm_device(&pending.phrase), false);

            let live_id = Uuid::from_u128(2);
            let live_nonce = random::<[u8; 32]>();
            harness
                .manager
                .begin_pairing_with_id(
                    live_id,
                    live_nonce,
                    harness.now + SignedDuration::from_mins(30),
                )
                .unwrap();
            assert_eq!(harness.manager.pending.lock().unwrap().len(), 2);

            let after_first_expiry = harness.now + SignedDuration::from_mins(6);
            match prune_via {
                "phrase" => assert_eq!(
                    harness.manager.phrase(live_id, after_first_expiry).unwrap(),
                    None
                ),
                "confirm" => assert_eq!(
                    harness
                        .manager
                        .confirm_host(live_id, &pending.phrase, after_first_expiry)
                        .unwrap_err(),
                    PairingError::PairingConfirmationRequired
                ),
                _ => {
                    harness
                        .manager
                        .enroll(
                            live_id,
                            live_nonce,
                            harness.request.clone(),
                            [3; 32],
                            after_first_expiry,
                        )
                        .unwrap();
                }
            }

            let remaining = harness.manager.pending.lock().unwrap();
            assert_eq!(
                remaining.len(),
                1,
                "{prune_via} left the expired completed pairing behind"
            );
            assert!(remaining.contains_key(&live_id));
        }
    }

    #[test]
    fn expired_or_mismatched_pairing_never_registers_device() {
        let harness = PairingHarness::new();
        assert_eq!(
            harness.enroll_after_expiry().unwrap_err(),
            PairingError::PairingExpired
        );
        assert!(harness.devices().is_empty());
    }

    #[test]
    fn phrase_is_deterministic_for_the_v1_transcript() {
        let transcript = synthetic_transcript();
        assert_eq!(
            derive_pairing_phrase(&transcript),
            ["athlete", "spatial", "stay", "border", "change", "report"].map(str::to_owned)
        );
    }

    #[test]
    fn pairing_v2_binds_offer_and_client_metadata() {
        let baseline = synthetic_v2_transcript();
        let baseline_hash = baseline.hash();

        let mut changed = synthetic_v2_transcript();
        if let PairingTranscript::V2 { offer_digest, .. } = &mut changed {
            *offer_digest = [3; 32];
        }
        assert_ne!(baseline_hash, changed.hash());

        let mut changed = synthetic_v2_transcript();
        if let PairingTranscript::V2 { device_name, .. } = &mut changed {
            device_name.push_str(" other");
        }
        assert_ne!(baseline_hash, changed.hash());

        let mut changed = synthetic_v2_transcript();
        if let PairingTranscript::V2 { app_version, .. } = &mut changed {
            app_version.push_str("-other");
        }
        assert_ne!(baseline_hash, changed.hash());
    }

    #[test]
    fn pairing_offer_binds_security_relevant_fields() {
        let expires_at = UtcTime::from_timestamp(1_785_326_700, 0).unwrap();
        let baseline = PairingOfferV2 {
            host_fingerprint: [3; 32],
            pairing_id: Uuid::from_u128(1),
            nonce: [7; 32],
            expires_at,
        };
        let baseline_hash = baseline.hash();

        let mut changed = baseline;
        changed.host_fingerprint = [4; 32];
        assert_ne!(baseline_hash, changed.hash());
        let mut changed = baseline;
        changed.pairing_id = Uuid::from_u128(2);
        assert_ne!(baseline_hash, changed.hash());
        let mut changed = baseline;
        changed.nonce = [8; 32];
        assert_ne!(baseline_hash, changed.hash());
        let mut changed = baseline;
        changed.expires_at += SignedDuration::from_secs(1);
        assert_ne!(baseline_hash, changed.hash());
    }

    #[test]
    fn portable_pairing_v2_vector_matches_the_contract() {
        let vector: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/mobile-pairing-v2/transcript-vector.json"
        ))
        .unwrap();
        let host_fingerprint: [u8; 32] = decode_hex(vector["hostFingerprintHex"].as_str().unwrap())
            .try_into()
            .unwrap();
        let nonce: [u8; 32] = decode_hex(vector["pairingNonceHex"].as_str().unwrap())
            .try_into()
            .unwrap();
        let offer = PairingOfferV2 {
            host_fingerprint,
            pairing_id: Uuid::parse_str(vector["pairingId"].as_str().unwrap()).unwrap(),
            nonce,
            expires_at: UtcTime::from_timestamp(vector["expiresAtUnix"].as_i64().unwrap(), 0)
                .unwrap(),
        };
        assert_eq!(
            encode_hex(&offer.hash()),
            vector["offerDigestHex"].as_str().unwrap()
        );
        assert_eq!(
            vector["requestedScopes"],
            serde_json::json!(["memory_read"])
        );

        let transcript = PairingTranscript::V2 {
            offer_digest: offer.hash(),
            protocol_version: vector["pairingProtocolVersion"].as_u64().unwrap() as u16,
            supported_minimum: vector["minimumPairingProtocolVersion"].as_u64().unwrap() as u16,
            supported_maximum: vector["maximumPairingProtocolVersion"].as_u64().unwrap() as u16,
            device_public_key: decode_hex(vector["devicePublicKeyX963Hex"].as_str().unwrap()),
            device_name: vector["deviceName"].as_str().unwrap().to_owned(),
            app_version: vector["appVersion"].as_str().unwrap().to_owned(),
            step_up_authorization: None,
        };
        assert_eq!(
            encode_hex(&transcript.hash()),
            vector["transcriptDigestHex"].as_str().unwrap()
        );
    }

    #[test]
    fn pairing_word_list_has_2048_unique_words() {
        let words = pairing_words();
        assert_eq!(words.len(), 2048);
        assert_eq!(words.iter().copied().collect::<HashSet<_>>().len(), 2048);
    }

    #[test]
    fn terminal_pairing_output_prints_a_v2_offer_once() {
        let expires_at = UtcTime::from_timestamp(1_785_326_700, 0).unwrap();
        let invitation = PairingInvitation {
            id: Uuid::from_u128(1),
            nonce: [7; 32],
            expires_at,
        };
        let url = build_pairing_url(&invitation, "https://192.0.2.1:7443", [3; 32]).unwrap();
        let parsed = Url::parse(&url).unwrap();
        let query: HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(query["version"], PAIRING_PROTOCOL_VERSION.to_string());
        assert_eq!(
            query["minimumVersion"],
            PAIRING_PROTOCOL_MINIMUM_VERSION.to_string()
        );
        assert_eq!(query["pairingId"], invitation.id.to_string());
        assert_eq!(query["scope"], PAIRING_SCOPE_MEMORY_READ);
        let expected_offer = PairingOfferV2 {
            host_fingerprint: [3; 32],
            pairing_id: invitation.id,
            nonce: invitation.nonce,
            expires_at,
        };
        assert_eq!(
            query["offerDigest"],
            URL_SAFE_NO_PAD.encode(expected_offer.hash())
        );

        let output = render_pairing_invitation(&url, expires_at).unwrap();
        assert_eq!(output.matches(&url).count(), 1);
        assert!(output.contains("Waiting for device"));
        assert!(output.contains("Ctrl-C"));
    }

    #[test]
    fn pairing_url_rejects_ambiguous_or_unencrypted_endpoints() {
        let invitation = PairingInvitation {
            id: Uuid::from_u128(1),
            nonce: [7; 32],
            expires_at: UtcTime::from_timestamp(1_785_326_700, 0).unwrap(),
        };
        for endpoint in [
            "http://192.0.2.1:7443",
            "https://user@192.0.2.1:7443",
            "https://192.0.2.1:7443/path",
            "https://192.0.2.1:7443?other=value",
            "https://192.0.2.1:7443#fragment",
        ] {
            assert_eq!(
                build_pairing_url(&invitation, endpoint, [3; 32]).unwrap_err(),
                PairingError::InvalidRequest
            );
        }
    }
}

#[cfg(test)]
mod initial_enrollment_uncertainty_tests {
    use super::super::config::{set_write_observer, MobileWritePhase};
    use super::*;
    #[test]
    fn uncertain_confirm_cannot_retry_or_claim_cancellation() {
        let home = tempfile::tempdir().unwrap();
        let registry = Arc::new(DeviceRegistry::load(home.path()).unwrap());
        let manager = PairingManager::new(Arc::clone(&registry));
        let (id, phrase) = manager
            .prepare_native_initial_enrollment_fixture([7; 32])
            .unwrap();
        let devices_path = home.path().join("mobile/devices.json");
        set_write_observer(Box::new(move |path, phase| {
            if path == devices_path && phase == MobileWritePhase::Renamed {
                anyhow::bail!("injected post-rename commit error");
            }
            Ok(())
        }));
        let first = manager.confirm_host(id, &phrase, UtcTime::now());
        set_write_observer(Box::new(|_, _| Ok(())));
        assert_eq!(first.unwrap_err(), PairingError::CommitUncertain);
        assert_eq!(
            manager
                .confirm_host(id, &phrase, UtcTime::now())
                .unwrap_err(),
            PairingError::CommitUncertain
        );
        assert_eq!(
            manager.cancel(id, UtcTime::now()).unwrap_err(),
            PairingError::CommitUncertain
        );
        assert_eq!(
            manager.status(id, UtcTime::now()).unwrap().state,
            PairingLifecycleState::Unavailable
        );
        let fresh = DeviceRegistry::load(home.path()).unwrap();
        assert_eq!(
            fresh.list_status().unwrap().len(),
            1,
            "unknown confirmation retried into duplicate enrollment"
        );
    }
}
