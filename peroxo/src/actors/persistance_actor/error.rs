//! Failure taxonomy for bounded persistence work.
//!
//! These types are deliberately small and concrete: there is no storage
//! abstraction here. `AttemptError` describes one RPC attempt; `JobError`
//! describes the terminal result after the retry policy has run.

use std::fmt;

use tonic::Code;

#[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
use crate::chat::ReadReceiptError;
use crate::metrics::PersistenceOutcome;

/// Why a job was not admitted at all. These are the only failures that can be
/// produced without issuing a storage call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionError {
    /// The class work or RPC permit pool is full.
    Overloaded,
    /// The scheduler has been closed for shutdown and is draining.
    ShuttingDown,
}

/// Failure of a single storage attempt. `retryable` is a property of the
/// attempt, not of the final outcome.
#[derive(Debug)]
pub(crate) enum AttemptError {
    /// A gRPC call returned a non-OK status. Retryability is derived from the
    /// status code, never from the message text.
    Status(tonic::Status),
    /// The server answered, but rejected the operation. Until the write RPCs
    /// carry an explicit `retryable` field, application errors are treated as
    /// permanent. Read-receipt RPCs already carry that field.
    Application { message: String, retryable: bool },
    /// The attempt did not finish inside its time slice. The request may or may
    /// not have been applied, so it is retryable: every write carries a stable
    /// message id and timestamp.
    Timeout,
}

impl AttemptError {
    pub(crate) fn retryable(&self) -> bool {
        match self {
            Self::Status(status) => status_is_retryable(status.code()),
            Self::Application { retryable, .. } => *retryable,
            Self::Timeout => true,
        }
    }

    pub(crate) fn into_job_error(self) -> JobError {
        match self {
            Self::Status(status) if status_is_retryable(status.code()) => {
                JobError::Retryable(format!("gRPC {}: {}", status.code(), status.message()))
            }
            Self::Status(status) => {
                JobError::Permanent(format!("gRPC {}: {}", status.code(), status.message()))
            }
            Self::Application {
                message,
                retryable: true,
            } => JobError::Retryable(message),
            Self::Application {
                message,
                retryable: false,
            } => JobError::Permanent(message),
            Self::Timeout => JobError::Retryable("persistence attempt timed out".to_string()),
        }
    }
}

impl fmt::Display for AttemptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => write!(f, "gRPC {}: {}", status.code(), status.message()),
            Self::Application { message, .. } => f.write_str(message),
            Self::Timeout => f.write_str("attempt timed out"),
        }
    }
}

/// Terminal result of a persistence job.
#[derive(Debug)]
pub(crate) enum JobError {
    /// Rejected before an attempt; the caller may retry with backoff.
    Overloaded,
    /// Rejected because the gateway is draining; the caller may retry after a
    /// reconnect.
    ShuttingDown,
    /// Every permitted attempt failed with a retryable error, or the job ran
    /// out of time. The write may or may not have been applied.
    Retryable(String),
    /// Retrying cannot succeed.
    Permanent(String),
}

impl JobError {
    pub(crate) fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Overloaded | Self::ShuttingDown | Self::Retryable(_)
        )
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::Overloaded => "persistence overloaded".to_string(),
            Self::ShuttingDown => "persistence is shutting down".to_string(),
            Self::Retryable(message) | Self::Permanent(message) => message.clone(),
        }
    }

    /// Maps the terminal result onto the bounded metrics outcome label.
    pub(crate) fn outcome(&self) -> PersistenceOutcome {
        match self {
            Self::Overloaded | Self::ShuttingDown => PersistenceOutcome::Rejected,
            Self::Retryable(_) => PersistenceOutcome::Exhausted,
            Self::Permanent(_) => PersistenceOutcome::Permanent,
        }
    }

    #[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
    pub(crate) fn into_read_receipt_error(self) -> ReadReceiptError {
        if self.is_retryable() {
            ReadReceiptError::retryable(self.message())
        } else {
            ReadReceiptError::rejected(self.message())
        }
    }
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl From<AdmissionError> for JobError {
    fn from(value: AdmissionError) -> Self {
        match value {
            AdmissionError::Overloaded => Self::Overloaded,
            AdmissionError::ShuttingDown => Self::ShuttingDown,
        }
    }
}

/// Only transport-level failures that can plausibly succeed on a later attempt
/// are retried. Every write is idempotent under the same message id, so an
/// `Unknown`/`DeadlineExceeded` that actually landed is harmless to repeat.
///
/// `Internal` is deliberately permanent: the chat-service contract maps
/// schema/config/deterministic faults there, and retrying those only repeats
/// the same failure. Business/validation faults are permanent statuses too.
pub(crate) fn status_is_retryable(code: Code) -> bool {
    matches!(
        code,
        Code::Unavailable
            | Code::ResourceExhausted
            | Code::Aborted
            | Code::DeadlineExceeded
            | Code::Unknown
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_retryability_is_derived_from_the_status_code() {
        for code in [
            Code::Unavailable,
            Code::ResourceExhausted,
            Code::Aborted,
            Code::DeadlineExceeded,
            Code::Unknown,
        ] {
            assert!(status_is_retryable(code), "{code:?} should be retryable");
        }

        for code in [
            Code::Cancelled,
            Code::InvalidArgument,
            Code::NotFound,
            Code::AlreadyExists,
            Code::PermissionDenied,
            Code::Unauthenticated,
            Code::FailedPrecondition,
            Code::OutOfRange,
            Code::Unimplemented,
            Code::DataLoss,
            Code::Internal,
        ] {
            assert!(!status_is_retryable(code), "{code:?} must not be retried");
        }
    }

    #[test]
    fn application_retryability_is_respected() {
        assert!(
            AttemptError::Application {
                message: "later".into(),
                retryable: true,
            }
            .retryable()
        );

        assert!(
            !AttemptError::Application {
                message: "never".into(),
                retryable: false,
            }
            .retryable()
        );
    }

    #[cfg(all(feature = "persistence", not(feature = "mongo_db")))]
    #[test]
    fn terminal_errors_map_to_read_receipt_outcomes() {
        assert!(JobError::Overloaded.into_read_receipt_error().retryable);
        assert!(
            JobError::Retryable("later".into())
                .into_read_receipt_error()
                .retryable
        );
        assert!(
            !JobError::Permanent("never".into())
                .into_read_receipt_error()
                .retryable
        );
    }

    #[test]
    fn terminal_errors_map_to_metric_outcomes() {
        assert_eq!(JobError::Overloaded.outcome(), PersistenceOutcome::Rejected);
        assert_eq!(
            JobError::Retryable("later".into()).outcome(),
            PersistenceOutcome::Exhausted
        );
        assert_eq!(
            JobError::Permanent("never".into()).outcome(),
            PersistenceOutcome::Permanent
        );
    }
}
