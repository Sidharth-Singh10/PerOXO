//! Mapping of backend failures onto gRPC statuses.
//!
//! Business RPCs keep their `success` envelope for successful calls, so the
//! protobuf surface is unchanged. Failures are returned as `tonic::Status` so
//! a caller can classify them without a second, in-band error taxonomy:
//!
//! * `InvalidArgument` / `PermissionDenied` / `FailedPrecondition` — permanent.
//!   Retrying the same request cannot succeed.
//! * `Unavailable` — transient. The same request may succeed later.
//! * `Internal` — permanent from the caller's point of view (a schema or
//!   configuration fault on our side). Retrying is pointless and would only
//!   amplify load.
//!
//! The distinction matters: a malformed query or a bad keyspace must never be
//! reported as `Unavailable`, or every caller retry turns a deterministic bug
//! into unbounded retry amplification.
//!
//! Retry ownership: the **business session** is built with
//! `FallthroughRetryPolicy` (`main.rs`), so the driver never retries a request
//! underneath the caller. The migration session keeps the driver default
//! (`DefaultRetryPolicy`); it only runs idempotent DDL at startup and is not on
//! a business path. The driver's default would otherwise retry some classes
//! even for non-idempotent statements (`Unavailable` at most once,
//! `ReadTimeout` shapes, `WriteTimeout(BatchLog)` at most once), which would
//! nest retries below the gateway's bounded loop. With that configuration there
//! is exactly one retry decision point for business traffic.

use scylla::errors::{DbError, ExecutionError, RequestAttemptError};
use tonic::Status;

/// Classifies a backend error for the caller.
///
/// The full error is logged, never returned: the status message is a fixed
/// generic string so internal details (keyspace names, query text, topology)
/// do not leak across the service boundary.
pub fn backend_status(context: &str, error: &(dyn std::error::Error + 'static)) -> Status {
    tracing::error!("{context}: {error}");

    match classify(error) {
        Class::Transient => Status::unavailable("storage temporarily unavailable"),
        Class::Permanent => Status::internal("request could not be served"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    Transient,
    Permanent,
}

fn classify(error: &(dyn std::error::Error + 'static)) -> Class {
    let Some(execution) = error.downcast_ref::<ExecutionError>() else {
        // Deserialization/type errors, I/O from our own code, and anything we
        // cannot attribute: treat as permanent rather than inviting retries.
        return Class::Permanent;
    };

    match execution {
        ExecutionError::RequestTimeout(_)
        | ExecutionError::ConnectionPoolError(_)
        | ExecutionError::EmptyPlan
        | ExecutionError::SchemaAgreementError(_)
        | ExecutionError::MetadataError(_) => Class::Transient,
        ExecutionError::LastAttemptError(attempt) => classify_attempt(attempt),
        ExecutionError::BadQuery(_)
        | ExecutionError::PrepareError(_)
        | ExecutionError::UseKeyspaceError(_) => Class::Permanent,
        // `ExecutionError` is `#[non_exhaustive]`.
        _ => Class::Permanent,
    }
}

fn classify_attempt(attempt: &RequestAttemptError) -> Class {
    match attempt {
        RequestAttemptError::DbError(db_error, _) => classify_db(db_error),
        RequestAttemptError::BrokenConnectionError(_)
        | RequestAttemptError::UnableToAllocStreamId => Class::Transient,
        RequestAttemptError::SerializationError(_)
        | RequestAttemptError::CqlRequestSerialization(_)
        | RequestAttemptError::CqlResultParseError(_)
        | RequestAttemptError::CqlErrorParseError(_)
        | RequestAttemptError::BodyExtensionsParseError(_)
        | RequestAttemptError::UnexpectedResponse(_) => Class::Permanent,
        // `RequestAttemptError` is `#[non_exhaustive]`.
        _ => Class::Permanent,
    }
}

fn classify_db(db_error: &DbError) -> Class {
    match db_error {
        // Replicas unreachable, coordinator busy, or a timeout: the same
        // request may succeed on another attempt.
        DbError::Unavailable { .. }
        | DbError::Overloaded
        | DbError::IsBootstrapping
        | DbError::TruncateError
        | DbError::ReadTimeout { .. }
        | DbError::WriteTimeout { .. }
        | DbError::ReadFailure { .. }
        | DbError::WriteFailure { .. }
        | DbError::RateLimitReached { .. }
        | DbError::ServerError
        | DbError::Unprepared { .. } => Class::Transient,

        // Deterministic faults. Reporting these as transient is exactly the
        // retry amplification this module exists to prevent.
        DbError::SyntaxError
        | DbError::Invalid
        | DbError::AlreadyExists { .. }
        | DbError::FunctionFailure { .. }
        | DbError::AuthenticationError
        | DbError::Unauthorized
        | DbError::ConfigError
        | DbError::ProtocolError => Class::Permanent,

        // `DbError` is `#[non_exhaustive]`.
        _ => Class::Permanent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scylla::statement::Consistency;

    fn execution_error(db_error: DbError) -> ExecutionError {
        ExecutionError::LastAttemptError(RequestAttemptError::DbError(db_error, "server".into()))
    }

    #[test]
    fn transient_database_errors_map_to_unavailable() {
        for db_error in [
            DbError::Overloaded,
            DbError::IsBootstrapping,
            DbError::ServerError,
            DbError::Unavailable {
                consistency: Consistency::LocalQuorum,
                required: 2,
                alive: 1,
            },
            DbError::WriteTimeout {
                consistency: Consistency::LocalQuorum,
                received: 1,
                required: 2,
                write_type: scylla::errors::WriteType::Simple,
            },
            // A CAS/LWT timeout is ambiguous: the condition may have been
            // applied. It must be retryable so the caller re-resolves the same
            // key instead of falling back to an upsert.
            DbError::WriteTimeout {
                consistency: Consistency::LocalQuorum,
                received: 1,
                required: 2,
                write_type: scylla::errors::WriteType::Cas,
            },
        ] {
            let error = execution_error(db_error.clone());
            assert_eq!(classify(&error), Class::Transient, "{db_error:?}");
        }

        assert_eq!(
            classify(&ExecutionError::RequestTimeout(
                std::time::Duration::from_secs(1)
            )),
            Class::Transient
        );
    }

    #[test]
    fn schema_and_configuration_errors_are_permanent() {
        for db_error in [
            DbError::SyntaxError,
            DbError::Invalid,
            DbError::Unauthorized,
            DbError::ConfigError,
            DbError::ProtocolError,
            DbError::AlreadyExists {
                keyspace: "affinity".into(),
                table: "user_conversations".into(),
            },
        ] {
            let error = execution_error(db_error.clone());
            assert_eq!(classify(&error), Class::Permanent, "{db_error:?}");
        }
    }

    #[test]
    fn unknown_errors_are_not_invited_to_retry() {
        let error = std::io::Error::other("local failure");
        assert_eq!(classify(&error), Class::Permanent);
    }

    #[test]
    fn statuses_are_safe_and_generic() {
        let transient = backend_status(
            "test",
            &execution_error(DbError::Unavailable {
                consistency: Consistency::LocalQuorum,
                required: 2,
                alive: 1,
            }),
        );
        assert_eq!(transient.code(), tonic::Code::Unavailable);
        assert_eq!(transient.message(), "storage temporarily unavailable");

        let permanent = backend_status("test", &execution_error(DbError::Invalid));
        assert_eq!(permanent.code(), tonic::Code::Internal);
        assert_eq!(permanent.message(), "request could not be served");
    }
}
