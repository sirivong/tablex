// GridFS: the real tab, opened from the real bucket row of the sidebar and its menu, against a scripted bucket (a fake session that lists,
// streams and changes files from a state the tests read, and logs every request it is given). The live checks of the driver itself, on a
// real MongoDB, are in `dbengine-mongo`'s `gridfs_live.rs`.

use crate::app::gridfs::{DeleteReport, Downloaded, GridError, GridFile, GridFsApi, GridFsView, InjectedGridFs, ListQuery, Listing, Snapshot, SortKey, Transfer, PAGE_SIZE};
use crate::settings::connection::PRODUCTION;
use serde_json::Value;

const GF_DB: &str = "fixture_db_0";
/// A real 48 x 30 picture (the preview decodes it): a PNG the tests upload, download and compare.
static GF_PNG: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    let image = image::RgbaImage::from_fn(48, 30, |x, y| image::Rgba([(x * 5) as u8, (y * 8) as u8, 120, 255]));
    let mut bytes = Vec::new();
    image.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).expect("a PNG");
    bytes
});

struct GfFile {
    file: GridFile,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct GfBucket {
    files: Vec<GfFile>,
    /// The listing requests, in order.
    lists: Vec<ListQuery>,
    list_error: Option<String>,
    /// `(id text, max_bytes)` of each download, in order.
    downloads: Vec<(String, Option<u64>)>,
    deleted: Vec<String>,
    renamed: Vec<(String, String)>,
    /// `(name, bytes, content type, read_only flag)` of each upload.
    uploads: Vec<(String, Vec<u8>, Option<String>, bool)>,
    /// A download of `big.bin` stops after its first piece until the test lets it go (or cancels it).
    pause: bool,
    /// The requests that were cancelled while they ran.
    cancelled: usize,
    opened: usize,
    closed: usize,
}

type GfState = std::sync::Arc<std::sync::Mutex<GfBucket>>;

struct GfApi(GfState);

impl Drop for GfApi {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed += 1;
    }
}

fn gf_id(n: u32) -> Value {
    serde_json::json!({ "$oid": format!("64b64c8f9d3a4a0c1c{n:06x}") })
}

fn gf_file(n: u32, name: &str, content_type: Option<&str>, bytes: Vec<u8>, date: i64) -> GfFile {
    GfFile {
        file: GridFile {
            id: gf_id(n),
            id_text: format!("64b64c8f9d3a4a0c1c{n:06x}"),
            filename: name.into(),
            length: bytes.len() as u64,
            content_type: content_type.map(str::to_owned),
            upload_date_ms: Some(date),
            metadata: None,
        },
        bytes,
    }
}

fn gf_bucket(extra: u32) -> GfState {
    let mut json = gf_file(5, "data.json", Some("application/json"), br#"{"a":1}"#.to_vec(), 1_700_000_500_000);
    json.file.metadata = Some(r#"{"owner":"ana"}"#.into());
    let mut text = String::new();
    for line in 1..=6_000 {
        text.push_str(&format!("line {line}\n"));
    }
    let mut files = vec![
        gf_file(1, "report.txt", Some("text/plain"), b"line one\nline two\nline three\n".to_vec(), 1_700_000_100_000),
        gf_file(2, "photo.png", Some("image/png"), GF_PNG.clone(), 1_700_000_200_000),
        gf_file(3, "archive.zip", Some("application/zip"), vec![0u8; 5_000], 1_700_000_300_000),
        gf_file(4, "huge.png", Some("image/png"), Vec::new(), 1_700_000_400_000),
        json,
        gf_file(6, "Notes.TXT", None, b"remember\n".to_vec(), 1_700_000_600_000),
        gf_file(7, "big.bin", None, vec![9u8; 3_000_000], 1_700_000_700_000),
        gf_file(8, "log.txt", None, text.into_bytes(), 1_700_000_800_000),
    ];
    // `huge.png` has the length of an image a preview does not read, without holding its bytes.
    files[3].file.length = 25 * 1024 * 1024;
    for n in 0..extra {
        files.push(gf_file(100 + n, &format!("bulk-{n:04}.dat"), None, vec![1u8; 10], 1_600_000_000_000 + i64::from(n)));
    }
    std::sync::Arc::new(std::sync::Mutex::new(GfBucket { files, ..GfBucket::default() }))
}

impl GridFsApi for GfApi {
    fn list(&self, query: &ListQuery, _: &Transfer) -> Result<Listing, GridError> {
        let mut state = self.0.lock().unwrap();
        state.lists.push(query.clone());
        if let Some(message) = &state.list_error {
            return Err(GridError::Failed(message.clone()));
        }
        let needle = query.name.to_lowercase();
        let mut files: Vec<GridFile> = state.files.iter().map(|entry| entry.file.clone()).filter(|file| file.filename.to_lowercase().contains(&needle)).collect();
        match query.sort {
            SortKey::Name => files.sort_by(|a, b| a.filename.cmp(&b.filename)),
            SortKey::Size => files.sort_by_key(|file| (file.length, file.id_text.clone())),
            SortKey::Date => files.sort_by_key(|file| (file.upload_date_ms, file.id_text.clone())),
        }
        if query.descending {
            files.reverse();
        }
        let total = files.len() as u64;
        let page = files.into_iter().skip((query.page * PAGE_SIZE) as usize).take(PAGE_SIZE as usize).collect();
        Ok(Listing { files: page, total: Some(total) })
    }

    fn download(&self, id: &Value, destination: &std::path::Path, max_bytes: Option<u64>, transfer: &Transfer) -> Result<Downloaded, GridError> {
        let (bytes, slow) = {
            let mut state = self.0.lock().unwrap();
            let entry = state.files.iter().find(|entry| entry.file.id == *id).ok_or_else(|| GridError::Failed("the file no longer exists".into()))?;
            let (text, bytes, slow) = (entry.file.id_text.clone(), entry.bytes.clone(), entry.file.filename == "big.bin");
            state.downloads.push((text, max_bytes));
            (bytes, slow)
        };
        let limit = max_bytes.map_or(bytes.len(), |max| bytes.len().min(max as usize));
        // As the driver does it: into a part file that becomes the destination only when whole, removed when stopped.
        let mut part = destination.as_os_str().to_owned();
        part.push(".tablex-part");
        let part = std::path::PathBuf::from(part);
        let mut file = std::fs::File::create(&part).map_err(|error| GridError::Failed(error.to_string()))?;
        let mut written = 0usize;
        for piece in bytes[..limit].chunks((limit / 3).max(1)) {
            if slow && written > 0 {
                while self.0.lock().unwrap().pause && !transfer.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(3));
                }
            }
            if transfer.is_cancelled() {
                drop(file);
                let _ = std::fs::remove_file(&part);
                self.0.lock().unwrap().cancelled += 1;
                return Err(GridError::Cancelled);
            }
            std::io::Write::write_all(&mut file, piece).map_err(|error| GridError::Failed(error.to_string()))?;
            written += piece.len();
            transfer.set_progress(written as u64);
        }
        drop(file);
        std::fs::rename(&part, destination).map_err(|error| GridError::Failed(error.to_string()))?;
        Ok(Downloaded { bytes: limit as u64, length: bytes.len() as u64, truncated: limit < bytes.len() })
    }

    fn upload(&self, source: &std::path::Path, filename: &str, content_type: Option<&str>, read_only: bool, transfer: &Transfer) -> Result<(), GridError> {
        let bytes = std::fs::read(source).map_err(|error| GridError::Failed(error.to_string()))?;
        transfer.set_progress(bytes.len() as u64);
        let mut state = self.0.lock().unwrap();
        state.uploads.push((filename.to_owned(), bytes.clone(), content_type.map(str::to_owned), read_only));
        let n = 1000 + state.files.len() as u32;
        state.files.push(gf_file(n, filename, content_type, bytes, 1_700_001_000_000));
        Ok(())
    }

    fn delete(&self, ids: &[Value], _: bool, _: &Transfer) -> Result<DeleteReport, GridError> {
        let mut state = self.0.lock().unwrap();
        let mut report = DeleteReport::default();
        for id in ids {
            match state.files.iter().position(|entry| entry.file.id == *id) {
                Some(at) => {
                    let removed = state.files.remove(at);
                    state.deleted.push(removed.file.id_text);
                    report.deleted += 1;
                }
                None => report.errors.push("file not found".into()),
            }
        }
        Ok(report)
    }

    fn rename(&self, id: &Value, new_name: &str, _: bool, _: &Transfer) -> Result<(), GridError> {
        let mut state = self.0.lock().unwrap();
        let entry = state.files.iter_mut().find(|entry| entry.file.id == *id).ok_or_else(|| GridError::Failed("file not found".into()))?;
        let old = std::mem::replace(&mut entry.file.filename, new_name.to_owned());
        state.renamed.push((old, new_name.to_owned()));
        Ok(())
    }
}

struct GfRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    bucket: GfState,
    dir: tempfile::TempDir,
}

fn gf_rig(cx: &mut TestAppContext, extra: u32) -> GfRig<'_> {
    let (app, visual) = mongo_admin_app(cx);
    let bucket = gf_bucket(extra);
    let wired = bucket.clone();
    app.update(visual, |this, _| {
        // `fs.files` beside `fs.chunks` is a bucket: the fixture lists it as the driver does.
        let fixture = this.scenario_ui.service.as_mut().unwrap().fixture_mut();
        for (from, to) in [("fixture_collection_00", "fs.files"), ("fixture_collection_01", "fs.chunks")] {
            fixture.apply_mongo_admin(crate::ui_fixture::MONGO_ID, GF_DB, &crate::mongo_admin::MongoAdminOp::RenameCollection { from: from.into(), to: to.into() }).unwrap();
        }
        this.gridfs_injected = Some(std::sync::Arc::new(move || -> std::sync::Arc<dyn GridFsApi> {
            wired.lock().unwrap().opened += 1;
            std::sync::Arc::new(GfApi(wired.clone()))
        }) as std::sync::Arc<InjectedGridFs>);
    });
    app.update(visual, |this, cx| {
        let database = NavigatorNodeId::Provider { connection: crate::ui_fixture::MONGO_ID.into(), node: format!("database:{GF_DB}") };
        let target = this.mongo_node_target(&database).expect("the database row");
        this.refresh_mongo_node(&target, cx);
    });
    settle(visual);
    GfRig { app, visual, bucket, dir: tempfile::tempdir().unwrap() }
}

impl GfRig<'_> {
    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    /// A click with ⌘ held on macOS, Ctrl elsewhere.
    fn click_secondary(&mut self, selector: &'static str) {
        let modifiers = self.visual.update(|_, cx| gpui::Modifiers::secondary_key(cx));
        self.click_with(selector, modifiers);
    }

    fn click_with(&mut self, selector: &'static str, modifiers: gpui::Modifiers) {
        let bounds = self.visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is rendered"));
        self.visual.simulate_click(bounds.center(), modifiers);
        settle(self.visual);
    }

    fn view(&self) -> gpui::Entity<GridFsView> {
        self.app.read_with(self.visual, |this, _| this.gridfs_views.values().next().cloned().expect("a GridFS tab is open"))
    }

    fn snap(&mut self) -> Snapshot {
        let view = self.view();
        view.read_with(self.visual, |view, cx| view.snapshot(cx))
    }

    fn tabs(&self) -> usize {
        self.app.read_with(self.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::GridFs).count())
    }

    /// Expands the database and clicks the bucket row, as a person does.
    fn open(&mut self) {
        let labels = sidebar_labels(&self.app, self.visual);
        let row = self.app.read_with(self.visual, |this, _| this.navigator.visible_rows().into_iter().find(|row| row.label == "fs")).unwrap_or_else(|| panic!("the bucket row is listed: {labels:?}"));
        self.app.update(self.visual, |this, cx| this.handle_navigator_click(&row, cx));
        wait_until(self.visual, "the GridFS tab", |visual| self.app.read_with(visual, |this, _| this.gridfs_views.len() == 1));
        self.wait_idle();
    }

    fn wait_idle(&mut self) {
        let view = self.view();
        wait_until(self.visual, "the list to be read", |visual| view.read_with(visual, |view, cx| !view.snapshot(cx).loading));
        settle(self.visual);
    }

    fn wait_for(&mut self, label: &'static str, ready: impl Fn(&GfBucket) -> bool) {
        let bucket = self.bucket.clone();
        wait_until(self.visual, label, |_| ready(&bucket.lock().unwrap()));
        settle(self.visual);
    }

    fn wait_job_end(&mut self) {
        let view = self.view();
        wait_until(self.visual, "the transfer to end", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).job.is_none()));
        settle(self.visual);
    }

    /// The selector of a row of the table (a probe string leaked per call, as the sidebar helpers do).
    fn row_selector(row: usize) -> &'static str {
        Box::leak(format!("gridfs-row-{row}").into_boxed_str())
    }

    fn select(&mut self, row: usize) {
        self.click(Self::row_selector(row));
        let view = self.view();
        // A preview (or the empty answer of one that is not read) is shown.
        wait_until(self.visual, "the preview", |visual| view.read_with(visual, |view, cx| view.snapshot(cx).preview != "reading"));
        settle(self.visual);
    }

    /// The row of the file named `name` in what is shown.
    fn row_of(&mut self, name: &str) -> usize {
        self.snap().names.iter().position(|shown| shown == name).unwrap_or_else(|| panic!("{name} is listed"))
    }

    fn give_profile(&mut self, profile: ConnectionProfile) {
        give_profile(&self.app, self.visual, crate::ui_fixture::MONGO_ID, profile);
    }

    fn dialog_open(&mut self) -> bool {
        self.visual.debug_bounds("gridfs-confirm-run").is_some()
    }
}

fn gf_names(snapshot: &Snapshot) -> Vec<&str> {
    snapshot.names.iter().map(String::as_str).collect()
}

// ---- opening ---------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_bucket_row_opens_one_gridfs_tab_that_lists_its_files_while_fs_files_and_fs_chunks_stay_listed(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    assert_eq!(rig.tabs(), 1);
    let (kind, title) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.title.clone())
    });
    assert_eq!((kind, title.as_str()), (TabKind::GridFs, "fs (GridFS)"));
    for selector in ["gridfs-view", "gridfs-title", "gridfs-header", "gridfs-filter", "gridfs-sort", "gridfs-direction", "gridfs-download", "gridfs-rename", "gridfs-delete", "gridfs-upload", "gridfs-refresh", "gridfs-range", "gridfs-prev", "gridfs-next", "gridfs-table", "gridfs-preview", "gridfs-cell-0-0"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    let snapshot = rig.snap();
    assert_eq!(gf_names(&snapshot), ["Notes.TXT", "archive.zip", "big.bin", "data.json", "huge.png", "log.txt", "photo.png", "report.txt"]);
    assert_eq!((snapshot.total, snapshot.range.as_str()), (Some(8), "1\u{2013}8 / 8"));
    // The columns: name, size, type, upload date, id, metadata.
    let json = snapshot.cells.iter().find(|cells| cells[0] == "data.json").unwrap();
    assert_eq!((json[1].as_str(), json[2].as_str(), json[4].as_str(), json[5].as_str()), ("7 B", "application/json", "64b64c8f9d3a4a0c1c000005", r#"{"owner":"ana"}"#));
    assert_eq!(json[3].len(), "2023-11-14 22:13:20".len(), "{}", json[3]);
    assert_eq!(snapshot.cells.iter().find(|cells| cells[0] == "big.bin").unwrap()[1], "2.9 MB");
    assert_eq!(rig.bucket.lock().unwrap().lists.len(), 1);
    assert_eq!(rig.bucket.lock().unwrap().opened, 1);
    // The two collections are still rows of the sidebar, beside the bucket.
    // The database lists its collections in pages; the renamed two are at the end.
    for _ in 0..4 {
        if sidebar_labels(&rig.app, rig.visual).contains(&"fs.chunks".to_owned()) {
            break;
        }
        let more = rig.app.read_with(rig.visual, |this, _| this.navigator.visible_rows().into_iter().find(|row| row.label == "Load More")).expect("a page more");
        rig.app.update(rig.visual, |this, cx| this.handle_navigator_click(&more, cx));
        settle(rig.visual);
    }
    let labels = sidebar_labels(&rig.app, rig.visual);
    assert!(labels.contains(&"fs.files".to_owned()) && labels.contains(&"fs.chunks".to_owned()) && labels.contains(&"fs".to_owned()), "{labels:?}");
    // Opening it again activates the same tab, on the same session.
    let row = rig.app.read_with(rig.visual, |this, _| this.navigator.visible_rows().into_iter().find(|row| row.label == "fs")).unwrap();
    rig.app.update(rig.visual, |this, cx| this.handle_navigator_click(&row, cx));
    settle(rig.visual);
    assert_eq!((rig.tabs(), rig.bucket.lock().unwrap().opened), (1, 1));
    // Closing the tab lets go of its session.
    let tab_id = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    rig.app.update(rig.visual, |this, cx| this.close_tab(tab_id, cx));
    settle(rig.visual);
    rig.wait_for("the session to be released", |bucket| bucket.closed == 1);
}

#[gpui::test]
fn the_bucket_menu_has_open_upload_refresh_and_copy_name(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    right_click_label(&rig.app, rig.visual, "fs");
    let ys = mongo_menu_ys(rig.visual, &["gridfs-menu-open", "gridfs-menu-upload", "gridfs-menu-refresh", "gridfs-menu-copy-name"]);
    assert!(ys.iter().all(Option::is_some), "{ys:?}");
    assert!(ys.windows(2).all(|pair| pair[0] < pair[1]), "in order: {ys:?}");
    // Copy Name puts the bucket's name on the clipboard.
    click_debug_button(rig.visual, "gridfs-menu-copy-name");
    assert_eq!(rig.visual.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("fs"));
    // Open opens the tab.
    right_click_label(&rig.app, rig.visual, "fs");
    click_debug_button(rig.visual, "gridfs-menu-open");
    wait_until(rig.visual, "the GridFS tab", |visual| rig.app.read_with(visual, |this, _| this.gridfs_views.len() == 1));
    rig.wait_idle();
    assert_eq!(rig.tabs(), 1);
    // Refresh reads the open tab again.
    right_click_label(&rig.app, rig.visual, "fs");
    click_debug_button(rig.visual, "gridfs-menu-refresh");
    rig.wait_idle();
    assert_eq!((rig.tabs(), rig.bucket.lock().unwrap().lists.len()), (1, 2));
}

#[gpui::test]
fn upload_in_the_bucket_menu_opens_the_tab_and_starts_with_the_file_picker(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    right_click_label(&rig.app, rig.visual, "fs");
    click_debug_button(rig.visual, "gridfs-menu-upload");
    wait_until(rig.visual, "the file picker", |visual| visual.did_prompt_for_paths());
    let picked = rig.dir.path().join("hello.txt");
    std::fs::write(&picked, b"hello gridfs").unwrap();
    rig.visual.simulate_path_prompt_response(|options| {
        assert!(options.files && !options.directories && options.multiple, "files, several of them");
        Some(vec![picked.clone()])
    });
    rig.wait_for("the upload", |bucket| bucket.uploads.len() == 1);
    rig.wait_job_end();
    rig.wait_idle();
    assert_eq!(rig.tabs(), 1);
    assert!(rig.snap().names.contains(&"hello.txt".to_owned()));
}

// ---- the list --------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn the_filter_runs_on_the_server_and_a_new_filter_starts_at_the_first_page(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 450);
    rig.open();
    // Page two, then a filter: the first page of the filtered list.
    rig.click("gridfs-next");
    rig.wait_idle();
    assert_eq!(rig.snap().page, 1);
    oa_type(rig.visual, "gridfs-filter", "REPORT");
    rig.visual.simulate_keystrokes("enter");
    rig.wait_idle();
    let snapshot = rig.snap();
    assert_eq!(gf_names(&snapshot), ["report.txt"]);
    assert_eq!((snapshot.page, snapshot.total, snapshot.range.as_str()), (0, Some(1), "1\u{2013}1 / 1"));
    let last = rig.bucket.lock().unwrap().lists.last().cloned().unwrap();
    assert_eq!((last.name.as_str(), last.page), ("REPORT", 0), "the server was asked, not the screen");
    // A filter nothing matches says so.
    oa_type(rig.visual, "gridfs-filter", "zzz");
    rig.visual.simulate_keystrokes("enter");
    rig.wait_idle();
    assert!(rig.snap().names.is_empty());
    assert!(rig.visual.debug_bounds("gridfs-empty").is_some());
    // Typing without Enter applies the filter after a pause.
    oa_type(rig.visual, "gridfs-filter", "notes");
    assert_eq!(rig.bucket.lock().unwrap().lists.last().unwrap().name, "zzz");
    rig.visual.cx.executor().advance_clock(std::time::Duration::from_millis(400));
    rig.wait_idle();
    assert_eq!(gf_names(&rig.snap()), ["Notes.TXT"]);
}

#[gpui::test]
fn the_list_is_read_a_page_at_a_time_and_the_buttons_follow_the_total(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 450);
    rig.open();
    let snapshot = rig.snap();
    assert_eq!((snapshot.names.len(), snapshot.total, snapshot.range.as_str()), (200, Some(458), "1\u{2013}200 / 458"));
    rig.click("gridfs-next");
    rig.wait_idle();
    assert_eq!(rig.snap().range, "201\u{2013}400 / 458");
    rig.click("gridfs-next");
    rig.wait_idle();
    let snapshot = rig.snap();
    assert_eq!((snapshot.names.len(), snapshot.range.as_str()), (58, "401\u{2013}458 / 458"));
    // On the last page Next does nothing.
    rig.click("gridfs-next");
    settle(rig.visual);
    assert_eq!(rig.bucket.lock().unwrap().lists.len(), 3);
    rig.click("gridfs-prev");
    rig.wait_idle();
    assert_eq!(rig.snap().page, 1);
    assert_eq!(rig.bucket.lock().unwrap().lists.iter().map(|query| query.page).collect::<Vec<_>>(), [0, 1, 2, 1]);
}

#[gpui::test]
fn the_sort_choice_and_its_direction_are_sent_to_the_server_and_start_at_the_first_page(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 250);
    rig.open();
    rig.click("gridfs-next");
    rig.wait_idle();
    // Size, through the real select: open it, move down, confirm.
    rig.click("gridfs-sort");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    rig.wait_idle();
    let last = rig.bucket.lock().unwrap().lists.last().cloned().unwrap();
    assert_eq!((last.sort, last.descending, last.page), (SortKey::Size, false, 0));
    assert_eq!(rig.snap().names[0], "data.json", "the smallest file first");
    rig.click("gridfs-direction");
    rig.wait_idle();
    let last = rig.bucket.lock().unwrap().lists.last().cloned().unwrap();
    assert_eq!((last.sort, last.descending), (SortKey::Size, true));
    assert_eq!(rig.snap().names[0], "huge.png", "the biggest first");
    // Date, newest first.
    rig.click("gridfs-sort");
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    rig.wait_idle();
    let last = rig.bucket.lock().unwrap().lists.last().cloned().unwrap();
    assert_eq!((last.sort, last.descending), (SortKey::Date, true));
    assert_eq!(rig.snap().names[0], "log.txt");
}

#[gpui::test]
fn a_failed_read_keeps_the_rows_says_why_and_the_next_read_recovers(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    rig.bucket.lock().unwrap().list_error = Some("not authorized on shop to execute command { find: \"fs.files\" }".into());
    rig.click("gridfs-refresh");
    rig.wait_idle();
    let snapshot = rig.snap();
    assert!(snapshot.error.is_some_and(|text| text.contains("not authorized")));
    assert!(rig.visual.debug_bounds("gridfs-error").is_some());
    assert_eq!(snapshot.names.len(), 8, "what was read stays");
    rig.bucket.lock().unwrap().list_error = None;
    rig.click("gridfs-refresh");
    rig.wait_idle();
    assert!(rig.snap().error.is_none());
}

// ---- the preview -----------------------------------------------------------------------------------------------------------

#[gpui::test]
fn selecting_a_file_previews_text_images_and_says_so_for_the_rest_reading_only_a_bounded_prefix(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    assert!(rig.visual.debug_bounds("gridfs-preview-empty").is_some(), "nothing selected yet");
    // Text: the first lines, as text; at most 2 MB of the file is asked for.
    let row = rig.row_of("report.txt");
    rig.select(row);
    let snapshot = rig.snap();
    assert_eq!((snapshot.selected.clone(), snapshot.preview.as_str()), (vec![row], "text 3 whole"));
    assert_eq!(snapshot.preview_text, "line one\nline two\nline three");
    assert!(rig.visual.debug_bounds("gridfs-preview-text").is_some() && rig.visual.debug_bounds("gridfs-preview-facts").is_some());
    assert_eq!(rig.bucket.lock().unwrap().downloads.last().unwrap(), &("64b64c8f9d3a4a0c1c000001".to_owned(), Some(2 * 1024 * 1024)));
    // A long text is cut to what is drawn, and says so.
    let row = rig.row_of("log.txt");
    rig.select(row);
    assert_eq!(rig.snap().preview, "text 5000 cut");
    assert!(rig.visual.debug_bounds("gridfs-preview-cut").is_some());
    // JSON is text.
    let row = rig.row_of("data.json");
    rig.select(row);
    assert_eq!(rig.snap().preview_text, r#"{"a":1}"#);
    // An image is shown from the file the preview read.
    let row = rig.row_of("photo.png");
    rig.select(row);
    assert_eq!(rig.snap().preview, "image");
    assert!(rig.visual.debug_bounds("gridfs-preview-image").is_some());
    // Neither: no preview, and the size.
    let row = rig.row_of("archive.zip");
    rig.select(row);
    assert_eq!(rig.snap().preview, "none");
    assert!(rig.visual.debug_bounds("gridfs-preview-none").is_some());
    let reads = rig.bucket.lock().unwrap().downloads.len();
    // An image over the limit is not read at all.
    let row = rig.row_of("huge.png");
    rig.select(row);
    assert_eq!(rig.snap().preview, "too-large");
    assert!(rig.visual.debug_bounds("gridfs-preview-too-large").is_some());
    assert_eq!(rig.bucket.lock().unwrap().downloads.len(), reads, "nothing was read for the file that has no preview");
}

#[gpui::test]
fn a_text_preview_fills_the_pane_below_the_facts_draws_its_first_lines_and_only_those(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    let row = rig.row_of("log.txt");
    rig.select(row);
    assert_eq!(rig.snap().preview, "text 5000 cut");
    let pane = rig.visual.debug_bounds("gridfs-preview").expect("the pane");
    let facts = rig.visual.debug_bounds("gridfs-preview-facts").expect("the facts");
    let lines = rig.visual.debug_bounds("gridfs-preview-lines").expect("the list of lines is drawn");
    // The list has the height that is left below the facts (less the note that the text was cut), not none.
    assert!(lines.size.height > gpui::px(200.0), "the lines get the rest of the pane: {lines:?}");
    assert!(lines.origin.y >= facts.origin.y + facts.size.height - gpui::px(1.0), "below the facts: {lines:?} {facts:?}");
    assert!(lines.origin.y + lines.size.height <= pane.origin.y + pane.size.height + gpui::px(1.0), "inside the pane");
    // The first lines are on screen, one under the other, and only as many as fit (the list is virtual).
    let first = rig.visual.debug_bounds("gridfs-preview-line-0").expect("the first line is drawn");
    let second = rig.visual.debug_bounds("gridfs-preview-line-1").expect("the second line is drawn");
    assert!(first.size.height > gpui::px(0.0) && second.origin.y > first.origin.y, "{first:?} {second:?}");
    assert!(first.origin.y >= lines.origin.y && first.origin.y < lines.origin.y + lines.size.height);
    assert!(rig.visual.debug_bounds("gridfs-preview-line-4999").is_none(), "5000 lines are not all built");
    // Scrolling the list brings later lines in.
    let center = lines.center();
    rig.visual.simulate_event(gpui::ScrollEvent { position: center, delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-3000.0))), ..Default::default() });
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("gridfs-preview-line-0").is_none(), "the first line scrolled away");
}

#[gpui::test]
fn an_image_preview_starts_right_under_the_facts_as_wide_as_the_pane_and_keeps_its_aspect(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    let row = rig.row_of("photo.png");
    rig.select(row);
    wait_until(rig.visual, "the picture to be drawn", |visual| visual.debug_bounds("gridfs-preview-picture").is_some());
    let pane = rig.visual.debug_bounds("gridfs-preview").unwrap();
    let facts = rig.visual.debug_bounds("gridfs-preview-facts").unwrap();
    let picture = rig.visual.debug_bounds("gridfs-preview-picture").unwrap();
    let gap = f32::from(picture.origin.y) - f32::from(facts.origin.y + facts.size.height);
    assert!((0.0..=16.0).contains(&gap), "the picture is top-aligned under the facts, not centred: gap {gap}");
    let width = f32::from(picture.size.width);
    assert!((width - (f32::from(pane.size.width) - 16.0)).abs() <= 2.0, "as wide as the pane: {width} in {}", f32::from(pane.size.width));
    assert!((width / f32::from(picture.size.height) - 48.0 / 30.0).abs() < 0.05, "the aspect of the 48 x 30 picture is kept: {picture:?}");
}

#[gpui::test]
fn the_preview_of_an_image_is_a_file_of_its_own_that_goes_when_another_file_is_shown(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    let temp = std::env::temp_dir().join("tablex-gridfs-preview");
    let ours = |temp: &std::path::Path| std::fs::read_dir(temp).map(|dir| dir.flatten().filter(|entry| entry.file_name().to_string_lossy().starts_with(&std::process::id().to_string())).count()).unwrap_or(0);
    let row = rig.row_of("photo.png");
    rig.select(row);
    assert_eq!(rig.snap().preview, "image");
    assert_eq!(ours(&temp), 1, "the picture is on disk while it is shown");
    let row = rig.row_of("report.txt");
    rig.select(row);
    wait_until(rig.visual, "the picture's file to go", |_| ours(&temp) == 0);
}

#[gpui::test]
fn several_selected_files_are_counted_not_previewed_and_a_modifier_click_adds_and_a_shift_click_takes_a_range(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    rig.select(0);
    assert_eq!(rig.snap().selected, [0]);
    rig.click_secondary("gridfs-row-2");
    let snapshot = rig.snap();
    assert_eq!(snapshot.selected, [0, 2]);
    assert!(snapshot.preview.starts_with("many 2"), "{}", snapshot.preview);
    assert!(rig.visual.debug_bounds("gridfs-preview-many").is_some());
    rig.click_with("gridfs-row-4", gpui::Modifiers::shift());
    assert_eq!(rig.snap().selected, [2, 3, 4], "a shift click takes the rows from the last one clicked");
    rig.click_secondary("gridfs-row-2");
    assert_eq!(rig.snap().selected, [3, 4], "a modifier click on a selected row takes it out");
    rig.select(5);
    assert_eq!(rig.snap().selected, [5], "a plain click is one file again");
    // A refresh keeps the selection on its files.
    let name = rig.snap().names[5].clone();
    rig.click("gridfs-refresh");
    rig.wait_idle();
    let snapshot = rig.snap();
    assert_eq!(snapshot.names[snapshot.selected[0]], name);
}

// ---- download --------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn downloading_one_file_asks_for_its_name_streams_it_and_writes_it_whole(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    let row = rig.row_of("big.bin");
    rig.select(row);
    rig.click("gridfs-download");
    wait_until(rig.visual, "the save dialog", |visual| visual.did_prompt_for_new_path());
    assert!(!rig.visual.did_prompt_for_paths(), "a save dialog, not the open dialog");
    let target = rig.dir.path().join("big-copy.bin");
    rig.visual.simulate_new_path_selection(|_| Some(target.clone()));
    rig.wait_for("the download", |bucket| bucket.downloads.iter().any(|(id, max)| id == "64b64c8f9d3a4a0c1c000007" && max.is_none()));
    rig.wait_job_end();
    assert_eq!(std::fs::read(&target).unwrap(), vec![9u8; 3_000_000]);
    assert!(rig.snap().notice.is_some_and(|(text, failed)| !failed && text == "Downloaded 1 files."));
    assert_eq!(std::fs::read_dir(rig.dir.path()).unwrap().count(), 1, "no partial file beside it");
}

#[gpui::test]
fn the_transfer_strip_shows_progress_and_cancel_stops_it_and_leaves_no_file(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    rig.bucket.lock().unwrap().pause = true;
    let row = rig.row_of("big.bin");
    rig.select(row);
    rig.click("gridfs-download");
    wait_until(rig.visual, "the save dialog", |visual| visual.did_prompt_for_new_path());
    let target = rig.dir.path().join("stopped.bin");
    rig.visual.simulate_new_path_selection(|_| Some(target.clone()));
    // The first piece is moved, then the transfer waits: the strip shows a file in flight and its bytes.
    let view = rig.view();
    wait_until(rig.visual, "the strip", |visual| visual.debug_bounds("gridfs-transfer-bytes").is_some() && view.read_with(visual, |view, cx| view.snapshot(cx).job == Some((true, 0, 1))));
    for selector in ["gridfs-transfer", "gridfs-transfer-cancel"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    let part = rig.dir.path().join("stopped.bin.tablex-part");
    wait_until(rig.visual, "the first piece", |_| part.exists());
    assert!(part.exists(), "the file exists only as a part while it is incomplete");
    assert!(!target.exists());
    // Download and Upload cannot start another transfer meanwhile.
    rig.click("gridfs-transfer-cancel");
    rig.wait_job_end();
    rig.wait_for("the driver to see the cancel", |bucket| bucket.cancelled == 1);
    assert!(!target.exists(), "no file");
    assert_eq!(std::fs::read_dir(rig.dir.path()).unwrap().count(), 0, "no partial file");
    assert!(rig.snap().notice.is_some_and(|(text, failed)| failed && text.starts_with("Cancelled")));
}

#[gpui::test]
fn downloading_several_files_goes_to_a_folder_and_never_overwrites_a_file_there(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    std::fs::write(rig.dir.path().join("report.txt"), b"mine").unwrap();
    let (a, b) = (rig.row_of("report.txt"), rig.row_of("photo.png"));
    rig.select(a);
    rig.click_secondary(GfRig::row_selector(b));
    rig.click("gridfs-download");
    wait_until(rig.visual, "the folder dialog", |visual| visual.did_prompt_for_paths());
    let folder = rig.dir.path().to_path_buf();
    rig.visual.simulate_path_prompt_response(|options| {
        assert!(options.directories && !options.files, "a folder");
        Some(vec![folder.clone()])
    });
    rig.wait_for("both downloads", |bucket| bucket.downloads.len() >= 2);
    rig.wait_job_end();
    assert_eq!(std::fs::read(rig.dir.path().join("report.txt")).unwrap(), b"mine", "the file that was there is untouched");
    assert_eq!(std::fs::read(rig.dir.path().join("report (2).txt")).unwrap(), b"line one\nline two\nline three\n");
    assert_eq!(std::fs::read(rig.dir.path().join("photo.png")).unwrap(), *GF_PNG);
}

// ---- upload ----------------------------------------------------------------------------------------------------------------

#[gpui::test]
fn upload_picks_files_guesses_the_content_type_and_reads_the_list_again(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    rig.click("gridfs-upload");
    wait_until(rig.visual, "the file picker", |visual| visual.did_prompt_for_paths());
    let (png, unknown) = (rig.dir.path().join("new.png"), rig.dir.path().join("blob.zzz"));
    std::fs::write(&png, &*GF_PNG).unwrap();
    std::fs::write(&unknown, b"abc").unwrap();
    rig.visual.simulate_path_prompt_response(|_| Some(vec![png.clone(), unknown.clone()]));
    rig.wait_for("both uploads", |bucket| bucket.uploads.len() == 2);
    rig.wait_job_end();
    rig.wait_idle();
    let uploads = rig.bucket.lock().unwrap().uploads.clone();
    assert_eq!(uploads[0], ("new.png".to_owned(), GF_PNG.clone(), Some("image/png".to_owned()), false));
    assert_eq!((uploads[1].0.as_str(), uploads[1].2.clone()), ("blob.zzz", None));
    let snapshot = rig.snap();
    assert!(snapshot.names.contains(&"new.png".to_owned()) && snapshot.names.contains(&"blob.zzz".to_owned()));
    assert_eq!(snapshot.total, Some(10));
    assert!(snapshot.notice.is_some_and(|(text, failed)| !failed && text == "Uploaded 2 files."));
}

// ---- a reconnect under the tab ---------------------------------------------------------------------------------------------

/// The connection closes and opens again (perhaps edited meanwhile) with the tab open.
fn gf_reconnect(rig: &mut GfRig<'_>) {
    rig.app.update(rig.visual, |this, cx| {
        this.gridfs_connection_released(crate::ui_fixture::MONGO_ID, cx);
        this.gridfs_connection_reopened(crate::ui_fixture::MONGO_ID, cx);
    });
    settle(rig.visual);
}

#[gpui::test]
fn a_delete_or_rename_asked_before_a_reconnect_is_not_sent_after_it(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    for button in ["gridfs-delete", "gridfs-rename"] {
        let row = rig.row_of("Notes.TXT");
        rig.select(row);
        rig.click(button);
        assert!(rig.dialog_open(), "{button}");
        gf_reconnect(&mut rig);
        rig.wait_idle();
        rig.click("gridfs-confirm-run");
        rig.wait_idle();
        assert!(rig.snap().notice.is_some_and(|(text, failed)| failed && text.contains("closed")), "{button}");
        let bucket = rig.bucket.lock().unwrap();
        assert!(bucket.deleted.is_empty() && bucket.renamed.is_empty(), "{button}");
    }
}

#[gpui::test]
fn files_picked_in_a_picker_left_open_over_a_reconnect_are_not_uploaded(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    rig.click("gridfs-upload");
    wait_until(rig.visual, "the file picker", |visual| visual.did_prompt_for_paths());
    let file = rig.dir.path().join("new.txt");
    std::fs::write(&file, b"abc").unwrap();
    gf_reconnect(&mut rig);
    rig.wait_idle();
    rig.visual.simulate_path_prompt_response(|_| Some(vec![file.clone()]));
    settle(rig.visual);
    assert!(rig.snap().notice.is_some_and(|(text, failed)| failed && text.contains("closed")));
    assert!(rig.bucket.lock().unwrap().uploads.is_empty());
}

#[gpui::test]
fn a_disconnect_does_not_wait_for_a_session_that_is_still_opening_and_the_old_rows_are_not_offered(cx: &mut TestAppContext) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut rig = gf_rig(cx, 0);
    rig.open();
    let row = rig.row_of("Notes.TXT");
    rig.select(row);
    // The next session takes long to open.
    let held = std::sync::Arc::new(AtomicBool::new(true));
    let (wired, hold) = (rig.bucket.clone(), held.clone());
    rig.app.update(rig.visual, |this, _| {
        this.gridfs_injected = Some(std::sync::Arc::new(move || -> std::sync::Arc<dyn GridFsApi> {
            let since = std::time::Instant::now();
            while hold.load(Ordering::SeqCst) && since.elapsed() < std::time::Duration::from_secs(10) {
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
            wired.lock().unwrap().opened += 1;
            std::sync::Arc::new(GfApi(wired.clone()))
        }) as std::sync::Arc<InjectedGridFs>);
    });
    gf_reconnect(&mut rig);
    let snapshot = rig.snap();
    assert!(snapshot.names.is_empty() && snapshot.selected.is_empty(), "{snapshot:?}");
    // The read is now inside the open. Closing again returns at once.
    let since = std::time::Instant::now();
    rig.app.update(rig.visual, |this, cx| this.gridfs_connection_released(crate::ui_fixture::MONGO_ID, cx));
    assert!(since.elapsed() < std::time::Duration::from_secs(5), "{:?}", since.elapsed());
    held.store(false, Ordering::SeqCst);
    settle(rig.visual);
    assert!(rig.snap().error.is_some_and(|text| text.contains("closed")));
}

// ---- delete and rename -----------------------------------------------------------------------------------------------------

#[gpui::test]
fn delete_names_the_files_asks_and_only_the_confirmation_deletes_them(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    assert!(rig.snap().names.len() == 8);
    // Nothing selected: the button does nothing.
    rig.click("gridfs-delete");
    assert!(!rig.dialog_open());
    let (a, b) = (rig.row_of("Notes.TXT"), rig.row_of("archive.zip"));
    rig.select(a);
    rig.click_secondary(GfRig::row_selector(b));
    rig.click("gridfs-delete");
    assert!(rig.dialog_open());
    assert!(rig.visual.debug_bounds("gridfs-confirm-summary").is_some() && rig.visual.debug_bounds("gridfs-confirm-names").is_some());
    assert!(rig.visual.debug_bounds("gridfs-confirm-ack").is_none(), "an ordinary connection asks nothing more");
    // Cancel: nothing happens.
    rig.click("gridfs-confirm-cancel");
    assert!(!rig.dialog_open());
    assert!(rig.bucket.lock().unwrap().deleted.is_empty());
    // Confirm: both go, and the list is read again without them.
    rig.click("gridfs-delete");
    rig.click("gridfs-confirm-run");
    rig.wait_for("the delete", |bucket| bucket.deleted.len() == 2);
    rig.wait_idle();
    let snapshot = rig.snap();
    assert_eq!(snapshot.names.len(), 6);
    assert!(!snapshot.names.contains(&"Notes.TXT".to_owned()) && !snapshot.names.contains(&"archive.zip".to_owned()));
    assert!(snapshot.selected.is_empty());
    assert!(snapshot.notice.is_some_and(|(text, failed)| !failed && text == "Deleted 2 files."));
}

#[gpui::test]
fn rename_asks_for_the_new_name_in_a_dialog_that_starts_with_the_old_one(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    // Rename needs exactly one file.
    rig.select(0);
    rig.click_secondary("gridfs-row-1");
    rig.click("gridfs-rename");
    assert!(!rig.dialog_open());
    let row = rig.row_of("report.txt");
    rig.select(row);
    rig.click("gridfs-rename");
    assert!(rig.dialog_open());
    assert!(rig.visual.debug_bounds("gridfs-rename-input").is_some());
    // Unchanged: nothing is sent.
    rig.click("gridfs-confirm-run");
    settle(rig.visual);
    assert!(rig.bucket.lock().unwrap().renamed.is_empty());
    rig.click("gridfs-rename");
    oa_type(rig.visual, "gridfs-rename-input", "summary.txt");
    rig.click("gridfs-confirm-run");
    rig.wait_for("the rename", |bucket| bucket.renamed.len() == 1);
    rig.wait_idle();
    assert_eq!(rig.bucket.lock().unwrap().renamed, [("report.txt".to_owned(), "summary.txt".to_owned())]);
    let snapshot = rig.snap();
    assert!(snapshot.names.contains(&"summary.txt".to_owned()) && !snapshot.names.contains(&"report.txt".to_owned()));
    assert!(snapshot.notice.is_some_and(|(text, failed)| !failed && text == "Renamed report.txt to summary.txt."));
}

// ---- the connection's rules ------------------------------------------------------------------------------------------------

#[gpui::test]
fn a_read_only_connection_changes_nothing_but_still_reads_and_downloads(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    publish_types(&rig.app, rig.visual, true);
    rig.give_profile(typed(PRODUCTION));
    let row = rig.row_of("report.txt");
    rig.select(row);
    let snapshot = rig.snap();
    assert!(!snapshot.writes_enabled);
    assert!(snapshot.read_only_message.is_some_and(|text| text.contains("read-only") && text.contains("Changing GridFS files")));
    for button in ["gridfs-delete", "gridfs-rename", "gridfs-upload"] {
        rig.click(button);
        assert!(!rig.dialog_open(), "{button}: a read-only connection does not ask");
    }
    assert!(!rig.visual.did_prompt_for_paths(), "not even the file picker of an upload");
    {
        let bucket = rig.bucket.lock().unwrap();
        assert!(bucket.deleted.is_empty() && bucket.renamed.is_empty() && bucket.uploads.is_empty());
    }
    // Reading and downloading are not changes.
    rig.click("gridfs-download");
    wait_until(rig.visual, "the save dialog", |visual| visual.did_prompt_for_new_path());
    let target = rig.dir.path().join("copy.txt");
    rig.visual.simulate_new_path_selection(|_| Some(target.clone()));
    rig.wait_job_end();
    assert_eq!(std::fs::read(&target).unwrap(), b"line one\nline two\nline three\n");
    // Writable and ordinary: the dialog opens; the connection turns read-only behind it; the button is refused when pressed.
    rig.give_profile(ConnectionProfile::default());
    rig.click("gridfs-delete");
    assert!(rig.dialog_open());
    rig.give_profile(typed(PRODUCTION));
    rig.click("gridfs-confirm-run");
    assert!(!rig.dialog_open(), "the dialog closed");
    settle(rig.visual);
    assert!(rig.bucket.lock().unwrap().deleted.is_empty(), "the gate is read again when the button is pressed");
    assert!(rig.snap().notice.is_some_and(|(text, failed)| failed && text.contains("read-only")));
}

#[gpui::test]
fn a_production_connection_wants_its_confirmation_ticked_before_files_change(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    publish_types(&rig.app, rig.visual, false);
    rig.give_profile(typed(PRODUCTION));
    let row = rig.row_of("report.txt");
    rig.select(row);
    rig.click("gridfs-delete");
    assert!(rig.visual.debug_bounds("gridfs-confirm-ack").is_some(), "Production asks for a named confirmation");
    // The button is disabled until it is ticked.
    rig.click("gridfs-confirm-run");
    assert!(rig.dialog_open());
    assert!(rig.bucket.lock().unwrap().deleted.is_empty());
    rig.click("gridfs-confirm-ack");
    rig.click("gridfs-confirm-run");
    rig.wait_for("the delete", |bucket| bucket.deleted.len() == 1);
    // An upload is a change too: the file picker, then the same question, then the transfer.
    rig.wait_idle();
    rig.click("gridfs-upload");
    wait_until(rig.visual, "the file picker", |visual| visual.did_prompt_for_paths());
    let picked = rig.dir.path().join("p.txt");
    std::fs::write(&picked, b"x").unwrap();
    rig.visual.simulate_path_prompt_response(|_| Some(vec![picked.clone()]));
    wait_until(rig.visual, "the question", |visual| visual.debug_bounds("gridfs-confirm-ack").is_some());
    assert!(rig.bucket.lock().unwrap().uploads.is_empty(), "nothing is sent before the answer");
    rig.click("gridfs-confirm-ack");
    rig.click("gridfs-confirm-run");
    rig.wait_for("the upload", |bucket| bucket.uploads.len() == 1);
}

#[gpui::test]
fn a_driver_without_gridfs_gets_a_tab_that_says_which_version_to_install_and_opens_no_session(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.app.update(rig.visual, |this, _| this.gridfs_injected = None);
    let row = rig.app.read_with(rig.visual, |this, _| this.navigator.visible_rows().into_iter().find(|row| row.label == "fs")).unwrap();
    rig.app.update(rig.visual, |this, cx| this.handle_navigator_click(&row, cx));
    wait_until(rig.visual, "the GridFS tab", |visual| rig.app.read_with(visual, |this, _| this.gridfs_views.len() == 1));
    settle(rig.visual);
    let snapshot = rig.snap();
    assert!(snapshot.needs_driver);
    for selector in ["gridfs-needs-driver", "gridfs-open-drivers"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(rig.visual.debug_bounds("gridfs-table").is_none());
    assert_eq!(rig.bucket.lock().unwrap().opened, 0);
    // The writes are off too.
    assert!(!snapshot.writes_enabled);
}

#[gpui::test]
fn closing_the_connection_lets_go_of_the_session_and_the_tab_says_so(cx: &mut TestAppContext) {
    let mut rig = gf_rig(cx, 0);
    rig.open();
    rig.app.update(rig.visual, |this, cx| this.gridfs_connection_released(crate::ui_fixture::MONGO_ID, cx));
    settle(rig.visual);
    rig.wait_for("the session to be released", |bucket| bucket.closed == 1);
    let snapshot = rig.snap();
    assert!(snapshot.error.is_some_and(|text| text.contains("closed")));
    assert_eq!(snapshot.names.len(), 8, "what was read stays");
}
