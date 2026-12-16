use serde::Deserialize;
#[cfg(unix)]
use serde::Serialize;

pub const PROTOCOL_VERSION: &str = "coven.daemon.v1";

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Health {
    pub ok: bool,
    pub api_version: String,
    pub coven_version: String,
    pub capabilities: HealthCapabilities,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HealthCapabilities {
    #[serde(default)]
    pub session_launch_policy: bool,
    #[serde(default)]
    pub sessions: bool,
    #[serde(default)]
    pub events: bool,
    #[serde(default)]
    pub event_cursor: Option<String>,
    #[serde(default)]
    pub structured_errors: bool,
    #[serde(default)]
    pub host_sync: bool,
    #[serde(default)]
    pub session_handoff: bool,
    #[serde(default)]
    pub afs: bool,
    #[serde(default)]
    pub afs_commit_receipt: bool,
    /// Reply-attribution contracts the daemon serves to this caller. Empty
    /// on an older daemon and on a transport the daemon does not trust.
    #[serde(default)]
    pub reply_attribution_contracts: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum ReadEndpoint {
    Session {
        session_id: String,
    },
    /// Session listing.
    ///
    /// The inherited `v1` route serves two response shapes and the query
    /// selects between them: the daemon inspects only `limit`, `cursor`, and
    /// `includeArchived`, and any one of the three switches it to the
    /// `{ sessions, next_cursor }` envelope, while a query carrying none of
    /// them returns the unpaginated `SessionRecord[]`. Callers that decode the
    /// envelope must therefore set at least one of the three, exactly as they
    /// already had to for `limit` alone. Note the envelope key is snake_case,
    /// unlike the event envelope's camelCase `nextCursor`.
    Sessions {
        limit: Option<u16>,
        /// Opaque page cursor echoed back from a previous page's
        /// `next_cursor`. It is never composed locally: a caller can only send
        /// a cursor the daemon just issued, so an older daemon that never
        /// issues one is never asked to honor one.
        cursor: Option<String>,
        /// Include archived sessions. `false` keeps the daemon's default
        /// `archived_at IS NULL` filter and is not sent on the wire.
        include_archived: bool,
    },
    Events {
        session_id: String,
        after_seq: Option<i64>,
        limit: Option<i64>,
    },
}

#[derive(Clone, Debug)]
pub enum WriteEndpoint {
    Sessions,
    SessionInput { session_id: String },
    SessionKill { session_id: String },
}

#[doc(hidden)]
#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleDaemonStatus {
    pub pid: u32,
    pub started_at: String,
    pub socket: String,
}

#[doc(hidden)]
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnixDaemonShutdown {
    Unavailable,
    IdentityMismatch,
    Exited,
    TimedOut,
}
