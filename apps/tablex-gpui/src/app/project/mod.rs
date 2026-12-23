//! Team projects: a folder of plain files (connections without secrets, saved queries) kept in a Git
//! repository (see `engine_connect::project` for the files themselves).
//!
//! The open projects, the folders the user trusted and the recent ones live in `projects.json` of the app's data
//! folder (the connection database is not touched: an older tablex ignores projects). A project's connections are
//! rows of the sidebar's connection list that are never stored: they are rebuilt from the files whenever those
//! change. The folder is read when a project opens and when the window comes to the front (as a file tab is: no
//! watcher thread and no polling), off the UI thread, together with `git status`; a `git pull` or another editor
//! shows up the next time the window is active, and an open tab whose file changed gets `file_changed`'s banner.
//!
//! `ui` has the menus, the dialogs and the Git panel; `git` runs the user's `git`.

use super::*;
use crate::navigator::{ProjectEntry, ProjectNode};
use engine_connect::project as files;
use engine_storage::connection::SavedConnectionRecord;
use std::path::{Path, PathBuf};

pub(super) mod git;
mod ui;

pub(super) use ui::{build_project_entry_menu, build_project_menu, ProjectSave};
#[cfg(test)]
pub(super) use ui::GitOp;

/// Where the open, recent and trusted projects are remembered, in the app's data folder.
pub(super) const STATE_FILE: &str = "projects.json";
/// A `queries/` tree bigger than this is cut off (a folder of a million files must not stall the sidebar).
const MAX_ENTRIES: usize = 5000;
const MAX_DEPTH: usize = 16;

/// One open project.
pub(super) struct OpenProject {
    pub(super) root: PathBuf,
    /// `Err` is why the manifest cannot be read: the project is listed with the reason.
    pub(super) project: Result<files::Project, String>,
    /// The user said to trust the folder: until then its tunnel and proxy are off and a connect asks first.
    pub(super) trusted: bool,
    pub(super) connections: Vec<files::ProjectConnection>,
    pub(super) entries: Vec<ProjectEntry>,
    /// `None`: the folder is not in a git work tree, or there is no `git`: the panel is not shown.
    pub(super) git: Option<git::Status>,
    /// A git command that is running (its panel buttons wait).
    pub(super) git_busy: Option<String>,
    /// What the folder looked like at the last scan (see [`scan`]).
    fingerprint: u64,
    /// The repository the folder is in, as the last scan found it (the trust of a folder is per repository).
    pub(super) repo: Option<PathBuf>,
    /// Remembered from the last run and not read yet: the first scan fills it in (or drops it, when the folder is gone).
    loading: bool,
}

impl OpenProject {
    pub(super) fn name(&self) -> String {
        match &self.project {
            Ok(project) => project.name(),
            Err(_) => self.root.file_name().map_or_else(|| "project".into(), |name| name.to_string_lossy().into_owned()),
        }
    }

    pub(super) fn read_only(&self) -> bool {
        self.project.as_ref().is_ok_and(|project| project.read_only)
    }

    pub(super) fn key(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    /// The text of the project's header in the tree: name, what is wrong with it, its Git state.
    fn label(&self) -> String {
        let mut label = self.name();
        if self.project.is_err() && !self.loading {
            label.push_str(&format!(" · {}", t!("project.unreadable")));
        } else if self.read_only() {
            label.push_str(&format!(" · {}", t!("project.read_only")));
        } else if !self.trusted && !self.loading {
            label.push_str(&format!(" · {}", t!("project.not_trusted")));
        }
        if self.project.as_ref().is_ok_and(|project| project.too_many) {
            label.push_str(&format!(" · {}", t!("project.too_many", count = files::MAX_CONNECTIONS)));
        }
        if let Some(status) = &self.git {
            let branch = status.branch.clone().unwrap_or_else(|| t!("project.detached").into_owned());
            label.push_str(&format!(" · {}", t!("project.git_state", branch = branch, ahead = status.ahead, behind = status.behind)));
            if !status.changes.is_empty() {
                label.push_str(&format!(" · {}", t!("project.git_changed", count = status.changes.len())));
            }
        }
        if let Some(op) = &self.git_busy {
            label.push_str(&format!(" · {}", t!("project.git_busy", op = op.as_str())));
        }
        label
    }
}

/// The projects of this run and what is remembered about them.
#[derive(Default)]
pub(super) struct ProjectUi {
    pub(super) open: Vec<OpenProject>,
    state: files::ProjectsState,
    /// `None` in a scenario and in the tests that do not give one: nothing is remembered.
    state_path: Option<PathBuf>,
    /// The state file is there and cannot be read: it is not written over.
    state_blocked: bool,
    pub(super) load_error: Option<String>,
    /// The ids the project connections of the list had at the last apply (they are not stored ones).
    listed: HashSet<uuid::Uuid>,
    /// The window's activation, watched from the first frame on.
    activation: Option<gpui::Subscription>,
    /// The projects with a scan in flight.
    scanning: HashSet<PathBuf>,
    /// The projects asked to be read again while a scan of theirs was running (it may have read the files before the change).
    rescan_after: HashSet<PathBuf>,
    /// Folders being opened (read off the UI thread, not in the list yet).
    opening: usize,
    #[cfg(test)]
    pub(super) opened_dialogs: Vec<&'static str>,
}

impl ProjectUi {
    /// The remembered projects, read from `state_path`: the folders that were open come back as entries that wait for
    /// their first scan (files, queries and Git state are read off the UI thread, from the first frame on).
    pub(super) fn load(state_path: Option<PathBuf>) -> Self {
        let mut ui = Self { state_path: state_path.clone(), ..Self::default() };
        let Some(path) = state_path else { return ui };
        match files::ProjectsState::load(&path) {
            Ok(state) => ui.state = state,
            Err(error) => {
                ui.state_blocked = true;
                ui.load_error = Some(error);
            }
        }
        for open in ui.state.open.clone() {
            ui.open.push(OpenProject::pending(PathBuf::from(open)));
        }
        ui
    }

    /// The rows of every connection of every open project.
    pub(super) fn records(&self) -> Vec<SavedConnectionRecord> {
        self.open.iter().flat_map(|project| project.connections.iter().map(|connection| connection.record.clone())).collect()
    }

    /// `saved` as the list shows it: a connection of a project nobody trusted never goes direct, whatever its
    /// switches say (they are off there).
    pub(super) fn adjust(&self, saved: &mut [SavedConnection]) {
        for project in self.open.iter().filter(|project| !project.trusted) {
            for connection in project.connections.iter().filter(|connection| connection.routed) {
                if let Some(saved) = saved.iter_mut().find(|saved| saved.id.to_string().eq_ignore_ascii_case(&connection.record.id)) {
                    saved.ssh_tunnel = true;
                }
            }
        }
    }

    /// The project and connection a list entry is, if it is a project's.
    pub(super) fn connection(&self, id: &str) -> Option<(&OpenProject, &files::ProjectConnection)> {
        let id = uuid::Uuid::parse_str(id).ok()?;
        self.open.iter().find_map(|project| {
            let found = project
                .connections
                .iter()
                .find(|connection| uuid::Uuid::parse_str(&connection.record.id).is_ok_and(|candidate| candidate == id))?;
            Some((project, found))
        })
    }

    pub(super) fn project(&self, root: &str) -> Option<&OpenProject> {
        self.open.iter().find(|project| project.key() == root)
    }

    fn project_mut(&mut self, root: &Path) -> Option<&mut OpenProject> {
        self.open.iter_mut().find(|project| project.root == root)
    }

    /// The sidebar's data of the open projects.
    fn nodes(&self) -> Vec<ProjectNode> {
        self.open
            .iter()
            .map(|project| ProjectNode {
                id: project.key(),
                label: project.label(),
                connections: project
                    .connections
                    .iter()
                    .filter_map(|connection| uuid::Uuid::parse_str(&connection.record.id).ok())
                    .map(|id| id.to_string())
                    .collect(),
                entries: project.entries.clone(),
            })
            .collect()
    }

    /// Whether `id` is a connection of an open project.
    pub(super) fn is_project_connection(&self, id: &str) -> bool {
        self.connection(id).is_some()
    }

    pub(super) fn recent(&self) -> Vec<PathBuf> {
        self.state.recent.iter().map(PathBuf::from).filter(|path| self.open.iter().all(|open| open.root != *path)).collect()
    }

    fn save_state(&self) -> Result<(), String> {
        match (&self.state_path, self.state_blocked) {
            (Some(path), false) => self.state.save(path),
            _ => Ok(()),
        }
    }
}

impl OpenProject {
    /// A remembered project that no scan has read yet.
    fn pending(root: PathBuf) -> Self {
        Self { root, project: Err(String::new()), trusted: false, connections: Vec::new(), entries: Vec::new(), git: None, git_busy: None, fingerprint: 0, repo: None, loading: true }
    }

    /// A project whose manifest was read (off the UI thread) and the repository its folder is in.
    fn read(root: PathBuf, project: Result<files::Project, String>, repo: Option<PathBuf>, state: &files::ProjectsState) -> Self {
        let trusted = state.is_trusted(&root, repo.as_deref());
        let connections = project.as_ref().map(|project| project.connections(trusted, &files::process_env)).unwrap_or_default();
        Self { root, project, trusted, connections, entries: Vec::new(), git: None, git_busy: None, fingerprint: 0, repo, loading: false }
    }
}

// ---- reading the folder (off the UI thread) -----------------------------------------------------

/// What one look at a project's folder found.
struct Snapshot {
    /// The manifest is there.
    present: bool,
    repo: Option<PathBuf>,
    project: Result<files::Project, String>,
    entries: Vec<ProjectEntry>,
    fingerprint: u64,
    git: Option<git::Status>,
}

/// Git runs only for a folder `state` trusts, since a folder from elsewhere can carry a `.git/config` that has git run a
/// command of its own (`core.fsmonitor` and the like).
fn snapshot(root: &Path, state: &files::ProjectsState) -> Snapshot {
    let repo = files::repo_root(root);
    let trusted = state.is_trusted(root, repo.as_deref());
    let (entries, fingerprint) = scan(root);
    let git = (trusted && git::is_work_tree(root)).then(|| git::status(root).ok()).flatten();
    Snapshot {
        present: root.join(files::MANIFEST_FILE).exists(),
        repo,
        project: files::load(root).map_err(|error| error.to_string()),
        entries,
        fingerprint,
        git,
    }
}

/// The `queries/` tree in tree order (folders first, then files, each by name; hidden names and symlinks
/// skipped: a link must not lead the sidebar out of the project) and a hash of what the project's files are
/// (name, size, modification time), which says whether anything changed without reading them.
fn scan(root: &Path) -> (Vec<ProjectEntry>, u64) {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut entries = Vec::new();
    let mut budget = MAX_ENTRIES;
    let stamp = |path: &Path, hasher: &mut std::collections::hash_map::DefaultHasher| {
        if let Ok(meta) = std::fs::metadata(path) {
            (meta.len(), meta.modified().ok()).hash(hasher);
        }
    };
    stamp(&root.join(files::MANIFEST_FILE), &mut hasher);
    for dir in [root.join(files::CONNECTIONS_DIR), root.join(files::LOCAL_DIR).join(files::CONNECTIONS_DIR)] {
        let mut names: Vec<_> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
        names.sort();
        for path in names {
            path.hash(&mut hasher);
            stamp(&path, &mut hasher);
        }
    }
    walk(root, files::QUERIES_DIR, 0, &mut entries, &mut budget, &mut hasher);
    (entries, hasher.finish())
}

fn walk(root: &Path, relative: &str, depth: usize, out: &mut Vec<ProjectEntry>, budget: &mut usize, hasher: &mut std::collections::hash_map::DefaultHasher) {
    use std::hash::Hash;
    if depth > MAX_DEPTH {
        return;
    }
    let mut children: Vec<(String, bool)> = std::fs::read_dir(root.join(relative))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            // `file_type` does not follow a link: a symlink is neither a folder nor a file here.
            let kind = entry.file_type().ok()?;
            if name.starts_with('.') || kind.is_symlink() {
                return None;
            }
            if kind.is_dir() {
                Some((name, true))
            } else if kind.is_file() && Path::new(&name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("sql")) {
                Some((name, false))
            } else {
                None
            }
        })
        .collect();
    children.sort_by_key(|(name, dir)| (!dir, name.to_lowercase()));
    for (name, dir) in children {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        let path = format!("{relative}/{name}");
        (&path, dir).hash(hasher);
        if let Ok(meta) = std::fs::metadata(root.join(&path)) {
            (meta.len(), meta.modified().ok()).hash(hasher);
        }
        out.push(ProjectEntry { path: path.clone(), dir });
        if dir {
            walk(root, &path, depth + 1, out, budget, hasher);
        }
    }
}

impl AppRoot {
    /// Called every frame: the window's activation is watched once (a window that comes to the front reads the
    /// open projects again), and the projects that were open at start are looked at once.
    pub(super) fn project_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.projects.activation.is_some() {
            return;
        }
        self.projects.activation = Some(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.rescan_projects(cx);
            }
        }));
        self.sync_project_nav();
        self.rescan_projects(cx);
        if let Some(error) = self.projects.load_error.take() {
            self.report_warning(Area::App, None, &error);
            self.sidebar.notice.get_or_insert(error);
        }
    }

    /// Reads every open project again, off the UI thread.
    pub(super) fn rescan_projects(&mut self, cx: &mut Context<Self>) {
        let roots: Vec<PathBuf> = self.projects.open.iter().map(|project| project.root.clone()).collect();
        for root in roots {
            self.rescan_project(root, cx);
        }
    }

    pub(super) fn rescan_project(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if !self.projects.scanning.insert(root.clone()) {
            // The scan in flight may have read the files before whatever asks for this one changed them.
            self.projects.rescan_after.insert(root);
            return;
        }
        let state = self.projects.state.clone();
        let job = cx.background_executor().spawn({
            let root = root.clone();
            async move { smol::unblock(move || snapshot(&root, &state)).await }
        });
        cx.spawn(async move |this, cx| {
            let found = job.await;
            let _ = this.update(cx, |this, cx| {
                this.projects.scanning.remove(&root);
                // A change was made while this scan ran: it may have read the files before it, so what it found is dropped
                // (it would put back a connection that was just deleted) and the folder is read again.
                if this.projects.rescan_after.remove(&root) {
                    this.rescan_project(root, cx);
                } else {
                    this.apply_project_snapshot(&root, found, cx);
                }
            });
        })
        .detach();
    }

    fn apply_project_snapshot(&mut self, root: &Path, found: Snapshot, cx: &mut Context<Self>) {
        let trusted_state = self.projects.state.clone();
        let Some(open) = self.projects.project_mut(root) else {
            return;
        };
        if open.loading && !found.present {
            // Remembered from the last run, and the folder is gone: it is not opened.
            self.projects.open.retain(|open| open.root != root);
            self.apply_project_connections(cx);
            cx.notify();
            return;
        }
        let same = |a: &[files::ProjectConnection], b: &[files::ProjectConnection]| {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (&a.slug, &a.record, &a.error, a.routed) == (&b.slug, &b.record, &b.error, b.routed))
        };
        open.trusted = trusted_state.is_trusted(root, found.repo.as_deref());
        open.repo = found.repo;
        let was_loading = std::mem::take(&mut open.loading);
        let connections = found.project.as_ref().map(|project| project.connections(open.trusted, &files::process_env)).unwrap_or_default();
        let connections_changed = !same(&connections, &open.connections);
        let changed = connections_changed
            || was_loading
            || open.fingerprint != found.fingerprint
            || open.git != found.git
            || open.entries != found.entries
            || open.project.is_err() != found.project.is_err();
        open.connections = connections;
        open.project = found.project;
        open.entries = found.entries;
        open.fingerprint = found.fingerprint;
        open.git = found.git;
        // The snippets/ folder is read at every scan: a pull may change it without touching anything else.
        self.sync_project_snippets(cx);
        if !changed {
            return;
        }
        if connections_changed {
            self.apply_project_connections(cx);
        } else {
            self.sync_project_nav();
        }
        cx.notify();
    }

    /// Hands the tree what the open projects hold now.
    pub(super) fn sync_project_nav(&mut self) {
        let nodes = self.projects.nodes();
        self.navigator.set_projects(nodes);
    }

    /// Puts the connections of the open projects in the list (and takes out the ones that went away: their
    /// sessions end), with the type and overrides each has, then the tree.
    pub(super) fn apply_project_connections(&mut self, cx: &mut Context<Self>) {
        let records = self.projects.records();
        let current: HashSet<uuid::Uuid> = records.iter().filter_map(|record| uuid::Uuid::parse_str(&record.id).ok()).collect();
        let mut saved: Vec<SavedConnection> =
            self.saved_connections.iter().filter(|saved| !self.projects.listed.contains(&saved.id) && !current.contains(&saved.id)).cloned().collect();
        let mut mine: Vec<SavedConnection> = records.iter().map(SavedConnection::from_record).collect();
        self.projects.adjust(&mut mine);
        self.projects.listed = mine.iter().map(|saved| saved.id).collect();
        for record in &records {
            self.connection_policy.set_profile(&record.id.to_lowercase(), crate::settings::connection::ConnectionProfile::from_record(record));
        }
        saved.extend(mine);
        self.apply_saved_connections(saved, cx);
        self.sync_project_nav();
    }

    // ---- opening, creating, closing ---------------------------------------------------------------

    /// File ▸ Open Project Folder…
    pub(super) fn open_project_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("project.open_prompt").into_owned().into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = prompt.await else { return };
            if let Some(path) = paths.into_iter().next() {
                let _ = this.update(cx, |this, cx| this.open_project_at(path, cx));
            }
        })
        .detach();
    }

    /// File ▸ New Project…: asks for the folder (its name is the project's), makes the layout in it.
    pub(super) fn new_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let start = crate::platform::save_dialog_dir();
        let prompt = crate::platform::prompt_for_new_path(cx, &start, "project");
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = prompt.await else { return };
            let _ = this.update(cx, |this, cx| this.create_project_at(path, cx));
        })
        .detach();
    }

    /// Makes a project in `path` (a folder that has no project yet) and opens it.
    pub(super) fn create_project_at(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let name = path.file_name().map_or_else(|| "project".to_owned(), |name| name.to_string_lossy().into_owned());
        match files::create(&path, &name) {
            Ok(_) => {
                // A folder the user made on purpose is theirs: it is trusted, nobody else's files are in it.
                if let Ok(root) = std::fs::canonicalize(&path) {
                    self.projects.state.trust(&root, files::repo_root(&root).as_deref());
                }
                self.open_project_at(path, cx);
            }
            Err(error) => self.project_failed(&error.to_string(), cx),
        }
    }

    /// Opens the project in `path`. A project that is open already is selected.
    pub(super) fn open_project_at(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        // The folder is looked at off the UI thread (a network drive may be slow); the project joins the list when it is read.
        self.projects.opening += 1;
        let state = self.projects.state.clone();
        let job = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let root = std::fs::canonicalize(&path).map_err(|error| (path, error.to_string()))?;
                let project = files::load(&root).map_err(|error| error.to_string());
                let repo = files::repo_root(&root);
                Ok(OpenProject::read(root, project, repo, &state))
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let read = job.await;
            let _ = this.update(cx, |this, cx| {
                this.projects.opening -= 1;
                this.finish_open_project(read, cx);
            });
        })
        .detach();
    }

    fn finish_open_project(&mut self, read: Result<OpenProject, (PathBuf, String)>, cx: &mut Context<Self>) {
        let open = match read {
            Ok(open) => open,
            Err((path, error)) => return self.project_failed(&t!("project.cannot_open", path = path.display().to_string(), error = error), cx),
        };
        let root = open.root.clone();
        if self.projects.open.iter().any(|open| open.root == root) {
            self.shell.sidebar_collapsed = false;
            self.navigator.select_visible(&NavigatorNodeId::ProjectSection { project: root.to_string_lossy().into_owned() }, false, false);
            cx.notify();
            return;
        }
        if let Err(error) = &open.project {
            let message = t!("project.cannot_open", path = root.display().to_string(), error = error.clone()).into_owned();
            return self.project_failed(&message, cx);
        }
        let (trusted, read_only) = (open.trusted, open.read_only());
        self.projects.open.push(open);
        self.projects.state.opened(&root);
        self.save_projects_state();
        self.shell.sidebar_collapsed = false;
        self.apply_project_connections(cx);
        self.rescan_project(root.clone(), cx);
        if read_only {
            self.project_notice(&t!("project.opened_read_only"), cx);
        }
        if !trusted {
            self.ask_to_trust_project(root, None, cx);
        }
        cx.notify();
    }

    /// Closes the project: its items leave the sidebar (its tabs stay as they are).
    pub(super) fn close_project(&mut self, root: &str, cx: &mut Context<Self>) {
        let Some(at) = self.projects.open.iter().position(|open| open.key() == root) else {
            return;
        };
        let closed = self.projects.open.remove(at);
        self.projects.state.closed(&closed.root);
        self.save_projects_state();
        self.sync_project_snippets(cx);
        self.apply_project_connections(cx);
        cx.notify();
    }

    /// The user trusts this folder (in this repository): its tunnel and proxy come on, its connections connect.
    pub(super) fn trust_project(&mut self, root: &Path, cx: &mut Context<Self>) {
        // The scan knows the repository; a project not scanned yet (remembered from the last run) is looked at here.
        let repo = match self.projects.project_mut(root) {
            Some(open) if !open.loading => open.repo.clone(),
            _ => files::repo_root(root),
        };
        self.projects.state.trust(root, repo.as_deref());
        self.save_projects_state();
        self.rescan_project(root.to_owned(), cx);
        // The rows now are what the files say; the scan brings the same rows, but a connect resumes at once.
        if let Some(open) = self.projects.project_mut(root) {
            open.trusted = true;
            if let Ok(project) = &open.project {
                open.connections = project.connections(true, &files::process_env);
            }
        }
        self.apply_project_connections(cx);
    }

    fn save_projects_state(&mut self) {
        if let Err(error) = self.projects.save_state() {
            self.report_warning(Area::App, None, &error);
            self.sidebar.notice = Some(error);
        }
    }

    /// Something about a project went wrong: the error log and a notice, never a crash.
    pub(super) fn project_failed(&mut self, message: &str, cx: &mut Context<Self>) {
        self.report_error(Area::App, None, message);
        self.project_notice(message, cx);
    }

    pub(super) fn project_notice(&mut self, message: &str, cx: &mut Context<Self>) {
        let message = message.to_owned();
        self.with_ui_window(cx, move |window, cx| window.push_notification(message, cx));
    }

    // ---- connections of projects in the rest of the app -------------------------------------------

    pub(super) fn is_project_connection(&self, id: &str) -> bool {
        self.projects.is_project_connection(id)
    }

    /// The tunnel settings of a project connection (the connector finds a stored connection's in the connection
    /// database, which holds no project): the route the file says, with the switches the folder's trust allows.
    pub(super) fn project_stored_ssh(&self, id: &str) -> Option<crate::ssh_tunnel::SshSettings> {
        let (_, connection) = self.projects.connection(id)?;
        crate::ssh_tunnel::SshSettings::parse(&connection.record.network_settings_json).ok()
    }
}

#[cfg(test)]
impl ProjectUi {
    /// A project state kept in a file of the test's own.
    pub(super) fn for_test(state_path: PathBuf) -> Self {
        Self { state_path: Some(state_path), ..Self::default() }
    }

    /// No scan is running.
    pub(super) fn idle(&self) -> bool {
        self.scanning.is_empty() && self.opening == 0
    }
}
