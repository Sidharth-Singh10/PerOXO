//! Claim-before-live message identity.
//!
//! A logical send is identified by
//! `(project_id, sender_id, kind, destination_id, client_message_id)`.
//! The chat service allocates the canonical v1 TimeUUID for that key and
//! returns it before the gateway routes anything live. Every representation of
//! this message must use the returned id and timestamp: the live frame, the
//! ack, and the async persistence request. There is no server-side speculative
//! id and no later remap.
//!
//! This module owns only the gateway-side contract and transport. The Scylla
//! claim table, the SHA-256 payload fingerprint, and the LWT live in
//! chat-service.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

#[cfg(feature = "persistence")]
use std::sync::Arc;
#[cfg(feature = "persistence")]
use std::time::Instant;
#[cfg(feature = "persistence")]
use tokio::sync::Semaphore;

#[cfg(feature = "persistence")]
use crate::metrics::{IdentityOutcome, Metrics, RoutingKind};

use uuid::{Uuid, Variant, Version};

/// Bound the identity RPC so a slow claim cannot hold a session forever.
pub const CLAIM_TIMEOUT: Duration = Duration::from_secs(5);

/// Fixed global admission for identity RPCs. This is deliberately separate
/// from message persistence: a claim happens before live and must never be
/// queued behind background persistence work. The semaphore is acquired with
/// `try_acquire`, so overload is an immediate retryable failure rather than an
/// unbounded queue.
pub const MAX_INFLIGHT_CLAIMS: usize = 64;

/// Scope discriminator. Values match the chat-service proto:
/// 1 = DIRECT, 2 = ROOM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    Direct,
    Room,
}

impl MessageKind {
    pub const fn as_i32(self) -> i32 {
        // Keep the wire values tied to the generated proto enum, not to a
        // duplicated numeric literal.
        match self {
            Self::Direct => crate::MessageKind::Direct as i32,
            Self::Room => crate::MessageKind::Room as i32,
        }
    }
}

/// The exact identity scope. `destination_id` is the peer user id for a DM
/// (the sender is already part of the key) and the room id for a room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimKey {
    pub project_id: String,
    pub sender_id: String,
    pub kind: MessageKind,
    pub destination_id: String,
    pub client_message_id: Uuid,
}

impl ClaimKey {
    pub fn direct(
        project_id: impl Into<String>,
        sender_id: impl Into<String>,
        receiver_id: impl Into<String>,
        client_message_id: Uuid,
    ) -> Result<Self, ClaimError> {
        Self::new(
            project_id,
            sender_id,
            MessageKind::Direct,
            receiver_id,
            client_message_id,
        )
    }

    pub fn room(
        project_id: impl Into<String>,
        sender_id: impl Into<String>,
        room_id: impl Into<String>,
        client_message_id: Uuid,
    ) -> Result<Self, ClaimError> {
        Self::new(
            project_id,
            sender_id,
            MessageKind::Room,
            room_id,
            client_message_id,
        )
    }

    fn new(
        project_id: impl Into<String>,
        sender_id: impl Into<String>,
        kind: MessageKind,
        destination_id: impl Into<String>,
        client_message_id: Uuid,
    ) -> Result<Self, ClaimError> {
        let project_id = project_id.into();
        let sender_id = sender_id.into();
        let destination_id = destination_id.into();

        validate_id("project_id", &project_id)?;
        validate_id("sender_id", &sender_id)?;
        validate_id("destination_id", &destination_id)?;

        if client_message_id.is_nil() {
            return Err(ClaimError::Invalid(
                "client_message_id must not be the nil UUID".to_string(),
            ));
        }

        if kind == MessageKind::Direct && sender_id == destination_id {
            return Err(ClaimError::Invalid(
                "cannot send a direct message to self".to_string(),
            ));
        }

        Ok(Self {
            project_id,
            sender_id,
            kind,
            destination_id,
            client_message_id,
        })
    }
}

/// The immutable identity returned by a successful claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaimedIdentity {
    pub message_id: Uuid,
    /// Unix milliseconds. Must equal the TimeUUID's embedded timestamp.
    pub timestamp: i64,
}

/// `Created` is a new identity; `AlreadyExists` is an idempotent retry with
/// byte-identical content. Both still require the persistence write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimOutcome {
    Created(ClaimedIdentity),
    AlreadyExists(ClaimedIdentity),
}

impl ClaimOutcome {
    pub fn identity(self) -> ClaimedIdentity {
        match self {
            Self::Created(identity) | Self::AlreadyExists(identity) => identity,
        }
    }

    pub fn deduplicated(self) -> bool {
        matches!(self, Self::AlreadyExists(_))
    }
}

/// A claim failure is always fail-closed: no live frame is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimError {
    /// The request is malformed or violates local policy.
    Invalid(String),
    /// The same identity key already accepted a different payload.
    Conflict(String),
    /// The claim may succeed later; the client should retry the same
    /// `client_message_id`.
    Retryable(String),
    /// The remote response violated the contract (for example a non-v1 id or
    /// an inconsistent timestamp).
    Internal(String),
}

impl ClaimError {
    pub fn retryable(&self) -> bool {
        matches!(self, Self::Retryable(_))
    }

    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict(_))
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Invalid(message)
            | Self::Conflict(message)
            | Self::Retryable(message)
            | Self::Internal(message) => message,
        }
    }
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ClaimError {}

pub type ClaimFuture =
    Pin<Box<dyn Future<Output = Result<ClaimOutcome, ClaimError>> + Send + 'static>>;

/// The session depends on this narrow interface, not on a concrete gRPC
/// client. The scheduler/state owner injects the real chat-service claimer via
/// `ConnectionManager::with_identity_client`.
pub trait IdentityClaimer: Send + Sync + 'static {
    fn claim(&self, key: ClaimKey, content: String) -> ClaimFuture;
}

/// Fail-closed placeholder used when no claimer was wired. It intentionally
/// never allocates an id: a deployment that forgets the plumbing must not send
/// unclaimed messages.
pub struct UnavailableClaimer;

impl IdentityClaimer for UnavailableClaimer {
    fn claim(&self, _key: ClaimKey, _content: String) -> ClaimFuture {
        Box::pin(async {
            Err(ClaimError::Retryable(
                "identity claimer is not configured".to_string(),
            ))
        })
    }
}

/// Real claimer for chat-service.
#[cfg(feature = "persistence")]
pub struct ChatServiceIdentityClaimer {
    client: crate::grpc_auth::ChatClient,
    admission: Arc<Semaphore>,
}

#[cfg(feature = "persistence")]
impl ChatServiceIdentityClaimer {
    pub fn new(client: crate::grpc_auth::ChatClient) -> Self {
        Self {
            client,
            admission: Arc::new(Semaphore::new(MAX_INFLIGHT_CLAIMS)),
        }
    }
}

#[cfg(feature = "persistence")]
impl IdentityClaimer for ChatServiceIdentityClaimer {
    fn claim(&self, key: ClaimKey, content: String) -> ClaimFuture {
        // Non-blocking admission: identity work must not queue behind
        // persistence, and overload must be visible immediately.
        let routing_kind = match key.kind {
            MessageKind::Direct => RoutingKind::Direct,
            MessageKind::Room => RoutingKind::Room,
        };

        let permit = match self.admission.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                // Local admission rejected this before any RPC. Record the
                // outcome, but do not observe a duration that never happened.
                Metrics::identity_claim(routing_kind, IdentityOutcome::Overloaded, None);
                return Box::pin(async {
                    Err(ClaimError::Retryable(
                        "identity claim admission is full".to_string(),
                    ))
                });
            }
        };

        let mut client = self.client.clone();

        Box::pin(async move {
            let _permit = permit;

            let request = crate::ClaimMessageIdentityRequest {
                project_id: key.project_id,
                sender_id: key.sender_id,
                kind: key.kind.as_i32(),
                destination_id: key.destination_id,
                client_message_id: key.client_message_id.to_string(),
                content,
            };

            // Bound the remote call itself as well as the local await. The
            // outer timeout protects against a buggy/hung client future; the
            // request timeout lets tonic cancel the in-flight RPC.
            let mut request = tonic::Request::new(request);
            request.set_timeout(CLAIM_TIMEOUT);

            let started = Instant::now();
            let response =
                match tokio::time::timeout(CLAIM_TIMEOUT, client.claim_message_identity(request))
                    .await
                {
                    Ok(Ok(response)) => response.into_inner(),
                    Ok(Err(status)) => {
                        let error = map_status(status);
                        Metrics::identity_claim(
                            routing_kind,
                            identity_outcome(&error),
                            Some(started.elapsed()),
                        );
                        return Err(error);
                    }
                    Err(_) => {
                        let error = ClaimError::Retryable("identity claim timed out".to_string());
                        Metrics::identity_claim(
                            routing_kind,
                            IdentityOutcome::Retryable,
                            Some(started.elapsed()),
                        );
                        return Err(error);
                    }
                };

            let identity = match validate_claimed_identity(&response.message_id, response.timestamp)
            {
                Ok(identity) => identity,
                Err(error) => {
                    Metrics::identity_claim(
                        routing_kind,
                        IdentityOutcome::Permanent,
                        Some(started.elapsed()),
                    );
                    return Err(error);
                }
            };

            if response.created {
                Metrics::identity_claim(
                    routing_kind,
                    IdentityOutcome::Created,
                    Some(started.elapsed()),
                );
                Ok(ClaimOutcome::Created(identity))
            } else {
                Metrics::identity_claim(
                    routing_kind,
                    IdentityOutcome::Existing,
                    Some(started.elapsed()),
                );
                Ok(ClaimOutcome::AlreadyExists(identity))
            }
        })
    }
}

#[cfg(feature = "persistence")]
fn map_status(status: tonic::Status) -> ClaimError {
    use tonic::Code;

    match status.code() {
        // The only signal for "same key, different payload" in the approved
        // response contract.
        Code::AlreadyExists => ClaimError::Conflict(status.message().to_string()),
        Code::InvalidArgument
        | Code::PermissionDenied
        | Code::Unauthenticated
        | Code::FailedPrecondition
        | Code::OutOfRange
        | Code::Unimplemented => ClaimError::Invalid(status.message().to_string()),
        // Transport/coordinator failures may succeed on retry with the same
        // client_message_id.
        Code::Unavailable
        | Code::DeadlineExceeded
        | Code::Cancelled
        | Code::ResourceExhausted
        | Code::Aborted
        | Code::Unknown => ClaimError::Retryable(format!(
            "identity claim failed ({}): {}",
            status.code(),
            status.message()
        )),
        // Internal is a deterministic server-side schema/config failure in
        // chat-service. Retrying the same request cannot succeed.
        Code::Internal => ClaimError::Internal(format!(
            "identity claim failed ({}): {}",
            status.code(),
            status.message()
        )),
        _ => ClaimError::Internal(format!(
            "identity claim failed ({}): {}",
            status.code(),
            status.message()
        )),
    }
}

#[cfg(feature = "persistence")]
fn identity_outcome(error: &ClaimError) -> IdentityOutcome {
    match error {
        ClaimError::Conflict(_) => IdentityOutcome::Conflict,
        ClaimError::Retryable(_) => IdentityOutcome::Retryable,
        ClaimError::Invalid(_) | ClaimError::Internal(_) => IdentityOutcome::Permanent,
    }
}

/// Validate the external service boundary. A claim must be a non-nil v1
/// TimeUUID whose returned millisecond timestamp matches the id's embedded
/// time exactly; otherwise the gateway has no trustworthy canonical identity
/// and must fail closed.
pub fn validate_claimed_identity(
    message_id: &str,
    timestamp: i64,
) -> Result<ClaimedIdentity, ClaimError> {
    let message_id = Uuid::parse_str(message_id).map_err(|_| {
        ClaimError::Internal("chat-service returned a non-UUID message_id".to_string())
    })?;

    if message_id.is_nil() {
        return Err(ClaimError::Internal(
            "chat-service returned the nil message_id".to_string(),
        ));
    }

    if message_id.get_version() != Some(Version::Mac) {
        return Err(ClaimError::Internal(
            "chat-service returned a non-v1 message_id".to_string(),
        ));
    }

    if message_id.get_variant() != Variant::RFC4122 {
        return Err(ClaimError::Internal(
            "chat-service returned a message_id with a non-RFC4122 variant".to_string(),
        ));
    }

    let embedded = message_id.get_timestamp().ok_or_else(|| {
        ClaimError::Internal("chat-service message_id has no timestamp".to_string())
    })?;
    let (seconds, nanos) = embedded.to_unix();
    let derived_millis = (seconds as i64)
        .checked_mul(1_000)
        .and_then(|millis| millis.checked_add(i64::from(nanos / 1_000_000)))
        .ok_or_else(|| {
            ClaimError::Internal("chat-service message_id timestamp overflow".to_string())
        })?;

    if timestamp != derived_millis {
        return Err(ClaimError::Internal(format!(
            "chat-service timestamp {timestamp} does not match message_id time {derived_millis}"
        )));
    }

    Ok(ClaimedIdentity {
        message_id,
        timestamp,
    })
}

fn validate_id(field: &str, value: &str) -> Result<(), ClaimError> {
    if value.is_empty() {
        return Err(ClaimError::Invalid(format!("{field} is empty")));
    }
    if value.len() > crate::validate::MAX_ID_LEN {
        return Err(ClaimError::Invalid(format!("{field} is too long")));
    }
    if !value.chars().all(|c| c.is_ascii_graphic()) {
        return Err(ClaimError::Invalid(format!(
            "{field} contains invalid characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uuid_v1() -> Uuid {
        Uuid::now_v1(&[1, 2, 3, 4, 5, 6])
    }

    #[test]
    fn direct_key_is_sender_scoped() {
        let id = uuid_v1();
        let key = ClaimKey::direct("p", "alice", "bob", id).unwrap();
        assert_eq!(key.kind, MessageKind::Direct);
        assert_eq!(key.destination_id, "bob");

        let reverse = ClaimKey::direct("p", "bob", "alice", id).unwrap();
        assert_ne!(key, reverse);
    }

    #[test]
    fn room_key_uses_room_id() {
        let key = ClaimKey::room("p", "alice", "room-1", uuid_v1()).unwrap();
        assert_eq!(key.kind, MessageKind::Room);
        assert_eq!(key.destination_id, "room-1");
    }

    #[test]
    fn self_dm_and_nil_client_id_are_rejected_before_claim() {
        assert!(matches!(
            ClaimKey::direct("p", "alice", "alice", uuid_v1()),
            Err(ClaimError::Invalid(_))
        ));
        assert!(matches!(
            ClaimKey::direct("p", "alice", "bob", Uuid::nil()),
            Err(ClaimError::Invalid(_))
        ));
    }

    #[test]
    fn external_identity_must_be_v1_and_timestamp_consistent() {
        let id = uuid_v1();
        let (seconds, nanos) = id.get_timestamp().unwrap().to_unix();
        let millis = seconds as i64 * 1_000 + i64::from(nanos / 1_000_000);

        assert_eq!(
            validate_claimed_identity(&id.to_string(), millis).unwrap(),
            ClaimedIdentity {
                message_id: id,
                timestamp: millis
            }
        );
        assert!(matches!(
            validate_claimed_identity(&Uuid::new_v4().to_string(), millis),
            Err(ClaimError::Internal(_))
        ));
        assert!(matches!(
            validate_claimed_identity(&id.to_string(), millis + 1),
            Err(ClaimError::Internal(_))
        ));
        assert!(matches!(
            validate_claimed_identity(&Uuid::nil().to_string(), 0),
            Err(ClaimError::Internal(_))
        ));

        // Version nibble 1, but variant bits are NCS rather than RFC4122.
        let mut bytes = *id.as_bytes();
        bytes[8] &= 0x3f;
        let wrong_variant = Uuid::from_bytes(bytes);
        assert_eq!(wrong_variant.get_version(), Some(Version::Mac));
        assert_ne!(wrong_variant.get_variant(), Variant::RFC4122);
        assert!(matches!(
            validate_claimed_identity(&wrong_variant.to_string(), millis),
            Err(ClaimError::Internal(_))
        ));
    }

    #[cfg(feature = "persistence")]
    #[test]
    fn claim_statuses_map_to_fail_closed_outcomes() {
        assert!(matches!(
            map_status(tonic::Status::already_exists("different payload")),
            ClaimError::Conflict(_)
        ));
        assert!(matches!(
            map_status(tonic::Status::unavailable("db down")),
            ClaimError::Retryable(_)
        ));
        assert!(matches!(
            map_status(tonic::Status::deadline_exceeded("slow")),
            ClaimError::Retryable(_)
        ));
        assert!(matches!(
            map_status(tonic::Status::invalid_argument("bad key")),
            ClaimError::Invalid(_)
        ));
        let internal = map_status(tonic::Status::internal("schema mismatch"));
        assert!(matches!(internal, ClaimError::Internal(_)));
        assert!(!internal.retryable());
    }

    struct FakeClaimer(Result<ClaimOutcome, ClaimError>);

    impl IdentityClaimer for FakeClaimer {
        fn claim(&self, _key: ClaimKey, _content: String) -> ClaimFuture {
            let outcome = self.0.clone();
            Box::pin(async move { outcome })
        }
    }

    #[tokio::test]
    async fn fake_claim_transport_preserves_identity_and_dedupe_semantics() {
        let id = uuid_v1();
        let (seconds, nanos) = id.get_timestamp().unwrap().to_unix();
        let identity = ClaimedIdentity {
            message_id: id,
            timestamp: seconds as i64 * 1_000 + i64::from(nanos / 1_000_000),
        };
        let key = ClaimKey::room("p", "alice", "r", uuid_v1()).unwrap();

        let created = FakeClaimer(Ok(ClaimOutcome::Created(identity)))
            .claim(key.clone(), "hello".to_string())
            .await
            .unwrap();
        assert_eq!(created.identity(), identity);
        assert!(!created.deduplicated());

        let existing = FakeClaimer(Ok(ClaimOutcome::AlreadyExists(identity)))
            .claim(key.clone(), "hello".to_string())
            .await
            .unwrap();
        assert_eq!(existing.identity(), identity);
        assert!(existing.deduplicated());

        let conflict = FakeClaimer(Err(ClaimError::Conflict("different".to_string())))
            .claim(key, "hello".to_string())
            .await;
        assert!(matches!(conflict, Err(ClaimError::Conflict(_))));
    }

    #[test]
    fn unavailable_claimer_fails_closed() {
        let claimer = UnavailableClaimer;
        let outcome = futures::executor::block_on(claimer.claim(
            ClaimKey::room("p", "alice", "r", uuid_v1()).unwrap(),
            "hello".to_string(),
        ));
        assert!(matches!(outcome, Err(ClaimError::Retryable(_))));
    }
}
