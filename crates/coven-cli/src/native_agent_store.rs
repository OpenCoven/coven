//! Daemon-owned SQLite persistence for native `coven-agents` conversations.
//!
//! Conversation history is stored in `<COVEN_HOME>/coven.sqlite3`, strictly
//! separate from the durable invocation journal (`FileInvocationJournal`).
//! Every read validates schema version, immutable conversation bindings
//! (`familiar_id`, `project_id`, `runtime_id`), expected optimistic revision,
//! contiguous sequence order, and canonical `RunItem` decoding. Every append
//! re-checks those same invariants and advances the revision by exactly one
//! inside a single durable SQLite write transaction.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use coven_agents::{BoxError, RunItem, SessionStore};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::timestamp::{Rfc3339, UtcTime};

pub(crate) const NATIVE_AGENT_CONVERSATION_SCHEMA_VERSION: i64 = 1;

pub(crate) const NATIVE_AGENT_CONVERSATIONS_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS native_agent_conversations (
    conversation_id TEXT PRIMARY KEY NOT NULL CHECK (length(conversation_id) > 0),
    familiar_id TEXT NOT NULL CHECK (length(familiar_id) > 0),
    project_id TEXT NOT NULL CHECK (length(project_id) > 0),
    runtime_id TEXT NOT NULL CHECK (length(runtime_id) > 0),
    schema_version INTEGER NOT NULL CHECK (schema_version >= 1),
    revision INTEGER NOT NULL CHECK (revision >= 0),
    last_run_id TEXT NOT NULL CHECK (length(last_run_id) > 0),
    last_invocation_id TEXT NOT NULL CHECK (length(last_invocation_id) > 0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS native_agent_conversation_items (
    conversation_id TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK (seq >= 0),
    schema_version INTEGER NOT NULL CHECK (schema_version >= 1),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    run_id TEXT NOT NULL CHECK (length(run_id) > 0),
    invocation_id TEXT NOT NULL CHECK (length(invocation_id) > 0),
    item_json TEXT NOT NULL CHECK (length(item_json) > 0),
    created_at TEXT NOT NULL,
    PRIMARY KEY (conversation_id, seq),
    FOREIGN KEY (conversation_id) REFERENCES native_agent_conversations(conversation_id) ON DELETE RESTRICT
);

CREATE INDEX IF NOT EXISTS idx_native_agent_conversation_items_conv_rev
    ON native_agent_conversation_items(conversation_id, revision, seq);
";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ConversationBinding {
    pub(crate) familiar_id: String,
    pub(crate) project_id: String,
    pub(crate) runtime_id: String,
}

impl ConversationBinding {
    pub(crate) fn validate(&self) -> Result<(), NativeAgentStoreError> {
        validate_non_empty_field("familiar_id", &self.familiar_id)?;
        validate_non_empty_field("project_id", &self.project_id)?;
        validate_non_empty_field("runtime_id", &self.runtime_id)?;
        Ok(())
    }

    pub(crate) fn check_matches(
        &self,
        conversation_id: &str,
        stored: &Self,
    ) -> Result<(), NativeAgentStoreError> {
        if stored.familiar_id != self.familiar_id {
            return Err(NativeAgentStoreError::BindingMismatch {
                conversation_id: conversation_id.to_owned(),
                field: "familiar_id",
                expected: stored.familiar_id.clone(),
                actual: self.familiar_id.clone(),
            });
        }
        if stored.project_id != self.project_id {
            return Err(NativeAgentStoreError::BindingMismatch {
                conversation_id: conversation_id.to_owned(),
                field: "project_id",
                expected: stored.project_id.clone(),
                actual: self.project_id.clone(),
            });
        }
        if stored.runtime_id != self.runtime_id {
            return Err(NativeAgentStoreError::BindingMismatch {
                conversation_id: conversation_id.to_owned(),
                field: "runtime_id",
                expected: stored.runtime_id.clone(),
                actual: self.runtime_id.clone(),
            });
        }
        Ok(())
    }

    /// Deterministic short hex digest binding this conversation tuple plus
    /// turn correlation (`run_id`, `expected_revision`) into a valid
    /// `coven_agents::AgentRevision` (`v1-<32-hex>`).
    pub(crate) fn invocation_revision_tag(&self, run_id: &str, expected_revision: u64) -> String {
        let payload = serde_json::json!({
            "contract": "coven.native-agent-turn-binding.v1",
            "familiar_id": self.familiar_id,
            "project_id": self.project_id,
            "runtime_id": self.runtime_id,
            "run_id": run_id,
            "expected_revision": expected_revision,
        });
        let bytes = serde_json::to_vec(&payload).expect("binding digest payload serializes");
        let digest = Sha256::digest(&bytes);
        let mut hex = String::with_capacity(35);
        hex.push_str("v1-");
        for byte in &digest[..16] {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConversationMetadata {
    pub(crate) conversation_id: String,
    pub(crate) familiar_id: String,
    pub(crate) project_id: String,
    pub(crate) runtime_id: String,
    pub(crate) schema_version: i64,
    pub(crate) revision: u64,
    pub(crate) last_run_id: String,
    pub(crate) last_invocation_id: String,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
}

impl ConversationMetadata {
    pub(crate) fn binding(&self) -> ConversationBinding {
        ConversationBinding {
            familiar_id: self.familiar_id.clone(),
            project_id: self.project_id.clone(),
            runtime_id: self.runtime_id.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredConversationItem {
    pub(crate) seq: u64,
    pub(crate) schema_version: i64,
    pub(crate) revision: u64,
    pub(crate) run_id: String,
    pub(crate) invocation_id: String,
    pub(crate) item: RunItem,
    pub(crate) created_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LoadedConversation {
    pub(crate) metadata: Option<ConversationMetadata>,
    pub(crate) revision: u64,
    pub(crate) items: Vec<RunItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NativeAgentStoreError {
    InvalidInput {
        field: &'static str,
        reason: &'static str,
    },
    StaleRevision {
        conversation_id: String,
        expected: u64,
        actual: u64,
    },
    BindingMismatch {
        conversation_id: String,
        field: &'static str,
        expected: String,
        actual: String,
    },
    UnsupportedSchemaVersion {
        conversation_id: String,
        found: i64,
        supported: i64,
    },
    MalformedRunItem {
        conversation_id: String,
        seq: i64,
        detail: String,
    },
    SequenceIntegrity {
        conversation_id: String,
        expected_seq: i64,
        actual_seq: i64,
    },
    Database {
        operation: &'static str,
        detail: String,
    },
}

impl NativeAgentStoreError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput { .. } => "invalid_request",
            Self::StaleRevision { .. } => "stale_revision",
            Self::BindingMismatch { .. } => "binding_mismatch",
            Self::UnsupportedSchemaVersion { .. } => "unsupported_schema_version",
            Self::MalformedRunItem { .. } => "malformed_run_item",
            Self::SequenceIntegrity { .. } => "corrupt_conversation_sequence",
            Self::Database { .. } => "conversation_store_failed",
        }
    }
}

impl fmt::Display for NativeAgentStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput { field, reason } => {
                write!(formatter, "invalid native-agent field `{field}`: {reason}")
            }
            Self::StaleRevision {
                conversation_id,
                expected,
                actual,
            } => write!(
                formatter,
                "stale revision for conversation `{conversation_id}`: expected {expected}, actual {actual}"
            ),
            Self::BindingMismatch {
                conversation_id,
                field,
                expected,
                actual,
            } => write!(
                formatter,
                "binding mismatch on `{field}` for conversation `{conversation_id}`: expected `{expected}`, got `{actual}`"
            ),
            Self::UnsupportedSchemaVersion {
                conversation_id,
                found,
                supported,
            } => write!(
                formatter,
                "unsupported schema version {found} for conversation `{conversation_id}` (supported: {supported})"
            ),
            Self::MalformedRunItem {
                conversation_id,
                seq,
                detail,
            } => write!(
                formatter,
                "malformed stored RunItem at seq {seq} for conversation `{conversation_id}`: {detail}"
            ),
            Self::SequenceIntegrity {
                conversation_id,
                expected_seq,
                actual_seq,
            } => write!(
                formatter,
                "sequence integrity error for conversation `{conversation_id}`: expected seq {expected_seq}, found {actual_seq}"
            ),
            Self::Database { operation, detail } => {
                write!(formatter, "native-agent store {operation} failed: {detail}")
            }
        }
    }
}

impl std::error::Error for NativeAgentStoreError {}

pub(crate) fn validate_non_empty_field(
    field: &'static str,
    value: &str,
) -> Result<(), NativeAgentStoreError> {
    if value.trim().is_empty() {
        return Err(NativeAgentStoreError::InvalidInput {
            field,
            reason: "must not be empty",
        });
    }
    if value.chars().any(char::is_control) {
        return Err(NativeAgentStoreError::InvalidInput {
            field,
            reason: "must not contain control characters",
        });
    }
    Ok(())
}

pub(crate) fn validate_schema_version(
    conversation_id: &str,
    found: i64,
) -> Result<(), NativeAgentStoreError> {
    if found != NATIVE_AGENT_CONVERSATION_SCHEMA_VERSION {
        return Err(NativeAgentStoreError::UnsupportedSchemaVersion {
            conversation_id: conversation_id.to_owned(),
            found,
            supported: NATIVE_AGENT_CONVERSATION_SCHEMA_VERSION,
        });
    }
    Ok(())
}

pub(crate) fn serialize_run_item(
    conversation_id: &str,
    seq: i64,
    item: &RunItem,
) -> Result<String, NativeAgentStoreError> {
    serde_json::to_string(item).map_err(|error| NativeAgentStoreError::MalformedRunItem {
        conversation_id: conversation_id.to_owned(),
        seq,
        detail: error.to_string(),
    })
}

pub(crate) fn deserialize_run_item(
    conversation_id: &str,
    seq: i64,
    raw_json: &str,
) -> Result<RunItem, NativeAgentStoreError> {
    serde_json::from_str::<RunItem>(raw_json).map_err(|error| {
        NativeAgentStoreError::MalformedRunItem {
            conversation_id: conversation_id.to_owned(),
            seq,
            detail: error.to_string(),
        }
    })
}

fn db_error(operation: &'static str, error: impl fmt::Display) -> NativeAgentStoreError {
    NativeAgentStoreError::Database {
        operation,
        detail: error.to_string(),
    }
}

fn i64_to_u64(
    operation: &'static str,
    field: &'static str,
    value: i64,
) -> Result<u64, NativeAgentStoreError> {
    u64::try_from(value).map_err(|_| NativeAgentStoreError::Database {
        operation,
        detail: format!("negative integer {value} stored in `{field}`"),
    })
}

fn load_metadata_row(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<ConversationMetadata>, NativeAgentStoreError> {
    let row = conn
        .query_row(
            "SELECT
                conversation_id,
                familiar_id,
                project_id,
                runtime_id,
                schema_version,
                revision,
                last_run_id,
                last_invocation_id,
                created_at,
                updated_at
             FROM native_agent_conversations
             WHERE conversation_id = ?1",
            [conversation_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                ))
            },
        )
        .optional()
        .map_err(|error| db_error("load_metadata", error))?;
    let Some((
        conversation_id,
        familiar_id,
        project_id,
        runtime_id,
        schema_version,
        revision_raw,
        last_run_id,
        last_invocation_id,
        created_at,
        updated_at,
    )) = row
    else {
        return Ok(None);
    };
    let revision = i64_to_u64("load_metadata", "revision", revision_raw)?;
    Ok(Some(ConversationMetadata {
        conversation_id,
        familiar_id,
        project_id,
        runtime_id,
        schema_version,
        revision,
        last_run_id,
        last_invocation_id,
        created_at,
        updated_at,
    }))
}

fn load_stored_items(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Vec<StoredConversationItem>, NativeAgentStoreError> {
    let mut statement = conn
        .prepare(
            "SELECT seq, schema_version, revision, run_id, invocation_id, item_json, created_at
             FROM native_agent_conversation_items
             WHERE conversation_id = ?1
             ORDER BY seq ASC",
        )
        .map_err(|error| db_error("load_items", error))?;
    let rows = statement
        .query_map([conversation_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|error| db_error("load_items", error))?;

    let mut items = Vec::new();
    for (index, row) in rows.enumerate() {
        let (seq_raw, schema_version, revision_raw, run_id, invocation_id, item_json, created_at) =
            row.map_err(|error| db_error("load_items", error))?;
        let expected_seq =
            i64::try_from(index).map_err(|_| db_error("load_items", "seq overflow"))?;
        if seq_raw != expected_seq {
            return Err(NativeAgentStoreError::SequenceIntegrity {
                conversation_id: conversation_id.to_owned(),
                expected_seq,
                actual_seq: seq_raw,
            });
        }
        validate_schema_version(conversation_id, schema_version)?;
        let item = deserialize_run_item(conversation_id, seq_raw, &item_json)?;
        let seq = i64_to_u64("load_items", "seq", seq_raw)?;
        let revision = i64_to_u64("load_items", "revision", revision_raw)?;
        items.push(StoredConversationItem {
            seq,
            schema_version,
            revision,
            run_id,
            invocation_id,
            item,
            created_at,
        });
    }
    Ok(items)
}

/// Validates conversation binding, schema version, and expected revision, then
/// loads all canonical ordered `RunItem` values without mutating storage.
pub(crate) fn load_conversation(
    conn: &Connection,
    conversation_id: &str,
    binding: &ConversationBinding,
    expected_revision: u64,
) -> Result<LoadedConversation, NativeAgentStoreError> {
    validate_non_empty_field("conversation_id", conversation_id)?;
    binding.validate()?;

    let Some(metadata) = load_metadata_row(conn, conversation_id)? else {
        if expected_revision != 0 {
            return Err(NativeAgentStoreError::StaleRevision {
                conversation_id: conversation_id.to_owned(),
                expected: expected_revision,
                actual: 0,
            });
        }
        return Ok(LoadedConversation {
            metadata: None,
            revision: 0,
            items: Vec::new(),
        });
    };

    validate_schema_version(conversation_id, metadata.schema_version)?;
    binding.check_matches(conversation_id, &metadata.binding())?;
    if metadata.revision != expected_revision {
        return Err(NativeAgentStoreError::StaleRevision {
            conversation_id: conversation_id.to_owned(),
            expected: expected_revision,
            actual: metadata.revision,
        });
    }

    let stored_items = load_stored_items(conn, conversation_id)?;
    let items = stored_items.into_iter().map(|entry| entry.item).collect();
    let revision = metadata.revision;
    Ok(LoadedConversation {
        metadata: Some(metadata),
        revision,
        items,
    })
}

/// Read-only inspection of a persisted conversation and all stored items,
/// still failing closed on unsupported schema version or malformed `RunItem`s.
pub(crate) fn inspect_conversation(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<(ConversationMetadata, Vec<StoredConversationItem>)>, NativeAgentStoreError> {
    validate_non_empty_field("conversation_id", conversation_id)?;
    let Some(metadata) = load_metadata_row(conn, conversation_id)? else {
        return Ok(None);
    };
    validate_schema_version(conversation_id, metadata.schema_version)?;
    let items = load_stored_items(conn, conversation_id)?;
    Ok(Some((metadata, items)))
}

/// Atomically validates schema version, immutable binding, expected revision,
/// and sequence contiguity, inserts every structured `RunItem`, and advances
/// the conversation revision by exactly one inside a single durable SQLite
/// write transaction. Any validation or persistence error rolls back all writes.
pub(crate) fn append_conversation_items(
    conn: &Connection,
    conversation_id: &str,
    binding: &ConversationBinding,
    expected_revision: u64,
    run_id: &str,
    invocation_id: &str,
    items: &[RunItem],
) -> Result<ConversationMetadata, NativeAgentStoreError> {
    validate_non_empty_field("conversation_id", conversation_id)?;
    binding.validate()?;
    validate_non_empty_field("run_id", run_id)?;
    validate_non_empty_field("invocation_id", invocation_id)?;
    if items.is_empty() {
        return Err(NativeAgentStoreError::InvalidInput {
            field: "items",
            reason: "must contain at least one RunItem",
        });
    }

    let encoded_items = items
        .iter()
        .enumerate()
        .map(|(offset, item)| {
            let seq = i64::try_from(offset)
                .map_err(|_| db_error("append_conversation_items", "item offset overflow"))?;
            serialize_run_item(conversation_id, seq, item)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let now = UtcTime::now().millis_z();
    let result = crate::store::durable_transaction(conn, || {
        let existing = load_metadata_row(conn, conversation_id).map_err(anyhow::Error::new)?;
        let (next_seq, new_revision, created_at) = match existing {
            None => {
                if expected_revision != 0 {
                    return Err(anyhow::Error::new(NativeAgentStoreError::StaleRevision {
                        conversation_id: conversation_id.to_owned(),
                        expected: expected_revision,
                        actual: 0,
                    }));
                }
                conn.execute(
                    "INSERT INTO native_agent_conversations (
                        conversation_id,
                        familiar_id,
                        project_id,
                        runtime_id,
                        schema_version,
                        revision,
                        last_run_id,
                        last_invocation_id,
                        created_at,
                        updated_at
                    ) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, ?9)",
                    params![
                        conversation_id,
                        binding.familiar_id,
                        binding.project_id,
                        binding.runtime_id,
                        NATIVE_AGENT_CONVERSATION_SCHEMA_VERSION,
                        run_id,
                        invocation_id,
                        now,
                        now,
                    ],
                )
                .map_err(|error| anyhow::Error::new(db_error("insert_conversation", error)))?;
                (0_i64, 1_u64, now.clone())
            }
            Some(existing) => {
                validate_schema_version(conversation_id, existing.schema_version)
                    .map_err(anyhow::Error::new)?;
                binding
                    .check_matches(conversation_id, &existing.binding())
                    .map_err(anyhow::Error::new)?;
                if existing.revision != expected_revision {
                    return Err(anyhow::Error::new(NativeAgentStoreError::StaleRevision {
                        conversation_id: conversation_id.to_owned(),
                        expected: expected_revision,
                        actual: existing.revision,
                    }));
                }
                let (count, max_seq): (i64, i64) = conn
                    .query_row(
                        "SELECT COUNT(*), COALESCE(MAX(seq), -1)
                         FROM native_agent_conversation_items
                         WHERE conversation_id = ?1",
                        [conversation_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|error| anyhow::Error::new(db_error("count_items", error)))?;
                if count != max_seq + 1 {
                    return Err(anyhow::Error::new(
                        NativeAgentStoreError::SequenceIntegrity {
                            conversation_id: conversation_id.to_owned(),
                            expected_seq: count - 1,
                            actual_seq: max_seq,
                        },
                    ));
                }
                let new_revision = expected_revision.checked_add(1).ok_or_else(|| {
                    anyhow::Error::new(db_error("advance_revision", "revision overflow"))
                })?;
                let new_revision_i64 = i64::try_from(new_revision).map_err(|_| {
                    anyhow::Error::new(db_error("advance_revision", "revision exceeds SQLite i64"))
                })?;
                let expected_revision_i64 = i64::try_from(expected_revision).map_err(|_| {
                    anyhow::Error::new(db_error("advance_revision", "expected revision overflow"))
                })?;
                let updated = conn
                    .execute(
                        "UPDATE native_agent_conversations
                         SET revision = ?1,
                             last_run_id = ?2,
                             last_invocation_id = ?3,
                             updated_at = ?4
                         WHERE conversation_id = ?5
                           AND revision = ?6
                           AND familiar_id = ?7
                           AND project_id = ?8
                           AND runtime_id = ?9
                           AND schema_version = ?10",
                        params![
                            new_revision_i64,
                            run_id,
                            invocation_id,
                            now,
                            conversation_id,
                            expected_revision_i64,
                            binding.familiar_id,
                            binding.project_id,
                            binding.runtime_id,
                            NATIVE_AGENT_CONVERSATION_SCHEMA_VERSION,
                        ],
                    )
                    .map_err(|error| anyhow::Error::new(db_error("update_conversation", error)))?;
                if updated != 1 {
                    return Err(anyhow::Error::new(NativeAgentStoreError::StaleRevision {
                        conversation_id: conversation_id.to_owned(),
                        expected: expected_revision,
                        actual: existing.revision,
                    }));
                }
                (count, new_revision, existing.created_at)
            }
        };

        let new_revision_i64 = i64::try_from(new_revision).map_err(|_| {
            anyhow::Error::new(db_error("insert_items", "revision exceeds SQLite i64"))
        })?;
        for (offset, item_json) in encoded_items.iter().enumerate() {
            let offset_i64 = i64::try_from(offset)
                .map_err(|_| anyhow::Error::new(db_error("insert_items", "seq offset overflow")))?;
            let seq = next_seq
                .checked_add(offset_i64)
                .ok_or_else(|| anyhow::Error::new(db_error("insert_items", "seq overflow")))?;
            conn.execute(
                "INSERT INTO native_agent_conversation_items (
                    conversation_id,
                    seq,
                    schema_version,
                    revision,
                    run_id,
                    invocation_id,
                    item_json,
                    created_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    conversation_id,
                    seq,
                    NATIVE_AGENT_CONVERSATION_SCHEMA_VERSION,
                    new_revision_i64,
                    run_id,
                    invocation_id,
                    item_json,
                    now,
                ],
            )
            .map_err(|error| anyhow::Error::new(db_error("insert_items", error)))?;
        }

        Ok(ConversationMetadata {
            conversation_id: conversation_id.to_owned(),
            familiar_id: binding.familiar_id.clone(),
            project_id: binding.project_id.clone(),
            runtime_id: binding.runtime_id.clone(),
            schema_version: NATIVE_AGENT_CONVERSATION_SCHEMA_VERSION,
            revision: new_revision,
            last_run_id: run_id.to_owned(),
            last_invocation_id: invocation_id.to_owned(),
            created_at,
            updated_at: now,
        })
    });

    result.map_err(|error| {
        error
            .downcast::<NativeAgentStoreError>()
            .unwrap_or_else(|other| db_error("append_conversation_items", format!("{other:#}")))
    })
}

/// Request-scoped `coven_agents::SessionStore` backed directly by the daemon's
/// SQLite store. Safety (binding checks, optimistic revision checks, atomic
/// item insertion, and single revision advancement) is enforced by SQLite in
/// [`load_conversation`] and [`append_conversation_items`].
pub(crate) struct SqliteConversationSessionStore {
    store_path: PathBuf,
    conversation_id: String,
    binding: ConversationBinding,
    expected_revision: u64,
    run_id: String,
    invocation_id: String,
    committed: Arc<Mutex<Option<ConversationMetadata>>>,
}

impl SqliteConversationSessionStore {
    pub(crate) fn new(
        store_path: PathBuf,
        conversation_id: String,
        binding: ConversationBinding,
        expected_revision: u64,
        run_id: String,
        invocation_id: String,
    ) -> Self {
        Self {
            store_path,
            conversation_id,
            binding,
            expected_revision,
            run_id,
            invocation_id,
            committed: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn committed_metadata(&self) -> Option<ConversationMetadata> {
        self.committed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn verify_session_id(&self, session_id: &str) -> Result<(), NativeAgentStoreError> {
        if session_id != self.conversation_id {
            return Err(NativeAgentStoreError::InvalidInput {
                field: "conversation_id",
                reason: "session id does not match admitted conversation binding",
            });
        }
        Ok(())
    }
}

#[async_trait]
impl SessionStore for SqliteConversationSessionStore {
    async fn load(&self, session_id: &str) -> Result<Vec<RunItem>, BoxError> {
        self.verify_session_id(session_id)
            .map_err(|error| Box::new(error) as BoxError)?;
        let conn = crate::store::open_store(&self.store_path)
            .map_err(|error| Box::new(db_error("open_store", format!("{error:#}"))) as BoxError)?;
        let loaded = load_conversation(&conn, session_id, &self.binding, self.expected_revision)
            .map_err(|error| Box::new(error) as BoxError)?;
        Ok(loaded.items)
    }

    async fn append(&self, session_id: &str, items: &[RunItem]) -> Result<(), BoxError> {
        self.verify_session_id(session_id)
            .map_err(|error| Box::new(error) as BoxError)?;
        let conn = crate::store::open_store(&self.store_path)
            .map_err(|error| Box::new(db_error("open_store", format!("{error:#}"))) as BoxError)?;
        let metadata = append_conversation_items(
            &conn,
            session_id,
            &self.binding,
            self.expected_revision,
            &self.run_id,
            &self.invocation_id,
            items,
        )
        .map_err(|error| Box::new(error) as BoxError)?;
        *self
            .committed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(metadata);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coven_agents::{AgentId, ToolCall};
    use serde_json::json;

    fn sample_binding() -> ConversationBinding {
        ConversationBinding {
            familiar_id: "familiar-alpha".to_owned(),
            project_id: "project-alpha".to_owned(),
            runtime_id: "runtime-coven-agents".to_owned(),
        }
    }

    fn turn_one_items() -> Vec<RunItem> {
        vec![
            RunItem::UserMessage {
                content: "run the fixture tool".to_owned(),
            },
            RunItem::ToolCall {
                agent: AgentId::from("familiar-alpha"),
                call: ToolCall::new("call-1", "record_effect", json!({ "step": 1 })),
            },
            RunItem::ToolResult {
                agent: AgentId::from("familiar-alpha"),
                call_id: "call-1".to_owned(),
                tool: "record_effect".to_owned(),
                output: json!({ "recorded": true, "effect_sequence": 1 }),
            },
            RunItem::AssistantMessage {
                agent: AgentId::from("familiar-alpha"),
                content: "effect recorded".to_owned(),
            },
        ]
    }

    #[test]
    fn schema_initializes_native_agent_tables_in_daemon_store() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
        for table in [
            "native_agent_conversations",
            "native_agent_conversation_items",
        ] {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )?;
            assert!(exists, "expected table {table} to be initialized");
        }
        Ok(())
    }

    #[test]
    fn binding_validation_and_mismatch_diagnostics_fail_closed() {
        let valid = sample_binding();
        assert!(valid.validate().is_ok());

        let blank_familiar = ConversationBinding {
            familiar_id: "   ".to_owned(),
            ..valid.clone()
        };
        assert_eq!(
            blank_familiar.validate(),
            Err(NativeAgentStoreError::InvalidInput {
                field: "familiar_id",
                reason: "must not be empty",
            })
        );

        let wrong_project = ConversationBinding {
            project_id: "project-beta".to_owned(),
            ..valid.clone()
        };
        let err = wrong_project
            .check_matches("conv-1", &valid)
            .expect_err("project mismatch must fail");
        assert_eq!(err.code(), "binding_mismatch");
        assert_eq!(
            err,
            NativeAgentStoreError::BindingMismatch {
                conversation_id: "conv-1".to_owned(),
                field: "project_id",
                expected: "project-alpha".to_owned(),
                actual: "project-beta".to_owned(),
            }
        );

        let tag_a = valid.invocation_revision_tag("run-1", 0);
        let tag_b = valid.invocation_revision_tag("run-1", 1);
        let tag_c = wrong_project.invocation_revision_tag("run-1", 0);
        assert!(tag_a.starts_with("v1-"));
        assert_eq!(tag_a.len(), 35);
        assert_ne!(tag_a, tag_b);
        assert_ne!(tag_a, tag_c);
    }

    #[test]
    fn canonical_run_item_serialization_and_schema_checks_fail_closed() {
        let items = turn_one_items();
        for (seq, item) in items.iter().enumerate() {
            let encoded = serialize_run_item("conv-1", seq as i64, item).expect("serialize");
            let decoded =
                deserialize_run_item("conv-1", seq as i64, &encoded).expect("deserialize");
            assert_eq!(&decoded, item);
        }

        let malformed = deserialize_run_item("conv-1", 2, r#"{"type":"unknown_variant"}"#)
            .expect_err("unknown variant must fail closed");
        assert_eq!(malformed.code(), "malformed_run_item");

        assert!(validate_schema_version("conv-1", 1).is_ok());
        let bad_version = validate_schema_version("conv-1", 99)
            .expect_err("unsupported schema version must fail closed");
        assert_eq!(bad_version.code(), "unsupported_schema_version");
    }

    #[test]
    fn atomic_append_and_reload_preserve_canonical_order_and_metadata() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db_path = temp.path().join("coven.sqlite3");
        let conn = crate::store::open_store(&db_path)?;
        let binding = sample_binding();

        let empty = load_conversation(&conn, "conv-1", &binding, 0)?;
        assert_eq!(empty.revision, 0);
        assert!(empty.metadata.is_none());
        assert!(empty.items.is_empty());

        let turn1 = turn_one_items();
        let meta1 =
            append_conversation_items(&conn, "conv-1", &binding, 0, "run-1", "inv-1", &turn1)?;
        assert_eq!(meta1.revision, 1);
        assert_eq!(meta1.schema_version, 1);
        assert_eq!(meta1.last_run_id, "run-1");
        assert_eq!(meta1.last_invocation_id, "inv-1");

        let loaded1 = load_conversation(&conn, "conv-1", &binding, 1)?;
        assert_eq!(loaded1.revision, 1);
        assert_eq!(loaded1.items, turn1);

        let turn2 = vec![
            RunItem::UserMessage {
                content: "continue without repeating tool".to_owned(),
            },
            RunItem::AssistantMessage {
                agent: AgentId::from("familiar-alpha"),
                content: "continued from saved history".to_owned(),
            },
        ];
        let meta2 =
            append_conversation_items(&conn, "conv-1", &binding, 1, "run-2", "inv-2", &turn2)?;
        assert_eq!(meta2.revision, 2);
        assert_eq!(meta2.last_run_id, "run-2");
        assert_eq!(meta2.last_invocation_id, "inv-2");

        let (inspected_meta, inspected_items) =
            inspect_conversation(&conn, "conv-1")?.expect("conversation must exist");
        assert_eq!(inspected_meta.revision, 2);
        assert_eq!(inspected_items.len(), 6);
        assert_eq!(
            inspected_items
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4, 5]
        );
        assert_eq!(inspected_items[0].run_id, "run-1");
        assert_eq!(inspected_items[0].invocation_id, "inv-1");
        assert_eq!(inspected_items[4].run_id, "run-2");
        assert_eq!(inspected_items[4].invocation_id, "inv-2");
        Ok(())
    }

    #[test]
    fn stale_revision_and_binding_mismatches_reject_without_mutating_store() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db_path = temp.path().join("coven.sqlite3");
        let conn = crate::store::open_store(&db_path)?;
        let binding = sample_binding();

        // Nonzero expected revision on an absent conversation fails without creating rows.
        assert_eq!(
            append_conversation_items(
                &conn,
                "conv-absent",
                &binding,
                1,
                "run-1",
                "inv-1",
                &turn_one_items(),
            ),
            Err(NativeAgentStoreError::StaleRevision {
                conversation_id: "conv-absent".to_owned(),
                expected: 1,
                actual: 0,
            })
        );
        assert!(inspect_conversation(&conn, "conv-absent")?.is_none());

        append_conversation_items(
            &conn,
            "conv-1",
            &binding,
            0,
            "run-1",
            "inv-1",
            &turn_one_items(),
        )?;

        let extra = vec![RunItem::UserMessage {
            content: "should not persist".to_owned(),
        }];

        // Stale revision on append (simulating a concurrent writer racing between load and append).
        assert_eq!(
            append_conversation_items(&conn, "conv-1", &binding, 0, "run-2", "inv-2", &extra),
            Err(NativeAgentStoreError::StaleRevision {
                conversation_id: "conv-1".to_owned(),
                expected: 0,
                actual: 1,
            })
        );
        assert_eq!(
            append_conversation_items(&conn, "conv-1", &binding, 2, "run-2", "inv-2", &extra),
            Err(NativeAgentStoreError::StaleRevision {
                conversation_id: "conv-1".to_owned(),
                expected: 2,
                actual: 1,
            })
        );

        // Familiar, project, and runtime binding mismatches fail on both load and append.
        for (field, wrong_binding) in [
            (
                "familiar_id",
                ConversationBinding {
                    familiar_id: "familiar-beta".to_owned(),
                    ..binding.clone()
                },
            ),
            (
                "project_id",
                ConversationBinding {
                    project_id: "project-beta".to_owned(),
                    ..binding.clone()
                },
            ),
            (
                "runtime_id",
                ConversationBinding {
                    runtime_id: "runtime-other".to_owned(),
                    ..binding.clone()
                },
            ),
        ] {
            let load_err = load_conversation(&conn, "conv-1", &wrong_binding, 1)
                .expect_err("binding mismatch must fail load");
            assert!(
                matches!(load_err, NativeAgentStoreError::BindingMismatch { field: f, .. } if f == field),
                "unexpected load error: {load_err:?}"
            );
            let append_err = append_conversation_items(
                &conn,
                "conv-1",
                &wrong_binding,
                1,
                "run-2",
                "inv-2",
                &extra,
            )
            .expect_err("binding mismatch must fail append");
            assert!(
                matches!(append_err, NativeAgentStoreError::BindingMismatch { field: f, .. } if f == field),
                "unexpected append error: {append_err:?}"
            );
        }

        // Verify zero mutation occurred from any rejected attempt.
        let (meta, items) = inspect_conversation(&conn, "conv-1")?.expect("conversation intact");
        assert_eq!(meta.revision, 1);
        assert_eq!(meta.last_run_id, "run-1");
        assert_eq!(meta.last_invocation_id, "inv-1");
        assert_eq!(items.len(), 4);
        Ok(())
    }

    #[test]
    fn corrupt_run_item_and_unsupported_schema_version_fail_closed() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db_path = temp.path().join("coven.sqlite3");
        let conn = crate::store::open_store(&db_path)?;
        let binding = sample_binding();

        append_conversation_items(
            &conn,
            "conv-malformed",
            &binding,
            0,
            "run-1",
            "inv-1",
            &turn_one_items(),
        )?;
        conn.execute(
            "UPDATE native_agent_conversation_items SET item_json = '{not-valid-json'
             WHERE conversation_id = 'conv-malformed' AND seq = 1",
            [],
        )?;
        let malformed_err = load_conversation(&conn, "conv-malformed", &binding, 1)
            .expect_err("corrupt JSON must fail closed");
        assert!(matches!(
            malformed_err,
            NativeAgentStoreError::MalformedRunItem { seq: 1, .. }
        ));

        append_conversation_items(
            &conn,
            "conv-header-schema",
            &binding,
            0,
            "run-1",
            "inv-1",
            &turn_one_items(),
        )?;
        conn.execute(
            "UPDATE native_agent_conversations SET schema_version = 99
             WHERE conversation_id = 'conv-header-schema'",
            [],
        )?;
        assert_eq!(
            load_conversation(&conn, "conv-header-schema", &binding, 1),
            Err(NativeAgentStoreError::UnsupportedSchemaVersion {
                conversation_id: "conv-header-schema".to_owned(),
                found: 99,
                supported: 1,
            })
        );

        append_conversation_items(
            &conn,
            "conv-item-schema",
            &binding,
            0,
            "run-1",
            "inv-1",
            &turn_one_items(),
        )?;
        conn.execute(
            "UPDATE native_agent_conversation_items SET schema_version = 77
             WHERE conversation_id = 'conv-item-schema' AND seq = 2",
            [],
        )?;
        assert_eq!(
            load_conversation(&conn, "conv-item-schema", &binding, 1),
            Err(NativeAgentStoreError::UnsupportedSchemaVersion {
                conversation_id: "conv-item-schema".to_owned(),
                found: 77,
                supported: 1,
            })
        );

        append_conversation_items(
            &conn,
            "conv-gap",
            &binding,
            0,
            "run-1",
            "inv-1",
            &turn_one_items(),
        )?;
        conn.execute(
            "DELETE FROM native_agent_conversation_items
             WHERE conversation_id = 'conv-gap' AND seq = 1",
            [],
        )?;
        assert_eq!(
            load_conversation(&conn, "conv-gap", &binding, 1),
            Err(NativeAgentStoreError::SequenceIntegrity {
                conversation_id: "conv-gap".to_owned(),
                expected_seq: 1,
                actual_seq: 2,
            })
        );
        Ok(())
    }

    #[test]
    fn sqlite_session_store_adapter_enforces_concurrent_revision_conflict() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db_path = temp.path().join("coven.sqlite3");
        let _ = crate::store::open_store(&db_path)?;
        let binding = sample_binding();

        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        runtime.block_on(async {
            let writer_a = SqliteConversationSessionStore::new(
                db_path.clone(),
                "conv-race".to_owned(),
                binding.clone(),
                0,
                "run-a".to_owned(),
                "inv-a".to_owned(),
            );
            let writer_b = SqliteConversationSessionStore::new(
                db_path.clone(),
                "conv-race".to_owned(),
                binding.clone(),
                0,
                "run-b".to_owned(),
                "inv-b".to_owned(),
            );

            // Both writers load revision 0 before either appends.
            assert!(writer_a.load("conv-race").await.unwrap().is_empty());
            assert!(writer_b.load("conv-race").await.unwrap().is_empty());

            writer_a
                .append("conv-race", &turn_one_items())
                .await
                .expect("first writer commits cleanly");
            assert_eq!(writer_a.committed_metadata().unwrap().revision, 1);

            // Second writer sees an atomic stale-revision rejection at append time.
            let err = writer_b
                .append(
                    "conv-race",
                    &[RunItem::UserMessage {
                        content: "raced turn".to_owned(),
                    }],
                )
                .await
                .expect_err("raced append must fail closed");
            let downcast = err
                .downcast_ref::<NativeAgentStoreError>()
                .expect("typed store error preserved through SessionStore");
            assert_eq!(
                downcast,
                &NativeAgentStoreError::StaleRevision {
                    conversation_id: "conv-race".to_owned(),
                    expected: 0,
                    actual: 1,
                }
            );
            assert!(writer_b.committed_metadata().is_none());
        });

        let conn = crate::store::open_store(&db_path)?;
        let (meta, items) = inspect_conversation(&conn, "conv-race")?.expect("conversation exists");
        assert_eq!(meta.revision, 1);
        assert_eq!(meta.last_run_id, "run-a");
        assert_eq!(items.len(), 4);
        Ok(())
    }
}
