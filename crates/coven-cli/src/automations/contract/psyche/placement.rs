//! Assignment-scoped placement for the opt-in review pair.

use super::{digest, known_digest, PLACEMENT};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Member {
    id: String,
    role_skill_digest: String,
    order_role: String,
    active: bool,
    restriction: String,
}

/// A bounded, owner-resolved projection. Its digest pins the entire membership
/// list. The claim carries no role text, local paths or execution permissions.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Snapshot {
    producer_instance: String,
    authority_key_id: String,
    familiar_id: String,
    order: String,
    identity_digest: String,
    roles: Vec<Member>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Choice {
    role: String,
    enrollment: String,
    role_id: String,
    snapshot_digest: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Policy {
    enabled: bool,
    automation_id: String,
    automation_revision: u64,
    request_digest: String,
    enrollment: Value,
    identities: [Snapshot; 2],
    choices: [Choice; 2],
}

fn key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
}

fn pair(order: &str, role: &str) -> bool {
    match order {
        "supreme" => matches!(role, "orchestrator" | "architect"),
        "builder" => matches!(
            role,
            "implementer" | "debugger" | "build_reviewer" | "operator"
        ),
        "weaver" => matches!(role, "researcher" | "librarian" | "synthesizer"),
        "examiner" => matches!(role, "analyst" | "verifier" | "critic"),
        "muse" => matches!(role, "art_director" | "designer" | "producer"),
        "sentinel" => matches!(role, "watcher" | "auditor" | "gatekeeper"),
        "strategist" => matches!(role, "navigator" | "planner" | "coordinator"),
        "herald" => matches!(role, "writer" | "voice" | "liaison" | "teacher"),
        "keeper" => matches!(role, "archivist" | "retrospector" | "chronicler"),
        _ => false,
    }
}

fn selection(inv: &Value, index: usize, c: &Choice, s: &Snapshot) -> Result<Value> {
    let role = ["implementer", "reviewer"][index];
    let workers = inv["workerEnrollment"]["workers"]
        .as_array()
        .context("workers")?;
    let worker = workers
        .iter()
        .find(|w| w["role"] == role)
        .context("position")?;
    ensure!(
        c.role == role
            && worker["id"] == c.enrollment
            && inv["producerInstance"] == s.producer_instance
            && key(&s.familiar_id)
            && known_digest(&s.identity_digest),
        "identity mismatch"
    );
    ensure!(
        c.snapshot_digest == digest(&json!(s))? && s.roles.len() <= 32,
        "stale snapshot"
    );
    let mut ids = std::collections::BTreeSet::new();
    for m in &s.roles {
        ensure!(
            key(&m.id)
                && ids.insert(&m.id)
                && known_digest(&m.role_skill_digest)
                && pair(&s.order, &m.order_role),
            "invalid role membership"
        );
    }
    let member = s
        .roles
        .iter()
        .find(|m| m.id == c.role_id)
        .context("missing role")?;
    ensure!(
        member.active
            && member.restriction == "unrestricted"
            && worker["familiarRestriction"] == member.restriction,
        "inactive or restricted role"
    );
    ensure!(s.order != "supreme", "assignment_order_ineligible");
    Ok(
        json!({"choice":c,"snapshot":s,"familiarOrder":{"order":s.order,"orderRole":member.order_role,"vocabulary":"opencoven.familiar_orders.v1"}}),
    )
}

impl Policy {
    // A legacy two-lane enrollment is an object keyed by lane. A catalog
    // uses a worker array. Check both even when the definition ID differs.
    #[cfg(any(unix, test))]
    fn check_generic(&self, enrollment: &Value) -> Result<()> {
        if enrollment.is_null() {
            return Ok(());
        }
        let reserved = self.enrollment["workers"]
            .as_array()
            .context("no owner roster")?;
        ensure!(reserved.len() == 2, "invalid reserved enrollment");
        let check = |w: &Value| -> Result<()> {
            ensure!(
                w["id"].is_string() && w["executableDigest"].is_string(),
                "unclassified worker"
            );
            ensure!(
                !reserved
                    .iter()
                    .any(|r| w["id"] == r["id"] || w["executableDigest"] == r["executableDigest"]),
                "reserved worker"
            );
            Ok(())
        };
        if let Some(entries) = enrollment["workers"].as_array() {
            for entry in entries {
                check(entry)?;
            }
        } else {
            check(&enrollment["digest"])?;
            check(&enrollment["verifier"])?;
        }
        Ok(())
    }

    fn resolve(&self, inv: &Value) -> Result<Value> {
        ensure!(
            self.enabled
                && inv["automationId"] == self.automation_id
                && inv["automationRevision"] == self.automation_revision
                && inv["requestDigest"] == self.request_digest
                && inv["workerEnrollment"] == self.enrollment,
            "no current placement authorization"
        );
        ensure!(
            self.identities[0].familiar_id != self.identities[1].familiar_id,
            "self review"
        );
        (0..2)
            .map(|j| selection(inv, j, &self.choices[j], &self.identities[j]))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array)
    }
}

// Owner-only unattended definition, independent of the caller's request.
// The complete policy is replaced atomically, including the selected pins.
#[cfg(unix)]
fn private_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    // SAFETY: geteuid has no arguments or preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "unsafe placement file"
    );
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 65536, "oversized placement file");
    Ok(Some(bytes))
}

// The owner reserves first. Removing the mutable choice cannot unreserve
// a definition or a worker. The newest immutable commitment is authoritative.
#[cfg(unix)]
fn authorized(home: &Path, inv: &Value) -> Result<Option<Policy>> {
    use std::os::unix::fs::MetadataExt;

    let path = home.join("psyche-placement-v3.json");
    let journal = home.join("psyche-placement-v3.owner");
    let anchor = private_bytes(&home.join("psyche-placement-v3.head"))?;
    let meta = match journal.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A pre-journal policy still reserves its workers, but cannot
            // authorize fresh v3 execution until explicitly provisioned.
            ensure!(
                anchor.is_none() && inv["profile"] != PLACEMENT,
                "owner reservation missing"
            );
            if let Some(bytes) = private_bytes(&path)? {
                let old: Policy = serde_json::from_slice(&bytes)?;
                old.exclude(inv)?;
            }
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    };
    // SAFETY: geteuid has no arguments or preconditions.
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "unsafe owner journal"
    );
    let bytes = private_bytes(&journal.join("reservation"))?.context("incomplete reservation")?;
    let anchor = anchor.context("missing owner head")?;
    let (pin, generation) = std::str::from_utf8(&anchor)?
        .split_once(':')
        .context("invalid owner head")?;
    ensure!(pin == super::sha256_hex(&bytes), "changed reservation");
    let reserved: Policy = serde_json::from_slice(&bytes)?;
    let workers = reserved.enrollment["workers"]
        .as_array()
        .context("missing roster")?;
    ensure!(
        !reserved.automation_id.is_empty()
            && workers.len() == 2
            && workers
                .iter()
                .all(|w| w["id"].as_str().is_some_and(|id| !id.trim().is_empty())
                    && w["executableDigest"].as_str().is_some_and(known_digest)),
        "incomplete roster"
    );
    if inv["profile"] != PLACEMENT {
        reserved.exclude(inv)?;
        return Ok(None);
    }
    let mut count = 0_u64;
    let mut latest = 0_u64;
    for entry in journal.read_dir()? {
        let name = entry?.file_name();
        if name == "reservation" {
            continue;
        }
        let name = name.to_str().context("invalid owner generation")?;
        let n = name.parse::<u64>()?;
        ensure!(n > 0 && n.to_string() == name, "invalid owner generation");
        count += 1;
        latest = latest.max(n);
        ensure!(count <= 65536, "owner journal full");
    }
    ensure!(
        latest > 0 && count == latest && generation == latest.to_string(),
        "incomplete owner generations"
    );
    let commitment =
        private_bytes(&journal.join(latest.to_string()))?.context("missing commitment")?;
    let bytes = private_bytes(&path)?.context("missing placement policy")?;
    ensure!(
        commitment == super::sha256_hex(&bytes).as_bytes(),
        "stale placement authorization"
    );
    let current: Policy = serde_json::from_slice(&bytes)?;
    ensure!(
        current.automation_id == reserved.automation_id
            && current.enrollment == reserved.enrollment,
        "changed owner reservation"
    );
    Ok(Some(current))
}

impl Policy {
    #[cfg(unix)]
    fn exclude(&self, inv: &Value) -> Result<()> {
        ensure!(
            inv["automationId"] != self.automation_id,
            "placement required"
        );
        self.check_generic(&inv["workerEnrollment"])
    }
}

#[cfg(not(unix))]
fn authorized(_: &Path, inv: &Value) -> Result<Option<Policy>> {
    ensure!(inv["profile"] != PLACEMENT, "unsupported placement host");
    Ok(None)
}

pub(crate) fn resolve(home: &Path, inv: &Value, authority_key: &Value) -> Result<Option<Value>> {
    let Some(p) = authorized(home, inv)? else {
        return Ok(None);
    };
    ensure!(
        p.identities
            .iter()
            .all(|s| !s.authority_key_id.is_empty() && authority_key == &s.authority_key_id),
        "untrusted identity origin"
    );
    Ok(Some(p.resolve(inv)?))
}

pub(crate) fn current(home: &Path, inv: &Value) -> Result<()> {
    let selection = resolve(home, inv, &inv["authentication"]["keyId"])?;
    ensure!(
        inv.get("familiarSelections") == selection.as_ref(),
        "placement revoked"
    );
    Ok(())
}

/// Reconstruct historical evidence solely from the signed packet.
pub(super) fn verified(inv: &Value) -> Result<Value> {
    let values = inv["familiarSelections"]
        .as_array()
        .context("missing selections")?;
    ensure!(values.len() == 2, "wrong selection count");
    let mut identities = std::collections::BTreeSet::new();
    for (j, v) in values.iter().enumerate() {
        let c: Choice = serde_json::from_value(v["choice"].clone())?;
        let s: Snapshot = serde_json::from_value(v["snapshot"].clone())?;
        ensure!(
            inv["authentication"]["keyId"] == s.authority_key_id
                && selection(inv, j, &c, &s)? == *v
                && identities.insert(s.familiar_id),
            "invalid placement"
        );
    }
    Ok(Value::Array(values.clone()))
}

#[cfg(test)]
fn example() -> Policy {
    let ids = ["builder", "examiner"];
    let identities = [0, 1].map(|j| Snapshot {
        producer_instance: "local-authority".into(),
        authority_key_id: "key:synthetic-paired-v1".into(),
        familiar_id: ids[j].into(),
        order: ids[j].into(),
        identity_digest: digest(&json!(ids[j])).unwrap(),
        roles: ["a", "b"]
            .map(|id| Member {
                id: id.into(),
                role_skill_digest: digest(&json!(id)).unwrap(),
                order_role: ["implementer", "critic"][j].into(),
                active: true,
                restriction: "unrestricted".into(),
            })
            .into(),
    });
    let choices = [0, 1].map(|j| {
        let role = ["implementer", "reviewer"][j];
        Choice {
            role: role.into(),
            enrollment: format!("worker-{role}"),
            role_id: "a".into(),
            snapshot_digest: digest(&json!(identities[j])).unwrap(),
        }
    });
    Policy {
        enabled: true,
        automation_id: "pair".into(),
        automation_revision: 1,
        request_digest: digest(&json!("request")).unwrap(),
        enrollment: Value::Null,
        identities,
        choices,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::contract::psyche::{RoleCatalog, CATALOG_V2, PLACEMENT};

    #[test]
    fn generic_routes_respect_disabled_reservations() {
        let mut policy = example();
        policy.enabled = false;
        let a = json!({"id":"a","executableDigest":"first"});
        let b = json!({"id":"b","executableDigest":"second"});
        let other = json!({"id":"x","executableDigest":"third"});
        policy.enrollment = json!({"workers":[a,b]});
        for conflict in [
            json!({"id":"a","executableDigest":"changed"}),
            json!({"id":"changed","executableDigest":"second"}),
            json!({}),
        ] {
            assert!(policy
                .check_generic(&json!({"digest":other,"verifier":conflict}))
                .is_err());
            assert!(policy
                .check_generic(&json!({"workers":[conflict,other]}))
                .is_err());
        }
        assert!(policy.check_generic(&json!({"workers":[other]})).is_ok());
        #[cfg(unix)]
        assert!(policy.exclude(&json!({"automationId":"pair"})).is_err());
    }

    #[test]
    fn role_choice_changes_admission_without_changing_enrollment() {
        let workers = ["implementer","reviewer"].map(|role| json!({
            "role":role,"id":format!("worker-{role}"),"executableDigest":digest(&json!(role)).unwrap(),
            "familiarRestriction":"unrestricted"
        }));
        let enrollment = json!({"catalogDigest":CATALOG_V2,"workers":workers});
        let catalog = RoleCatalog::parse(PLACEMENT, &enrollment).unwrap();
        let mut policy = example();
        let mut invocation = json!({"authentication":{"keyId":"key:synthetic-paired-v1"},"profile":PLACEMENT,"producerInstance":"local-authority","automationId":"pair",
            "automationRevision":1,"requestDigest":policy.request_digest,"workerEnrollment":enrollment});
        policy.enrollment = enrollment.clone();
        assert!(policy.check_generic(&enrollment).is_err());
        let mut old =
            json!({"digest":enrollment["workers"][0],"verifier":enrollment["workers"][1]});
        assert!(policy.check_generic(&old).is_err());
        for name in ["digest", "verifier"] {
            old[name]["id"] = json!(name);
            old[name]["executableDigest"] = json!(digest(&json!(name)).unwrap());
        }
        assert!(policy.check_generic(&old).is_ok());
        old["digest"]["id"] = json!("worker-implementer");
        assert!(policy.check_generic(&old).is_err());
        let a = policy.resolve(&invocation).unwrap();
        invocation["familiarSelections"] = a.clone();
        let granted = &["analysis.read"];
        let first = catalog.bound(&invocation, granted).unwrap();
        policy.choices[0].role_id = "b".into();
        let b = policy.resolve(&invocation).unwrap();
        invocation["familiarSelections"] = b.clone();
        let second = catalog.bound(&invocation, granted).unwrap();
        assert_eq!(first["assignments"], second["assignments"]);
        assert_eq!(a[0]["snapshot"], b[0]["snapshot"]);
        assert_eq!(
            super::super::canonicalize(&first).unwrap(),
            include_bytes!("../../../../tests/fixtures/psyche-placement-v3/a.json").as_slice()
        );
        assert_eq!(
            super::super::canonicalize(&second).unwrap(),
            include_bytes!("../../../../tests/fixtures/psyche-placement-v3/b.json").as_slice()
        );
        assert_ne!(digest(&first).unwrap(), digest(&second).unwrap());
        for bad in [json!([]), json!([a[0], a[0]]), json!([a[0], a[1], a[1]])] {
            invocation["familiarSelections"] = bad;
            assert!(catalog.bound(&invocation, granted).is_err());
        }
        for order_role in ["architect", "orchestrator"] {
            let mut denied = example();
            denied.enrollment = enrollment.clone();
            let identity = &mut denied.identities[0];
            identity.order = "supreme".into();
            for m in &mut identity.roles {
                m.order_role = order_role.into();
            }
            denied.choices[0].snapshot_digest = digest(&json!(identity)).unwrap();
            assert_eq!(
                denied.resolve(&invocation).unwrap_err().to_string(),
                "assignment_order_ineligible"
            );
        }
        policy.enabled = false;
        assert!(policy.resolve(&invocation).is_err());
        policy.enabled = true;
        policy.identities[0].roles[1].active = false;
        assert!(policy.resolve(&invocation).is_err());
        policy.choices[0].snapshot_digest = digest(&json!(policy.identities[0])).unwrap();
        assert!(policy.resolve(&invocation).is_err());
        policy.identities[0].roles[1].active = true;
        policy.choices[0].snapshot_digest = digest(&json!(policy.identities[0])).unwrap();
        assert!(policy.resolve(&invocation).is_ok());
        invocation["workerEnrollment"]["workers"][0]["id"] = json!("other");
        assert!(policy.resolve(&invocation).is_err());
    }
}
