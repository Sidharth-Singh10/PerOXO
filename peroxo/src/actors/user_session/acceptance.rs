//! Session-facing acceptance and ACK capability groundwork.
//!
//! Legacy semantics are unchanged: `MessageStatus::Persisted` still means the
//! chat-service canonical write and its required side effects are confirmed.
//! A local append is a different milestone (`LocallyAccepted`) and must never
//! be reported as `Persisted`. The synthetic-local path is not wired:
//! capabilities default to legacy and no runtime token exists yet, so this
//! module cannot emit an early acceptance event.

use crate::chat::{ChatMessage, MessageStatus};
use uuid::Uuid;

/// Versioned client capability for the additive WAL acceptance events.
pub const WAL_EVENTS_V1: &str = "wal_events_v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcceptanceCapability {
    /// Default until an authenticated negotiation exists. Only legacy
    /// `MessageAck` frames are allowed.
    Legacy,
    /// The client negotiated `wal_events_v1`. This permits additive events; it
    /// does not activate local identity or local admission.
    WalEventsV1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionCapabilities {
    acceptance: AcceptanceCapability,
}

impl SessionCapabilities {
    /// The only capability state reachable from the current session entry
    /// points. No versioned handshake exists yet.
    pub const fn legacy() -> Self {
        Self {
            acceptance: AcceptanceCapability::Legacy,
        }
    }

    /// Entry point for a future authenticated negotiation. Passing
    /// `WalEventsV1` changes only which additive events may be produced; it
    /// never enables the local authority by itself.
    pub const fn negotiated(acceptance: AcceptanceCapability) -> Self {
        Self { acceptance }
    }

    pub const fn acceptance(&self) -> AcceptanceCapability {
        self.acceptance
    }

    pub const fn accepts_wal_events_v1(&self) -> bool {
        matches!(self.acceptance, AcceptanceCapability::WalEventsV1)
    }

    /// Build the legacy acknowledgement. `MessageStatus` has no local-append
    /// variant, so an append cannot be mislabeled as `Persisted` through this
    /// helper.
    pub fn message_ack(
        &self,
        client_message_id: Uuid,
        message_id: Uuid,
        timestamp: i64,
        status: MessageStatus,
        deduplicated: bool,
        retryable: bool,
        conflict: Option<String>,
    ) -> ChatMessage {
        // Capability gates additive events only. The legacy frame is valid
        // under both values.
        let _ = self.acceptance;

        ChatMessage::MessageAck {
            client_message_id,
            message_id,
            timestamp,
            status,
            deduplicated,
            retryable,
            conflict,
        }
    }

    /// A capability-specific local append notice. The runtime proof is created
    /// only by a fully wired writer/mirror/persistence integration;
    /// configuration alone cannot create it, so this call is unreachable in
    /// the current build.
    pub fn locally_accepted_notice(
        &self,
        _runtime: &LocalAuthorityAcceptanceProof,
        notice: LocallyAcceptedNotice,
    ) -> Option<LocallyAcceptedNotice> {
        self.accepts_wal_events_v1().then_some(notice)
    }
}

/// Proof that a fully connected local authority runtime exists.
///
/// Deliberately has no constructor in this build. The lead-owned wiring must
/// add one only after the writer, verify-only mirror and persistence workers
/// are connected and the gate is approved.
pub struct LocalAuthorityAcceptanceProof(());

/// Additive `wal_events_v1` milestone for a locally appended record. It is
/// intentionally not a [`MessageStatus`] and is never converted into a legacy
/// acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocallyAcceptedNotice {
    pub client_message_id: Uuid,
    pub message_id: Uuid,
    pub timestamp: i64,
}
