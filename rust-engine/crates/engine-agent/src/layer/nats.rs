//! `nats_read` and `nats_write`: the tools of a NATS connection (see `crate::nats` for what each request asks of the driver).
//!
//! A read needs access `read`, a change `read_write`. A change the connection's approval level asks about is put to the user as the
//! exact change (the target and its details as JSON) before anything is sent and checked again after the answer; every change leaves its
//! audit line before it runs, as a MongoDB write does. One that deletes or overwrites data is dangerous: it needs `dangerous: true` and a
//! front end that runs dangerous changes.

use super::*;
use crate::nats::{self, WritePlan};
use crate::tools::{NatsReadRequest, NatsWriteRequest, NatsWriteResult};

impl ToolLayer {
    fn require_nats(slot: &OpenSession, tool: ToolName) -> Result<(), AgentError> {
        if slot.info.kind == ConnectionKind::Nats {
            return Ok(());
        }
        Err(AgentError::Unsupported(format!(
            "`{}` is for NATS connections; this is {}",
            tool.as_str(),
            slot.info.kind.driver_id()
        )))
    }

    pub(super) fn nats_read(
        &self,
        request: NatsReadRequest,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<QueryResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let (info, _) = self.authorize(ToolName::NatsRead, &request.connection_id)?;
        let plan = nats::read_plan(&request)?;
        let (slot, _pinned) = self.session_slot(&info, trace)?;
        Self::require_nats(&slot, ToolName::NatsRead)?;
        let text = format!("{} {}", plan.kind, plan.payload);
        self.check_length(&text)?;
        trace.statement = Some(match &plan.object {
            Some(object) => format!("{object} {text}"),
            None => text,
        });
        let Some(_busy) = BusyGuard::acquire(&slot.busy) else {
            return Err(AgentError::Limit(
                "another statement is still running on this connection; wait for it or cancel it".into(),
            ));
        };
        let _active = ActiveStatement::begin(&slot, cancel)?;
        let timeout = info.statement_timeout(&self.limits);
        let watchdog = Watchdog::arm(cancel, timeout);
        let rows = self.limits.rows_for(request.limit);
        let outcome = slot.session.nats_query(plan.kind, plan.object.as_deref(), &plan.payload, rows, &self.limits, cancel);
        drop(watchdog);
        let result = outcome.map_err(|error| match error {
            AgentError::Cancelled if cancel.timed_out() => AgentError::Limit(format!(
                "the read was cancelled after the {} s statement timeout",
                timeout.as_secs()
            )),
            error => error,
        })?;
        trace.rows = Some(result.row_count as u64);
        Ok(result)
    }

    pub(super) fn nats_write(
        &self,
        request: NatsWriteRequest,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<NatsWriteResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let (info, _) = self.authorize(ToolName::NatsWrite, &request.connection_id)?;
        let plan = nats::write_plan(&request)?;
        let (slot, _pinned) = self.session_slot(&info, trace)?;
        Self::require_nats(&slot, ToolName::NatsWrite)?;
        let shown = serde_json::to_string_pretty(&plan.shown)
            .map_err(|error| AgentError::Internal(format!("the change cannot be shown: {error}")))?;
        self.check_length(&shown)?;
        // The record says what was changed, not only how: `stream_delete {}` names nothing.
        trace.statement = Some(match &plan.object {
            Some(object) => format!("{} {object} {}", plan.kind, plan.payload),
            None => format!("{} {}", plan.kind, plan.payload),
        });
        self.approve_nats_write(&plan, &shown, &info, &slot, cancel, trace)?;
        let Some(_busy) = BusyGuard::acquire(&slot.busy) else {
            return Err(AgentError::Limit(
                "another statement is still running on this connection; wait for it or cancel it".into(),
            ));
        };
        let _active = ActiveStatement::begin(&slot, cancel)?;
        // A change is audited BEFORE it is sent: if the record cannot be written, it is not sent.
        if let Some(audit) = &self.audit {
            let mut entry = AuditEntry::now(&self.front_end, ToolName::NatsWrite.as_str()).with_origin(&trace.origin);
            entry.connection_id = Some(info.id.chars().take(128).collect());
            entry.statement = trace.statement.as_ref().map(|text| slot.masks.redact(&mask_statement(text)));
            entry.outcome = "started".into();
            entry.approval = trace.approval.clone();
            if audit.record_blocking(entry).is_err() {
                return Err(AgentError::AuditUnavailable);
            }
        }
        let started = Instant::now();
        let timeout = info.statement_timeout(&self.limits);
        let watchdog = Watchdog::arm(cancel, timeout);
        let outcome = slot.session.nats_change(plan.kind, plan.object.as_deref(), &plan.payload, cancel);
        drop(watchdog);
        let affected = outcome.map_err(|error| match error {
            AgentError::Cancelled if cancel.timed_out() => AgentError::Limit(format!(
                "the change was cancelled after the {} s statement timeout; it may or may not have been applied",
                timeout.as_secs()
            )),
            error => error,
        })?;
        trace.rows = Some(affected);
        Ok(NatsWriteResult { affected, elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX) })
    }

    /// The question for a change of a NATS server: the target and the details as JSON. A yes is checked again against the connection and
    /// the front end's own conditions; anything else sends nothing.
    fn approve_nats_write(
        &self,
        plan: &WritePlan,
        shown: &str,
        info: &ConnectionInfo,
        slot: &OpenSession,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<(), AgentError> {
        const WHAT: &str = "NATS change";
        if let (Some(reason), false) = (plan.dangerous.as_deref(), self.approver.allows_dangerous(info)) {
            return Err(self.dangerous_not_run(WHAT, reason, info));
        }
        // No point asking the user for a change that could not be audited.
        if self.audit.as_ref().is_some_and(|audit| !audit.is_healthy()) {
            return Err(AgentError::AuditUnavailable);
        }
        let target = plan.object.as_deref().map(|name| clean_name(name, MAX_NAME_CHARS));
        let request = WriteApproval {
            connection_id: &info.id,
            connection_name: &info.name,
            connection_type: &info.connection_type.name,
            production: info.connection_type.production,
            language: Language::Other,
            database: None,
            collection: target.as_deref(),
            statement: shown,
            script: None,
            dangerous: plan.dangerous.as_deref(),
            approval: info.approval_level(),
            change: if plan.kind.contains("create") || plan.kind.contains("delete_bucket") || plan.kind.contains("delete_store") || plan.kind == "stream_update" || plan.kind == "stream_delete" {
                ChangeKind::Schema
            } else {
                ChangeKind::Data
            },
            transaction: None,
        };
        self.ask_approval(ToolName::NatsWrite, info, slot, &request, WHAT, "approved", cancel, trace).map(drop)
    }
}
