//! The GridFS tab: the files of one bucket, the preview of the selected one, and what can be done with them.
//!
//! The list is a page of the bucket's `files` collection (filter, sort and paging run on the server) drawn by a `gpui-component`
//! `DataTable`, which builds only the rows in view; a row is cells of text with no entity or timer of its own. A text preview is a
//! `uniform_list` of lines. The only clocks are one debounce while the filter is typed in and one ticker while a transfer runs.
//!
//! Nothing is read whole. A preview asks the driver for a bounded prefix (2 MB of a text, an image up to 20 MB) and is cancelled when
//! the selection moves on; a download streams chunk by chunk into a file that exists only when the transfer is complete; an upload
//! streams from the file. Delete, Rename and Upload go through a dialog that names the connection, and on a Production connection (or
//! one that confirms executions) want its explicit confirmation ticked first; a read-only connection cannot change a file at all. The
//! gate is read again when the dialog's button is pressed.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{ClipboardItem, Entity, SharedString, StyledImage as _, Subscription, Task, UniformListScrollHandle, WeakEntity};
use gpui_component::dialog::DialogFooter;
use gpui_component::input::InputEvent;
use gpui_component::menu::PopupMenu;
use gpui_component::progress::Progress;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use gpui_component::IndexPath;

use super::super::process_list::GateCache;
use super::super::stuck::{retry_button, watchdog, READ_TIMEOUT};
use super::super::*;
use super::model::*;
use super::BucketTarget;
use super::session::{api_of, release, DeleteReport, GridError, Slot, Source, Transfer};
use crate::app::data_import::view::human_bytes;

/// How long after the last keystroke the filter is applied.
const FILTER_DEBOUNCE: Duration = Duration::from_millis(300);
/// How often a running transfer's strip is redrawn.
const TICK: Duration = Duration::from_millis(120);
/// The width of the preview pane.
const PREVIEW_WIDTH: f32 = 340.0;
/// Height of a line of a text preview.
const LINE_HEIGHT: f32 = 16.0;
/// The file names a dialog lists before "and n more".
const NAMES_LISTED: usize = 5;

/// `1700000000000` as `2023-11-14 22:13:20` in the local time zone.
fn local_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map(|time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

fn sort_label(key: SortKey) -> std::borrow::Cow<'static, str> {
    match key {
        SortKey::Name => t!("gridfs.sort_name"),
        SortKey::Size => t!("gridfs.sort_size"),
        SortKey::Date => t!("gridfs.sort_date"),
    }
}

// ---- the table ---------------------------------------------------------------------------------------------------------------

/// The columns: key, width, right-aligned.
const COLUMNS: [(&str, f32, bool); 6] = [("name", 200.0, false), ("size", 80.0, true), ("type", 120.0, false), ("date", 150.0, false), ("id", 190.0, false), ("metadata", 340.0, false)];

fn column_title(key: &str) -> std::borrow::Cow<'static, str> {
    match key {
        "name" => t!("gridfs.col_name"),
        "size" => t!("gridfs.col_size"),
        "type" => t!("gridfs.col_type"),
        "date" => t!("gridfs.col_date"),
        "id" => t!("gridfs.col_id"),
        _ => t!("gridfs.col_metadata"),
    }
}

struct FilesDelegate {
    files: Arc<Vec<GridFile>>,
    /// The rows of the selection (the table itself shows only the last one it was clicked on).
    selected: BTreeSet<usize>,
    empty: SharedString,
    view: WeakEntity<GridFsView>,
}

impl TableDelegate for FilesDelegate {
    fn columns_count(&self, _: &gpui::App) -> usize {
        COLUMNS.len()
    }

    fn rows_count(&self, _: &gpui::App) -> usize {
        self.files.len()
    }

    fn column(&self, ix: usize, _: &gpui::App) -> Column {
        let (key, width, right) = COLUMNS[ix];
        let column = Column::new(key, column_title(key).into_owned()).width(px(width)).movable(false);
        if right {
            column.text_right()
        } else {
            column
        }
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> gpui::Stateful<Div> {
        let row = div().id(("gridfs-row", row_ix));
        // The table also draws filler rows past the last file.
        if row_ix >= self.files.len() {
            return row;
        }
        let view = self.view.clone();
        row.debug_selector(move || format!("gridfs-row-{row_ix}")).when(self.selected.contains(&row_ix), |row| row.bg(theme::selected())).on_click(move |event, _, cx| {
            let modifiers = event.modifiers();
            let (toggle, range) = (modifiers.secondary(cx), modifiers.shift);
            let _ = view.update(cx, |view, cx| view.row_clicked(row_ix, toggle, range, cx));
        })
    }

    fn render_td(&mut self, row_ix: usize, col_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        let Some(file) = self.files.get(row_ix) else {
            return div().into_any_element();
        };
        let text: SharedString = match COLUMNS[col_ix].0 {
            "name" => file.filename.clone().into(),
            "size" => human_bytes(file.length).into(),
            "type" => file.content_type.clone().unwrap_or_default().into(),
            "date" => file.upload_date_ms.map(local_time).unwrap_or_default().into(),
            "id" => file.id_text.clone().into(),
            _ => file.metadata.clone().unwrap_or_default().into(),
        };
        div().size_full().truncate().text_size(px(12.0)).text_color(theme::text()).debug_selector(move || format!("gridfs-cell-{row_ix}-{col_ix}")).child(text).into_any_element()
    }

    fn render_empty(&mut self, _: &mut Window, _: &mut Context<TableState<Self>>) -> impl IntoElement {
        div().size_full().flex().items_center().justify_center().text_size(px(12.0)).text_color(theme::text_muted()).debug_selector(|| "gridfs-empty".into()).child(self.empty.clone())
    }

    fn context_menu(&mut self, row_ix: usize, menu: PopupMenu, _: &mut Window, _: &mut Context<TableState<Self>>) -> PopupMenu {
        let Some(file) = self.files.get(row_ix) else { return menu };
        let (name, id) = (file.filename.clone(), file.id_text.clone());
        let item = |label: std::borrow::Cow<'static, str>, run: fn(&mut GridFsView, &mut Window, &mut Context<GridFsView>), view: WeakEntity<GridFsView>| {
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                let _ = view.update(cx, |view, cx| {
                    view.select_for_menu(row_ix, cx);
                    run(view, window, cx);
                });
            })
        };
        menu.item(item(t!("gridfs.download"), GridFsView::download_selected, self.view.clone()))
            .item(item(t!("gridfs.rename"), GridFsView::ask_rename, self.view.clone()))
            .item(item(t!("gridfs.delete"), GridFsView::ask_delete, self.view.clone()))
            .separator()
            .item(PopupMenuItem::new(t!("gridfs.copy_name")).on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(name.clone()))))
            .item(PopupMenuItem::new(t!("gridfs.copy_id")).on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(id.clone()))))
    }
}

// ---- state -------------------------------------------------------------------------------------------------------------------

/// What the preview pane shows.
enum PreviewState {
    /// No file is selected.
    Empty,
    /// Several are: how many, and their size together.
    Many(usize, u64),
    Reading,
    Image(PathBuf),
    Text { lines: Arc<Vec<SharedString>>, cut: bool, length: u64 },
    /// Neither an image nor text.
    NoPreview,
    /// An image beyond what a preview reads.
    TooLarge,
    Failed(String),
}

/// What a dialog is asked to confirm.
#[derive(Clone)]
enum Action {
    Delete(Vec<GridFile>),
    Rename(GridFile),
    Upload(Vec<PathBuf>),
}

#[derive(Clone)]
struct Pending {
    action: Action,
    question: String,
    subject: String,
    needs_ack: bool,
    acked: bool,
    /// The connection's releases when it was asked.
    released: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum JobKind {
    Download,
    Upload,
}

/// One file of a transfer: its name, the bytes it has, where it goes (a download) or comes from (an upload).
#[derive(Clone)]
struct JobItem {
    name: String,
    length: u64,
    path: PathBuf,
    /// A download: the file's id.
    id: Option<serde_json::Value>,
}

/// The transfer running: files one after another, with the bytes of the one in flight read from its [`Transfer`].
struct Job {
    kind: JobKind,
    items: Vec<JobItem>,
    /// Files finished (done, failed or skipped).
    finished: usize,
    /// Bytes of the files finished.
    bytes_done: u64,
    total: u64,
    current: Option<Arc<Transfer>>,
    cancelled: bool,
    failures: Vec<String>,
    /// What was moved, for the notice when it ends.
    moved: usize,
}

/// What the connection's settings say about changing files, as read when a change is asked for.
struct Gate {
    read_only: Option<String>,
    needs_ack: bool,
    subject: String,
}

/// A preview's file on disk: removed when it is replaced and with the tab.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.0);
        std::thread::spawn(move || {
            let _ = std::fs::remove_file(path);
        });
    }
}

pub(in crate::app) struct GridFsView {
    root: WeakEntity<AppRoot>,
    tab_id: u64,
    connection: String,
    database: String,
    bucket: String,
    table: Entity<TableState<FilesDelegate>>,
    filter_input: Entity<InputState>,
    rename_input: Entity<InputState>,
    sort_select: Entity<SelectState<Vec<SharedString>>>,
    query: ListQuery,
    files: Arc<Vec<GridFile>>,
    total: Option<u64>,
    selected: BTreeSet<usize>,
    anchor: Option<usize>,
    session: Slot,
    /// Counts the reads given up on or replaced: the answer of an earlier one is dropped.
    generation: u64,
    /// Counts the times the connection closed under the tab: what was asked before is not done after.
    released: u64,
    list_transfer: Option<Arc<Transfer>>,
    watchdog: Option<Task<()>>,
    filter_task: Option<Task<()>>,
    timed_out: bool,
    loading: bool,
    loaded: bool,
    error: Option<String>,
    /// What the last action did, and whether it failed.
    notice: Option<(String, bool)>,
    preview: PreviewState,
    preview_epoch: u64,
    preview_transfer: Option<Arc<Transfer>>,
    preview_file: Option<TempFile>,
    preview_scroll: UniformListScrollHandle,
    pending: Option<Pending>,
    job: Option<Job>,
    ticker: Option<Task<()>>,
    /// An action (delete, rename) is running.
    acting: bool,
    disconnected: bool,
    too_old: bool,
    gate: Option<GateCache>,
    _subscriptions: Vec<Subscription>,
}

impl GridFsView {
    pub(super) fn new(root: WeakEntity<AppRoot>, tab_id: u64, target: BucketTarget, too_old: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let BucketTarget { connection, database, bucket } = target;
        let view = cx.entity().downgrade();
        let delegate = FilesDelegate { files: Arc::new(Vec::new()), selected: BTreeSet::new(), empty: t!("gridfs.reading").into(), view };
        let table = cx.new(|cx| TableState::new(delegate, window, cx).col_resizable(true).col_movable(false).sortable(false).row_header(false).select_on_modifier_click(false));
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder(t!("gridfs.filter_placeholder")));
        let rename_input = cx.new(|cx| InputState::new(window, cx));
        let labels: Vec<SharedString> = SortKey::ALL.iter().map(|key| SharedString::from(sort_label(*key).into_owned())).collect();
        let sort_select = cx.new(|cx| SelectState::new(labels, Some(IndexPath::default().row(0)), window, cx));
        let subscriptions = vec![
            // The arrow keys move the table's own selection; a click is handled by the row (it knows the modifiers).
            cx.subscribe(&table, |this: &mut Self, _, event: &TableEvent, cx| {
                if let TableEvent::SelectRow(row) = event {
                    if !this.selected.contains(row) || this.selected.len() > 1 && this.anchor != Some(*row) {
                        this.row_clicked(*row, false, false, cx);
                    }
                }
            }),
            cx.subscribe(&filter_input, |this: &mut Self, _, event: &InputEvent, cx| match event {
                InputEvent::Change => this.filter_changed(cx),
                InputEvent::PressEnter { .. } => this.apply_filter(cx),
                _ => {}
            }),
            cx.subscribe(&sort_select, |this: &mut Self, _, event: &SelectEvent<Vec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(label)) = event {
                    if let Some(key) = SortKey::ALL.iter().copied().find(|key| sort_label(*key) == label.as_ref()) {
                        this.query.sort = key;
                        this.first_page(cx);
                    }
                }
            }),
        ];
        Self {
            root,
            tab_id,
            connection,
            database,
            bucket,
            table,
            filter_input,
            rename_input,
            sort_select,
            query: ListQuery::default(),
            files: Arc::new(Vec::new()),
            total: None,
            selected: BTreeSet::new(),
            anchor: None,
            session: Slot::default(),
            generation: 0,
            released: 0,
            list_transfer: None,
            watchdog: None,
            filter_task: None,
            timed_out: false,
            loading: false,
            loaded: false,
            error: None,
            notice: None,
            preview: PreviewState::Empty,
            preview_epoch: 0,
            preview_transfer: None,
            preview_file: None,
            preview_scroll: UniformListScrollHandle::new(),
            pending: None,
            job: None,
            ticker: None,
            acting: false,
            disconnected: false,
            too_old,
            gate: None,
            _subscriptions: subscriptions,
        }
    }

    fn source(&self, cx: &gpui::App) -> Result<Source, String> {
        self.root.read_with(cx, |root, _| root.gridfs_source(&self.connection, &self.database, &self.bucket)).unwrap_or_else(|_| Err(t!("gridfs.window_closing").into_owned()))
    }

    /// Keeps `error` as the tab's message.
    fn show_error(&mut self, error: GridError) {
        self.error = Some(match error {
            GridError::Cancelled => t!("gridfs.cancelled").into_owned(),
            GridError::Failed(message) => message,
        });
    }

    // ---- reading the list ------------------------------------------------------------------------------------------------

    /// The first read, with the source the app made.
    pub(in crate::app) fn start(&mut self, source: Result<Source, String>, cx: &mut Context<Self>) {
        self.read_with(source, cx);
    }

    /// The Refresh button and every change of the filter, the sort or the page.
    pub(in crate::app) fn refresh(&mut self, cx: &mut Context<Self>) {
        let source = self.source(cx);
        self.disconnected &= source.is_err();
        self.read_with(source, cx);
    }

    fn read_with(&mut self, source: Result<Source, String>, cx: &mut Context<Self>) {
        if self.too_old {
            self.loaded = true;
            self.apply_view(cx);
            return;
        }
        // A newer read replaces the one in flight: that one is cancelled in the driver and its answer dropped.
        if let Some(previous) = self.list_transfer.take() {
            previous.cancel();
        }
        self.generation += 1;
        let generation = self.generation;
        let transfer = Transfer::new();
        self.list_transfer = Some(Arc::clone(&transfer));
        self.loading = true;
        self.timed_out = false;
        self.watchdog = Some(watchdog(cx, READ_TIMEOUT, move |this: &mut Self, cx| this.read_timed_out(generation, cx)));
        cx.notify();
        let (slot, query) = (Arc::clone(&self.session), self.query.clone());
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { smol::unblock(move || api_of(&slot, source).and_then(|api| api.list(&query, &transfer))).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.listed(generation, result, cx));
        })
        .detach();
    }

    fn read_timed_out(&mut self, generation: u64, cx: &mut Context<Self>) {
        if generation != self.generation || !self.loading {
            return;
        }
        if let Some(transfer) = self.list_transfer.take() {
            transfer.cancel();
        }
        self.generation += 1;
        self.loading = false;
        self.loaded = true;
        self.timed_out = true;
        self.watchdog = None;
        self.error = Some(t!("gridfs.read_timed_out", seconds = READ_TIMEOUT.as_secs()).into_owned());
        self.apply_view(cx);
    }

    fn listed(&mut self, generation: u64, result: Result<Listing, GridError>, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        self.loading = false;
        self.watchdog = None;
        self.list_transfer = None;
        self.loaded = true;
        match result {
            Ok(listing) => {
                self.error = None;
                // The selection follows its files by id, so a refresh does not move it.
                let kept: Vec<serde_json::Value> = self.selected.iter().filter_map(|row| self.files.get(*row)).map(|file| file.id.clone()).collect();
                self.files = Arc::new(listing.files);
                self.total = listing.total;
                self.selected = self.files.iter().enumerate().filter(|(_, file)| kept.contains(&file.id)).map(|(row, _)| row).collect();
                self.anchor = self.selected.iter().next().copied();
            }
            Err(GridError::Cancelled) => {}
            Err(error) => self.show_error(error),
        }
        if self.disconnected {
            self.error = Some(t!("gridfs.connection_closed").into_owned());
        }
        self.apply_view(cx);
        self.show_preview(cx);
    }

    /// The table shows what was read.
    fn apply_view(&mut self, cx: &mut Context<Self>) {
        let empty: SharedString = match (self.loaded, self.error.is_some(), self.too_old) {
            (_, _, true) => SharedString::default(),
            (false, ..) => t!("gridfs.reading").into(),
            (true, true, _) if self.files.is_empty() => t!("gridfs.unreadable").into(),
            _ if !self.query.name.is_empty() => t!("gridfs.no_match").into(),
            _ => t!("gridfs.empty").into(),
        };
        let (files, selected) = (Arc::clone(&self.files), self.selected.clone());
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.files = files;
            delegate.selected = selected;
            delegate.empty = empty;
            table.refresh(cx);
            cx.notify();
        });
        cx.notify();
    }

    fn filter_changed(&mut self, cx: &mut Context<Self>) {
        self.filter_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FILTER_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.apply_filter(cx));
        }));
    }

    /// The filter text as typed becomes the filter of the list (Enter, or a pause in typing).
    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        self.filter_task = None;
        let text = self.filter_input.read(cx).value().trim().to_owned();
        if text != self.query.name {
            self.query.name = text;
            self.first_page(cx);
        }
    }

    fn first_page(&mut self, cx: &mut Context<Self>) {
        self.query.page = 0;
        self.refresh(cx);
    }

    fn go_to_page(&mut self, page: u64, cx: &mut Context<Self>) {
        self.query.page = page;
        self.refresh(cx);
    }

    fn toggle_direction(&mut self, cx: &mut Context<Self>) {
        self.query.descending = !self.query.descending;
        self.first_page(cx);
    }

    // ---- selection and preview -------------------------------------------------------------------------------------------

    /// A click on a row (`toggle`: ⌘ or Ctrl held, `range`: Shift held).
    pub(in crate::app) fn row_clicked(&mut self, row: usize, toggle: bool, range: bool, cx: &mut Context<Self>) {
        if row >= self.files.len() {
            return;
        }
        let (selected, anchor) = click_selection(&self.selected, self.anchor, row, toggle, range);
        if selected == self.selected {
            self.anchor = anchor;
            return;
        }
        self.selected = selected;
        self.anchor = anchor;
        self.apply_view(cx);
        self.show_preview(cx);
    }

    /// A right click on a row: a row outside the selection becomes the selection.
    fn select_for_menu(&mut self, row: usize, cx: &mut Context<Self>) {
        if !self.selected.contains(&row) {
            self.row_clicked(row, false, false, cx);
        }
    }

    fn selected_files(&self) -> Vec<GridFile> {
        self.selected.iter().filter_map(|row| self.files.get(*row).cloned()).collect()
    }

    /// Stops the preview in flight and, for one selected file, starts the read of what it shows.
    fn show_preview(&mut self, cx: &mut Context<Self>) {
        self.preview_epoch += 1;
        if let Some(previous) = self.preview_transfer.take() {
            previous.cancel();
        }
        let files = self.selected_files();
        let [file] = files.as_slice() else {
            self.preview_file = None;
            self.preview = match files.len() {
                0 => PreviewState::Empty,
                count => PreviewState::Many(count, files.iter().map(|file| file.length).sum()),
            };
            return cx.notify();
        };
        let (kind, max_bytes) = match preview_of(&file.filename, file.content_type.as_deref(), file.length) {
            Preview::Image => (Preview::Image, file.length),
            Preview::Text => (Preview::Text, TEXT_PREVIEW_BYTES),
            Preview::TooLarge => {
                self.preview_file = None;
                self.preview = PreviewState::TooLarge;
                return cx.notify();
            }
            Preview::None => {
                self.preview_file = None;
                self.preview = PreviewState::NoPreview;
                return cx.notify();
            }
        };
        self.preview = PreviewState::Reading;
        cx.notify();
        let epoch = self.preview_epoch;
        let transfer = Transfer::new();
        self.preview_transfer = Some(Arc::clone(&transfer));
        let extension = extension(&file.filename).filter(|extension| extension.len() <= 5 && extension.chars().all(|ch| ch.is_ascii_alphanumeric())).unwrap_or_else(|| "bin".to_owned());
        let path = std::env::temp_dir().join("tablex-gridfs-preview").join(format!("{}-{}-{epoch}.{extension}", std::process::id(), self.tab_id));
        let (slot, source, id) = (Arc::clone(&self.session), self.source(cx), file.id.clone());
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                smol::unblock(move || -> Result<(PreviewState, Option<TempFile>), GridError> {
                    let api = api_of(&slot, source)?;
                    if let Some(dir) = path.parent() {
                        std::fs::create_dir_all(dir).map_err(|error| GridError::Failed(error.to_string()))?;
                    }
                    let temp = TempFile(path.clone());
                    let downloaded = api.download(&id, &path, Some(max_bytes), &transfer)?;
                    if kind == Preview::Text {
                        let bytes = std::fs::read(&path).map_err(|error| GridError::Failed(error.to_string()))?;
                        let (lines, cut) = preview_lines(&bytes);
                        // A text file is read: its file goes with `temp`.
                        return Ok((PreviewState::Text { lines: Arc::new(lines.into_iter().map(SharedString::from).collect()), cut: cut || downloaded.truncated, length: downloaded.length }, None));
                    }
                    // An image stays on disk until another file is shown.
                    Ok((PreviewState::Image(path), Some(temp)))
                })
                .await
            });
            let result: Result<(PreviewState, Option<TempFile>), GridError> = work.await;
            let _ = this.update(cx, |this, cx| this.previewed(epoch, result, cx));
        })
        .detach();
    }

    fn previewed(&mut self, epoch: u64, result: Result<(PreviewState, Option<TempFile>), GridError>, cx: &mut Context<Self>) {
        if epoch != self.preview_epoch {
            return;
        }
        self.preview_transfer = None;
        match result {
            Ok((state, file)) => {
                self.preview = state;
                self.preview_file = file;
            }
            Err(GridError::Cancelled) => return,
            Err(GridError::Failed(message)) => {
                self.preview = PreviewState::Failed(message);
                self.preview_file = None;
            }
        }
        cx.notify();
    }

    // ---- download and upload ---------------------------------------------------------------------------------------------

    /// Download: one file asks for its name in a save dialog, several for a folder.
    pub(super) fn download_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let files = self.selected_files();
        if files.is_empty() || self.job.is_some() {
            return;
        }
        if self.too_old || self.disconnected {
            return self.refuse(if self.too_old { t!("gridfs.needs_driver", version = DRIVER_VERSION).into_owned() } else { t!("gridfs.connection_closed").into_owned() }, cx);
        }
        let directory = crate::platform::save_dialog_dir();
        if let [file] = files.as_slice() {
            let prompt = crate::platform::prompt_for_new_path(cx, &directory, &safe_file_name(&file.filename));
            let file = file.clone();
            cx.spawn_in(window, async move |this, cx| {
                if let Ok(Ok(Some(path))) = prompt.await {
                    let _ = this.update(cx, |this, cx| this.start_download(vec![JobItem { name: file.filename.clone(), length: file.length, path, id: Some(file.id.clone()) }], cx));
                }
            })
            .detach();
            return;
        }
        let prompt = cx.prompt_for_paths(gpui::PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some(t!("gridfs.choose_folder").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = prompt.await else { return };
            let Some(dir) = paths.into_iter().next() else { return };
            let _ = this.update(cx, |this, cx| {
                // The names go into the folder as they are, or with a number when the folder has the name already (or an earlier
                // file of this download took it).
                let mut chosen: Vec<PathBuf> = Vec::new();
                let items = files
                    .iter()
                    .map(|file| {
                        let path = unique_destination(&dir, &file.filename, |candidate| candidate.exists() || chosen.iter().any(|taken| taken == candidate));
                        chosen.push(path.clone());
                        JobItem { name: file.filename.clone(), length: file.length, path, id: Some(file.id.clone()) }
                    })
                    .collect();
                this.start_download(items, cx);
            });
        })
        .detach();
    }

    fn start_download(&mut self, items: Vec<JobItem>, cx: &mut Context<Self>) {
        self.notice = None;
        self.run_job(JobKind::Download, items, cx);
    }

    /// The Upload button: a file picker for one file or several.
    pub(in crate::app) fn upload_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.job.is_some() {
            return;
        }
        if self.too_old || self.disconnected {
            return self.refuse(if self.too_old { t!("gridfs.needs_driver", version = DRIVER_VERSION).into_owned() } else { t!("gridfs.connection_closed").into_owned() }, cx);
        }
        let Some(gate) = self.fresh_gate(cx) else { return };
        if let Some(message) = gate.read_only {
            return self.refuse(message, cx);
        }
        let prompt = cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some(t!("gridfs.choose_files").into()) });
        let released = self.released;
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = prompt.await else { return };
            if paths.is_empty() {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                // The picker stayed open over a disconnect: the connection may be another server's now.
                if this.released != released {
                    return this.refuse(t!("gridfs.connection_closed").into_owned(), cx);
                }
                this.upload_chosen(paths, window, cx)
            });
        })
        .detach();
    }

    /// The files picked: uploaded at once, or after the connection's confirmation when it wants one.
    fn upload_chosen(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(gate) = self.fresh_gate(cx) else { return };
        if let Some(message) = gate.read_only {
            return self.refuse(message, cx);
        }
        if !gate.needs_ack {
            return self.start_upload(paths, cx);
        }
        let question = t!("gridfs.upload_q", n = paths.len(), bucket = self.bucket).into_owned();
        self.ask(Action::Upload(paths), question, gate.subject, true, window, cx);
    }

    fn start_upload(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let items = paths
            .into_iter()
            .map(|path| JobItem { name: path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(), length: std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0), path, id: None })
            .collect();
        self.notice = None;
        self.run_job(JobKind::Upload, items, cx);
    }

    /// Runs the files of a transfer one after another on the tab's session, off the UI thread.
    fn run_job(&mut self, kind: JobKind, items: Vec<JobItem>, cx: &mut Context<Self>) {
        if items.is_empty() || self.job.is_some() {
            return;
        }
        let total = items.iter().map(|item| item.length).sum();
        self.job = Some(Job { kind, items: items.clone(), finished: 0, bytes_done: 0, total, current: None, cancelled: false, failures: Vec::new(), moved: 0 });
        self.ticker = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(TICK).await;
            if this.update(cx, |this, cx| if this.job.is_some() { cx.notify() }).is_err() {
                return;
            }
        }));
        cx.notify();
        let (slot, read_only) = (Arc::clone(&self.session), self.gate.as_ref().and_then(|cache| cache.gate.read_only.clone()).is_some());
        cx.spawn(async move |this, cx| {
            for (index, item) in items.into_iter().enumerate() {
                let transfer = Transfer::new();
                let source = this.update(cx, |this, cx| this.job_item_started(Arc::clone(&transfer), cx).then(|| this.source(cx))).ok().flatten();
                let Some(source) = source else { break };
                let (slot, worker) = (Arc::clone(&slot), Arc::clone(&transfer));
                let item_for_worker = item.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        smol::unblock(move || {
                            let api = api_of(&slot, source)?;
                            match (kind, &item_for_worker.id) {
                                (JobKind::Download, Some(id)) => api.download(id, &item_for_worker.path, None, &worker).map(|_| ()),
                                _ => {
                                    let content_type = guess_content_type(&item_for_worker.name);
                                    api.upload(&item_for_worker.path, &item_for_worker.name, content_type, read_only, &worker)
                                }
                            }
                        })
                        .await
                    })
                    .await;
                let go_on = this.update(cx, |this, cx| this.job_item_done(index, &item, result, cx)).unwrap_or(false);
                if !go_on {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| this.job_finished(cx));
        })
        .detach();
    }

    /// The next file begins: `false` when the job was cancelled before it.
    fn job_item_started(&mut self, transfer: Arc<Transfer>, cx: &mut Context<Self>) -> bool {
        let Some(job) = self.job.as_mut() else { return false };
        if job.cancelled {
            return false;
        }
        job.current = Some(transfer);
        cx.notify();
        true
    }

    /// A file ended: `true` when the next one should go.
    fn job_item_done(&mut self, index: usize, item: &JobItem, result: Result<(), GridError>, cx: &mut Context<Self>) -> bool {
        let Some(job) = self.job.as_mut() else { return false };
        job.current = None;
        job.finished = index + 1;
        match result {
            Ok(()) => {
                job.bytes_done += item.length;
                job.moved += 1;
            }
            Err(GridError::Cancelled) => job.cancelled = true,
            Err(GridError::Failed(message)) => job.failures.push(format!("{}: {message}", item.name)),
        }
        cx.notify();
        !job.cancelled
    }

    fn job_finished(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.job.take() else { return };
        self.ticker = None;
        let verb = |n: usize| match job.kind {
            JobKind::Download => t!("gridfs.downloaded", n = n).into_owned(),
            JobKind::Upload => t!("gridfs.uploaded", n = n).into_owned(),
        };
        self.notice = Some(if job.cancelled {
            (t!("gridfs.transfer_cancelled", done = verb(job.moved)).into_owned(), true)
        } else if let Some(first) = job.failures.first() {
            (t!("gridfs.transfer_failed", n = job.failures.len(), first = first).into_owned(), true)
        } else {
            (verb(job.moved), false)
        });
        if job.kind == JobKind::Upload && job.moved > 0 && !self.disconnected {
            self.refresh(cx);
        }
        cx.notify();
    }

    /// The Cancel button of the transfer strip: the file in flight is stopped in the driver (which leaves no partial file or chunks)
    /// and the rest of the job does not start.
    pub(super) fn cancel_job(&mut self, cx: &mut Context<Self>) {
        if let Some(job) = self.job.as_mut() {
            job.cancelled = true;
            if let Some(current) = &job.current {
                current.cancel();
            }
        }
        cx.notify();
    }

    // ---- delete, rename --------------------------------------------------------------------------------------------------

    fn refuse(&mut self, message: String, cx: &mut Context<Self>) {
        self.notice = Some((message, true));
        cx.notify();
    }

    /// The gate as the connection's settings say it now (read again here: the settings may have changed since the last frame).
    fn fresh_gate(&mut self, cx: &gpui::App) -> Option<Gate> {
        let cache = self.root.read_with(cx, |root, _| root.gridfs_gate_cache(&self.connection)).ok()?;
        let read = Gate { read_only: cache.gate.read_only.clone(), needs_ack: cache.gate.needs_ack, subject: cache.gate.subject.clone() };
        self.gate = Some(cache);
        Some(read)
    }

    pub(super) fn ask_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let files = self.selected_files();
        if files.is_empty() || !self.can_change(cx) {
            return;
        }
        let gate = self.gate.as_ref().map(|cache| (cache.gate.subject.clone(), cache.gate.needs_ack)).unwrap_or_default();
        let question = t!("gridfs.delete_q", n = files.len()).into_owned();
        self.ask(Action::Delete(files), question, gate.0, gate.1, window, cx);
    }

    pub(super) fn ask_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let files = self.selected_files();
        let [file] = files.as_slice() else { return };
        if !self.can_change(cx) {
            return;
        }
        let gate = self.gate.as_ref().map(|cache| (cache.gate.subject.clone(), cache.gate.needs_ack)).unwrap_or_default();
        self.rename_input.update(cx, |input, cx| input.set_value(file.filename.clone(), window, cx));
        let question = t!("gridfs.rename_q", name = file.filename).into_owned();
        self.ask(Action::Rename(file.clone()), question, gate.0, gate.1, window, cx);
    }

    /// Whether the files may be changed now; if not, the notice says why.
    fn can_change(&mut self, cx: &mut Context<Self>) -> bool {
        let refusal = if self.too_old {
            Some(t!("gridfs.needs_driver", version = DRIVER_VERSION).into_owned())
        } else if self.disconnected {
            Some(t!("gridfs.connection_closed").into_owned())
        } else if self.acting || self.job.is_some() {
            Some(t!("gridfs.busy").into_owned())
        } else {
            self.fresh_gate(cx).and_then(|gate| gate.read_only)
        };
        match refusal {
            Some(message) => {
                self.refuse(message, cx);
                false
            }
            None => true,
        }
    }

    /// The names a dialog lists: the first few, and how many more.
    fn names_text(names: &[&str]) -> String {
        let mut text = names.iter().take(NAMES_LISTED).copied().collect::<Vec<_>>().join(", ");
        if names.len() > NAMES_LISTED {
            text.push_str(&t!("gridfs.and_more", n = names.len() - NAMES_LISTED));
        }
        text
    }

    /// Opens the dialog that asks. Nothing is sent from here.
    fn ask(&mut self, action: Action, question: String, subject: String, needs_ack: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.pending = Some(Pending { action, question, subject, needs_ack, acked: false, released: self.released });
        self.notice = None;
        let view = cx.entity();
        let rename_input = self.rename_input.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let Some(pending) = view.read(cx).pending.clone() else { return dialog };
            let ready = !pending.needs_ack || pending.acked;
            let (ack_view, run_view, close_view, cancel_view) = (view.clone(), view.clone(), view.clone(), view.clone());
            let (what, label, danger) = match &pending.action {
                Action::Delete(files) => (Self::names_text(&files.iter().map(|file| file.filename.as_str()).collect::<Vec<_>>()), t!("gridfs.delete"), true),
                Action::Rename(_) => (String::new(), t!("gridfs.rename"), false),
                Action::Upload(paths) => (Self::names_text(&paths.iter().map(|path| path.file_name().and_then(|name| name.to_str()).unwrap_or_default()).collect::<Vec<_>>()), t!("gridfs.upload"), false),
            };
            let body = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(div().debug_selector(|| "gridfs-confirm-summary".into()).text_size(px(12.5)).child(t!("gridfs.on_connection", subject = pending.subject).into_owned()))
                .children((!what.is_empty()).then(|| div().debug_selector(|| "gridfs-confirm-names".into()).text_size(px(12.0)).text_color(theme::text_muted()).child(what)))
                .children(matches!(pending.action, Action::Rename(_)).then(|| div().debug_selector(|| "gridfs-rename-input".into()).child(Input::new(&rename_input))))
                .children(pending.needs_ack.then(|| {
                    div().debug_selector(|| "gridfs-confirm-ack".into()).child(
                        Checkbox::new("gridfs-confirm-ack-box")
                            .checked(pending.acked)
                            .label(t!("gridfs.run_it_on", subject = pending.subject).into_owned())
                            .on_click(move |checked: &bool, _, cx| {
                                let checked = *checked;
                                ack_view.update(cx, |this, cx| {
                                    if let Some(pending) = this.pending.as_mut() {
                                        pending.acked = checked;
                                    }
                                    cx.notify();
                                });
                            }),
                    )
                }));
            let run = Button::new("gridfs-confirm-run").label(label).compact().disabled(!ready).debug_selector(|| "gridfs-confirm-run".into()).on_click(move |_, window, cx| {
                run_view.update(cx, |this, cx| this.run_pending(window, cx));
                window.close_dialog(cx);
            });
            dialog
                .w(px(520.0))
                .title(pending.question)
                .child(body)
                .on_close(move |_, _, cx| {
                    close_view.update(cx, |this, _| this.pending = None);
                })
                .footer(
                    DialogFooter::new()
                        .child(Button::new("gridfs-confirm-cancel").label(t!("process_list.cancel")).compact().ghost().debug_selector(|| "gridfs-confirm-cancel".into()).on_click(move |_, window, cx| {
                            // `close_dialog` does not call `on_close`: the question is answered here.
                            cancel_view.update(cx, |this, _| this.pending = None);
                            window.close_dialog(cx);
                        }))
                        .child(if danger { run.danger() } else { run.primary() }),
                )
        });
        if matches!(self.pending.as_ref().map(|pending| &pending.action), Some(Action::Rename(_))) {
            self.rename_input.update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }

    /// The dialog's button: acts, once the connection's gate still lets it.
    fn run_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending.take() else { return };
        let gate = self.fresh_gate(cx).map(|gate| (gate.read_only, gate.needs_ack));
        let blocked = match gate {
            _ if self.disconnected || pending.released != self.released => Some(t!("gridfs.connection_closed").into_owned()),
            None => Some(t!("gridfs.window_closing").into_owned()),
            Some((Some(message), _)) => Some(message),
            Some((None, true)) if !pending.acked => Some(t!("gridfs.confirm_the_connection_first").into_owned()),
            Some(_) => None,
        };
        if let Some(message) = blocked {
            return self.refuse(message, cx);
        }
        let _ = window;
        match pending.action {
            Action::Upload(paths) => self.start_upload(paths, cx),
            Action::Delete(files) => self.run_delete(files, cx),
            Action::Rename(file) => {
                let name = self.rename_input.read(cx).value().trim().to_owned();
                if name.is_empty() || name == file.filename {
                    return;
                }
                self.run_rename(file, name, cx);
            }
        }
    }

    fn run_delete(&mut self, files: Vec<GridFile>, cx: &mut Context<Self>) {
        self.acting = true;
        self.notice = None;
        cx.notify();
        let (slot, source) = (Arc::clone(&self.session), self.source(cx));
        let ids: Vec<serde_json::Value> = files.iter().map(|file| file.id.clone()).collect();
        let shown = self.files.len();
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move { smol::unblock(move || api_of(&slot, source).and_then(|api| api.delete(&ids, false, &Transfer::default()))).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.deleted(shown, result, cx));
        })
        .detach();
    }

    fn deleted(&mut self, shown: usize, result: Result<DeleteReport, GridError>, cx: &mut Context<Self>) {
        self.acting = false;
        self.notice = Some(match result {
            Ok(report) if report.errors.is_empty() => (t!("gridfs.deleted", n = report.deleted).into_owned(), false),
            Ok(report) => (t!("gridfs.delete_partial", n = report.deleted, failed = report.errors.len(), first = report.errors[0]).into_owned(), true),
            Err(error) => (t!("gridfs.delete_failed", error = error).into_owned(), true),
        });
        let removed = self.selected.len();
        self.selected.clear();
        self.anchor = None;
        self.query.page = page_after_removal(self.query.page, shown, removed);
        if self.disconnected {
            return cx.notify();
        }
        self.refresh(cx);
    }

    fn run_rename(&mut self, file: GridFile, name: String, cx: &mut Context<Self>) {
        self.acting = true;
        self.notice = None;
        cx.notify();
        let (slot, source) = (Arc::clone(&self.session), self.source(cx));
        cx.spawn(async move |this, cx| {
            let old = file.filename.clone();
            let new = name.clone();
            let work = cx.background_executor().spawn(async move { smol::unblock(move || api_of(&slot, source).and_then(|api| api.rename(&file.id, &name, false, &Transfer::default()))).await });
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.renamed(old, new, result, cx));
        })
        .detach();
    }

    fn renamed(&mut self, old: String, new: String, result: Result<(), GridError>, cx: &mut Context<Self>) {
        self.acting = false;
        self.notice = Some(match result {
            Ok(()) => (t!("gridfs.renamed", old = old, new = new).into_owned(), false),
            Err(error) => (t!("gridfs.rename_failed", error = error).into_owned(), true),
        });
        if self.disconnected {
            return cx.notify();
        }
        self.refresh(cx);
    }

    // ---- the connection --------------------------------------------------------------------------------------------------

    /// The connection closed: the tab lets go of its session and says so; what it shows stays as it was read.
    pub(in crate::app) fn connection_released(&mut self, cx: &mut Context<Self>) {
        self.disconnected = true;
        self.released += 1;
        self.generation += 1;
        self.loading = false;
        self.watchdog = None;
        for transfer in [self.list_transfer.take(), self.preview_transfer.take()].into_iter().flatten() {
            transfer.cancel();
        }
        if let Some(current) = self.job.as_ref().and_then(|job| job.current.clone()) {
            current.cancel();
        }
        if let Some(job) = self.job.as_mut() {
            job.cancelled = true;
        }
        release(&mut self.session);
        self.error = Some(t!("gridfs.connection_closed").into_owned());
        cx.notify();
    }

    /// The connection is open again: the tab reads again.
    pub(in crate::app) fn connection_reopened(&mut self, source: Result<Source, String>, too_old: bool, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.disconnected) {
            return;
        }
        self.too_old = too_old;
        self.error = None;
        // The rows are the old session's (another server's, when the connection was edited meanwhile): none can be picked for a
        // change before the new list is here.
        self.files = Arc::new(Vec::new());
        self.total = None;
        self.selected.clear();
        self.anchor = None;
        self.loaded = false;
        self.apply_view(cx);
        self.show_preview(cx);
        self.read_with(source, cx);
    }

    /// Reads the gate again when what it comes from changed (settings, the connection's profile).
    fn keep_gate_current(&mut self, cx: &gpui::App) {
        let current = self.root.read_with(cx, |root, _| self.gate.as_ref().is_some_and(|cache| root.process_list_gate_current(&self.connection, cache))).unwrap_or(true);
        if !current {
            if let Ok(cache) = self.root.read_with(cx, |root, _| root.gridfs_gate_cache(&self.connection)) {
                self.gate = Some(cache);
            }
        }
        if self.gate.is_none() {
            if let Ok(cache) = self.root.read_with(cx, |root, _| root.gridfs_gate_cache(&self.connection)) {
                self.gate = Some(cache);
            }
        }
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot(&self, cx: &gpui::App) -> Snapshot {
        let delegate_files = Arc::clone(&self.table.read(cx).delegate().files);
        let read_only = self.gate.as_ref().and_then(|cache| cache.gate.read_only.clone());
        Snapshot {
            names: delegate_files.iter().map(|file| file.filename.clone()).collect(),
            cells: delegate_files.iter().map(|file| vec![file.filename.clone(), human_bytes(file.length), file.content_type.clone().unwrap_or_default(), file.upload_date_ms.map(local_time).unwrap_or_default(), file.id_text.clone(), file.metadata.clone().unwrap_or_default()]).collect(),
            total: self.total,
            range: range_text(self.query.page * PAGE_SIZE, self.files.len(), self.total),
            page: self.query.page,
            selected: self.selected.iter().copied().collect(),
            loading: self.loading,
            error: self.error.clone(),
            notice: self.notice.clone(),
            preview: match &self.preview {
                PreviewState::Empty => "empty".into(),
                PreviewState::Many(count, _) => format!("many {count}"),
                PreviewState::Reading => "reading".into(),
                PreviewState::Image(_) => "image".into(),
                PreviewState::Text { lines, cut, .. } => format!("text {} {}", lines.len(), if *cut { "cut" } else { "whole" }),
                PreviewState::NoPreview => "none".into(),
                PreviewState::TooLarge => "too-large".into(),
                PreviewState::Failed(message) => format!("failed {message}"),
            },
            preview_text: match &self.preview {
                PreviewState::Text { lines, .. } => lines.iter().map(|line| line.to_string()).collect::<Vec<_>>().join("\n"),
                _ => String::new(),
            },
            job: self.job.as_ref().map(|job| (job.kind == JobKind::Download, job.finished, job.items.len())),
            needs_driver: self.too_old,
            writes_enabled: read_only.is_none() && !self.too_old,
            read_only_message: read_only,
        }
    }
}

/// What the tests read of a tab.
#[cfg(test)]
#[derive(Debug, Clone)]
pub(in crate::app) struct Snapshot {
    pub(in crate::app) names: Vec<String>,
    /// Name, size, type, date, id and metadata of each shown file.
    pub(in crate::app) cells: Vec<Vec<String>>,
    pub(in crate::app) total: Option<u64>,
    pub(in crate::app) range: String,
    pub(in crate::app) page: u64,
    pub(in crate::app) selected: Vec<usize>,
    pub(in crate::app) loading: bool,
    pub(in crate::app) error: Option<String>,
    pub(in crate::app) notice: Option<(String, bool)>,
    pub(in crate::app) preview: String,
    pub(in crate::app) preview_text: String,
    /// A transfer running: (is a download, files finished, files in it).
    pub(in crate::app) job: Option<(bool, usize, usize)>,
    pub(in crate::app) needs_driver: bool,
    pub(in crate::app) writes_enabled: bool,
    pub(in crate::app) read_only_message: Option<String>,
}

impl Drop for GridFsView {
    /// Closing the tab stops what is in flight and ends its session (off the UI thread).
    fn drop(&mut self) {
        for transfer in [self.list_transfer.take(), self.preview_transfer.take()].into_iter().flatten() {
            transfer.cancel();
        }
        if let Some(current) = self.job.as_ref().and_then(|job| job.current.clone()) {
            current.cancel();
        }
        release(&mut self.session);
    }
}

// ---- drawing -----------------------------------------------------------------------------------------------------------------

impl GridFsView {
    fn render_preview(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let muted = |text: SharedString, selector: &'static str| div().size_full().flex().items_center().justify_center().p(px(12.0)).text_size(px(12.0)).text_color(theme::text_muted()).debug_selector(move || selector.into()).child(text).into_any_element();
        let files = self.selected_files();
        let body = match &self.preview {
            PreviewState::Empty => muted(t!("gridfs.select_to_preview").into(), "gridfs-preview-empty"),
            PreviewState::Many(count, total) => muted(t!("gridfs.n_selected", n = *count, size = human_bytes(*total)).into(), "gridfs-preview-many"),
            PreviewState::Reading => muted(t!("gridfs.reading").into(), "gridfs-preview-reading"),
            PreviewState::NoPreview => muted(t!("gridfs.no_preview", size = files.first().map(|file| human_bytes(file.length)).unwrap_or_default()).into(), "gridfs-preview-none"),
            PreviewState::TooLarge => muted(t!("gridfs.image_too_large", size = files.first().map(|file| human_bytes(file.length)).unwrap_or_default(), limit = human_bytes(IMAGE_PREVIEW_BYTES)).into(), "gridfs-preview-too-large"),
            PreviewState::Failed(message) => div().size_full().p(px(12.0)).text_size(px(12.0)).text_color(theme::danger()).debug_selector(|| "gridfs-preview-failed".into()).child(message.clone()).into_any_element(),
            // From the top of the pane, as wide as the pane (the aspect kept); a tall picture scrolls.
            PreviewState::Image(path) => div()
                .id(("gridfs-preview-image-scroll", self.tab_id))
                .size_full()
                .overflow_y_scroll()
                .p(px(8.0))
                .debug_selector(|| "gridfs-preview-image".into())
                .child(
                    gpui::img(path.clone())
                        .w_full()
                        .object_fit(gpui::ObjectFit::Contain)
                        .debug_selector(|| "gridfs-preview-picture".into())
                        .with_fallback(|| div().text_size(px(12.0)).text_color(theme::text_muted()).child(t!("gridfs.image_undecodable")).into_any_element()),
                )
                .into_any_element(),
            PreviewState::Text { lines, cut, length } => {
                let count = lines.len();
                let list = uniform_list(
                    "gridfs-preview-lines",
                    count,
                    cx.processor(move |this, range: Range<usize>, _, cx| {
                        let mono = gpui_component::theme::Theme::global(cx).mono_font_family.clone();
                        let PreviewState::Text { lines, .. } = &this.preview else { return Vec::new() };
                        range
                            .filter_map(|ix| {
                                lines.get(ix).map(|line| div().h(px(LINE_HEIGHT)).px(px(8.0)).whitespace_nowrap().font_family(mono.clone()).text_size(px(11.5)).text_color(theme::text()).debug_selector(move || format!("gridfs-preview-line-{ix}")).child(line.clone()))
                            })
                            .collect()
                    }),
                )
                .flex_1()
                .min_h_0()
                .track_scroll(&self.preview_scroll);
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .debug_selector(|| "gridfs-preview-text".into())
                    // A flex column of its own, so the list's `flex_1` has the pane's height to fill.
                    .child(div().relative().flex().flex_col().flex_1().min_h_0().debug_selector(|| "gridfs-preview-lines".into()).child(list).child(Scrollbar::vertical(&self.preview_scroll)))
                    .children(cut.then(|| div().flex_shrink_0().px(px(8.0)).py(px(4.0)).border_t_1().border_color(theme::border()).text_size(px(11.0)).text_color(theme::text_muted()).debug_selector(|| "gridfs-preview-cut".into()).child(t!("gridfs.preview_cut", shown = human_bytes(TEXT_PREVIEW_BYTES.min(*length)), size = human_bytes(*length)))))
                    .into_any_element()
            }
        };
        let facts = (files.len() == 1).then(|| {
            let file = &files[0];
            let mut rows: Vec<(std::borrow::Cow<'static, str>, String)> = vec![(t!("gridfs.col_name"), file.filename.clone()), (t!("gridfs.col_size"), format!("{} ({} B)", human_bytes(file.length), crate::app::data_import::view::grouped(file.length)))];
            if let Some(content_type) = &file.content_type {
                rows.push((t!("gridfs.col_type"), content_type.clone()));
            }
            if let Some(date) = file.upload_date_ms {
                rows.push((t!("gridfs.col_date"), local_time(date)));
            }
            rows.push((t!("gridfs.col_id"), file.id_text.clone()));
            if let Some(metadata) = &file.metadata {
                rows.push((t!("gridfs.col_metadata"), metadata.clone()));
            }
            div().debug_selector(|| "gridfs-preview-facts".into()).flex_shrink_0().p(px(10.0)).flex().flex_col().gap(px(3.0)).border_b_1().border_color(theme::border()).children(rows.into_iter().map(|(label, value)| {
                div().flex().gap(px(8.0)).text_size(px(11.5)).child(div().w(px(60.0)).flex_shrink_0().text_color(theme::text_muted()).child(label)).child(div().min_w_0().flex_1().max_h(px(54.0)).overflow_hidden().child(value))
            }))
        });
        div().w(px(PREVIEW_WIDTH)).flex_shrink_0().h_full().flex().flex_col().border_l_1().border_color(theme::border()).debug_selector(|| "gridfs-preview".into()).children(facts).child(div().flex_1().min_h_0().child(body)).into_any_element()
    }

    fn render_job(&self, tab_id: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        let job = self.job.as_ref()?;
        let current = job.current.as_ref().map_or(0, |transfer| transfer.progress());
        let done = job.bytes_done + current;
        let percent = if job.total == 0 { 0.0 } else { done as f32 * 100.0 / job.total as f32 };
        let index = (job.finished + 1).min(job.items.len());
        let name = job.items.get(index - 1).map(|item| item.name.clone()).unwrap_or_default();
        let title = match job.kind {
            JobKind::Download => t!("gridfs.downloading", name = name, i = index, n = job.items.len()),
            JobKind::Upload => t!("gridfs.uploading", name = name, i = index, n = job.items.len()),
        };
        Some(
            div()
                .debug_selector(|| "gridfs-transfer".into())
                .flex_shrink_0()
                .px(px(12.0))
                .py(px(6.0))
                .flex()
                .items_center()
                .gap(px(10.0))
                .border_b_1()
                .border_color(theme::border())
                .child(div().min_w_0().flex_1().truncate().text_size(px(11.5)).child(title))
                .child(div().debug_selector(|| "gridfs-transfer-bytes".into()).flex_shrink_0().text_size(px(11.0)).text_color(theme::text_muted()).child(bytes_of(done, job.total)))
                .child(div().w(px(160.0)).flex_shrink_0().child(Progress::new(("gridfs-progress", tab_id)).value(percent)))
                .child(Button::new(("gridfs-transfer-cancel", tab_id)).debug_selector(|| "gridfs-transfer-cancel".into()).label(t!("process_list.cancel")).compact().ghost().on_click(cx.listener(|this, _, _, cx| this.cancel_job(cx))))
                .into_any_element(),
        )
    }
}

impl Render for GridFsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_id = self.tab_id;
        self.keep_gate_current(cx);
        let read_only = self.gate.as_ref().and_then(|cache| cache.gate.read_only.clone());
        let writable = read_only.is_none() && !self.too_old && !self.disconnected;
        let busy = self.acting || self.job.is_some();
        let selected = self.selected.len();
        let offset = self.query.page * PAGE_SIZE;
        let range = range_text(offset, self.files.len(), self.total);
        let subtitle = match self.total {
            Some(total) => t!("gridfs.header", database = self.database, n = crate::app::data_import::view::grouped(total)).into_owned(),
            None => self.database.clone(),
        };
        let message = self.error.clone().or_else(|| self.notice.clone().filter(|(_, failed)| *failed).map(|(text, _)| text));
        let info = self.notice.clone().filter(|(_, failed)| !*failed).map(|(text, _)| text);
        let write_tip = |tip: Option<String>| tip;
        let button = |id: &'static str, label: std::borrow::Cow<'static, str>, icon: &'static str| Button::new((id, tab_id)).debug_selector(move || id.into()).label(label).icon(Icon::empty().path(icon).size(px(12.0))).compact();
        let upload = button("gridfs-upload", t!("gridfs.upload"), "icons/upload.svg").disabled(!writable || busy).when_some(write_tip(read_only.clone()), |this, tip| this.tooltip(tip)).on_click(cx.listener(|this, _, window, cx| this.upload_prompt(window, cx)));
        let download = button("gridfs-download", t!("gridfs.download"), "icons/download.svg").ghost().disabled(selected == 0 || self.too_old || self.disconnected || self.job.is_some()).on_click(cx.listener(|this, _, window, cx| this.download_selected(window, cx)));
        let rename = button("gridfs-rename", t!("gridfs.rename"), "icons/pencil.svg").ghost().disabled(selected != 1 || !writable || busy).when_some(write_tip(read_only.clone()), |this, tip| this.tooltip(tip)).on_click(cx.listener(|this, _, window, cx| this.ask_rename(window, cx)));
        let delete = button("gridfs-delete", t!("gridfs.delete"), "icons/trash.svg").ghost().disabled(selected == 0 || !writable || busy).when_some(write_tip(read_only.clone()), |this, tip| this.tooltip(tip)).on_click(cx.listener(|this, _, window, cx| this.ask_delete(window, cx)));
        let previous = Button::new(("gridfs-prev", tab_id)).debug_selector(|| "gridfs-prev".into()).icon(Icon::empty().path("icons/chevron-left.svg").size(px(12.0))).compact().ghost().disabled(self.query.page == 0 || self.loading).on_click(cx.listener(|this, _, _, cx| {
            let page = this.query.page.saturating_sub(1);
            this.go_to_page(page, cx);
        }));
        let next = Button::new(("gridfs-next", tab_id)).debug_selector(|| "gridfs-next".into()).icon(Icon::empty().path("icons/chevron-right.svg").size(px(12.0))).compact().ghost().disabled(!has_next_page(offset, self.files.len(), self.total) || self.loading).on_click(cx.listener(|this, _, _, cx| {
            let page = this.query.page + 1;
            this.go_to_page(page, cx);
        }));
        let direction = Button::new(("gridfs-direction", tab_id))
            .debug_selector(|| "gridfs-direction".into())
            .icon(Icon::empty().path(if self.query.descending { "icons/arrow-up-z-a.svg" } else { "icons/arrow-down-a-z.svg" }).size(px(12.0)))
            .tooltip(if self.query.descending { t!("gridfs.descending") } else { t!("gridfs.ascending") })
            .compact()
            .ghost()
            .on_click(cx.listener(|this, _, _, cx| this.toggle_direction(cx)));
        let preview = self.render_preview(cx);
        let job = self.render_job(tab_id, cx);
        div()
            .id(("gridfs-view", tab_id))
            .debug_selector(|| "gridfs-view".into())
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme::background())
            .text_size(px(12.0))
            .text_color(theme::text())
            .child(
                div()
                    .h(px(48.0))
                    .flex_shrink_0()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .bg(theme::chrome())
                    .border_b_1()
                    .border_color(theme::border())
                    .child(Icon::empty().path("icons/folder-open.svg").size(px(16.0)).text_color(theme::icon_bucket()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().debug_selector(|| "gridfs-title".into()).truncate().text_size(px(13.0)).child(t!("gridfs.title", bucket = self.bucket)))
                            .child(div().debug_selector(|| "gridfs-header".into()).truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(subtitle)),
                    )
                    .child(
                        Button::new(("gridfs-refresh", tab_id))
                            .debug_selector(|| "gridfs-refresh".into())
                            .icon(Icon::empty().path("icons/refresh-cw.svg").size(px(12.0)))
                            .tooltip(t!("process_list.refresh"))
                            .compact()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
                    .child(upload),
            )
            .when(self.too_old, |this| {
                this.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(10.0))
                        .child(div().debug_selector(|| "gridfs-needs-driver".into()).text_size(px(12.5)).child(t!("gridfs.needs_driver", version = DRIVER_VERSION)))
                        .child(Button::new(("gridfs-open-drivers", tab_id)).debug_selector(|| "gridfs-open-drivers".into()).label(t!("redis.open_driver_manager")).compact().on_click(cx.listener(|this, _, _, cx| {
                            let _ = this.root.update(cx, |root, cx| root.open_driver_manager(cx));
                        }))),
                )
            })
            .when(!self.too_old, |this| {
                this.child(
                    div()
                        .h(px(40.0))
                        .flex_shrink_0()
                        .px(px(12.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .border_b_1()
                        .border_color(theme::border())
                        .child(div().debug_selector(|| "gridfs-filter".into()).w(px(240.0)).child(Input::new(&self.filter_input).small().cleanable(true)))
                        .child(div().debug_selector(|| "gridfs-sort".into()).w(px(110.0)).child(Select::new(&self.sort_select).small().w_full()))
                        .child(direction)
                        .child(div().w(px(1.0)).h(px(16.0)).bg(theme::border()))
                        .child(download)
                        .child(rename)
                        .child(delete)
                        .child(div().flex_1())
                        .child(div().debug_selector(|| "gridfs-range".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(if self.loading && !self.loaded { t!("gridfs.reading").into_owned() } else { range }))
                        .child(previous)
                        .child(next),
                )
                .children(message.map(|text| {
                    div()
                        .debug_selector(|| "gridfs-error".into())
                        .flex_shrink_0()
                        .px(px(12.0))
                        .py(px(6.0))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .border_b_1()
                        .border_color(theme::border())
                        .text_size(px(11.5))
                        .text_color(theme::danger())
                        .child(div().min_w_0().child(text))
                        .children(self.timed_out.then(|| retry_button(("gridfs-retry", tab_id), "gridfs-retry").on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))))
                }))
                .children(info.map(|text| div().debug_selector(|| "gridfs-notice".into()).flex_shrink_0().px(px(12.0)).py(px(6.0)).border_b_1().border_color(theme::border()).text_size(px(11.5)).text_color(theme::text_muted()).child(text)))
                .children(job)
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .child(div().debug_selector(|| "gridfs-table".into()).flex_1().min_w_0().min_h_0().child(DataTable::new(&self.table).stripe(true)))
                        .child(preview),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::COLUMNS;

    #[test]
    fn the_id_column_ends_where_a_table_beside_the_preview_pane_still_shows_it_whole() {
        // The table of a 1360 px window beside the sidebar and the preview pane is about 750 px wide: the columns up to the id
        // (a 24 character ObjectId) fit in it, and the metadata column is the one that scrolls.
        let to_id: f32 = COLUMNS.iter().take_while(|column| column.0 != "id").map(|column| column.1).sum();
        let id = COLUMNS.iter().find(|column| column.0 == "id").unwrap().1;
        assert!(to_id + id <= 750.0, "{}", to_id + id);
        assert!(id >= 24.0 * 7.5, "room for 24 hex digits at 12 px: {id}");
    }
}
