//! Transport-derived authority for daemon API requests.
//!
//! The local IPC transport is protected by filesystem permissions on Unix and
//! an owner-only named pipe on Windows. Loopback TCP guards reduce browser
//! risk, but they do not prove ownership of the daemon process.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestAuthority {
    OwnerLocalIpc,
    Tcp,
}

impl RequestAuthority {
    pub(crate) fn allows_adoption_resolution(self) -> bool {
        matches!(self, Self::OwnerLocalIpc)
    }

    pub(crate) fn allows_chat_context_admission(self) -> bool {
        matches!(self, Self::OwnerLocalIpc)
    }

    pub(crate) fn allows_session_launch_policy(self) -> bool {
        matches!(self, Self::OwnerLocalIpc)
    }

    pub(crate) fn allows_ward_proposal_access(self) -> bool {
        matches!(self, Self::OwnerLocalIpc)
    }

    /// Automation mutations and the reads that expose prompts, run logs,
    /// receipts, or stored event checkpoints.
    pub(crate) fn allows_owner_automation_access(self) -> bool {
        matches!(self, Self::OwnerLocalIpc)
    }

    /// Minting, resolving and continuing a reply reference (coven#1962).
    /// Sessions are private to the owner and the daemon has no narrower
    /// principal, so the transport is the whole access decision.
    pub(crate) fn allows_reply_attribution(self) -> bool {
        matches!(self, Self::OwnerLocalIpc)
    }

    /// Internal native-agent continuation experiment routes (coven#2312).
    /// Never reachable over loopback TCP or mobile transports.
    pub(crate) fn allows_native_agent_experiment(self) -> bool {
        matches!(self, Self::OwnerLocalIpc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_capabilities_require_owner_local_ipc() {
        assert!(RequestAuthority::OwnerLocalIpc.allows_session_launch_policy());
        assert!(RequestAuthority::OwnerLocalIpc.allows_ward_proposal_access());
        assert!(RequestAuthority::OwnerLocalIpc.allows_chat_context_admission());
        assert!(!RequestAuthority::Tcp.allows_session_launch_policy());
        assert!(!RequestAuthority::Tcp.allows_ward_proposal_access());
        assert!(!RequestAuthority::Tcp.allows_chat_context_admission());
        assert!(RequestAuthority::OwnerLocalIpc.allows_owner_automation_access());
        assert!(!RequestAuthority::Tcp.allows_owner_automation_access());
        assert!(RequestAuthority::OwnerLocalIpc.allows_reply_attribution());
        assert!(!RequestAuthority::Tcp.allows_reply_attribution());
        assert!(RequestAuthority::OwnerLocalIpc.allows_native_agent_experiment());
        assert!(!RequestAuthority::Tcp.allows_native_agent_experiment());
    }
}
