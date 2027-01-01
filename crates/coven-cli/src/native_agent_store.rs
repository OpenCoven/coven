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

use coven_agents::RunItem;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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

#[cfg(test)]
mod tests {
    use super::*;
    use coven_agents::{AgentId, ToolCall};
    use serde_json::json;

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
        let valid = ConversationBinding {
            familiar_id: "familiar-alpha".to_owned(),
            project_id: "project-alpha".to_owned(),
            runtime_id: "runtime-coven-agents".to_owned(),
        };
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
        let items = [
            RunItem::UserMessage {
                content: "hello".to_owned(),
            },
            RunItem::ToolCall {
                agent: AgentId::from("familiar-alpha"),
                call: ToolCall::new("call-1", "record_effect", json!({ "step": 1 })),
            },
            RunItem::ToolResult {
                agent: AgentId::from("familiar-alpha"),
                call_id: "call-1".to_owned(),
                tool: "record_effect".to_owned(),
                output: json!({ "recorded": true }),
            },
            RunItem::AssistantMessage {
                agent: AgentId::from("familiar-alpha"),
                content: "done".to_owned(),
            },
        ];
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
}
