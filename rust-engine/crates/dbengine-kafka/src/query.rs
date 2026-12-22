//! Query execution under the shared SQL contract (`engine_driver_kit::api::sql`): `kind` is `sql`
//! and `payload.sql` is one command of the Kafka language (`engine_driver_kit::kafka`).
//!
//! * A command that only reads is pageable (`offset`, `limit`: see `exec`); a command that changes
//!   something runs once, at offset 0.
//! * `payload.read_only` refuses a command that changes something
//!   (`query.read_only_violation`); `payload.confirmed` is needed for one that cannot be taken back
//!   (`query.confirmation_required`).
//! * `limit == 0` is a page of 200 rows, a page is at most 100 000 rows. `payload.run_to_end`
//!   takes offset 0 and keeps `limit` rows.

use crate::exec::{self, Options};
use crate::wire::{cancelled, is_outcome_unknown, Control};
use crate::{KafkaConnection, PageShapes};
use engine_driver_kit::api::sql::codes;
use engine_driver_kit::api::{PageFlags, QueryRequest};
use engine_driver_kit::kafka::{self, Class};
use engine_driver_kit::{BackendError, OperationGuard, QueryOutput};
use serde_json::Value;
use std::sync::Arc;

const DEFAULT_PAGE_ROWS: u64 = 200;
const MAX_PAGE_ROWS: u64 = 100_000;

fn flag(request: &QueryRequest, name: &str) -> bool {
    request.payload.get(name).and_then(Value::as_bool) == Some(true)
}

fn refused(code: &'static str, message: impl Into<String>) -> BackendError {
    BackendError::with_code(code, message)
}

/// What a command ends with when a cancel was asked for while it ran. A change that may have been applied says so, cancelled or not,
/// and one that went through is reported as done. A read that "succeeded" anyway (the cancel raced the last fetch) did not produce the
/// rows the caller asked for.
fn settled<T>(result: Result<T, BackendError>, class: Class, cancel_requested: bool) -> Result<T, BackendError> {
    match result {
        Err(error) if cancel_requested && !is_outcome_unknown(&error) => Err(cancelled()),
        Ok(_) if cancel_requested && class == Class::Read => Err(cancelled()),
        other => other,
    }
}

pub(crate) fn open_query(
    connection: &KafkaConnection,
    request: &QueryRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput<PageShapes>, BackendError> {
    if request.kind != "sql" && request.kind != "sql_query" {
        return Err(refused("query.unsupported", "driver accepts kind=sql"));
    }
    let text = request.payload.get("sql").and_then(Value::as_str).unwrap_or_default();
    if text.trim().is_empty() {
        return Err(refused("query.bad_request", "missing command"));
    }
    let command = kafka::parse(text).map_err(|reason| refused("query.bad_request", reason))?;
    let class = command.class();
    if flag(request, "read_only") && class != Class::Read {
        return Err(refused(
            codes::QUERY_READ_ONLY_VIOLATION,
            format!("{} changes the cluster, and this connection is read-only", command.verb()),
        ));
    }
    if let (Class::Dangerous(reason), false) = (class, flag(request, "confirmed")) {
        return Err(refused(codes::QUERY_CONFIRMATION_REQUIRED, reason));
    }
    let run_to_end = flag(request, "run_to_end");
    if run_to_end && request.offset > 0 {
        return Err(refused("query.bad_request", "run_to_end takes offset 0"));
    }
    if request.offset > 0 && class != Class::Read {
        return Err(refused(codes::QUERY_NOT_PAGEABLE, "a command that changes something runs once, at offset 0"));
    }
    let limit = match request.limit {
        0 => DEFAULT_PAGE_ROWS,
        limit => limit.min(MAX_PAGE_ROWS),
    } as usize;
    connection.check_open("query.not_connected")?;
    let guard = connection.lock("query.busy", "query.not_connected")?;
    // `active` owns the gate: the operation stops being active before the connection is released.
    let active = operation.activate(guard)?;
    if active.cancel_requested() {
        return Err(cancelled());
    }
    let is_cancelled = || active.cancel_requested();
    let control = Control { cancelled: &is_cancelled, timeout: connection.request_timeout };
    let options = Options {
        offset: usize::try_from(request.offset).unwrap_or(usize::MAX),
        limit,
        show_internal: connection.show_internal,
    };
    let mut cluster = connection.cluster("query.not_connected")?;
    let outcome = exec::run(&mut cluster, command, &options, &control);
    let outcome = settled(outcome, class, active.cancel_requested())?;
    let batch = outcome.table.batch()?;
    Ok(QueryOutput {
        columns: outcome.table.page_columns(),
        batch,
        total_count: outcome.total,
        total_is_exact: false,
        flags: PageFlags { truncated: outcome.truncated, cancelled: false, read_only: true },
        context: outcome.shapes.map(Arc::new),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{outcome_unknown, CHANGE_UNCONFIRMED};

    #[test]
    fn a_change_that_went_through_is_done_despite_a_cancel_and_a_read_is_not() {
        let code = |result: Result<u8, BackendError>| result.map_err(|error| error.code.unwrap_or_default().into_owned());
        let failed = || Err(BackendError::with_code("connect.io", "gone"));
        for class in [Class::Write, Class::Dangerous("why")] {
            assert_eq!(code(settled(Ok(1), class, true)), Ok(1));
            assert_eq!(code(settled(Err(outcome_unknown(cancelled())), class, true)), Err(CHANGE_UNCONFIRMED.to_owned()));
            // Not sent: the cancel is all there is to say.
            assert_eq!(code(settled(failed(), class, true)), Err(codes::QUERY_CANCELLED.to_owned()));
        }
        assert_eq!(code(settled(Ok(1), Class::Read, true)), Err(codes::QUERY_CANCELLED.to_owned()));
        assert_eq!(code(settled(failed(), Class::Read, false)), Err("connect.io".to_owned()));
        assert_eq!(code(settled(Ok(1), Class::Read, false)), Ok(1));
    }
}
