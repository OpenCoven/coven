//! Owner CLI for the protected introduction policy. The owner-root private key
//! is read transiently from outside `COVEN_HOME`, used to sign one exact action
//! after the owner reviews every signed field, and never persisted by Coven.

use crate::timestamp::Rfc3339;
use std::fs::OpenOptions;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::timestamp::UtcTime;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey, LineEnding};
use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::assurance::RequestedAssurance;
use super::grant::{DeviceActionIntent, DeviceScope};
use super::identity::installed_host_fingerprint;
use super::introduction::IntroductionPolicy;
use super::owner_policy::{
    broadened_dimensions, InstalledPolicy, OwnerPolicyStore, PolicyApproval, PolicyProposal,
};

const ROOT_ACTION_SECONDS: i64 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyChangeKind {
    Install,
    Replace,
}

impl PolicyChangeKind {
    const fn confirm_word(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Replace => "replace",
        }
    }
}

pub fn run_generate_owner_root(out: &Path) -> Result<()> {
    let home = crate::coven_home_dir()?;
    refuse_inside_home(&home, out)?;
    let key = SigningKey::from_slice(&rand::random::<[u8; 32]>())
        .context("failed to generate owner-root key")?;
    let pem = key
        .to_pkcs8_pem(LineEnding::LF)
        .context("failed to encode owner-root key")?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(out)
        .with_context(|| format!("failed to create {}", out.display()))?;
    file.write_all(pem.as_bytes())?;
    file.sync_all()?;
    let public = public_key(&key);
    println!("Owner-root key written to {}.", out.display());
    println!("Public key fingerprint: {}", key_fingerprint(&public));
    println!(
        "Keep this file offline. Coven stores only the public key; losing the file means policy \
         downgrades and owner recovery require a trust-domain reset."
    );
    Ok(())
}

pub fn run_show(json: bool) -> Result<()> {
    let home = crate::coven_home_dir()?;
    let store = OwnerPolicyStore::open(&home, installed_host_fingerprint(&home)?)?;
    let Some(head) = store.current()? else {
        if json {
            println!("null");
        } else {
            println!("No introduction policy is installed.");
        }
        return Ok(());
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&ShownPolicy::from(&head))?
        );
    } else {
        print!("{}", render_head(&head));
    }
    Ok(())
}

pub fn run_root_change(
    kind: PolicyChangeKind,
    root_key: &Path,
    policy: IntroductionPolicy,
    assume_yes: bool,
) -> Result<()> {
    let home = crate::coven_home_dir()?;
    refuse_inside_home(&home, root_key)?;
    let store = OwnerPolicyStore::open(&home, installed_host_fingerprint(&home)?)?;
    let key = load_root_key(root_key)?;
    let mut stdin = std::io::stdin().lock();
    let mut reader = |prompt: &str| -> Result<String> {
        if assume_yes {
            return Ok(kind.confirm_word().to_owned());
        }
        print!("{prompt}");
        std::io::stdout().flush()?;
        let mut line = String::new();
        stdin.read_line(&mut line)?;
        Ok(line.trim().to_owned())
    };
    match apply_root_change(
        &store,
        kind,
        &key,
        policy,
        UtcTime::now(),
        rand::random(),
        &mut reader,
    )? {
        // Nothing from the signing flow is echoed; `show` reads the stored head.
        Some(_) => {
            println!(
                "Introduction policy committed and audited. Run `coven device \
                 introduction-policy show` to review it."
            );
            Ok(())
        }
        None => bail!("introduction policy change cancelled; nothing was signed"),
    }
}

pub fn run_rotate_root(old_key: &Path, new_key: &Path, assume_yes: bool) -> Result<()> {
    let home = crate::coven_home_dir()?;
    let store = OwnerPolicyStore::open(&home, installed_host_fingerprint(&home)?)?;
    let old = load_owner_root(&home, old_key)?;
    let new = load_owner_root(&home, new_key)?;
    let mut stdin = std::io::stdin().lock();
    let mut reader = |prompt: &str| -> Result<String> {
        if assume_yes {
            return Ok("rotate".to_owned());
        }
        print!("{prompt}");
        std::io::stdout().flush()?;
        let mut line = String::new();
        stdin.read_line(&mut line)?;
        Ok(line.trim().to_owned())
    };
    match apply_root_rotation(
        &store,
        &old,
        &new,
        UtcTime::now(),
        rand::random(),
        &mut reader,
    )? {
        Some(head) => {
            println!(
                "Owner root rotated at policy revision {}; the event is in the mobile audit log.",
                head.revision
            );
            println!("Store the new key offline. The old key no longer approves anything.");
            Ok(())
        }
        None => bail!("owner-root rotation cancelled; nothing was signed"),
    }
}

/// Owner identity rotation: both keys sign one exact action after review.
pub(super) fn apply_root_rotation(
    store: &OwnerPolicyStore,
    old: &SigningKey,
    new: &SigningKey,
    now: UtcTime,
    nonce: [u8; 32],
    reader: &mut impl FnMut(&str) -> Result<String>,
) -> Result<Option<InstalledPolicy>> {
    let head = store
        .current()?
        .context("introduction policy is not installed")?;
    if head.owner_root_key != public_key(old) {
        bail!("the outgoing key is not the installed owner-root credential");
    }
    let incoming = public_key(new);
    if incoming == head.owner_root_key {
        bail!("the incoming key must differ from the installed owner root");
    }
    let proposal = PolicyProposal {
        revision: head.revision + 1,
        previous_digest: Some(head.digest.clone()),
        policy: head.policy.clone(),
        nonce,
        issued_at: now,
        expires_at: now + jiff::SignedDuration::from_secs(ROOT_ACTION_SECONDS),
    };
    let action = store.rotation_action(&incoming, &proposal)?;
    let mut review = String::from("Review the exact owner-root rotation:\n");
    let mut field = |name: &str, value: String| {
        review.push_str(&format!("  {name:<28} {value}\n"));
    };
    field("operation", action.operation.clone());
    field("scope", action.scope.as_str().into());
    field("installation (audience)", action.target.clone());
    field(
        "outgoing owner-root key",
        key_fingerprint(&head.owner_root_key),
    );
    field("incoming owner-root key", key_fingerprint(&incoming));
    field("revision", proposal.revision.to_string());
    field("previous digest", head.digest.clone());
    // The effect digest covers the whole policy, so every field is shown
    // even though a rotation must keep it exactly.
    for (name, value) in policy_fields(&proposal.policy) {
        field(name, value);
    }
    field("nonce", action.nonce.clone());
    field("issued at", timestamp(action.issued_at));
    field("expires at", timestamp(action.expires_at));
    field("effect digest", action.effect_digest.clone());
    review.push_str(
        "  Devices, grants and familiars are unchanged. Signatures bound to the current\n  \
         policy head, such as unused recovery approvals, are retired. The policy\n  \
         above is unchanged.\n",
    );
    let answer = reader(&format!(
        "{review}Type `rotate` to sign this exact action with both keys (anything else cancels): "
    ))?;
    if answer != "rotate" {
        return Ok(None);
    }
    let bytes = action.canonical_bytes()?;
    Ok(Some(store.rotate_root(
        &incoming,
        &proposal,
        &sign(old, &bytes),
        &sign(new, &bytes),
        now,
    )?))
}

/// Builds the exact action, shows every signed field, and signs only after
/// the owner types the confirmation word. Returns `None` when cancelled.
pub(super) fn apply_root_change(
    store: &OwnerPolicyStore,
    kind: PolicyChangeKind,
    key: &SigningKey,
    policy: IntroductionPolicy,
    now: UtcTime,
    nonce: [u8; 32],
    reader: &mut impl FnMut(&str) -> Result<String>,
) -> Result<Option<InstalledPolicy>> {
    let root = public_key(key);
    let current = store.current()?;
    let proposal = PolicyProposal {
        revision: current.as_ref().map_or(1, |head| head.revision + 1),
        previous_digest: current.as_ref().map(|head| head.digest.clone()),
        policy,
        nonce,
        issued_at: now,
        expires_at: now + jiff::SignedDuration::from_secs(ROOT_ACTION_SECONDS),
    };
    let action = match (kind, &current) {
        (PolicyChangeKind::Install, None) => store.install_action(&root, &proposal)?,
        (PolicyChangeKind::Install, Some(_)) => bail!("introduction policy is already installed"),
        (PolicyChangeKind::Replace, None) => bail!("introduction policy is not installed"),
        (PolicyChangeKind::Replace, Some(head)) => {
            if head.owner_root_key != root {
                bail!("this key is not the installed owner-root credential");
            }
            store.replace_action(&proposal)?
        }
    };
    let review = render_review(&action, &proposal, &root, current.as_ref());
    let word = kind.confirm_word();
    let answer = reader(&format!(
        "{review}Type `{word}` to sign this exact action with the owner-root key \
         (anything else cancels): "
    ))?;
    if answer != word {
        return Ok(None);
    }
    let signature = sign(key, &action.canonical_bytes()?);
    let head = match kind {
        PolicyChangeKind::Install => store.install(&root, &proposal, &signature, now)?,
        PolicyChangeKind::Replace => {
            store.replace(&proposal, &PolicyApproval::OwnerRoot { signature }, now)?
        }
    };
    Ok(Some(head))
}

/// Every field covered by the signature, in the order the action binds them.
pub(super) fn render_review(
    action: &DeviceActionIntent,
    proposal: &PolicyProposal,
    root: &str,
    current: Option<&InstalledPolicy>,
) -> String {
    let policy = &proposal.policy;
    let mut out = String::from("Review the exact owner-root action:\n");
    let mut field = |name: &str, value: String| out.push_str(&format!("  {name:<28} {value}\n"));
    field("operation", action.operation.clone());
    field("scope", action.scope.as_str().into());
    field("installation (audience)", action.target.clone());
    field("owner-root key", key_fingerprint(root));
    field("revision", proposal.revision.to_string());
    field(
        "previous digest",
        proposal
            .previous_digest
            .clone()
            .unwrap_or_else(|| "(none: first install)".into()),
    );
    for (name, value) in policy_fields(policy) {
        field(name, value);
    }
    field("nonce", action.nonce.clone());
    field("issued at", timestamp(action.issued_at));
    field("expires at", timestamp(action.expires_at));
    field("effect digest", action.effect_digest.clone());
    if let Some(head) = current {
        let broadened = broadened_dimensions(policy, &head.policy);
        out.push_str(&if broadened.is_empty() {
            "  Change keeps or tightens the current policy.\n".to_owned()
        } else {
            format!(
                "  DOWNGRADE: broadens {}. Only the owner-root key can approve this.\n",
                broadened.join(", ")
            )
        });
    }
    out
}

/// The policy fields an owner-root action's effect digest covers.
fn policy_fields(policy: &IntroductionPolicy) -> [(&'static str, String); 7] {
    [
        ("eligible introducers", join(&policy.eligible_introducers)),
        ("required approvals", policy.required_approvals.to_string()),
        (
            "allowed scopes",
            policy
                .allowed_scopes
                .iter()
                .map(|scope| scope.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        ),
        (
            "maximum grant lifetime",
            format!("{} seconds", policy.maximum_grant_lifetime_seconds),
        ),
        (
            "required assurance",
            policy.required_assurance.as_str().into(),
        ),
        (
            "maximum step-up age",
            format!("{} seconds", policy.maximum_step_up_age_seconds),
        ),
        (
            "minimum attestation",
            policy.minimum_attestation.as_str().into(),
        ),
    ]
}

fn render_head(head: &InstalledPolicy) -> String {
    let policy = &head.policy;
    let scopes: Vec<_> = policy.allowed_scopes.iter().map(|s| s.as_str()).collect();
    format!(
        "Introduction policy revision {}\n  digest                {}\n  owner-root key        {}\n  \
         eligible introducers  {}\n  required approvals    {}\n  allowed scopes        {}\n  \
         max grant lifetime    {} seconds\n  required assurance    {}\n  max step-up age       {} \
         seconds\n  committed at          {}\n",
        head.revision,
        head.digest,
        key_fingerprint(&head.owner_root_key),
        join(&policy.eligible_introducers),
        policy.required_approvals,
        scopes.join(", "),
        policy.maximum_grant_lifetime_seconds,
        policy.required_assurance.as_str(),
        policy.maximum_step_up_age_seconds,
        timestamp(head.committed_at),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ShownPolicy {
    revision: u64,
    digest: String,
    owner_root_key_fingerprint: String,
    root_generation: String,
    eligible_introducers: Vec<Uuid>,
    required_approvals: u16,
    allowed_scopes: Vec<DeviceScope>,
    maximum_grant_lifetime_seconds: u32,
    required_assurance: RequestedAssurance,
    maximum_step_up_age_seconds: u32,
    committed_at: UtcTime,
}

impl From<&InstalledPolicy> for ShownPolicy {
    fn from(head: &InstalledPolicy) -> Self {
        Self {
            revision: head.revision,
            digest: head.digest.clone(),
            owner_root_key_fingerprint: key_fingerprint(&head.owner_root_key),
            root_generation: head.root_generation.clone(),
            eligible_introducers: head.policy.eligible_introducers.clone(),
            required_approvals: head.policy.required_approvals,
            allowed_scopes: head.policy.allowed_scopes.clone(),
            maximum_grant_lifetime_seconds: head.policy.maximum_grant_lifetime_seconds,
            required_assurance: head.policy.required_assurance,
            maximum_step_up_age_seconds: head.policy.maximum_step_up_age_seconds,
            committed_at: head.committed_at,
        }
    }
}

/// The root key must never live in `COVEN_HOME`, where it would fall to the
/// same compromise as the state it is meant to protect.
fn refuse_inside_home(home: &Path, path: &Path) -> Result<()> {
    let resolve = |path: &Path| -> PathBuf {
        if let Ok(resolved) = path.canonicalize() {
            return resolved;
        }
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => {
                let parent = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
                parent
                    .canonicalize()
                    .map_or_else(|_| path.to_owned(), |parent| parent.join(name))
            }
            _ => path.to_owned(),
        }
    };
    if resolve(path).starts_with(resolve(home)) {
        bail!("the owner-root key must be kept outside COVEN_HOME");
    }
    Ok(())
}

/// Loads the owner-root key for one signature, refusing any path in `COVEN_HOME`.
pub(super) fn load_owner_root(home: &Path, path: &Path) -> Result<SigningKey> {
    refuse_inside_home(home, path)?;
    load_root_key(path)
}

pub(super) fn sign_action(key: &SigningKey, action: &DeviceActionIntent) -> Result<String> {
    Ok(sign(key, &action.canonical_bytes()?))
}

fn load_root_key(path: &Path) -> Result<SigningKey> {
    let pem = Zeroizing::new(
        std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?,
    );
    SigningKey::from_pkcs8_pem(&pem).context("owner-root key is not a P-256 PKCS#8 PEM key")
}

pub(super) fn public_key(key: &SigningKey) -> String {
    URL_SAFE_NO_PAD.encode(key.verifying_key().to_sec1_point(false).as_bytes())
}

fn key_fingerprint(public_key: &str) -> String {
    let digest = Sha256::digest(public_key.as_bytes());
    format!("sha256:{}", URL_SAFE_NO_PAD.encode(&digest[..12]))
}

fn sign(key: &SigningKey, bytes: &[u8]) -> String {
    let signature: Signature = key.sign(bytes);
    URL_SAFE_NO_PAD.encode(signature.to_der().as_bytes())
}

fn join(ids: &[Uuid]) -> String {
    ids.iter()
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn timestamp(value: UtcTime) -> String {
    value.millis_z()
}

#[cfg(test)]
#[path = "../../tests/fixtures/owner-introduction-policy/cli.rs"]
mod tests;
