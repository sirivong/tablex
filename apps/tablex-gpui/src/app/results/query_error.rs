//! The result area of a run that failed: what happened in a few words, the reason, what to do next, and the
//! driver's own text folded away.
use super::super::*;

/// Hosts named before the rest is a count.
const HOSTS_SHOWN: usize = 3;

/// A failure in the words of the result area.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::app) struct ErrorText {
    pub title: String,
    pub message: String,
    /// The driver's whole text, when `message` leaves some of it out.
    pub details: Option<String>,
    /// The server may have applied the change: nothing here may offer to send it again.
    pub outcome_unknown: bool,
    /// The connection is the problem, not the statement.
    pub connection: bool,
}

/// The reason in a driver's text: without the wire prefix, and without the fields the MongoDB client prints
/// around its own message (`Kind: <reason>, labels: {}, source: None, server response: None`).
fn reason_of(text: &str) -> &str {
    let text = crate::error_log::DriverRejection::parse(text)
        .and_then(|rejection| rejection.message_if_leading)
        .unwrap_or(text)
        .trim();
    let Some(kind) = text.strip_prefix("Kind: ") else { return text };
    kind.split(", labels: {").next().unwrap_or(kind).trim()
}

/// The hosts a MongoDB topology dump lists (`Servers: [ { Address: h:27017, ... }, ... ]`).
fn topology_hosts(text: &str) -> Vec<&str> {
    text.split("Address: ").skip(1).filter_map(|rest| rest.split([',', ' ', '}']).next()).filter(|host| !host.is_empty()).collect()
}

/// `text` as one readable line, for a card that has a title of its own.
pub(in crate::app) fn readable(text: &str) -> String {
    let reason = reason_of(text);
    if !reason.to_ascii_lowercase().contains("server selection timeout") {
        return reason.to_owned();
    }
    let hosts = topology_hosts(text);
    match hosts.len() {
        0 => t!("grid.no_server_answered").into_owned(),
        1..=HOSTS_SHOWN => t!("grid.no_answer_from", hosts = hosts.join(", ")).into_owned(),
        count => t!("grid.no_answer_from_more", hosts = hosts[..HOSTS_SHOWN].join(", "), count = count - HOSTS_SHOWN).into_owned(),
    }
}

pub(in crate::app) fn error_text(error: &str) -> ErrorText {
    let error = crate::sessions::redact_secrets(error);
    let whole = crate::error_log::DriverRejection::parse(&error).and_then(|rejection| rejection.message_if_leading).unwrap_or(&error).trim().to_owned();
    // Read first: such a message often says the connection was reset, and "run it again" would write twice.
    if crate::error_log::DriverRejection::parse(&error).is_some_and(|rejection| crate::sessions::is_commit_unknown_code(rejection.code)) {
        return ErrorText {
            title: t!("grid.error_unknown_title").into_owned(),
            message: t!("grid.commit_unknown", detail = whole).into_owned(),
            details: None,
            outcome_unknown: true,
            connection: false,
        };
    }
    let mut message = readable(&error);
    let connection = crate::sessions::is_connection_lost_error(&error);
    let title = if connection { t!("grid.error_connection_title") } else { t!("grid.error_title") }.into_owned();
    let details = (message != whole).then_some(whole);
    if crate::error_log::is_server_out_of_memory(&error) {
        message = format!("{}\n{message}", t!("grid.server_out_of_memory"));
    }
    ErrorText { title, message, details, outcome_unknown: false, connection }
}

impl AppRoot {
    /// `run`: the button that runs the tab again; not offered when the change may have been saved.
    pub(super) fn render_query_error(&self, tab_id: u64, error: &str, browse: bool, cx: &mut Context<Self>) -> AnyElement {
        let text = error_text(error);
        let open = self.view(tab_id).grid_ui.error_details && text.details.is_some();
        let copied = text.details.clone().unwrap_or_else(|| text.message.clone());
        let saved = self
            .workspace
            .tab(tab_id)
            .and_then(|tab| self.saved_connections.iter().find(|saved| saved.matches_id(&tab.connection_id)))
            .cloned();
        // The whole text can be selected; it scrolls when it is long.
        let block = |id: &'static str, text: &str, height: f32| {
            div()
                .id((id, tab_id))
                .w_full()
                .max_h(px(height))
                .overflow_y_scroll()
                .child(gpui_component::text::TextView::markdown((id, tab_id), super::super::navigator_status::problem_markdown(text)).selectable(true))
        };
        let actions = div()
            .flex()
            .flex_wrap()
            .justify_center()
            .gap(px(8.0))
            .when(!text.outcome_unknown, |this| {
                this.child(
                    Button::new(("result-error-retry", tab_id))
                        .debug_selector(|| "result-error-retry".into())
                        .icon(Icon::empty().path("icons/refresh-cw.svg").size(px(12.0)))
                        .label(if browse { t!("common.retry") } else { t!("grid.run_again") })
                        .compact()
                        .primary()
                        .on_click(cx.listener(move |this, _, window, cx| this.run_tab_as_its_run_button(tab_id, window, cx))),
                )
            })
            .when(text.connection && saved.is_some(), |this| {
                this.child(
                    Button::new(("result-error-edit", tab_id))
                        .debug_selector(|| "result-error-edit".into())
                        .label(t!("menu.edit_connection"))
                        .compact()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_connection_dialog_with_requirement(saved.clone(), false, window, cx);
                        })),
                )
            })
            .when(text.details.is_some(), |this| {
                this.child(
                    Button::new(("result-error-details-toggle", tab_id))
                        .debug_selector(|| "result-error-details-toggle".into())
                        .label(if open { t!("grid.hide_details") } else { t!("grid.show_details") })
                        .compact()
                        .ghost()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let ui = &mut this.view_mut(tab_id).grid_ui;
                            ui.error_details = !ui.error_details;
                            cx.notify();
                        })),
                )
            })
            .child(
                Button::new(("result-error-copy", tab_id))
                    .debug_selector(|| "result-error-copy".into())
                    .label(t!("grid.copy_error"))
                    .compact()
                    .ghost()
                    .on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(copied.clone()))),
            );
        div()
            .w_full()
            .max_w(px(640.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.0))
            // One line, not a big icon over a title: the pane under an editor is often only a few lines high.
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .debug_selector(|| "result-error-icon".into())
                            .flex_none()
                            .child(Icon::empty().path("icons/circle-x.svg").size(px(16.0)).text_color(theme::danger())),
                    )
                    .child(div().debug_selector(|| "result-error-title".into()).text_size(px(14.0)).text_color(theme::text()).child(text.title)),
            )
            .child(block("result-error-message", &text.message, 160.0).debug_selector(|| "result-error-text".into()).text_center().text_color(theme::text_muted()))
            .child(div().pt(px(4.0)).child(actions))
            .when_some(text.details.filter(|_| open), |this, details| {
                this.child(
                    block("result-error-details", &details, 200.0)
                        .debug_selector(|| "result-error-details".into())
                        .p(px(8.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme::border())
                        .bg(theme::surface())
                        .text_color(theme::text_muted()),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_PRIMARY: &str = "driver rejected the request: query.failed: Kind: Server selection timeout: No available servers. Topology: { Type: ReplicaSetNoPrimary, Set Name: rs0, Servers: [ { Address: db1.example:27017, Type: Unknown, Error: Kind: I/O error: timed out, labels: {}, source: None, server response: None }, { Address: db2.example:27017, Type: Unknown } ] }, labels: {}, source: None, server response: None";

    #[test]
    fn a_replica_set_that_does_not_answer_names_its_hosts_and_keeps_the_dump_as_details() {
        let text = error_text(NO_PRIMARY);
        assert!(text.connection && !text.outcome_unknown);
        assert!(text.message.contains("db1.example:27017, db2.example:27017") && !text.message.contains("Topology"), "{}", text.message);
        assert!(text.details.is_some_and(|details| details.starts_with("Kind: Server selection timeout") && details.contains("ReplicaSetNoPrimary")));
    }

    #[test]
    fn a_statement_the_server_refused_shows_its_reason_without_the_wrapping() {
        let text = error_text("driver rejected the request: query.failed: Kind: Command failed: Error code 2 (BadValue): unknown operator: $foo, labels: {}, source: None, server response: None");
        assert_eq!(text.message, "Command failed: Error code 2 (BadValue): unknown operator: $foo");
        assert!(!text.connection && text.details.is_some());
        let plain = error_text("driver rejected the request: query.failed: no such table: orders");
        assert_eq!((plain.message.as_str(), plain.details), ("no such table: orders", None), "nothing left out, nothing to unfold");
    }

    #[test]
    fn a_write_with_no_answer_is_not_said_to_have_failed_nor_offered_again() {
        let text = error_text("driver rejected the request: query.commit_unknown: connection reset by peer");
        assert!(text.outcome_unknown && !text.connection);
        assert!(text.message.contains("connection reset by peer") && !text.title.to_ascii_lowercase().contains("failed"), "{text:?}");
        // A reply cut by the network: the words of a lost connection do not come before the code.
        let cut = error_text("driver rejected the request: query.commit_unknown: Connection reset by peer (os error 104)").message;
        assert!(cut.starts_with("The server did not say whether") && cut.contains("Reload the table") && cut.contains("before you run it again"), "{cut}");
    }

    #[test]
    fn secrets_stay_out_of_the_message_and_the_details() {
        let text = error_text("driver rejected the request: query.failed: Kind: bad uri mongodb://u:hunter2@h/, labels: {}, source: None");
        assert!(!format!("{text:?}").contains("hunter2"), "{text:?}");
    }
}
