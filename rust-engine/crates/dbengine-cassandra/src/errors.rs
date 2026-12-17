//! What a failed request means: the wire code, whether the app may retry, and whether a write
//! that was sent may have been applied anyway.

use engine_driver_kit::BackendError;
use scylla::errors::{DbError, ExecutionError, RequestAttemptError};

/// The part of the API a call belongs to: the prefix of its error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Area {
    Query,
    Mutation,
    Navigator,
    Describe,
}

impl Area {
    fn prefix(self) -> &'static str {
        match self {
            Area::Query => "query",
            Area::Mutation => "mutation",
            Area::Navigator => "navigator",
            Area::Describe => "describe",
        }
    }

    pub(crate) fn code(self, suffix: &str) -> String {
        format!("{}.{suffix}", self.prefix())
    }

    pub(crate) fn not_connected(self) -> String {
        self.code("not_connected")
    }

    pub(crate) fn busy(self) -> String {
        self.code("busy")
    }

    pub(crate) fn cancelled(self) -> BackendError {
        BackendError::with_code(self.code("cancelled"), "operation cancelled")
    }
}

/// A failed request.
pub(crate) struct Failure {
    pub error: BackendError,
    /// The statement was (or may have been) accepted by a node before it failed: a write may be
    /// applied. `false`: nothing was written (the node refused it, or it never got out).
    pub unknown: bool,
}

pub(crate) fn failure(area: Area, error: &ExecutionError) -> Failure {
    let message = error.to_string();
    let plain = |code: Option<String>, retryable: bool| {
        let built = match code {
            Some(code) => BackendError::with_code(code, message.clone()),
            None => BackendError::new(message.clone()),
        };
        if retryable {
            built.retryable()
        } else {
            built
        }
    };
    match error {
        ExecutionError::RequestTimeout(_) => Failure {
            error: plain(Some(area.code("timeout")), true),
            unknown: true,
        },
        ExecutionError::LastAttemptError(attempt) => match attempt {
            RequestAttemptError::DbError(db, _) => {
                let (code, retryable, unknown) = match db {
                    DbError::Unavailable { .. } => (Some("unavailable"), true, false),
                    DbError::Overloaded | DbError::IsBootstrapping | DbError::RateLimitReached { .. } => {
                        (Some("unavailable"), true, false)
                    }
                    DbError::ReadTimeout { .. } | DbError::ReadFailure { .. } => (Some("timeout"), true, false),
                    DbError::WriteTimeout { .. } | DbError::WriteFailure { .. } => (Some("timeout"), true, true),
                    DbError::Unauthorized => (Some("unauthorized"), false, false),
                    DbError::AuthenticationError => (Some("not_connected"), false, false),
                    DbError::ServerError => (None, true, true),
                    _ => (None, false, false),
                };
                Failure {
                    error: plain(code.map(|suffix| area.code(suffix)), retryable),
                    unknown,
                }
            }
            RequestAttemptError::BrokenConnectionError(_) | RequestAttemptError::UnableToAllocStreamId => Failure {
                error: plain(Some(area.not_connected()), true),
                unknown: true,
            },
            _ => Failure {
                error: plain(None, false),
                unknown: false,
            },
        },
        // No node had a connection: nothing was sent.
        ExecutionError::ConnectionPoolError(_) | ExecutionError::EmptyPlan => Failure {
            error: plain(Some(area.not_connected()), true),
            unknown: false,
        },
        ExecutionError::BadQuery(_) => Failure {
            error: plain(Some(area.code("bad_request")), false),
            unknown: false,
        },
        // A schema change that was applied but whose agreement did not finish: the statement ran.
        ExecutionError::SchemaAgreementError(_) | ExecutionError::MetadataError(_) => Failure {
            error: plain(None, false),
            unknown: true,
        },
        _ => Failure {
            error: plain(None, false),
            unknown: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_timeout_may_have_applied_a_write_and_a_refusal_did_not() {
        let timeout = failure(Area::Mutation, &ExecutionError::RequestTimeout(Duration::from_secs(1)));
        assert_eq!(timeout.error.code.as_deref(), Some("mutation.timeout"));
        assert!(timeout.unknown && timeout.error.retryable);
        let refused = failure(
            Area::Query,
            &ExecutionError::LastAttemptError(RequestAttemptError::DbError(DbError::SyntaxError, "line 1".into())),
        );
        assert_eq!(refused.error.code, None);
        assert!(!refused.unknown && !refused.error.retryable);
        assert!(refused.error.message.contains("line 1"));
        let unavailable = failure(
            Area::Query,
            &ExecutionError::LastAttemptError(RequestAttemptError::DbError(DbError::Overloaded, "busy".into())),
        );
        assert_eq!(unavailable.error.code.as_deref(), Some("query.unavailable"));
        assert!(unavailable.error.retryable && !unavailable.unknown);
        let pool = failure(Area::Navigator, &ExecutionError::EmptyPlan);
        assert_eq!(pool.error.code.as_deref(), Some("navigator.not_connected"));
        assert!(pool.error.retryable && !pool.unknown);
        let write = failure(
            Area::Mutation,
            &ExecutionError::LastAttemptError(RequestAttemptError::UnableToAllocStreamId),
        );
        assert!(write.unknown);
        assert_eq!(Area::Query.cancelled().code.as_deref(), Some("query.cancelled"));
    }
}
