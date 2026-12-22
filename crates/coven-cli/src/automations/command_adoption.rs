//! Transactional adoption for definition-mutating automation commands.

pub use super::owner_grants::CommandAuthority;
use std::collections::BTreeMap;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::capability_negotiation::{
    capability_profile, negotiate_definition, DefinitionNegotiation, UnsupportedVariant,
};
use super::contract::canonical_json::{canonicalize, sha256_hex};
use super::contract::error::{AdoptionConflictOutcome, ErrorAdoption, ErrorCode, ErrorEnvelope};
use super::contract::types::{AdoptionKey, PositiveInteger};
use super::definition::RoutineDefinition;

#[doc(hidden)]
pub const DEFINITION_VALIDATION_FAILED_MESSAGE: &str = "automation definition failed validation";

/// Internal cancellation keys share the command ledger with public keys.
/// Reject them before any public command can reserve or adopt even a refusal:
/// mission projections trust `mc:`/`mr:`, and delegated stops require `rc:`.
#[doc(hidden)]
pub fn reserved_adoption_key_error(key: &str) -> Option<ErrorEnvelope> {
    ["mc:", "mr:", "rc:"]
        .into_iter()
        .find(|prefix| key.trim().starts_with(prefix))
        .map(|prefix| {
            protocol_error(
                ErrorCode::ValidationFailed,
                format!(
                    "adoption keys beginning `{prefix}` are reserved for internal cancellations"
                ),
            )
        })
}

#[doc(hidden)]
pub fn reserved_request_adoption_key_error(body: &Value) -> Option<ErrorEnvelope> {
    body.get("adoptionKey")
        .and_then(Value::as_str)
        .and_then(reserved_adoption_key_error)
}

pub const AUTOMATION_COMMAND_ADOPTIONS_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS automation_command_reservations (
        adoption_key TEXT PRIMARY KEY NOT NULL,
        request_digest TEXT NOT NULL,
        command TEXT NOT NULL,
        reserved_at TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS automation_command_adoptions (
        adoption_key TEXT PRIMARY KEY NOT NULL,
        request_digest TEXT NOT NULL,
        command TEXT NOT NULL,
        automation_id TEXT,
        outcome TEXT NOT NULL CHECK (outcome IN ('committed', 'rejected')),
        revision INTEGER,
        response_json TEXT NOT NULL,
        adopted_at TEXT NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_automation_command_adoptions_automation
        ON automation_command_adoptions(automation_id, adopted_at);

    CREATE TRIGGER IF NOT EXISTS automation_command_adoptions_immutable_columns
    BEFORE UPDATE OF
        adoption_key,
        request_digest,
        command,
        automation_id,
        outcome,
        revision,
        adopted_at
    ON automation_command_adoptions
    BEGIN
        SELECT RAISE(ABORT, 'automation command adoptions are append-only');
    END;

    CREATE TRIGGER IF NOT EXISTS automation_command_adoptions_immutable_rowid
    BEFORE UPDATE ON automation_command_adoptions
    WHEN NEW.rowid IS NOT OLD.rowid
    BEGIN
        SELECT RAISE(ABORT, 'automation command adoptions are append-only');
    END;

    CREATE TRIGGER IF NOT EXISTS automation_command_adoptions_response_update_guard
    BEFORE UPDATE OF response_json ON automation_command_adoptions
    WHEN NOT (
        OLD.command IN ('definition.create.v1', 'definition.revise.v1')
        AND OLD.outcome = 'rejected'
        AND json_valid(OLD.response_json)
        AND json_extract(OLD.response_json, '$.outcome') IS 'rejected'
        AND json_extract(OLD.response_json, '$.error.code') IS 'VALIDATION_FAILED'
        AND json_valid(NEW.response_json)
        AND json_type(NEW.response_json, '$') IS 'object'
        AND json_extract(NEW.response_json, '$.outcome') IS 'rejected'
        AND json_type(NEW.response_json, '$.error') IS 'object'
        AND json_extract(NEW.response_json, '$.error.code') IS 'VALIDATION_FAILED'
        AND json_extract(NEW.response_json, '$.error.httpStatus') IS 400
        AND json_extract(NEW.response_json, '$.error.message')
            IS 'automation definition failed validation'
        AND json_extract(NEW.response_json, '$.error.retryable') IS 0
        AND json_extract(NEW.response_json, '$.error.currentRevision')
            IS json_extract(OLD.response_json, '$.error.currentRevision')
        AND NOT EXISTS (
            SELECT 1
            FROM json_each(NEW.response_json)
            WHERE key NOT IN ('outcome', 'error')
        )
        AND NOT EXISTS (
            SELECT 1
            FROM json_each(NEW.response_json, '$.error')
            WHERE key NOT IN (
                'code',
                'httpStatus',
                'message',
                'retryable',
                'currentRevision'
            )
        )
    )
    BEGIN
        SELECT RAISE(ABORT, 'automation command adoptions are append-only');
    END;

    DROP TRIGGER IF EXISTS automation_command_adoptions_no_update;

    CREATE TRIGGER IF NOT EXISTS automation_command_adoptions_no_delete
    BEFORE DELETE ON automation_command_adoptions
    BEGIN
        SELECT RAISE(ABORT, 'automation command adoptions are append-only');
    END;
";

#[doc(hidden)]
pub const GLOBAL_ADOPTION_KEY_GUARDS_SQL: &str = "
    CREATE TRIGGER IF NOT EXISTS automation_attempt_adoption_key_global_insert
    BEFORE INSERT ON automation_attempts
    WHEN EXISTS (
        SELECT 1 FROM automation_command_reservations
        WHERE adoption_key = NEW.adoption_key
    ) OR EXISTS (
        SELECT 1 FROM automation_command_adoptions
        WHERE adoption_key = NEW.adoption_key
    )
    BEGIN
        SELECT RAISE(ABORT, 'automation adoption key is already used by a command');
    END;

    CREATE TRIGGER IF NOT EXISTS automation_command_reservation_key_global_insert
    BEFORE INSERT ON automation_command_reservations
    WHEN EXISTS (
        SELECT 1 FROM automation_attempts
        WHERE adoption_key = NEW.adoption_key
    )
    BEGIN
        SELECT RAISE(ABORT, 'automation adoption key is already used by an attempt');
    END;

    CREATE TRIGGER IF NOT EXISTS automation_command_adoption_key_global_insert
    BEFORE INSERT ON automation_command_adoptions
    WHEN EXISTS (
        SELECT 1 FROM automation_attempts
        WHERE adoption_key = NEW.adoption_key
    )
    BEGIN
        SELECT RAISE(ABORT, 'automation adoption key is already used by an attempt');
    END;
";

#[doc(hidden)]
pub fn ensure_global_adoption_key_guards(conn: &Connection) -> Result<()> {
    let command_collision: Option<String> = conn
        .query_row(
            "SELECT reservation.adoption_key
             FROM automation_command_reservations AS reservation
             JOIN automation_command_adoptions AS adoption
               ON adoption.adoption_key = reservation.adoption_key
             LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .context("failed to inspect automation command adoption ownership")?;
    anyhow::ensure!(
        command_collision.is_none(),
        "automation adoption key `{}` is both reserved and adopted",
        command_collision.as_deref().unwrap_or_default()
    );
    let collision: Option<String> = conn
        .query_row(
            "SELECT attempt.adoption_key
             FROM automation_attempts AS attempt
             WHERE EXISTS (
                 SELECT 1 FROM automation_command_reservations AS reservation
                 WHERE reservation.adoption_key = attempt.adoption_key
             ) OR EXISTS (
                 SELECT 1 FROM automation_command_adoptions AS adoption
                 WHERE adoption.adoption_key = attempt.adoption_key
             )
             LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .context("failed to inspect global automation adoption keys")?;
    anyhow::ensure!(
        collision.is_none(),
        "automation adoption key `{}` is already shared by an attempt and command",
        collision.as_deref().unwrap_or_default()
    );
    conn.execute_batch(GLOBAL_ADOPTION_KEY_GUARDS_SQL)
        .context("failed to initialize global automation adoption-key guards")
}

#[doc(hidden)]
pub fn attempt_adoption_key_exists(conn: &Connection, adoption_key: &str) -> Result<bool> {
    conn.query_row(
        "SELECT 1 FROM automation_attempts WHERE adoption_key = ?1",
        [adoption_key],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
    .context("failed to inspect automation attempt adoption key")
}

#[derive(Debug, Clone)]
pub enum DefinitionCommand {
    Invalid {
        command: String,
        request: Value,
        message: String,
    },
    LegacyCreate {
        definition: Value,
    },
    LegacyRevise {
        definition: Value,
    },
    LegacyDelete {
        automation_id: String,
    },
    Create {
        definition: Value,
    },
    Revise {
        definition: Value,
        expected_revision: Option<u64>,
    },
    Disable {
        automation_id: String,
        expected_revision: Option<u64>,
        reason: Option<String>,
    },
    Activate {
        automation_id: String,
        expected_revision: Option<u64>,
        reason: Option<String>,
    },
    Pause {
        automation_id: String,
        expected_revision: Option<u64>,
        reason: Option<String>,
    },
    Delete {
        automation_id: String,
        expected_revision: Option<u64>,
    },
    /// `definition.create.v1` with a rich `AutomationDefinition` body.
    RichCreate {
        definition: Value,
    },
    /// `definition.revise.v1` with a rich `AutomationDefinition` body.
    RichRevise {
        definition: Value,
        expected_revision: Option<u64>,
    },
    /// `legacy.import.v1` from `codex-automation-toml`, the only v1 source.
    LegacyImport {
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefinitionCommandOutcome {
    Committed,
    Replayed,
    Rejected,
}

#[derive(Debug, Clone)]
pub struct DefinitionCommandResponse {
    pub outcome: DefinitionCommandOutcome,
    pub revision: Option<u64>,
    pub result: Option<Value>,
    pub error: Option<ErrorEnvelope>,
    pub replay_first_committed_at: Option<String>,
    pub event_ref: Option<super::contract::events::EventRef>,
    #[doc(hidden)]
    pub mutation_committed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[doc(hidden)]
pub enum StoredResponse {
    Committed {
        result: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event_ref: Option<super::contract::events::EventRef>,
    },
    Rejected {
        error: ErrorEnvelope,
    },
}

#[doc(hidden)]
pub struct StoredAdoption {
    #[doc(hidden)]
    pub request_digest: String,
    #[doc(hidden)]
    pub command: String,
    #[doc(hidden)]
    pub automation_id: Option<String>,
    #[doc(hidden)]
    pub outcome: String,
    #[doc(hidden)]
    pub revision: Option<u64>,
    #[doc(hidden)]
    pub response: StoredResponse,
    #[doc(hidden)]
    pub adopted_at: String,
}

#[doc(hidden)]
pub struct DefinitionState {
    #[doc(hidden)]
    pub revision: u64,
    #[doc(hidden)]
    pub tombstoned: bool,
    #[doc(hidden)]
    pub authority_version: u8,
    #[doc(hidden)]
    pub lifecycle_state: String,
}

pub fn execute_definition_command(
    conn: &Connection,
    adoption_key: &str,
    command: DefinitionCommand,
    adopted_at: &str,
    authority: CommandAuthority,
) -> Result<DefinitionCommandResponse> {
    if let Some(error) = reserved_adoption_key_error(adoption_key) {
        return Ok(rejected(error.code(), error.message.as_str(), None));
    }
    let adoption_key = match AdoptionKey::new(adoption_key.to_owned()) {
        Ok(adoption_key) => adoption_key,
        Err(_) => {
            return Ok(rejected(
                ErrorCode::ValidationFailed,
                "automation command adoptionKey is invalid",
                None,
            ));
        }
    };
    let compatible_request_digests = compatible_request_digests(&command)?;
    let request_digest = compatible_request_digests
        .first()
        .expect("every automation command has a current request digest");
    let transaction = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("failed to begin automation command adoption transaction")?;

    if attempt_adoption_key_exists(&transaction, adoption_key.as_str())? {
        transaction
            .rollback()
            .context("failed to close conflicting attempt adoption transaction")?;
        return Ok(rejected(
            ErrorCode::AdoptionReplayMismatch,
            "adoption key was already used by an automation attempt",
            None,
        ));
    }

    if let Some((reserved_command, reserved_digest)) = transaction
        .query_row(
            "SELECT command, request_digest
             FROM automation_command_reservations
             WHERE adoption_key = ?1",
            [adoption_key.as_str()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .context("failed to inspect automation command reservation")?
    {
        let response = if reserved_command == command_identity(&command).0
            && request_digest_matches(&reserved_digest, &compatible_request_digests)
        {
            rejected(
                ErrorCode::CancelPending,
                "automation command adoption is still in progress",
                None,
            )
        } else {
            rejected(
                ErrorCode::AdoptionReplayMismatch,
                "adoption key is reserved for a different automation command",
                None,
            )
        };
        transaction
            .rollback()
            .context("failed to close reserved automation command transaction")?;
        return Ok(response);
    }

    if let Some(mut stored) = load_adoption(&transaction, adoption_key.as_str())? {
        if request_digest_matches(&stored.request_digest, &compatible_request_digests) {
            let sanitized = sanitize_v1_validation_replay(&mut stored);
            if sanitized {
                transaction
                    .execute(
                        "UPDATE automation_command_adoptions
                         SET response_json = ?2
                         WHERE adoption_key = ?1",
                        params![
                            adoption_key.as_str(),
                            serde_json::to_string(&stored.response).context(
                                "failed to serialize sanitized automation command response"
                            )?,
                        ],
                    )
                    .context("failed to persist sanitized automation command response")?;
                transaction
                    .commit()
                    .context("failed to commit sanitized automation command replay")?;
            } else {
                transaction
                    .rollback()
                    .context("failed to close automation command replay transaction")?;
            }
            return Ok(replay_response(stored));
        }
        let response = replay_mismatch_response(&adoption_key, &stored);
        transaction
            .rollback()
            .context("failed to close automation command replay transaction")?;
        return Ok(response);
    }

    let (command_name, automation_id) = command_identity(&command);
    let effective_adopted_at = match automation_id.as_deref() {
        Some(automation_id) => {
            super::store::monotonic_definition_timestamp(&transaction, automation_id, adopted_at)?
        }
        None => adopted_at.to_owned(),
    };
    let mut response = apply_command(&transaction, command, &effective_adopted_at)?;
    if response.mutation_committed {
        if let (Some(automation_id), Some(revision)) = (automation_id.as_deref(), response.revision)
        {
            let record =
                super::store::get_definition_with_tombstone(&transaction, automation_id, true)?
                    .with_context(|| {
                        format!("committed automation definition `{automation_id}` is missing")
                    })?;
            let lifecycle_state = if record.tombstoned_at.is_some() {
                "tombstoned"
            } else {
                record.lifecycle_state.as_str()
            };
            // Record the rich revision first, so the event publishes the same
            // document digest the command result returns.
            super::rich_definition::record_revision(
                &transaction,
                automation_id,
                &effective_adopted_at,
            )?;
            let definition_digest = super::rich_definition::published_digest(
                &transaction,
                automation_id,
                revision,
                record.definition_digest.as_deref(),
            )?;
            response.event_ref = Some(super::contract::events::append_definition_event(
                &transaction,
                super::contract::events::DefinitionEventInput {
                    command: command_name,
                    automation_id,
                    revision,
                    definition_digest: definition_digest.as_deref(),
                    lifecycle_state,
                    adoption_key: adoption_key.as_str(),
                    observed_at: &effective_adopted_at,
                },
            )?);
            // The owner command that made this revision active is what later
            // authorizes its scheduled runs (coven#857).
            super::owner_grants::record_grant_if_activating(
                &transaction,
                authority,
                command_name,
                lifecycle_state,
                automation_id,
                revision,
                adoption_key.as_str(),
                request_digest,
                &effective_adopted_at,
            )?;
        }
    }
    let stored = match (&response.result, &response.error) {
        (Some(result), None) => StoredResponse::Committed {
            result: result.clone(),
            event_ref: response.event_ref.clone(),
        },
        (None, Some(error)) => StoredResponse::Rejected {
            error: error.clone(),
        },
        _ => anyhow::bail!("automation command produced an invalid response shape"),
    };
    let outcome = match response.outcome {
        DefinitionCommandOutcome::Committed => "committed",
        DefinitionCommandOutcome::Rejected => "rejected",
        DefinitionCommandOutcome::Replayed => {
            anyhow::bail!("new automation command cannot produce a replay response")
        }
    };
    let stored_revision = response.revision.map(sqlite_revision).transpose()?;
    transaction
        .execute(
            "INSERT INTO automation_command_adoptions (
                adoption_key, request_digest, command, automation_id, outcome,
                revision, response_json, adopted_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                adoption_key.as_str(),
                request_digest,
                command_name,
                automation_id,
                outcome,
                stored_revision,
                serde_json::to_string(&stored)
                    .context("failed to serialize automation command outcome")?,
                effective_adopted_at,
            ],
        )
        .context("failed to persist automation command adoption")?;
    transaction
        .commit()
        .context("failed to commit automation command adoption")?;
    Ok(response)
}

#[doc(hidden)]
pub fn canonical_command(command: &DefinitionCommand) -> Result<Value> {
    Ok(match command {
        DefinitionCommand::Invalid {
            command, request, ..
        } => json!({
            "command": command,
            "request": lossless_json_fingerprint(request),
        }),
        DefinitionCommand::LegacyCreate { definition } => json!({
            "command": "legacy.definition.create.v1",
            "definition": legacy_adoption_definition_preimage(definition)?,
        }),
        DefinitionCommand::LegacyRevise { definition } => json!({
            "command": "legacy.definition.revise.v1",
            "definition": legacy_adoption_definition_preimage(definition)?,
        }),
        DefinitionCommand::LegacyDelete { automation_id } => json!({
            "command": "legacy.definition.delete.v1",
            "automationId": automation_id,
        }),
        DefinitionCommand::Create { definition } => json!({
            "command": "definition.create.v1",
            "definition": adoption_definition_preimage(definition)?,
        }),
        DefinitionCommand::Revise {
            definition,
            expected_revision,
        } => json!({
            "command": "definition.revise.v1",
            "expectedRevision": expected_revision,
            "definition": adoption_definition_preimage(definition)?,
        }),
        DefinitionCommand::Disable {
            automation_id,
            expected_revision,
            reason,
        } => json!({
            "command": "definition.disable.v1",
            "automationId": automation_id,
            "expectedRevision": expected_revision,
            "reason": reason,
        }),
        DefinitionCommand::Activate {
            automation_id,
            expected_revision,
            reason,
        } => json!({
            "command": "definition.activate.v1",
            "automationId": automation_id,
            "expectedRevision": expected_revision,
            "reason": reason,
        }),
        DefinitionCommand::Pause {
            automation_id,
            expected_revision,
            reason,
        } => json!({
            "command": "definition.pause.v1",
            "automationId": automation_id,
            "expectedRevision": expected_revision,
            "reason": reason,
        }),
        DefinitionCommand::Delete {
            automation_id,
            expected_revision,
        } => json!({
            "command": "definition.tombstone.v1",
            "automationId": automation_id,
            "expectedRevision": expected_revision,
        }),
        // Keyed apart from the routine-bodied forms, so one adoption key cannot
        // stand for both a routine and a rich request.
        DefinitionCommand::RichCreate { definition } => json!({
            "command": "definition.create.v1",
            "richDefinition": lossless_json_fingerprint(definition),
        }),
        DefinitionCommand::RichRevise {
            definition,
            expected_revision,
        } => json!({
            "command": "definition.revise.v1",
            "expectedRevision": expected_revision,
            "richDefinition": lossless_json_fingerprint(definition),
        }),
        DefinitionCommand::LegacyImport { dry_run } => json!({
            "command": "legacy.import.v1",
            "source": "codex-automation-toml",
            "dryRun": dry_run,
        }),
    })
}

#[doc(hidden)]
pub fn canonical_command_digest(command: &Value) -> Result<String> {
    Ok(sha256_hex(&canonicalize(command).context(
        "failed to canonicalize automation definition command",
    )?))
}

#[doc(hidden)]
pub fn compatible_request_digests(command: &DefinitionCommand) -> Result<Vec<String>> {
    let mut digests = vec![canonical_command_digest(&canonical_command(command)?)?];
    let (command_name, definition, expected_revision) = match command {
        DefinitionCommand::Create { definition } => ("definition.create.v1", definition, None),
        DefinitionCommand::Revise {
            definition,
            expected_revision,
        } => ("definition.revise.v1", definition, *expected_revision),
        _ => return Ok(digests),
    };

    let mut legacy_preimages = Vec::with_capacity(3);
    if let Ok(parsed) = RoutineDefinition::from_json(definition) {
        let normalized = serde_json::to_value(parsed)
            .context("failed to normalize routine definition for legacy adoption replay")?;
        if definition == &normalized {
            legacy_preimages.push(json!({
                "kind": "valid",
                "value": normalized,
            }));
        }
    }
    let wire = lossless_json_fingerprint(definition);
    legacy_preimages.push(json!({
        "kind": "invalid",
        "value": wire,
    }));
    legacy_preimages.push(json!({
        "kind": "unsupported",
        "value": lossless_json_fingerprint(definition),
    }));

    for definition_preimage in legacy_preimages {
        let mut legacy = json!({
            "command": command_name,
            "definition": definition_preimage,
        });
        if command_name == "definition.revise.v1" {
            legacy["expectedRevision"] = json!(expected_revision);
        }
        let digest = canonical_command_digest(&legacy)?;
        if !digests.contains(&digest) {
            digests.push(digest);
        }
    }
    Ok(digests)
}

#[doc(hidden)]
pub fn request_digest_matches(stored: &str, compatible: &[String]) -> bool {
    compatible.iter().any(|digest| digest == stored)
}

#[doc(hidden)]
pub fn sanitize_v1_validation_replay(stored: &mut StoredAdoption) -> bool {
    if !matches!(
        stored.command.as_str(),
        "definition.create.v1" | "definition.revise.v1"
    ) {
        return false;
    }
    let StoredResponse::Rejected { error } = &stored.response else {
        return false;
    };
    if error.code() != ErrorCode::ValidationFailed {
        return false;
    }

    let mut sanitized = ErrorEnvelope::try_new(
        ErrorCode::ValidationFailed,
        DEFINITION_VALIDATION_FAILED_MESSAGE,
        false,
    )
    .expect("static automation definition validation message is valid");
    if let Some(current_revision) = error.current_revision {
        sanitized = sanitized.with_current_revision(current_revision);
    }
    if error == &sanitized {
        return false;
    }
    stored.response = StoredResponse::Rejected { error: sanitized };
    true
}

#[doc(hidden)]
pub fn adoption_definition_preimage(definition: &Value) -> Result<Value> {
    Ok(json!({
        "kind": "wire",
        "value": lossless_json_fingerprint(definition),
    }))
}

#[doc(hidden)]
pub fn legacy_adoption_definition_preimage(definition: &Value) -> Result<Value> {
    let definition = RoutineDefinition::legacy_wire_projection(definition);
    match RoutineDefinition::from_json(&definition) {
        Ok(definition) => Ok(json!({
            "kind": "valid",
            "value": serde_json::to_value(definition)
                .context("failed to normalize legacy routine definition for adoption")?,
        })),
        Err(_) => Ok(json!({
            "kind": "invalid",
            "value": lossless_json_fingerprint(&definition),
        })),
    }
}

#[doc(hidden)]
pub fn lossless_json_fingerprint(value: &Value) -> Value {
    match value {
        Value::Null => json!(["null"]),
        Value::Bool(value) => json!(["bool", value]),
        Value::Number(value) => json!(["number", value.to_string()]),
        Value::String(value) => json!(["string", value]),
        Value::Array(values) => json!([
            "array",
            values
                .iter()
                .map(lossless_json_fingerprint)
                .collect::<Vec<_>>()
        ]),
        Value::Object(values) => json!([
            "object",
            values
                .iter()
                .map(|(key, value)| json!([key, lossless_json_fingerprint(value)]))
                .collect::<Vec<_>>()
        ]),
    }
}

#[doc(hidden)]
pub fn command_identity(command: &DefinitionCommand) -> (&'static str, Option<String>) {
    match command {
        DefinitionCommand::Invalid {
            command, request, ..
        } => (
            match command.as_str() {
                "definition.create.v1" => "definition.create.v1",
                "definition.revise.v1" => "definition.revise.v1",
                "definition.disable.v1" => "definition.disable.v1",
                "definition.activate.v1" => "definition.activate.v1",
                "definition.pause.v1" => "definition.pause.v1",
                "definition.tombstone.v1" => "definition.tombstone.v1",
                "legacy.import.v1" => "legacy.import.v1",
                _ => "definition.invalid.v1",
            },
            request
                .get("id")
                .or_else(|| request.get("definition").and_then(|value| value.get("id")))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        ),
        DefinitionCommand::LegacyCreate { definition } => (
            "legacy.definition.create.v1",
            definition
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        ),
        DefinitionCommand::LegacyRevise { definition } => (
            "legacy.definition.revise.v1",
            definition
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        ),
        DefinitionCommand::LegacyDelete { automation_id } => {
            ("legacy.definition.delete.v1", Some(automation_id.clone()))
        }
        DefinitionCommand::Create { definition } => (
            "definition.create.v1",
            definition
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        ),
        DefinitionCommand::Revise { definition, .. } => (
            "definition.revise.v1",
            definition
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        ),
        DefinitionCommand::Disable { automation_id, .. } => {
            ("definition.disable.v1", Some(automation_id.clone()))
        }
        DefinitionCommand::Activate { automation_id, .. } => {
            ("definition.activate.v1", Some(automation_id.clone()))
        }
        DefinitionCommand::Pause { automation_id, .. } => {
            ("definition.pause.v1", Some(automation_id.clone()))
        }
        DefinitionCommand::Delete { automation_id, .. } => {
            ("definition.tombstone.v1", Some(automation_id.clone()))
        }
        DefinitionCommand::RichCreate { definition } => (
            "definition.create.v1",
            definition
                .get("automationId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        ),
        DefinitionCommand::RichRevise { definition, .. } => (
            "definition.revise.v1",
            definition
                .get("automationId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        ),
        // An import touches many definitions and appends its own events.
        DefinitionCommand::LegacyImport { .. } => ("legacy.import.v1", None),
    }
}

#[doc(hidden)]
pub fn load_adoption(conn: &Connection, adoption_key: &str) -> Result<Option<StoredAdoption>> {
    conn.query_row(
        "SELECT request_digest, command, automation_id, outcome, revision,
                response_json, adopted_at
         FROM automation_command_adoptions
         WHERE adoption_key = ?1",
        [adoption_key],
        |row| {
            let response_json: String = row.get(5)?;
            let response = serde_json::from_str(&response_json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    5,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            let revision = row
                .get::<_, Option<i64>>(4)?
                .map(|revision| {
                    u64::try_from(revision).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            4,
                            rusqlite::types::Type::Integer,
                            Box::new(error),
                        )
                    })
                })
                .transpose()?;
            Ok(StoredAdoption {
                request_digest: row.get(0)?,
                command: row.get(1)?,
                automation_id: row.get(2)?,
                outcome: row.get(3)?,
                revision,
                response,
                adopted_at: row.get(6)?,
            })
        },
    )
    .optional()
    .context("failed to load automation command adoption")
}

#[doc(hidden)]
pub fn replay_response(stored: StoredAdoption) -> DefinitionCommandResponse {
    match stored.response {
        StoredResponse::Committed { result, event_ref } => DefinitionCommandResponse {
            outcome: DefinitionCommandOutcome::Replayed,
            revision: stored.revision,
            result: Some(result),
            error: None,
            replay_first_committed_at: Some(stored.adopted_at),
            event_ref,
            mutation_committed: false,
        },
        StoredResponse::Rejected { error } => DefinitionCommandResponse {
            outcome: DefinitionCommandOutcome::Rejected,
            revision: stored.revision,
            result: None,
            error: Some(error),
            replay_first_committed_at: None,
            event_ref: None,
            mutation_committed: false,
        },
    }
}

#[doc(hidden)]
pub fn replay_mismatch_response(
    adoption_key: &AdoptionKey,
    stored: &StoredAdoption,
) -> DefinitionCommandResponse {
    let conflict_outcome = match stored.outcome.as_str() {
        "committed" => AdoptionConflictOutcome::Committed,
        "rejected" => AdoptionConflictOutcome::Rejected,
        _ => unreachable!("database constraint limits stored adoption outcomes"),
    };
    let error = ErrorEnvelope::try_new(
        ErrorCode::AdoptionReplayMismatch,
        "adoption key was already used for a different automation command",
        false,
    )
    .expect("static adoption mismatch message is valid")
    .with_adoption(ErrorAdoption {
        key: adoption_key.clone(),
        conflict_outcome: Some(conflict_outcome),
    })
    .with_details(BTreeMap::from([
        (
            "committedCommand".to_owned(),
            Value::String(stored.command.clone()),
        ),
        (
            "committedOutcome".to_owned(),
            Value::String(stored.outcome.clone()),
        ),
        (
            "committedRevision".to_owned(),
            stored.revision.map_or(Value::Null, Value::from),
        ),
        (
            "automationId".to_owned(),
            stored
                .automation_id
                .clone()
                .map_or(Value::Null, Value::String),
        ),
    ]));
    DefinitionCommandResponse {
        outcome: DefinitionCommandOutcome::Rejected,
        revision: stored.revision,
        result: None,
        error: Some(error),
        replay_first_committed_at: None,
        event_ref: None,
        mutation_committed: false,
    }
}

#[doc(hidden)]
pub fn apply_command(
    conn: &Connection,
    command: DefinitionCommand,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    match command {
        DefinitionCommand::Invalid { message, .. } => {
            Ok(rejected(ErrorCode::ValidationFailed, message, None))
        }
        DefinitionCommand::LegacyCreate { definition } => {
            apply_legacy_create(conn, &definition, adopted_at)
        }
        DefinitionCommand::LegacyRevise { definition } => {
            apply_legacy_revise(conn, &definition, adopted_at)
        }
        DefinitionCommand::LegacyDelete { automation_id } => {
            apply_legacy_delete(conn, &automation_id, adopted_at)
        }
        DefinitionCommand::Create { definition } => apply_create(conn, &definition, adopted_at),
        DefinitionCommand::Revise {
            definition,
            expected_revision,
        } => apply_revise(conn, &definition, expected_revision, adopted_at),
        DefinitionCommand::Disable {
            automation_id,
            expected_revision,
            reason,
        } => apply_disable(
            conn,
            &automation_id,
            expected_revision,
            reason.as_deref(),
            adopted_at,
        ),
        DefinitionCommand::Activate {
            automation_id,
            expected_revision,
            reason,
        } => apply_status_transition(
            conn,
            &automation_id,
            expected_revision,
            reason.as_deref(),
            StatusTransition::Activate,
            adopted_at,
        ),
        DefinitionCommand::Pause {
            automation_id,
            expected_revision,
            reason,
        } => apply_status_transition(
            conn,
            &automation_id,
            expected_revision,
            reason.as_deref(),
            StatusTransition::Pause,
            adopted_at,
        ),
        DefinitionCommand::Delete {
            automation_id,
            expected_revision,
        } => apply_delete(conn, &automation_id, expected_revision, adopted_at),
        DefinitionCommand::RichCreate { definition } => {
            apply_rich_create(conn, &definition, adopted_at)
        }
        DefinitionCommand::RichRevise {
            definition,
            expected_revision,
        } => apply_rich_revise(conn, &definition, expected_revision, adopted_at),
        DefinitionCommand::LegacyImport { dry_run } => {
            let report = super::import_legacy::import_codex_as_draft(conn, dry_run, adopted_at)?;
            Ok(DefinitionCommandResponse {
                outcome: DefinitionCommandOutcome::Committed,
                revision: None,
                mutation_committed: !dry_run && !report.imported.is_empty(),
                result: Some(json!({
                    "source": "codex-automation-toml",
                    "dryRun": dry_run,
                    "imported": report.imported,
                    "skipped": report.skipped,
                    "failures": report.failures,
                })),
                error: None,
                replay_first_committed_at: None,
                event_ref: None,
            })
        }
    }
}

#[doc(hidden)]
pub fn apply_legacy_create(
    conn: &Connection,
    definition_value: &Value,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    let definition = match RoutineDefinition::from_legacy_json(definition_value)
        .and_then(RoutineDefinition::resolve_timezone_for_persistence)
    {
        Ok(definition) => definition,
        Err(error) => {
            return Ok(rejected(ErrorCode::ValidationFailed, error, None));
        }
    };
    if definition.status == super::definition::RoutineStatus::Disabled {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            "legacy create cannot create a disabled definition",
            None,
        ));
    }
    if let Some(current) = current_definition_state(conn, &definition.id)? {
        if current.tombstoned && current.authority_version == 0 {
            let next_revision = next_revision(current.revision)?;
            let definition_json = serde_json::to_string(&definition)
                .context("failed to serialize legacy routine definition")?;
            let definition_digest =
                super::contract::migration::definition_digest(&definition_json)?;
            let lifecycle_state =
                super::contract::migration::lifecycle_state(status_text(definition.status));
            let changed = conn
                .execute(
                    "UPDATE automation_definitions
                     SET name = ?2,
                         status = ?3,
                         definition_json = ?4,
                         definition_digest = ?5,
                         lifecycle_state = ?6,
                         revision = ?7,
                         tombstoned_at = NULL,
                         created_at = ?8,
                         updated_at = ?8
                     WHERE id = ?1
                       AND revision = ?9
                       AND tombstoned_at IS NOT NULL
                       AND authority_version = 0",
                    params![
                        definition.id,
                        definition.name,
                        status_text(definition.status),
                        definition_json,
                        definition_digest,
                        lifecycle_state,
                        sqlite_revision(next_revision)?,
                        adopted_at,
                        sqlite_revision(current.revision)?,
                    ],
                )
                .context("failed to revive legacy automation definition")?;
            anyhow::ensure!(
                changed == 1,
                "automation definition changed inside legacy revival transaction"
            );
            return Ok(committed(
                next_revision,
                json!({
                    "routine": definition,
                    "createdAt": adopted_at,
                }),
            ));
        }
        return Ok(if current.tombstoned {
            rejected(
                ErrorCode::GoneTombstoned,
                format!("routine `{}` is tombstoned", definition.id),
                Some(current.revision),
            )
        } else {
            revision_conflict(current.revision)
        });
    }
    let definition_json =
        serde_json::to_string(&definition).context("failed to serialize routine definition")?;
    let definition_digest = super::contract::migration::definition_digest(&definition_json)?;
    let lifecycle_state =
        super::contract::migration::lifecycle_state(status_text(definition.status));
    conn.execute(
        "INSERT INTO automation_definitions (
            id, name, status, definition_json, revision, definition_digest, lifecycle_state,
            tombstoned_at, authority_version, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, NULL, 0, ?7, ?7)",
        params![
            definition.id,
            definition.name,
            status_text(definition.status),
            definition_json,
            definition_digest,
            lifecycle_state,
            adopted_at,
        ],
    )
    .context("failed to insert legacy automation definition")?;
    Ok(committed(
        1,
        json!({
            "routine": definition,
            "createdAt": adopted_at,
        }),
    ))
}

#[doc(hidden)]
pub fn apply_legacy_revise(
    conn: &Connection,
    definition_value: &Value,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    let definition = match RoutineDefinition::from_legacy_json(definition_value)
        .and_then(RoutineDefinition::resolve_timezone_for_persistence)
    {
        Ok(definition) => definition,
        Err(error) => {
            return Ok(rejected(ErrorCode::ValidationFailed, error, None));
        }
    };
    let Some(current) = current_definition_state(conn, &definition.id)? else {
        return Ok(rejected(
            ErrorCode::NotFound,
            format!("no routine with id `{}`", definition.id),
            None,
        ));
    };
    if current.tombstoned {
        return Ok(rejected(
            ErrorCode::GoneTombstoned,
            format!("routine `{}` is tombstoned", definition.id),
            Some(current.revision),
        ));
    }
    if current.lifecycle_state == "disabled" {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            "legacy update cannot reactivate a disabled definition",
            Some(current.revision),
        ));
    }
    if definition.status == super::definition::RoutineStatus::Disabled {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            "legacy update cannot disable a definition",
            Some(current.revision),
        ));
    }
    if current.authority_version == 1 {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            format!(
                "routine `{}` is managed by the versioned authority API",
                definition.id
            ),
            Some(current.revision),
        ));
    }
    let next_revision = next_revision(current.revision)?;
    let definition_json =
        serde_json::to_string(&definition).context("failed to serialize routine definition")?;
    let definition_digest = super::contract::migration::definition_digest(&definition_json)?;
    let lifecycle_state =
        super::contract::migration::lifecycle_state(status_text(definition.status));
    let changed = conn
        .execute(
            "UPDATE automation_definitions
             SET name = ?2,
                 status = ?3,
                 definition_json = ?4,
                 definition_digest = ?5,
                 lifecycle_state = ?6,
                 revision = ?7,
                 updated_at = ?8
             WHERE id = ?1
               AND revision = ?9
               AND tombstoned_at IS NULL
               AND authority_version = 0",
            params![
                definition.id,
                definition.name,
                status_text(definition.status),
                definition_json,
                definition_digest,
                lifecycle_state,
                sqlite_revision(next_revision)?,
                adopted_at,
                sqlite_revision(current.revision)?,
            ],
        )
        .context("failed to revise legacy automation definition")?;
    anyhow::ensure!(
        changed == 1,
        "automation definition revision changed inside adoption transaction"
    );
    Ok(committed(
        next_revision,
        json!({
            "routine": definition,
            "updatedAt": adopted_at,
        }),
    ))
}

#[doc(hidden)]
pub fn apply_legacy_delete(
    conn: &Connection,
    automation_id: &str,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    let Some(current) = current_definition_state(conn, automation_id)? else {
        return Ok(committed_delete(false, automation_id, None));
    };
    if current.tombstoned || current.authority_version == 1 {
        return Ok(committed_delete(
            false,
            automation_id,
            Some(current.revision),
        ));
    }
    let next_revision = next_revision(current.revision)?;
    let changed = conn
        .execute(
            "UPDATE automation_definitions
             SET revision = ?2,
                 tombstoned_at = ?3,
                 updated_at = ?3
             WHERE id = ?1
               AND revision = ?4
               AND tombstoned_at IS NULL
               AND authority_version = 0",
            params![
                automation_id,
                sqlite_revision(next_revision)?,
                adopted_at,
                sqlite_revision(current.revision)?,
            ],
        )
        .context("failed to delete legacy automation definition")?;
    anyhow::ensure!(
        changed == 1,
        "automation definition changed inside legacy delete transaction"
    );
    Ok(committed_delete(true, automation_id, Some(next_revision)))
}

#[doc(hidden)]
pub fn apply_create(
    conn: &Connection,
    definition_value: &Value,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    let definition = match negotiate_definition(definition_value) {
        Ok(DefinitionNegotiation::Supported(definition)) => {
            match definition.resolve_timezone_for_persistence() {
                Ok(definition) => definition,
                Err(_) => {
                    return Ok(rejected(
                        ErrorCode::ValidationFailed,
                        DEFINITION_VALIDATION_FAILED_MESSAGE,
                        None,
                    ));
                }
            }
        }
        Ok(DefinitionNegotiation::Unsupported(unsupported)) => {
            return Ok(capability_unsupported(unsupported));
        }
        Err(_) => {
            return Ok(rejected(
                ErrorCode::ValidationFailed,
                DEFINITION_VALIDATION_FAILED_MESSAGE,
                None,
            ));
        }
    };
    if definition.status == super::definition::RoutineStatus::Disabled {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            "definition.create.v1 cannot create a disabled definition",
            None,
        ));
    }
    if let Some(current) = current_definition_state(conn, &definition.id)? {
        if current.tombstoned {
            return Ok(rejected(
                ErrorCode::GoneTombstoned,
                format!("routine `{}` is tombstoned", definition.id),
                Some(current.revision),
            ));
        }
        return Ok(revision_conflict(current.revision));
    }
    let definition_json =
        serde_json::to_string(&definition).context("failed to serialize routine definition")?;
    let definition_digest = super::contract::migration::definition_digest(&definition_json)?;
    let lifecycle_state =
        super::contract::migration::lifecycle_state(status_text(definition.status));
    conn.execute(
        "INSERT INTO automation_definitions (
            id, name, status, definition_json, revision, definition_digest, lifecycle_state,
            tombstoned_at, authority_version, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, NULL, 1, ?7, ?7)",
        params![
            definition.id,
            definition.name,
            status_text(definition.status),
            definition_json,
            definition_digest,
            lifecycle_state,
            adopted_at,
        ],
    )
    .context("failed to insert adopted automation definition")?;
    Ok(committed(
        1,
        json!({
            "routine": definition,
            "revision": 1,
        }),
    ))
}

fn rich_refusal(refusal: super::rich_definition::Refusal) -> DefinitionCommandResponse {
    use super::rich_definition::Refusal;
    match refusal {
        Refusal::Invalid(message) => rejected(ErrorCode::ValidationFailed, message, None),
        Refusal::Unsupported { variant, reason } => {
            capability_unsupported(UnsupportedVariant { variant, reason })
        }
        Refusal::Transition(message) => rejected(ErrorCode::IllegalTransition, message, None),
    }
}

/// Stores the rich body beside a committed routine write and adds the
/// regenerated rich definition to the committed result.
#[doc(hidden)]
pub fn attach_rich_body(
    conn: &Connection,
    mut response: DefinitionCommandResponse,
    automation_id: &str,
    canonical: &str,
    lifecycle_state: &str,
) -> Result<DefinitionCommandResponse> {
    if response.outcome != DefinitionCommandOutcome::Committed {
        return Ok(response);
    }
    let changed = conn
        .execute(
            "UPDATE automation_definitions
             SET rich_definition_json = ?2, lifecycle_state = ?3
             WHERE id = ?1 AND tombstoned_at IS NULL",
            params![automation_id, canonical, lifecycle_state],
        )
        .context("failed to store rich automation definition")?;
    anyhow::ensure!(changed == 1, "rich automation definition row disappeared");
    if let (Some(result), Some(view)) = (
        response.result.as_mut(),
        super::rich_definition::current_view(conn, automation_id)?,
    ) {
        result["definition"] = view;
    }
    Ok(response)
}

/// `definition.create.v1` with a rich body: new definitions start in
/// `draft` at revision 1 and run nothing until activated.
#[doc(hidden)]
pub fn apply_rich_create(
    conn: &Connection,
    definition: &Value,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    let projection = match super::rich_definition::project(definition) {
        Ok(projection) => projection,
        Err(refusal) => return Ok(rich_refusal(refusal)),
    };
    if projection.revision != 1 {
        return Ok(rejected(
            ErrorCode::ValidationFailed,
            "a created definition must be revision 1",
            None,
        ));
    }
    if projection.lifecycle_state != "draft" {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            "new definitions start in draft; activate is a separate command",
            None,
        ));
    }
    let response = apply_create(conn, &projection.routine, adopted_at)?;
    attach_rich_body(
        conn,
        response,
        &projection.automation_id,
        &projection.canonical,
        "draft",
    )
}

/// `definition.revise.v1` with a rich body: the full next revision, whose
/// lifecycle state must be the one a revise can lawfully leave.
#[doc(hidden)]
pub fn apply_rich_revise(
    conn: &Connection,
    definition: &Value,
    expected_revision: Option<u64>,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    let projection = match super::rich_definition::project(definition) {
        Ok(projection) => projection,
        Err(refusal) => return Ok(rich_refusal(refusal)),
    };
    if expected_revision.and_then(|expected| expected.checked_add(1)) != Some(projection.revision) {
        return Ok(rejected(
            ErrorCode::ValidationFailed,
            "a revised definition's revision must be expectedRevision + 1",
            None,
        ));
    }
    if let Some(current) = current_definition_state(conn, &projection.automation_id)? {
        // `state-machines.json`: draft and invalid revise only to paused;
        // otherwise a revise keeps the state, since activation and pausing are
        // their own commands.
        let lawful = match current.lifecycle_state.as_str() {
            "draft" | "invalid" | "paused" => "paused",
            "active" => "active",
            _ => projection.lifecycle_state.as_str(),
        };
        if !current.tombstoned && projection.lifecycle_state != lawful {
            return Ok(rejected(
                ErrorCode::IllegalTransition,
                format!(
                    "revising a {} definition must write lifecycleState `{lawful}`",
                    current.lifecycle_state
                ),
                Some(current.revision),
            ));
        }
    }
    let lifecycle_state = projection.lifecycle_state.clone();
    let response = apply_revise(conn, &projection.routine, expected_revision, adopted_at)?;
    attach_rich_body(
        conn,
        response,
        &projection.automation_id,
        &projection.canonical,
        &lifecycle_state,
    )
}

#[doc(hidden)]
pub fn apply_revise(
    conn: &Connection,
    definition_value: &Value,
    expected_revision: Option<u64>,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    let definition = match negotiate_definition(definition_value) {
        Ok(DefinitionNegotiation::Supported(definition)) => {
            match definition.resolve_timezone_for_persistence() {
                Ok(definition) => definition,
                Err(_) => {
                    return Ok(rejected(
                        ErrorCode::ValidationFailed,
                        DEFINITION_VALIDATION_FAILED_MESSAGE,
                        None,
                    ));
                }
            }
        }
        Ok(DefinitionNegotiation::Unsupported(unsupported)) => {
            return Ok(capability_unsupported(unsupported));
        }
        Err(_) => {
            return Ok(rejected(
                ErrorCode::ValidationFailed,
                DEFINITION_VALIDATION_FAILED_MESSAGE,
                None,
            ));
        }
    };
    let Some(current) = current_definition_state(conn, &definition.id)? else {
        return Ok(rejected(
            ErrorCode::NotFound,
            format!("no routine with id `{}`", definition.id),
            None,
        ));
    };
    if current.tombstoned {
        return Ok(rejected(
            ErrorCode::GoneTombstoned,
            format!("routine `{}` is tombstoned", definition.id),
            Some(current.revision),
        ));
    }
    if expected_revision.is_some_and(|expected| current.revision != expected) {
        return Ok(revision_conflict(current.revision));
    }
    if current.lifecycle_state == "disabled" {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            "disabled definitions must use an explicit lifecycle transition",
            Some(current.revision),
        ));
    }
    if definition.status == super::definition::RoutineStatus::Disabled {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            "definition.revise.v1 cannot disable a definition",
            Some(current.revision),
        ));
    }
    // `state-machines.json`: a revise takes draft and invalid definitions only
    // to `paused`; activation is a separate transition.
    if matches!(current.lifecycle_state.as_str(), "draft" | "invalid")
        && definition.status != super::definition::RoutineStatus::Paused
    {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            format!(
                "a {} definition can only be revised to PAUSED",
                current.lifecycle_state
            ),
            Some(current.revision),
        ));
    }
    let next_revision = next_revision(current.revision)?;
    let next_revision_sql = sqlite_revision(next_revision)?;
    let current_revision_sql = sqlite_revision(current.revision)?;
    let definition_json =
        serde_json::to_string(&definition).context("failed to serialize routine definition")?;
    let definition_digest = super::contract::migration::definition_digest(&definition_json)?;
    let lifecycle_state =
        super::contract::migration::lifecycle_state(status_text(definition.status));
    let changed = conn
        .execute(
            "UPDATE automation_definitions
             SET name = ?2,
                 status = ?3,
                 definition_json = ?4,
                 definition_digest = ?5,
                 lifecycle_state = ?6,
                 revision = ?7,
                 authority_version = 1,
                 updated_at = ?8,
                 rich_definition_json = NULL
             WHERE id = ?1 AND revision = ?9",
            params![
                definition.id,
                definition.name,
                status_text(definition.status),
                definition_json,
                definition_digest,
                lifecycle_state,
                next_revision_sql,
                adopted_at,
                current_revision_sql,
            ],
        )
        .context("failed to revise adopted automation definition")?;
    anyhow::ensure!(
        changed == 1,
        "automation definition revision changed inside adoption transaction"
    );
    Ok(committed(
        next_revision,
        json!({
            "routine": definition,
            "revision": next_revision,
        }),
    ))
}

#[doc(hidden)]
pub fn apply_disable(
    conn: &Connection,
    automation_id: &str,
    expected_revision: Option<u64>,
    reason: Option<&str>,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    let Some(current) = current_definition_state(conn, automation_id)? else {
        return Ok(rejected(
            ErrorCode::NotFound,
            format!("no routine with id `{automation_id}`"),
            None,
        ));
    };
    if current.tombstoned {
        return Ok(rejected(
            ErrorCode::GoneTombstoned,
            format!("routine `{automation_id}` is tombstoned"),
            Some(current.revision),
        ));
    }
    if expected_revision.is_some_and(|expected| current.revision != expected) {
        return Ok(revision_conflict(current.revision));
    }
    if current.lifecycle_state == "disabled" {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            "automation definition is already disabled",
            Some(current.revision),
        ));
    }
    let record = super::store::get_definition(conn, automation_id)?
        .with_context(|| format!("automation definition `{automation_id}` disappeared"))?;
    let mut definition: RoutineDefinition = serde_json::from_str(&record.definition_json)
        .context("failed to parse automation definition for disable")?;
    definition.status = super::definition::RoutineStatus::Disabled;
    let definition_json =
        serde_json::to_string(&definition).context("failed to serialize disabled definition")?;
    let definition_digest = super::contract::migration::definition_digest(&definition_json)?;
    let next_revision = next_revision(current.revision)?;
    let changed = conn
        .execute(
            "UPDATE automation_definitions
             SET status = 'DISABLED',
                 definition_json = ?3,
                 definition_digest = ?4,
                 lifecycle_state = 'disabled',
                 revision = ?5,
                 authority_version = 1,
                 updated_at = ?6
             WHERE id = ?1 AND revision = ?2 AND tombstoned_at IS NULL",
            params![
                automation_id,
                sqlite_revision(current.revision)?,
                definition_json,
                definition_digest,
                sqlite_revision(next_revision)?,
                adopted_at,
            ],
        )
        .context("failed to disable adopted automation definition")?;
    anyhow::ensure!(
        changed == 1,
        "automation definition revision changed inside disable transaction"
    );
    Ok(committed(
        next_revision,
        json!({
            "disabled": true,
            "id": automation_id,
            "revision": next_revision,
            "reason": reason,
        }),
    ))
}

#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
pub enum StatusTransition {
    Activate,
    Pause,
}

impl StatusTransition {
    #[doc(hidden)]
    pub fn command(self) -> &'static str {
        match self {
            Self::Activate => "definition.activate.v1",
            Self::Pause => "definition.pause.v1",
        }
    }

    /// The only lifecycle state each transition leaves, per `definition.v1`.
    #[doc(hidden)]
    pub fn required_state(self) -> &'static str {
        match self {
            Self::Activate => "paused",
            Self::Pause => "active",
        }
    }

    #[doc(hidden)]
    pub fn target(self) -> super::definition::RoutineStatus {
        match self {
            Self::Activate => super::definition::RoutineStatus::Active,
            Self::Pause => super::definition::RoutineStatus::Paused,
        }
    }
}

/// `paused -> active` or `active -> paused`, as a new revision of the stored
/// body with only its status changed. Disabled, draft and invalid
/// definitions are refused: re-enabling and repair are separate transitions.
#[doc(hidden)]
pub fn apply_status_transition(
    conn: &Connection,
    automation_id: &str,
    expected_revision: Option<u64>,
    reason: Option<&str>,
    transition: StatusTransition,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    let Some(current) = current_definition_state(conn, automation_id)? else {
        return Ok(rejected(
            ErrorCode::NotFound,
            format!("no routine with id `{automation_id}`"),
            None,
        ));
    };
    if current.tombstoned {
        return Ok(rejected(
            ErrorCode::GoneTombstoned,
            format!("routine `{automation_id}` is tombstoned"),
            Some(current.revision),
        ));
    }
    if expected_revision.is_some_and(|expected| current.revision != expected) {
        return Ok(revision_conflict(current.revision));
    }
    if current.lifecycle_state != transition.required_state() {
        return Ok(rejected(
            ErrorCode::IllegalTransition,
            format!(
                "{} requires a {} definition; this one is {}",
                transition.command(),
                transition.required_state(),
                current.lifecycle_state
            ),
            Some(current.revision),
        ));
    }
    let record = super::store::get_definition(conn, automation_id)?
        .with_context(|| format!("automation definition `{automation_id}` disappeared"))?;
    let mut body: Value = serde_json::from_str(&record.definition_json)
        .context("failed to parse automation definition for a status transition")?;
    body["status"] = json!(status_text(transition.target()));
    // Activation re-validates the stored body exactly as a revise to ACTIVE
    // would, so a body that became unsupported cannot be switched on.
    let definition = match negotiate_definition(&body) {
        Ok(DefinitionNegotiation::Supported(definition)) => *definition,
        Ok(DefinitionNegotiation::Unsupported(unsupported)) => {
            return Ok(capability_unsupported(unsupported));
        }
        Err(_) => {
            return Ok(rejected(
                ErrorCode::ValidationFailed,
                DEFINITION_VALIDATION_FAILED_MESSAGE,
                Some(current.revision),
            ));
        }
    };
    let status = status_text(definition.status);
    let definition_json = serde_json::to_string(&definition)
        .context("failed to serialize automation definition for a status transition")?;
    let definition_digest = super::contract::migration::definition_digest(&definition_json)?;
    let next_revision = next_revision(current.revision)?;
    let changed = conn
        .execute(
            "UPDATE automation_definitions
             SET status = ?3,
                 definition_json = ?4,
                 definition_digest = ?5,
                 lifecycle_state = ?6,
                 revision = ?7,
                 authority_version = 1,
                 updated_at = ?8
             WHERE id = ?1 AND revision = ?2 AND tombstoned_at IS NULL",
            params![
                automation_id,
                sqlite_revision(current.revision)?,
                status,
                definition_json,
                definition_digest,
                super::contract::migration::lifecycle_state(status),
                sqlite_revision(next_revision)?,
                adopted_at,
            ],
        )
        .context("failed to apply automation definition status transition")?;
    anyhow::ensure!(
        changed == 1,
        "automation definition revision changed inside status transition"
    );
    Ok(committed(
        next_revision,
        json!({
            "id": automation_id,
            "status": status,
            "revision": next_revision,
            "reason": reason,
        }),
    ))
}

#[doc(hidden)]
pub fn apply_delete(
    conn: &Connection,
    automation_id: &str,
    expected_revision: Option<u64>,
    adopted_at: &str,
) -> Result<DefinitionCommandResponse> {
    let Some(current) = current_definition_state(conn, automation_id)? else {
        return Ok(rejected(
            ErrorCode::NotFound,
            format!("no routine with id `{automation_id}`"),
            None,
        ));
    };
    if current.tombstoned {
        return Ok(rejected(
            ErrorCode::GoneTombstoned,
            format!("routine `{automation_id}` is tombstoned"),
            Some(current.revision),
        ));
    }
    if expected_revision.is_some_and(|expected| current.revision != expected) {
        return Ok(revision_conflict(current.revision));
    }
    let next_revision = next_revision(current.revision)?;
    let current_revision_sql = sqlite_revision(current.revision)?;
    let changed = conn
        .execute(
            "UPDATE automation_definitions
             SET revision = ?3,
                 tombstoned_at = ?4,
                 authority_version = 1,
                 updated_at = ?4
             WHERE id = ?1 AND revision = ?2 AND tombstoned_at IS NULL",
            params![
                automation_id,
                current_revision_sql,
                sqlite_revision(next_revision)?,
                adopted_at,
            ],
        )
        .context("failed to delete adopted automation definition")?;
    anyhow::ensure!(
        changed == 1,
        "automation definition revision changed inside adoption transaction"
    );
    Ok(committed(
        next_revision,
        json!({
            "deleted": true,
            "id": automation_id,
            "revision": next_revision,
        }),
    ))
}

#[doc(hidden)]
pub fn current_definition_state(
    conn: &Connection,
    automation_id: &str,
) -> Result<Option<DefinitionState>> {
    let state = conn
        .query_row(
            // A mission's internal definition is not a routine: no definition
            // command may revise, activate or tombstone it.
            "SELECT revision, tombstoned_at IS NOT NULL, authority_version, lifecycle_state
             FROM automation_definitions
             WHERE id = ?1
               AND NOT EXISTS (SELECT 1 FROM automation_missions WHERE automation_id = ?1)",
            [automation_id],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, u8>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .context("failed to load automation definition state")?;
    state
        .map(
            |(revision, tombstoned, authority_version, lifecycle_state)| {
                Ok(DefinitionState {
                    revision: u64::try_from(revision)
                        .context("automation definition revision must be non-negative")?,
                    tombstoned,
                    authority_version,
                    lifecycle_state,
                })
            },
        )
        .transpose()
}

#[doc(hidden)]
pub fn committed(revision: u64, result: Value) -> DefinitionCommandResponse {
    DefinitionCommandResponse {
        outcome: DefinitionCommandOutcome::Committed,
        revision: Some(revision),
        result: Some(result),
        error: None,
        replay_first_committed_at: None,
        event_ref: None,
        mutation_committed: true,
    }
}

#[doc(hidden)]
pub fn committed_delete(
    deleted: bool,
    automation_id: &str,
    revision: Option<u64>,
) -> DefinitionCommandResponse {
    DefinitionCommandResponse {
        outcome: DefinitionCommandOutcome::Committed,
        revision,
        result: Some(json!({
            "deleted": deleted,
            "id": automation_id,
        })),
        error: None,
        replay_first_committed_at: None,
        event_ref: None,
        mutation_committed: deleted,
    }
}

#[doc(hidden)]
pub fn rejected(
    code: ErrorCode,
    message: impl Into<String>,
    revision: Option<u64>,
) -> DefinitionCommandResponse {
    let mut error = protocol_error(code, message);
    if let Some(revision) = revision {
        error = error.with_current_revision(
            PositiveInteger::new(revision)
                .expect("stored automation revisions are positive safe integers"),
        );
    }
    DefinitionCommandResponse {
        outcome: DefinitionCommandOutcome::Rejected,
        revision,
        result: None,
        error: Some(error),
        replay_first_committed_at: None,
        event_ref: None,
        mutation_committed: false,
    }
}

#[doc(hidden)]
pub fn capability_unsupported(unsupported: UnsupportedVariant) -> DefinitionCommandResponse {
    let error = ErrorEnvelope::try_new(
        ErrorCode::CapabilityUnsupported,
        "automation definition uses a variant not supported by the negotiated contract profile",
        false,
    )
    .expect("static unsupported-capability message is valid")
    .with_details(BTreeMap::from([
        (
            "contractProfile".to_owned(),
            Value::String(capability_profile().contract_profile.clone()),
        ),
        ("reason".to_owned(), Value::String(unsupported.reason)),
        ("variant".to_owned(), Value::String(unsupported.variant)),
    ]));
    DefinitionCommandResponse {
        outcome: DefinitionCommandOutcome::Rejected,
        revision: None,
        result: None,
        error: Some(error),
        replay_first_committed_at: None,
        event_ref: None,
        mutation_committed: false,
    }
}

#[doc(hidden)]
pub fn protocol_error(code: ErrorCode, message: impl Into<String>) -> ErrorEnvelope {
    let message = message.into();
    let bounded = if message.is_empty() {
        "automation command failed".to_owned()
    } else {
        message.chars().take(1_000).collect()
    };
    ErrorEnvelope::try_new(code, bounded, false)
        .expect("bounded non-empty automation error message is valid")
}

#[doc(hidden)]
pub fn revision_conflict(current_revision: u64) -> DefinitionCommandResponse {
    rejected(
        ErrorCode::RevisionConflict,
        "automation definition revision does not match expectedRevision",
        Some(current_revision),
    )
}

#[doc(hidden)]
pub fn status_text(status: super::definition::RoutineStatus) -> &'static str {
    match status {
        super::definition::RoutineStatus::Active => "ACTIVE",
        super::definition::RoutineStatus::Paused => "PAUSED",
        super::definition::RoutineStatus::Disabled => "DISABLED",
    }
}

#[doc(hidden)]
pub fn sqlite_revision(revision: u64) -> Result<i64> {
    i64::try_from(revision).context("automation definition revision exceeds SQLite integer range")
}

#[doc(hidden)]
pub fn next_revision(current_revision: u64) -> Result<u64> {
    current_revision
        .checked_add(1)
        .filter(|revision| *revision <= 9_007_199_254_740_991)
        .context("automation definition revision overflow")
}
