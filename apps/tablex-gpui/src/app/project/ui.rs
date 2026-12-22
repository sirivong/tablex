//! What the user sees and does with a project: the header's menu and Git panel (pull, commit, push, refresh), the
//! trust question, saved queries (open, new), "Add to Project…" and the edit and removal of a project connection.

use super::*;
use crate::app::mongo_admin_view::{entry_item, Entry};
use crate::app::tunnel_ui::{open_decision, Decision};
use crate::workspace::TabMetadata;
use crate::sql_file;
use crate::ssh_tunnel::ConnectFailure;
use engine_connect::records::RuntimeUri;
use gpui::WeakEntity;
use gpui_component::menu::PopupMenu;
use std::rc::Rc;

/// A Git command of the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum GitOp {
    Pull,
    Push,
    Refresh,
}

/// The connect that waits for the answer to "Trust this project?".
#[derive(Clone)]
pub(in crate::app) struct Resume {
    saved: SavedConnection,
    uri_override: Option<RuntimeUri>,
    attempt: u64,
}

fn entry(selector: &'static str, label: std::borrow::Cow<'static, str>, icon: &'static str) -> Entry {
    Entry { selector, label, icon: Icon::empty().path(icon).size(px(12.0)), disabled: None, destructive: false }
}

/// The menu of a project's header: New Query, the Git panel's actions, Trust, Close.
pub(in crate::app) fn build_project_menu(menu: PopupMenu, root: WeakEntity<AppRoot>, project: String, cx: &mut gpui::App) -> PopupMenu {
    let state = root
        .update(cx, |this, _| {
            this.projects.project(&project).map(|open| (open.git.is_some(), open.git_busy.clone(), open.trusted, open.read_only()))
        })
        .ok()
        .flatten();
    let Some((has_git, busy, trusted, read_only)) = state else {
        return menu;
    };
    let wait = |mut entry: Entry| {
        if let Some(op) = &busy {
            entry.disabled = Some(t!("project.git_busy", op = op.as_str()).into_owned().into());
        }
        entry
    };
    let (query_root, query_project) = (root.clone(), project.clone());
    let mut new_query = entry("project-menu-new-query", t!("titlebar.new_query"), "icons/square-terminal.svg");
    if read_only {
        new_query.disabled = Some(t!("project.opened_read_only"));
    }
    let mut menu = menu.item(entry_item(new_query, move |_, app| {
        let _ = query_root.update(app, |this, cx| this.new_project_query(&query_project, None, cx));
    }));
    if has_git {
        let git_item = |selector: &'static str, label: std::borrow::Cow<'static, str>, icon: &'static str, op: Option<GitOp>| {
            let root = root.clone();
            let project = project.clone();
            entry_item(wait(entry(selector, label, icon)), move |_, app| {
                let _ = root.update(app, |this, cx| match op {
                    Some(op) => this.run_project_git(&project, op, cx),
                    None => this.open_commit_dialog(&project, cx),
                });
            })
        };
        menu = menu
            .separator()
            .item(git_item("project-menu-pull", t!("project.pull"), "icons/download.svg", Some(GitOp::Pull)))
            .item(git_item("project-menu-commit", t!("project.commit"), "icons/check.svg", None))
            .item(git_item("project-menu-push", t!("project.push"), "icons/upload.svg", Some(GitOp::Push)))
            .item(git_item("project-menu-refresh", t!("project.refresh"), "icons/refresh-cw.svg", Some(GitOp::Refresh)));
    }
    menu = menu.separator();
    if !trusted {
        let (trust_root, trust_project) = (root.clone(), project.clone());
        menu = menu.item(entry_item(entry("project-menu-trust", t!("project.trust_menu"), "icons/check.svg"), move |_, app| {
            let _ = trust_root.update(app, |this, cx| this.ask_to_trust_project(PathBuf::from(&trust_project), None, cx));
        }));
    }
    menu.item(entry_item(entry("project-menu-close", t!("project.close"), "icons/circle-x.svg"), move |_, app| {
        let _ = root.update(app, |this, cx| this.close_project(&project, cx));
    }))
}

/// The menu of a row of `queries/`: a folder starts a query in it, a file opens.
pub(in crate::app) fn build_project_entry_menu(menu: PopupMenu, root: WeakEntity<AppRoot>, project: String, path: String, dir: bool) -> PopupMenu {
    if dir {
        return menu.item(entry_item(entry("project-menu-new-query-here", t!("titlebar.new_query"), "icons/square-terminal.svg"), move |_, app| {
            let _ = root.update(app, |this, cx| this.new_project_query(&project, Some(&path), cx));
        }));
    }
    let (open_root, open_project, open_path) = (root.clone(), project.clone(), path.clone());
    menu.item(entry_item(entry("project-menu-open-query", t!("sidebar.open"), "icons/file.svg"), move |_, app| {
        let _ = open_root.update(app, |this, cx| this.open_project_query(&open_project, &open_path, None, cx));
    }))
    .item(entry_item(entry("project-menu-copy-path", t!("project.copy_path"), "icons/copy-plus.svg"), move |_, app| {
        app.write_to_clipboard(gpui::ClipboardItem::new_string(path.clone()));
    }))
}

/// An error as long as a notification can hold.
fn shorten(text: &str) -> String {
    const LIMIT: usize = 600;
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(LIMIT).collect();
    cut.push('…');
    cut
}

/// The letter and colour a changed path has in the Commit dialog: what the commit does with it (the first status letter
/// that is not `.`; a file Git does not know yet is added).
fn change_badge(code: &str) -> (&'static str, gpui::Rgba) {
    match code.chars().find(|letter| *letter != '.').unwrap_or('M') {
        '?' | 'A' | 'C' => ("A", theme::success()),
        'D' => ("D", theme::danger()),
        'U' => ("U", theme::danger()),
        'R' => ("R", theme::text_muted()),
        _ => ("M", theme::warning()),
    }
}

fn paragraph(text: impl Into<gpui::SharedString>) -> AnyElement {
    div().text_size(px(12.0)).text_color(theme::text_muted()).child(text.into()).into_any_element()
}

fn mono_box(text: String, selector: &'static str) -> AnyElement {
    div()
        .debug_selector(move || selector.into())
        .px(px(8.0))
        .py(px(5.0))
        .rounded(px(4.0))
        .border_1()
        .border_color(theme::border())
        .bg(theme::surface())
        .text_size(px(12.0))
        .text_color(theme::text())
        .font_family("Menlo")
        .child(text)
        .into_any_element()
}

impl AppRoot {
    // ---- trust -------------------------------------------------------------------------------------

    /// "Trust this project?": a folder comes from other people. Until it is trusted its SSH tunnel and proxy are
    /// off and a connect asks first; nothing in it is ever run. `resume` is the connect that waits for the answer
    /// (`None`: the question was asked when the project opened). `false` when there is no window to ask in.
    pub(in crate::app) fn ask_to_trust_project(&mut self, root: PathBuf, resume: Option<Resume>, cx: &mut Context<Self>) -> bool {
        #[cfg(test)]
        self.projects.opened_dialogs.push("project-trust");
        let app = cx.entity().downgrade();
        let name = self.projects.project(&root.to_string_lossy()).map(OpenProject::name).unwrap_or_default();
        self.with_ui_window(cx, move |window, cx| {
            let (ok_app, cancel_app) = (app.clone(), app);
            let (ok_root, cancel_resume, ok_resume) = (root.clone(), resume.clone(), resume);
            let shown = root.display().to_string();
            open_decision(
                window,
                cx,
                Decision {
                    title: t!("project.trust_title", name = name).into_owned(),
                    width: 480.0,
                    body: Rc::new(move || {
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(paragraph(t!("project.trust_body")))
                            .child(mono_box(shown.clone(), "project-trust-path"))
                            .into_any_element()
                    }),
                    ok: Some((tstatic!("project.trust"), "project-trust-ok")),
                    cancel: (tstatic!("project.trust_not_now"), "project-trust-cancel"),
                    // Enter declines: trusting is deliberate.
                    enter_accepts: false,
                    on_done: Rc::new(|_, _| {}),
                    focus: None,
                    on_ok: Rc::new(move |_, cx| {
                        let (root, resume) = (ok_root.clone(), ok_resume.clone());
                        let _ = ok_app.update(cx, |this, cx| {
                            this.trust_project(&root, cx);
                            if let Some(resume) = resume {
                                let key = resume.saved.id.to_string();
                                if this.attempt_is_current(&key, resume.attempt) {
                                    let latest = this.saved_connections.iter().find(|saved| saved.matches_id(&key)).cloned().unwrap_or(resume.saved);
                                    this.continue_connect(latest, resume.uri_override, resume.attempt, cx);
                                }
                            }
                        });
                    }),
                    on_cancel: Rc::new(move |_, cx| {
                        let resume = cancel_resume.clone();
                        let _ = cancel_app.update(cx, |this, cx| {
                            if let Some(resume) = resume {
                                this.cancel_project_attempt(&resume.saved.id.to_string(), resume.attempt, cx);
                            }
                        });
                    }),
                },
            );
        })
    }

    /// A connect attempt of a project connection, called before the password, driver and tunnel steps: a
    /// connection whose file or environment is wrong fails with the reason (the variable is named), one of a
    /// folder nobody trusted asks first. `true`: the attempt is parked or failed here.
    pub(in crate::app) fn gate_project_connect(&mut self, saved: &SavedConnection, uri_override: &Option<RuntimeUri>, attempt: u64, cx: &mut Context<Self>) -> bool {
        let key = saved.id.to_string();
        let Some((project, connection)) = self.projects.connection(&key) else {
            return false;
        };
        let (root, trusted, error) = (project.root.clone(), project.trusted, connection.error.clone());
        if let Some(error) = error {
            let message = match &error {
                files::ProjectError::SecretEnv { name, file } => t!("project.secret_env", name = name.as_str(), file = file.as_str()).into_owned(),
                other => other.to_string(),
            };
            self.fail_driver_connect(&key, attempt, ConnectFailure::Message(message), cx);
            return true;
        }
        if trusted {
            return false;
        }
        let resume = Resume { saved: saved.clone(), uri_override: uri_override.clone(), attempt };
        let asked = !self.connection_ui.background_connect && self.ask_to_trust_project(root, Some(resume), cx);
        if !asked {
            self.fail_driver_connect(&key, attempt, ConnectFailure::Message(t!("project.untrusted_connect").into_owned()), cx);
        }
        true
    }

    /// The user declined to trust: the connection stays disconnected and what waited for it is dropped.
    pub(in crate::app) fn cancel_project_attempt(&mut self, key: &str, attempt: u64, cx: &mut Context<Self>) {
        if !self.attempt_is_current(key, attempt) {
            return;
        }
        self.sessions.disconnect(key);
        self.discard_pending_runs(key, attempt, &t!("project.connect_cancelled"), cx);
        self.navigator_ui.pending_loads.remove(key);
        self.navigator_ui.create_database_after_connect.remove(key);
        self.navigator.reset_node(&NavigatorNodeId::Connection { connection: key.to_owned() });
        self.navigator_ui.generation = self.navigator.generation();
        self.assistant_mention_loaded(false, cx);
        self.sync_sidebar_connections(cx);
        cx.notify();
    }

    // ---- Git ---------------------------------------------------------------------------------------

    /// Pull, Push or Refresh of the project's repository: run off the UI thread with a timeout; a failure shows
    /// what git wrote on stderr (error log and notification) and changes nothing.
    pub(in crate::app) fn run_project_git(&mut self, project: &str, op: GitOp, cx: &mut Context<Self>) {
        let Some(open) = self.projects.project_mut(Path::new(project)) else {
            return;
        };
        if open.git_busy.is_some() || open.git.is_none() {
            return;
        }
        let (label, done) = match op {
            GitOp::Pull => (t!("project.op_pull").into_owned(), Some(t!("project.pulled").into_owned())),
            GitOp::Push => (t!("project.op_push").into_owned(), Some(t!("project.pushed").into_owned())),
            GitOp::Refresh => (t!("project.op_refresh").into_owned(), None),
        };
        // The label is shown in the header while the command runs.
        open.git_busy = Some(label.clone());
        let root = open.root.clone();
        self.sync_project_nav();
        let job = cx.background_executor().spawn({
            let root = root.clone();
            async move {
                smol::unblock(move || match op {
                    GitOp::Pull => git::pull(&root).map(|_| ()),
                    GitOp::Push => git::push(&root).map(|_| ()),
                    GitOp::Refresh => Ok(()),
                })
                .await
            }
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| this.git_finished(&root, &label, op, done, result, cx));
        })
        .detach();
    }

    fn git_finished(&mut self, root: &Path, label: &str, op: GitOp, done: Option<String>, result: Result<(), git::GitError>, cx: &mut Context<Self>) {
        if let Some(open) = self.projects.project_mut(root) {
            open.git_busy = None;
        }
        match result {
            Ok(()) => {
                if let Some(done) = done {
                    self.project_notice(&done, cx);
                }
            }
            Err(error) => {
                let message = shorten(&t!("project.git_failed", op = label, error = error.to_string()));
                self.report_error(Area::App, None, &message);
                self.project_notice(&message, cx);
            }
        }
        if op == GitOp::Pull {
            // Files may have changed under the open tabs: each is looked at the next time it is drawn.
            self.mark_files_stale(cx);
        }
        // Whatever happened, the panel shows the repository as it is now.
        self.sync_project_nav();
        self.rescan_project(root.to_owned(), cx);
    }

    /// Commit…: the changed files of the project first, then the message. Only the files under the project folder
    /// are staged and committed.
    pub(in crate::app) fn open_commit_dialog(&mut self, project: &str, cx: &mut Context<Self>) {
        let Some(open) = self.projects.project(project) else {
            return;
        };
        if open.git_busy.is_some() || open.git.is_none() {
            return;
        }
        let root = open.root.clone();
        // Read now, not shown from the last look: the list is what the commit will take.
        let job = cx.background_executor().spawn({
            let root = root.clone();
            async move { smol::unblock(move || git::status(&root)).await }
        });
        cx.spawn(async move |this, cx| {
            let status = job.await;
            let _ = this.update(cx, |this, cx| match status {
                Ok(status) if status.changes.is_empty() => this.project_notice(&t!("project.nothing_to_commit"), cx),
                Ok(status) => this.show_commit_dialog(root, status.changes, String::new(), cx),
                Err(error) => {
                    let message = shorten(&t!("project.git_failed", op = t!("project.commit"), error = error.to_string()));
                    this.report_error(Area::App, None, &message);
                    this.project_notice(&message, cx);
                }
            });
        })
        .detach();
    }

    fn show_commit_dialog(&mut self, root: PathBuf, changes: Vec<git::Change>, message: String, cx: &mut Context<Self>) {
        #[cfg(test)]
        self.projects.opened_dialogs.push("project-commit");
        let app = cx.entity().downgrade();
        self.with_ui_window(cx, move |window, cx| {
            let input = cx.new(|cx| {
                let mut state = InputState::new(window, cx).placeholder(t!("project.commit_message").into_owned());
                state.set_value(message.clone(), window, cx);
                state
            });
            let (body_input, ok_input) = (input.clone(), input.clone());
            let (body_changes, ok_changes, ok_root) = (changes.clone(), changes, root.clone());
            open_decision(
                window,
                cx,
                Decision {
                    title: t!("project.commit_title").into_owned(),
                    width: 520.0,
                    body: Rc::new(move || {
                        const SHOWN: usize = 200;
                        // Scrolls: a project with many changes must not hide files of the list the commit takes.
                        let mut list = div().id("project-commit-files").flex().flex_col().gap(px(2.0)).max_h(px(220.0)).overflow_y_scroll().debug_selector(|| "project-commit-files".into());
                        for change in body_changes.iter().take(SHOWN) {
                            let (letter, color) = change_badge(&change.code);
                            list = list.child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .gap(px(8.0))
                                    .text_size(px(12.0))
                                    .font_family("Menlo")
                                    .child(div().w(px(12.0)).flex_shrink_0().text_color(color).child(letter))
                                    .child(div().min_w(px(0.0)).truncate().text_color(theme::text()).child(change.path.clone())),
                            );
                        }
                        if body_changes.len() > SHOWN {
                            list = list.child(paragraph(t!("project.commit_more", count = body_changes.len() - SHOWN)));
                        }
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(paragraph(t!("project.commit_files", count = body_changes.len())))
                            .child(list)
                            .child(div().debug_selector(|| "project-commit-message".into()).child(Input::new(&body_input)))
                            .into_any_element()
                    }),
                    ok: Some((tstatic!("project.commit_ok"), "project-commit-ok")),
                    cancel: (tstatic!("app_dialogs.cancel"), "project-commit-cancel"),
                    enter_accepts: true,
                    on_done: Rc::new(|_, _| {}),
                    focus: Some(input.clone()),
                    on_ok: Rc::new(move |_, cx| {
                        let text = ok_input.read(cx).value().trim().to_owned();
                        let (root, changes) = (ok_root.clone(), ok_changes.clone());
                        let _ = app.update(cx, |this, cx| {
                            if text.is_empty() {
                                // No message: the dialog comes back, with the files again.
                                this.project_notice(&t!("project.commit_needs_message"), cx);
                                this.show_commit_dialog(root, changes, String::new(), cx);
                            } else {
                                this.commit_project(root, text, changes, cx);
                            }
                        });
                    }),
                    on_cancel: Rc::new(|_, _| {}),
                },
            );
        });
    }

    /// Commits exactly `changes`, the files the dialog showed.
    fn commit_project(&mut self, root: PathBuf, message: String, changes: Vec<git::Change>, cx: &mut Context<Self>) {
        let Some(open) = self.projects.project_mut(&root) else {
            return;
        };
        let label = t!("project.op_commit").into_owned();
        open.git_busy = Some(label.clone());
        self.sync_project_nav();
        let job = cx.background_executor().spawn({
            let root = root.clone();
            async move { smol::unblock(move || git::commit(&root, &message, &changes).map(|_| ())).await }
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| this.git_finished(&root, &label, GitOp::Refresh, Some(t!("project.committed").into_owned()), result, cx));
        })
        .detach();
    }

    // ---- saved queries -----------------------------------------------------------------------------

    /// Opens `relative` (a `.sql` file of the project's `queries/`) in a query tab bound to the file, so Save writes
    /// it: on the connection its first line names (`-- tablex: connection=<slug>`), else the selected one.
    pub(in crate::app) fn open_project_query(&mut self, project: &str, relative: &str, selected: Option<String>, cx: &mut Context<Self>) {
        let root = PathBuf::from(project);
        // The file the same guards the saved scripts have: no link on the way out of the project.
        if let Err(error) = crate::saved_sql::no_symlinks(&root, Path::new(relative)) {
            return self.project_failed(&error, cx);
        }
        let path = root.join(relative);
        let app = cx.entity().downgrade();
        self.with_ui_window(cx, move |window, cx| {
            let _ = app.update(cx, |this, cx| this.open_project_query_in(root, path, selected, window, cx));
        });
    }

    fn open_project_query_in(&mut self, root: PathBuf, path: PathBuf, selected: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.workspace.tabs().iter().find(|tab| tab.file.as_ref().is_some_and(|file| file.path == path)).map(|tab| tab.id) {
            self.workspace.activate_tab(tab);
            cx.notify();
            return;
        }
        let read_path = path.clone();
        let read = cx.background_executor().spawn(async move { smol::unblock(move || sql_file::read_stamped(&read_path)).await });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = read.await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok((text, stamp)) => {
                    let metadata = this.project_query_metadata(&root, &text, selected, cx);
                    this.show_opened_file(path, text, stamp, metadata, window, cx);
                }
                Err(error) => this.project_failed(&error.to_string(), cx),
            });
        })
        .detach();
    }

    /// Where a project query opens: the connection of its first line, else the connection that was selected in the
    /// tree, else the project's only connection, else beside the active tab (`None`).
    fn project_query_metadata(&mut self, root: &Path, text: &str, selected: Option<String>, cx: &mut Context<Self>) -> Option<TabMetadata> {
        let bound = files::parse_binding(text).map(str::to_owned);
        if let Some(slug) = bound {
            let found = self
                .projects
                .project(&root.to_string_lossy())
                .and_then(|open| open.connections.iter().find(|connection| connection.slug == slug))
                .and_then(|connection| uuid::Uuid::parse_str(&connection.record.id).ok());
            match found {
                Some(id) => return Some(TabMetadata { connection_id: id.to_string(), ..Default::default() }),
                None => self.project_notice(&t!("project.unknown_connection", slug = slug), cx),
            }
        }
        let only = self.projects.project(&root.to_string_lossy()).filter(|open| open.connections.len() == 1).map(|open| open.connections[0].record.id.to_lowercase());
        let chosen = selected.or_else(|| self.navigator.selected().and_then(navigator_ui::row_connection_id).map(str::to_owned)).or(only)?;
        self.is_sql_connection(&chosen).then(|| TabMetadata { connection_id: chosen, ..Default::default() })
    }

    /// New Query in a project: a file of `queries/` (of `folder` below it), bound to the selected connection of the
    /// project, or to its only one; the file is opened in a tab.
    pub(in crate::app) fn new_project_query(&mut self, project: &str, folder: Option<&str>, cx: &mut Context<Self>) {
        let Some(open) = self.projects.project(project) else {
            return;
        };
        if open.read_only() {
            return self.project_notice(&t!("project.opened_read_only"), cx);
        }
        let selected = self.navigator.selected().and_then(navigator_ui::row_connection_id).and_then(|id| open.connections.iter().find(|connection| connection.record.id.eq_ignore_ascii_case(id)));
        let slug = selected.or_else(|| (open.connections.len() == 1).then(|| &open.connections[0])).map(|connection| connection.slug.clone());
        let folder = folder.filter(|folder| folder.starts_with(files::QUERIES_DIR)).unwrap_or(files::QUERIES_DIR).to_owned();
        let root = open.root.clone();
        let directory = root.join(&folder);
        if let Err(error) = crate::saved_sql::no_symlinks(&root, Path::new(&folder)) {
            return self.project_failed(&error, cx);
        }
        let mut name = "query.sql".to_owned();
        for n in 2..1000 {
            if !directory.join(&name).exists() {
                break;
            }
            name = format!("query-{n}.sql");
        }
        let text = slug.map(|slug| format!("{}\n", files::binding_line(&slug))).unwrap_or_default();
        let written = std::fs::create_dir_all(&directory).and_then(|()| {
            std::fs::OpenOptions::new().write(true).create_new(true).open(directory.join(&name)).and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes()))
        });
        if let Err(error) = written {
            return self.project_failed(&t!("project.cannot_write", path = directory.join(&name).display().to_string(), error = error.to_string()), cx);
        }
        self.rescan_project(root, cx);
        self.open_project_query(project, &format!("{folder}/{name}"), None, cx);
    }

    // ---- connections of projects -------------------------------------------------------------------

    /// The record of a connection kept in the app (not a project's).
    fn stored_record(&self, connection: &str) -> Option<SavedConnectionRecord> {
        engine_connect::connect::accounts_of(connection).iter().find_map(|id| engine_storage::connection::get_connection(id).ok().flatten())
    }

    /// "Add to Project…": the connection's file in `connections/`, without a secret (what the existing export
    /// writes: no password, no secret option, no secret of a tunnel). The password stays where it is; a teammate
    /// is asked for theirs the first time.
    pub(in crate::app) fn add_connection_to_project(&mut self, connection: &str, project: &str, cx: &mut Context<Self>) {
        let Some(record) = self.stored_record(connection) else {
            return self.project_notice(&t!("project.cannot_add"), cx);
        };
        let root = PathBuf::from(project);
        let result = files::ConnectionFile::from_record(&record).and_then(|file| files::add_connection(&root, &record.name, &file));
        match result {
            Ok(slug) => {
                self.project_notice(&t!("project.added", name = record.name.clone(), slug = slug), cx);
                self.reload_project_now(&root, cx);
            }
            Err(error) => self.project_failed(&t!("project.cannot_add_error", error = error.to_string()), cx),
        }
    }

    /// The project's files were changed (by this app): they are read again off the UI thread, and what they say goes in
    /// the list (with the queries and Git state) when the scan ends.
    pub(in crate::app) fn reload_project_now(&mut self, root: &Path, cx: &mut Context<Self>) {
        self.rescan_project(root.to_owned(), cx);
    }

    /// The folder and slug of a project connection.
    pub(in crate::app) fn project_slot_of(&self, id: &str) -> Option<(PathBuf, String)> {
        self.projects.connection(id).map(|(project, connection)| (project.root.clone(), connection.slug.clone()))
    }

    /// The file of a project connection, as the project names it (`connections/orders.toml`).
    pub(in crate::app) fn project_connection_file(&self, id: &str) -> Option<String> {
        self.projects.connection(id).map(|(_, connection)| format!("{}/{}.toml", files::CONNECTIONS_DIR, connection.slug))
    }

    /// The saved record of a project connection (what an edit starts from).
    pub(in crate::app) fn project_record(&self, id: &str) -> Option<SavedConnectionRecord> {
        self.projects.connection(id).map(|(_, connection)| connection.record.clone())
    }

    /// What saving an edit of the project connection `id` writes: the file, and what it said before. `None`: not a
    /// project's connection. `Err`: it is one, but its file cannot be written back, so the save writes nothing (a
    /// project connection never goes into the connection database).
    pub(in crate::app) fn project_save_of(&self, id: &str) -> Option<Result<ProjectSave, String>> {
        let (project, connection) = self.projects.connection(id)?;
        Some(
            files::ConnectionFile::from_record_for_edit(&connection.record)
                .map(|before| ProjectSave { root: project.root.clone(), slug: connection.slug.clone(), before })
                .map_err(|error| t!("project.cannot_save", error = error.to_string()).into_owned()),
        )
    }

    /// The connection `id` was saved to its file: the list takes what the file says.
    pub(in crate::app) fn project_saved(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(root) = self.projects.connection(id).map(|(project, _)| project.root.clone()) {
            self.reload_project_now(&root, cx);
        }
    }

    /// Delete on a project connection: its file (and this user's overrides of it) goes; the rest of "delete
    /// connection" (sessions, secrets, tabs) is the same as for a stored one.
    pub(in crate::app) fn remove_project_connection_file(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let (root, slug) = self.projects.connection(id).map(|(project, connection)| (project.root.clone(), connection.slug.clone())).ok_or("not a project connection")?;
        files::remove_connection(&root, &slug).map_err(|error| error.to_string())?;
        // The row goes now; the scan that follows reads the folder again, off the UI thread.
        if let Some(open) = self.projects.project_mut(&root) {
            open.connections.retain(|connection| connection.slug != slug);
        }
        self.rescan_project(root, cx);
        Ok(())
    }
}

/// Where an edit of a project connection is written, and what the file said before it.
#[derive(Clone)]
pub(in crate::app) struct ProjectSave {
    root: PathBuf,
    slug: String,
    before: files::ConnectionFile,
}

impl ProjectSave {
    /// Writes the form's connection to the file (only what the user changed, see `files::save_connection`) and
    /// what the form says about its secrets to the credential store, under the project connection's id. The
    /// connection database is not touched.
    pub(in crate::app) fn save(
        &self,
        form: &crate::connection_form::ConnectionFormState,
        record: SavedConnectionRecord,
        original: Option<&SavedConnectionRecord>,
        store: &Arc<dyn engine_connect::credentials::CredentialStore + Send + Sync>,
        saving: bool,
    ) -> Result<(), String> {
        let after = files::ConnectionFile::from_record_for_edit(&record).map_err(|error| error.to_string())?;
        files::save_connection(&self.root, &self.slug, &self.before, &after).map_err(|error| error.to_string())?;
        files::set_save_password(&self.root, &self.slug, record.save_password).map_err(|error| error.to_string())?;
        super::super::connection_ui::save_connection_secrets(form, &record, original, store, saving)
    }
}
