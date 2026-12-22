//! The server answers a publish or a subscription an account may not make with
//! `-ERR 'Permissions Violation ...'`, which the client hands to its event callback and to nothing
//! else: the publish reports success, the subscription stays silent and a request waits for its
//! timeout. The violations are kept here by subject, so the operation that caused one can say so
//! and no other operation is blamed for it.

use crate::BackendError;
use async_nats::{Client, Event, ServerError};
use futures_util::StreamExt;
use std::collections::VecDeque;
use std::future::Future;
use std::time::Duration;
use tokio::sync::watch;

/// The violations remembered; an operation only looks at those since it began.
const KEPT: usize = 256;
/// How long the event of a violation may take to be handed over after the reply that followed it.
const GRACE: Duration = Duration::from_millis(20);
/// How long [`Violations::round_trip`] waits for the server: no answer fails a change, so it is as long as an API call's.
const ROUND_TRIP: Duration = crate::js::API_TIMEOUT;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Violation {
    Publish(String),
    Subscribe { subject: String, queue: Option<String> },
}

#[derive(Debug, Default)]
struct Log {
    /// Violations seen since the connection was made: each is numbered by it.
    count: u64,
    entries: VecDeque<(u64, Violation)>,
}

#[derive(Debug, Default)]
pub(crate) struct Violations {
    log: watch::Sender<Log>,
}

/// The first `"..."` of a server message (Go's quoting: `\"` and `\\`), and what follows it.
fn quoted(text: &str) -> Option<(String, &str)> {
    let text = &text[text.find('"')? + 1..];
    let mut chars = text.char_indices();
    let mut out = String::new();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Some((out, &text[at + 1..])),
            '\\' => out.push(chars.next()?.1),
            c => out.push(c),
        }
    }
    None
}

/// `Permissions Violation for Publish to "a.b"`, `... for Subscription to "a.>" using queue "q"`,
/// `... for Publish with Reply of "r"`.
fn parse(text: &str) -> Option<Violation> {
    let lower = text.to_ascii_lowercase();
    let after = |marker: &str| lower.find(marker).map(|at| &text[at + marker.len()..]);
    if let Some(rest) = after("permissions violation for publish to").or_else(|| after("permissions violation for publish with reply of")) {
        return quoted(rest).map(|(subject, _)| Violation::Publish(subject));
    }
    let (subject, rest) = quoted(after("permissions violation for subscription to")?)?;
    Some(Violation::Subscribe { subject, queue: quoted(rest).map(|(queue, _)| queue) })
}

/// The failure of an operation the account may not do; `area` is `query` or `mutation`.
pub(crate) fn denied(area: &str, what: &str, subject: &str) -> BackendError {
    BackendError::with_code(
        format!("{area}.permission_denied"),
        format!("permissions violation: the server does not allow this account to {what} `{subject}`"),
    )
}

/// Whether `subject` is a JetStream, Key-Value or Object store subject that names the stream, bucket or store `name`. Deleting a
/// browse consumer is left out: it is best effort, and the page read before it is good.
pub(crate) fn names(subject: &str, name: &str) -> bool {
    subject.starts_with('$')
        && !subject.starts_with("$JS.API.CONSUMER.DELETE.")
        && subject.split('.').any(|token| token == name || token.strip_prefix("KV_") == Some(name) || token.strip_prefix("OBJ_") == Some(name))
}

impl Violations {
    /// The client's event callback.
    pub(crate) fn note(&self, event: &Event) {
        let Event::ServerError(ServerError::Other(text)) = event else { return };
        let Some(violation) = parse(text) else { return };
        self.log.send_modify(|log| {
            log.count += 1;
            log.entries.push_back((log.count, violation));
            if log.entries.len() > KEPT {
                log.entries.pop_front();
            }
        });
    }

    /// The point an operation looks from.
    pub(crate) fn mark(&self) -> u64 {
        self.log.borrow().count
    }

    fn find_publish(log: &Log, mark: u64, matches: &impl Fn(&str) -> bool) -> Option<String> {
        log.entries.iter().filter(|(number, _)| *number > mark).find_map(|(_, violation)| match violation {
            Violation::Publish(subject) if matches(subject) => Some(subject.clone()),
            _ => None,
        })
    }

    /// The first subject since `mark` that was refused to publish to and that `matches`.
    pub(crate) fn published(&self, mark: u64, matches: impl Fn(&str) -> bool) -> Option<String> {
        Self::find_publish(&self.log.borrow(), mark, &matches)
    }

    /// Whether the subscription was refused since `mark`.
    pub(crate) fn subscribed(&self, mark: u64, subject: &str, queue: Option<&str>) -> bool {
        self.log.borrow().entries.iter().filter(|(number, _)| *number > mark).any(|(_, violation)| {
            matches!(violation, Violation::Subscribe { subject: refused, queue: group } if refused == subject && group.as_deref() == queue)
        })
    }

    /// Returns what `find` finds in the log, as soon as it does.
    async fn wait_for<T>(&self, find: impl Fn(&Log) -> Option<T>) -> T {
        let mut log = self.log.subscribe();
        loop {
            if let Some(found) = find(&log.borrow_and_update()) {
                return found;
            }
            if log.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }

    /// Returns when a publish to `subject` is refused after `mark`.
    pub(crate) async fn refused(&self, mark: u64, subject: &str) {
        self.wait_for(|log| Self::find_publish(log, mark, &|refused| refused == subject)).await;
    }

    /// `future`, ended at once when the server refuses a publish it made (the request would only time out).
    pub(crate) async fn watched<T>(
        &self,
        area: &str,
        matches: impl Fn(&str) -> bool,
        future: impl Future<Output = Result<T, BackendError>>,
    ) -> Result<T, BackendError> {
        let mark = self.mark();
        let refused = |subject: &str| denied(area, "publish to", subject);
        tokio::select! {
            biased;
            outcome = future => outcome.map_err(|error| self.published(mark, &matches).map_or(error, |subject| refused(&subject))),
            subject = self.wait_for(|log| Self::find_publish(log, mark, &matches)) => Err(refused(&subject)),
        }
    }

    /// Waits until the violations of everything sent before this call are known: the server answers in order, so its answer to what
    /// is sent after comes after them. That is a new inbox the client subscribes to and then publishes to: the message comes back, or
    /// the account is told it may not publish it or may not subscribe to it, and each is an answer. `false`: none came, so nothing is
    /// known of what was sent before (a half-open connection, a link slower than the wait).
    pub(crate) async fn round_trip(&self, client: &Client) -> bool {
        let probe = client.new_inbox();
        let mark = self.mark();
        let Ok(mut echo) = client.subscribe(probe.clone()).await else { return false };
        if client.publish(probe.clone(), Default::default()).await.is_err() {
            return false;
        }
        let refused = |log: &Log| Self::find_refusal(log, mark, &probe);
        tokio::select! {
            echoed = tokio::time::timeout(ROUND_TRIP, echo.next()) => match echoed {
                Ok(Some(_)) => {
                    // The violations before it are on their way to the log.
                    tokio::time::sleep(GRACE).await;
                    true
                }
                _ => refused(&self.log.borrow()).is_some(),
            },
            () = self.wait_for(refused) => true,
        }
    }

    /// A violation since `mark` of publishing or subscribing to `subject`.
    fn find_refusal(log: &Log, mark: u64, subject: &str) -> Option<()> {
        log.entries.iter().filter(|(number, _)| *number > mark).find_map(|(_, violation)| match violation {
            Violation::Publish(refused) | Violation::Subscribe { subject: refused, .. } => (refused == subject).then_some(()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_servers_violations_are_read() {
        assert_eq!(parse(r#"Permissions Violation for Publish to "a.b""#), Some(Violation::Publish("a.b".into())));
        assert_eq!(parse(r#"Permissions Violation for Publish with Reply of "r.1""#), Some(Violation::Publish("r.1".into())));
        assert_eq!(parse(r#"Permissions Violation for Subscription to "a.>""#), Some(Violation::Subscribe { subject: "a.>".into(), queue: None }));
        assert_eq!(
            parse(r#"permissions violation for subscription to "A.\"x" using queue "q""#),
            Some(Violation::Subscribe { subject: "A.\"x".into(), queue: Some("q".into()) })
        );
        assert_eq!(parse("Maximum Payload Violation"), None);
        assert_eq!(parse("Permissions Violation for Publish to nothing"), None);
    }

    #[test]
    fn a_violation_is_blamed_on_the_operation_that_names_its_subject_and_began_before_it() {
        let violations = Violations::default();
        let before = violations.mark();
        violations.note(&Event::ServerError(ServerError::Other(r#"Permissions Violation for Publish to "$JS.API.STREAM.LIST""#.into())));
        assert_eq!(violations.published(before, |subject| names(subject, "orders")), None, "another operation's");
        assert!(violations.published(before, |subject| subject == "$JS.API.STREAM.LIST").is_some());
        assert_eq!(violations.published(violations.mark(), |_| true), None, "an earlier one");
    }

    #[test]
    fn a_refused_subscription_of_the_probe_is_an_answer_too() {
        let violations = Violations::default();
        let mark = violations.mark();
        violations.note(&Event::ServerError(ServerError::Other(r#"Permissions Violation for Subscription to "_INBOX.probe""#.into())));
        assert!(Violations::find_refusal(&violations.log.borrow(), mark, "_INBOX.probe").is_some());
        assert!(Violations::find_refusal(&violations.log.borrow(), mark, "_INBOX.other").is_none());
        assert!(Violations::find_refusal(&violations.log.borrow(), violations.mark(), "_INBOX.probe").is_none());
    }

    #[test]
    fn a_subject_names_a_stream_bucket_or_store() {
        for (subject, name) in [("$JS.API.STREAM.INFO.orders", "orders"), ("$JS.API.STREAM.INFO.KV_cfg", "cfg"), ("$KV.cfg.a.b", "cfg"), ("$O.files.C.x", "files"), ("$JS.API.CONSUMER.MSG.NEXT.OBJ_files.c", "files")] {
            assert!(names(subject, name), "{subject}");
        }
        assert!(!names("orders.new", "orders"));
        assert!(!names("$JS.API.CONSUMER.DELETE.orders.tablex-browse-1", "orders"));
        assert!(!names("$JS.API.STREAM.INFO.orders2", "orders"));
    }
}
