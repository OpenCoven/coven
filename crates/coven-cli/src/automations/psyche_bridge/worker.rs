//! One admission per worker assignment of a two-lane or role-catalog execution.
//!
//! The host permit admits the reservation and enters no worker. A host that advertises
//! `coven.psyche.worker-admission.v1` asks again before each worker, and each answer is
//! decided and written to the child under the writer lock that also serializes an owner
//! stop. A stop that commits first refuses the assignment, and that worker never enters.
//! Nothing is stored. The host permit's durable issuance already leaves entry uncertain
//! until the host is observed, and a refused lane does not narrow that.
use super::*;
use std::cell::Cell;

/// The two lanes in dependency order, under the two-lane names. A role catalog's first
/// role runs in the digest lane and its second in the verifier lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    Digest,
    Verifier,
}

impl Role {
    pub(super) const ORDER: [Self; 2] = [Self::Digest, Self::Verifier];

    /// The role key of this lane under `profile`. A role catalog names its own two
    /// roles. Both two-lane profiles keep the original names.
    fn key(self, profile: &str) -> &'static str {
        catalog(profile)
            .and_then(|catalog| catalog.lane_key(self.lane()))
            .unwrap_or(match self {
                Self::Digest => "digest",
                Self::Verifier => "verifier",
            })
    }

    fn lane(self) -> usize {
        match self {
            Self::Digest => 0,
            Self::Verifier => 1,
        }
    }
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn known_digest(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|hex| lower_hex(hex, 64))
}

/// One worker assignment the verified child asks to enter.
#[derive(Debug)]
struct Request<'a> {
    nonce: &'a str,
    role: Role,
    execution: &'a str,
    assignment: &'a str,
    dependency: Option<&'a str>,
}

impl<'a> Request<'a> {
    /// A child frame is a request only in this exact shape, for the next lane in order.
    /// The first lane depends on nothing and the second on exactly one retained outcome.
    fn parse(frame: &'a Value, role: Role, profile: &str) -> Result<Self> {
        let field = |name: &str| frame[name].as_str().context("worker admission field");
        let dependency = match role {
            Role::Digest => {
                ensure!(frame["dependency"].is_null(), "first lane has a dependency");
                None
            }
            Role::Verifier => Some(field("dependency")?),
        };
        let request = Self {
            nonce: field("nonce")?,
            role,
            execution: field("executionId")?,
            assignment: field("assignmentDigest")?,
            dependency,
        };
        ensure!(
            frame.as_object().is_some_and(|o| o.len() == 6)
                && frame["status"] == "worker_admission_challenge"
                && frame["role"] == role.key(profile)
                && lower_hex(request.nonce, 64)
                && request.execution.starts_with("psyche-execution:")
                && request.execution.len() <= 128
                && known_digest(request.assignment)
                && request.dependency.is_none_or(known_digest),
            "unexpected worker admission frame"
        );
        Ok(request)
    }
}

fn key(packet: &Value) -> Result<&str> {
    packet["invocation"]["invocationKey"]
        .as_str()
        .context("missing invocation key")
}

/// The assignment digest this producer's own signed packet implies for the lane. The
/// host's claim is never signed as presented.
fn expected_assignment(packet: &Value, request: &Request<'_>) -> Result<String> {
    let invocation = &packet["invocation"];
    let profile = invocation["profile"]
        .as_str()
        .context("missing invocation profile")?;
    ensure!(
        pair_profile(profile),
        "worker admission needs a two-lane profile"
    );
    if catalog(profile).is_some() {
        // A role catalog runs two lanes as well. Its assignments also commit the
        // catalog and the admitted set this producer recomputes from the signed enrollment.
        return RoleCatalog::parse(profile, &invocation["workerEnrollment"])?.lane_assignment(
            invocation,
            request.execution,
            request.role.lane(),
            request.dependency,
            PAIR_CAPABILITIES,
        );
    }
    Workers::parse(&invocation["workerEnrollment"])?.lane_assignment(
        profile,
        invocation,
        request.execution,
        request.role.lane(),
        request.dependency,
    )
}

/// Every condition of host entry, read under the caller's write transaction so that an
/// owner stop or a withdrawn grant is ordered before or after this decision, never across it.
fn authorize(conn: &Connection, home: &Path, packet: &Value) -> Result<()> {
    stop::check(conn, packet)?;
    authorize_host_entry(conn, packet)?;
    let until = packet["executionBinding"]["authorization"]["validUntil"]
        .as_str()
        .context("missing authority deadline")?
        .parse::<chrono::DateTime<Utc>>()?;
    ensure!(Utc::now() < until, "authorization window closed");
    recovery::require_original_signer(conn, home, packet)
}

/// The lanes this dispatching process may still decide. Each lane is decided once, in
/// order, and a refused or failed lane ends the sequence. A process that did not negotiate
/// worker admission for the packet it just created, a restarted one included, has none.
#[derive(Default)]
pub(super) struct Sequence(Cell<Option<Role>>);

impl Sequence {
    pub(super) fn negotiated() -> Self {
        Self(Cell::new(Some(Role::Digest)))
    }

    /// A sequence already at `role`, to probe one decision in isolation.
    #[cfg(test)]
    pub(super) fn at(role: Role) -> Self {
        Self(Cell::new(Some(role)))
    }

    /// Takes the one decision for the next lane, so no outcome of it can be asked for again.
    fn take(&self) -> Result<Role> {
        self.0.replace(None).context("no worker lane to decide")
    }

    fn admitted(&self, role: Role) {
        if role == Role::Digest {
            self.0.set(Some(Role::Verifier));
        }
    }
}

/// Decides the next assignment from the child's one frame for it and hands the signed
/// permit to `deliver`, all under the writer gate. An owner stop or a withdrawn grant is
/// therefore ordered wholly before this decision, which then refuses, or wholly after the
/// permit crossed the pipe. Whatever the frame holds, it spends that lane's one decision.
pub(super) fn admit(
    conn: &Connection,
    home: &Path,
    packet: &Value,
    lanes: &Sequence,
    frame: &Value,
    deliver: impl FnOnce(&Value) -> Result<()>,
) -> Result<()> {
    // The lane's one decision is spent first, whatever the packet or the frame holds.
    let lane = lanes.take()?;
    let profile = packet["invocation"]["profile"].as_str().unwrap_or_default();
    let request = &Request::parse(frame, lane, profile)?;
    let gate = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    ensure!(
        required_packet(&gate, key(packet)?)? == *packet,
        "unreserved invocation"
    );
    ensure!(
        recovery::is_issued(&gate, packet)?,
        "worker admission needs the issued host permit"
    );
    ensure!(
        expected_assignment(packet, request)? == request.assignment,
        "worker assignment differs from the signed enrollment"
    );
    authorize(&gate, home, packet)?;
    let permit = TrustedAuthority::new(&gate, home, Utc::now()).psyche_worker_admission(
        &packet["invocation"],
        request.nonce,
        request.execution,
        request.role.key(profile),
        request.assignment,
        request.dependency,
    )?;
    deliver(&permit)?;
    gate.commit()?;
    lanes.admitted(request.role);
    Ok(())
}
