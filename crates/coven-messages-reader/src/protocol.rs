//! Data-only contract for a single reader connection. No fixture mutation
//! or transport identity is accepted from a request.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub enum Request {
    Open {},
    ListConversations {
        view: Uuid,
    },
    Select {
        view: Uuid,
        conversation: Uuid,
    },
    Search {
        view: Uuid,
        selection: Uuid,
        query: String,
    },
    Revalidate {
        view: Uuid,
        selection: Uuid,
        revision: Uuid,
    },
    Close {
        view: Uuid,
    },
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum Reply {
    Opened { view: Uuid },
    Conversations { conversations: Vec<Choice> },
    Selected { selection: Uuid },
    Results { rows: Vec<Row> },
    Current { row: Row },
    Closed,
    Error { code: ErrorCode },
}

#[derive(Serialize)]
pub struct Choice {
    pub conversation: Uuid,
    pub label: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub revision: Uuid,
    pub sent_at_ms: i64,
    pub text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorCode {
    InvalidRequest,
    InvalidView,
    InvalidConversation,
    InvalidSelection,
    InvalidRevision,
    BlankQuery,
    AccessRevoked,
    StaleRead,
    Unavailable,
}
