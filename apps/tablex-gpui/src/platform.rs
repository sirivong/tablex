//! OS conventions in one place: where user data lives and how primary
//! shortcuts are spelled. Everything else asks here instead of branching on
//! `target_os` or assuming macOS paths (`$HOME/Library/...`).

use std::path::{Path, PathBuf};

// Where tablex keeps its files and what the OS calls its credential store are shared with
// `tablex-mcp`, so they live in `engine-connect`.
pub use engine_connect::platform::{
    app_data_dir, ssh_known_hosts_path, CREDENTIAL_STORE_LABEL,
};

/// Where a save dialog opens when the caller has no better idea.
pub fn save_dialog_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(std::env::temp_dir)
}

/// `App::prompt_for_new_path`, for every "save as". With Explorer hiding known file extensions (its
/// default) the Windows dialog returns `chart` for the suggested `chart.png`: the extension is put
/// back ([`with_suggested_extension`]). The dialog asked about replacing only the name it returned, so
/// a file that has the completed name is left alone and a numbered name beside it is taken.
#[cfg(feature = "ui")]
pub fn prompt_for_new_path(
    cx: &gpui::App,
    directory: &Path,
    suggested: &str,
) -> impl std::future::Future<Output = Result<gpui::Result<Option<PathBuf>>, impl std::fmt::Debug>> {
    let prompt = cx.prompt_for_new_path(directory, Some(suggested));
    let background = cx.background_executor().clone();
    let suggested = suggested.to_owned();
    async move {
        let mut answer = prompt.await;
        if cfg!(windows) {
            if let Ok(Ok(Some(path))) = &mut answer {
                if let Some(completed) = with_suggested_extension(path, &suggested) {
                    *path = background.spawn(async move { free_path(completed, Path::exists) }).await;
                }
            }
        }
        answer
    }
}

/// `picked` with the extension of `suggested` added, when it has lost it: it is the suggested name
/// without its extension (`sales.2026` of `sales.2026.png`), or it has no extension at all. `None`
/// keeps `picked`: it has an extension the user chose, or the suggestion has none.
#[cfg(feature = "ui")]
fn with_suggested_extension(picked: &Path, suggested: &str) -> Option<PathBuf> {
    let suggested = Path::new(suggested);
    let extension = suggested.extension()?;
    let name = picked.file_name()?;
    if picked.extension().is_some() && !suggested.file_stem().is_some_and(|stem| name.eq_ignore_ascii_case(stem)) {
        return None;
    }
    let mut completed = picked.as_os_str().to_owned();
    completed.push(".");
    completed.push(extension);
    Some(completed.into())
}

/// `path`, or `name (2).ext` and on beside it while `taken` says the path is in use.
#[cfg(feature = "ui")]
pub fn free_path(path: PathBuf, taken: impl Fn(&Path) -> bool) -> PathBuf {
    if !taken(&path) {
        return path;
    }
    let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name.as_str(), String::new()),
    };
    (2u32..)
        .map(|n| path.with_file_name(format!("{stem} ({n}){extension}")))
        .find(|candidate| !taken(candidate))
        .expect("an unbounded count finds a free name")
}

/// DBeaver's workspace folder holding `data-sources.json`:
/// `~/Library/DBeaverData/…` on macOS, `~/.local/share/DBeaverData/…` on Linux,
/// `%APPDATA%\DBeaverData\…` on Windows. Only a hint for the importer; the
/// folder may not exist.
pub fn dbeaver_workspace_dir() -> Option<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        dirs::home_dir().map(|home| home.join("Library"))
    } else {
        dirs::data_dir()
    };
    base.map(|base| base.join("DBeaverData/workspace6/General/.dbeaver"))
}

/// The `JetBrains` folder with one `DataGrip<version>/options` below it:
/// `~/Library/Application Support/JetBrains` on macOS, `~/.config/JetBrains`
/// on Linux, `%APPDATA%\JetBrains` on Windows.
pub fn datagrip_config_root() -> Option<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        dirs::data_dir()
    } else {
        dirs::config_dir()
    };
    base.map(|base| base.join("JetBrains"))
}

/// `<Downloads>/tablex`, the default target of result exports. Versions up to 0.1.14 wrote to
/// `<Downloads>/TableX`: that folder moves to `tablex` the first time the path is asked for
/// (see [`adopt_legacy`]).
///
/// Where `TABLEX_DATA_DIR` moves the app's files, and in unit tests, nothing of the user's is looked at or
/// renamed: the folder is `<data dir>/exports` (tests: `<Downloads>/tablex`, never created here).
pub fn exports_dir() -> Option<PathBuf> {
    let downloads = dirs::download_dir().or_else(|| dirs::home_dir().map(|home| home.join("Downloads")));
    exports_dir_for(engine_storage::paths::data_dir_override(), downloads, !cfg!(test), &RealFs)
}

/// [`exports_dir`] with its inputs given: `adopt` is whether the old folder may be moved.
fn exports_dir_for(data_dir: Option<PathBuf>, downloads: Option<PathBuf>, adopt: bool, fs: &dyn Fs) -> Option<PathBuf> {
    if let Some(data_dir) = data_dir {
        return Some(data_dir.join("exports"));
    }
    let downloads = downloads?;
    Some(if adopt { exports_dir_in(fs, &downloads) } else { downloads.join("tablex") })
}

fn exports_dir_in(fs: &dyn Fs, downloads: &Path) -> PathBuf {
    adopt_legacy(fs, &downloads.join("TableX"), &downloads.join("tablex"), Mode::MoveDir { fix_case: true })
}

/// A file or folder of the config dir (`<config dir>/tablex/<name>`, see
/// `engine_connect::platform::config_dir`) that versions up to 0.1.14 kept in
/// `<system config dir>/TableX/<name>` (the legacy copy is never looked at when `TABLEX_DATA_DIR`
/// moves the app's files: scenarios and tests must not reach the user's real folders). A file is
/// moved; a folder is copied, so a version that still looks in the old place finds its state too.
pub fn config_item(name: &str, dir: bool) -> Option<PathBuf> {
    let current = engine_connect::platform::config_dir()?.join(name);
    if engine_storage::paths::data_dir_override().is_some() {
        return Some(current);
    }
    let legacy = dirs::config_dir()?.join("TableX").join(name);
    let mode = if dir { Mode::CopyDir } else { Mode::MoveFile };
    Some(adopt_legacy(&RealFs, &legacy, &current, mode))
}

/// The file system calls of [`adopt_legacy`], replaceable in tests (a case-insensitive disk, a failing
/// rename).
trait Fs {
    /// `Some(is_dir)` when something is at `path` (a symlink counts, and is a dir when it points at one).
    fn entry(&self, path: &Path) -> Option<bool>;
    /// `path` is itself a symlink (not what it points at).
    fn is_symlink(&self, path: &Path) -> bool;
    /// The path as the disk spells it, symlinks resolved.
    fn canonical(&self, path: &Path) -> Option<PathBuf>;
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()>;
    /// Copies the folder `from` (files and folders only, permissions kept) to the new path `to`.
    fn copy_dir(&self, from: &Path, to: &Path) -> std::io::Result<()>;
}

struct RealFs;

impl Fs for RealFs {
    fn entry(&self, path: &Path) -> Option<bool> {
        std::fs::symlink_metadata(path).ok()?;
        Some(std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()))
    }

    fn is_symlink(&self, path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink())
    }

    fn canonical(&self, path: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(path).ok()
    }

    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::rename(from, to)
    }

    fn copy_dir(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::create_dir(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let target = to.join(entry.file_name());
            match entry.file_type()? {
                kind if kind.is_dir() => self.copy_dir(&entry.path(), &target)?,
                kind if kind.is_file() => {
                    std::fs::copy(entry.path(), &target)?;
                }
                _ => return Err(std::io::Error::other("neither a file nor a folder")),
            }
        }
        std::fs::set_permissions(to, std::fs::metadata(from)?.permissions())
    }
}

/// What [`adopt_legacy`] does with data under the old name.
#[derive(Clone, Copy)]
enum Mode {
    /// Rename a file.
    MoveFile,
    /// Rename a folder; `fix_case` also respells a folder that a case-insensitive disk resolves.
    MoveDir { fix_case: bool },
    /// Copy a folder and leave the old one: state that an older version still reads after a downgrade.
    CopyDir,
}

/// Deletes the half copies (`<prefix><pid>` beside `new`) that a crash of an earlier run left behind.
fn remove_stale_copies(new: &Path, prefix: &std::ffi::OsStr) {
    let Some(parent) = new.parent() else { return };
    let prefix = prefix.to_string_lossy();
    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(prefix.as_ref()) && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Brings data kept under the old brand-cased name `old` to the lowercase `new` and returns the path to
/// use from now on. Nothing the user has is ever lost:
/// - no `old` (or one of the other kind): `new`;
/// - `old` only: it is renamed to `new` (one volume, so one atomic step), or for [`Mode::CopyDir`]
///   copied beside a temporary name and renamed into place (never a half copy at `new`) with `old`
///   left as it is; when that fails `old` is returned and stays the place to read and write;
/// - both: `new` wins and `old` is left as it is;
/// - one entry that both names resolve to (a case-insensitive disk): `new`; with `fix_case` an `old`
///   spelling on the disk is renamed through a temporary name, so the lowercase name is the real one
///   (a failed second step puts the first back). Callers that share the folder with live files (the
///   config dir on macOS and Windows is the data dir) leave the spelling alone.
fn adopt_legacy(fs: &dyn Fs, old: &Path, new: &Path, mode: Mode) -> PathBuf {
    let dir = !matches!(mode, Mode::MoveFile);
    if fs.entry(old) != Some(dir) {
        return new.to_owned();
    }
    // A folder the user linked elsewhere stays as it is: it is never renamed, nor is what it points at.
    if matches!(mode, Mode::MoveDir { .. }) && fs.is_symlink(old) {
        return if fs.entry(new).is_some() { new.to_owned() } else { old.to_owned() };
    }
    if fs.entry(new).is_none() {
        if let Some(parent) = new.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let done = if matches!(mode, Mode::CopyDir) {
            let mut prefix = std::ffi::OsString::from(".");
            prefix.push(new.file_name().unwrap_or_default());
            prefix.push("-copy-");
            remove_stale_copies(new, &prefix);
            let mut name = prefix;
            name.push(std::process::id().to_string());
            let temporary = new.with_file_name(name);
            let copied = fs.copy_dir(old, &temporary).and_then(|()| fs.rename(&temporary, new));
            if copied.is_err() {
                let _ = std::fs::remove_dir_all(&temporary);
            }
            copied.is_ok()
        } else {
            fs.rename(old, new).is_ok()
        };
        return if done { new.to_owned() } else { old.to_owned() };
    }
    if matches!(mode, Mode::MoveDir { fix_case: true }) {
        if let (Some(on_disk), Some(other)) = (fs.canonical(old), fs.canonical(new)) {
            if on_disk == other && on_disk.file_name() != new.file_name() {
                let mut name = std::ffi::OsString::from(".");
                name.push(new.file_name().unwrap_or_default());
                name.push(format!("-case-{}", std::process::id()));
                let temporary = on_disk.with_file_name(name);
                if fs.rename(&on_disk, &temporary).is_ok() && fs.rename(&temporary, new).is_err() {
                    let _ = fs.rename(&temporary, &on_disk);
                }
            }
        }
    }
    new.to_owned()
}

/// Label of the primary-modifier shortcut `secondary-<key>` (`secondary-shift-<key>`
/// with `shift`): `⌘S` / `⇧⌘L` on macOS, `Ctrl+S` / `Ctrl+Shift+L` elsewhere.
/// `key` is a printable character or `"Enter"`.
pub fn primary_label(shift: bool, key: &str) -> String {
    if cfg!(target_os = "macos") {
        let key = if key == "Enter" { "↵" } else { key };
        format!("{}⌘{key}", if shift { "⇧" } else { "" })
    } else {
        format!("Ctrl+{}{key}", if shift { "Shift+" } else { "" })
    }
}

/// Command-palette footer for a database / schema row: Enter reveals it in the
/// sidebar; these are the other two activations.
pub const PALETTE_NODE_HINT: &str = if cfg!(target_os = "macos") {
    "⇧↵ New Query  ⌘↵ Diagram"
} else {
    "Shift+Enter New Query  Ctrl+Enter Diagram"
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_labels_follow_the_platform_convention() {
        if cfg!(target_os = "macos") {
            assert_eq!(primary_label(false, "S"), "⌘S");
            assert_eq!(primary_label(true, "L"), "⇧⌘L");
            assert_eq!(primary_label(false, "Enter"), "⌘↵");
        } else {
            assert_eq!(primary_label(false, "S"), "Ctrl+S");
            assert_eq!(primary_label(true, "L"), "Ctrl+Shift+L");
            assert_eq!(primary_label(false, "Enter"), "Ctrl+Enter");
        }
    }

    #[cfg(feature = "ui")]
    #[test]
    fn a_save_dialog_name_gets_back_the_extension_the_dialog_hid() {
        let completed = |picked: &str, suggested: &str| {
            with_suggested_extension(&Path::new("out").join(picked), suggested)
        };
        let to = |name: &str| Some(Path::new("out").join(name));
        assert_eq!(completed("chart", "chart.png"), to("chart.png"));
        assert_eq!(completed("sales.2026", "sales.2026.png"), to("sales.2026.png"));
        assert_eq!(completed("Sales.2026", "sales.2026.png"), to("Sales.2026.png"));
        assert_eq!(completed("shop.archive", "shop.archive.gz"), to("shop.archive.gz"));
        assert_eq!(completed("mine", "chart.png"), to("mine.png"), "another name, typed without one");
        assert_eq!(completed("chart.png", "chart.png"), None);
        assert_eq!(completed("chart.PNG", "chart.png"), None);
        assert_eq!(completed("chart.jpg", "chart.png"), None, "the user's extension stays");
        assert_eq!(completed("project", "project"), None);
        assert_eq!(completed("notes.txt", "README"), None);
        assert_eq!(completed("env", ".env"), None, "a leading dot is not an extension");
    }

    #[cfg(feature = "ui")]
    #[test]
    fn a_completed_name_that_is_in_use_gets_a_number() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chart.png");
        assert_eq!(free_path(path.clone(), Path::exists), path);
        std::fs::write(&path, b"first").unwrap();
        assert_eq!(free_path(path.clone(), Path::exists), dir.path().join("chart (2).png"));
        std::fs::write(dir.path().join("chart (2).png"), b"second").unwrap();
        assert_eq!(free_path(path.clone(), Path::exists), dir.path().join("chart (3).png"));
    }

    #[cfg(feature = "ui")]
    #[gpui::test]
    async fn the_save_prompt_completes_the_name_on_windows_only(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("chart.png"), b"first").unwrap();
        let prompt = cx.update(|cx| prompt_for_new_path(cx, dir.path(), "chart.png"));
        cx.simulate_new_path_selection(|dir| Some(dir.join("chart")));
        let picked = prompt.await.unwrap().unwrap();
        assert_eq!(picked, Some(dir.path().join(if cfg!(windows) { "chart (2).png" } else { "chart" })));
    }

    #[test]
    fn data_paths_are_platform_dirs_under_the_app_folder() {
        let dir = app_data_dir().expect("a data dir exists");
        assert!(dir.ends_with("tablex"));
    }

    // `disk(false)` stands for a case-sensitive disk over the temporary dir: the tests that put `TableX` and `tablex`
    // side by side need a real one, so they run where the disk is case-sensitive (not macOS or Windows, whose disks fold the
    // case: macOS has `the_lowercase_migration_on_the_real_disk`, and `disk(true)` stands for them in the tests that run everywhere).
    /// A disk that treats names case-insensitively and keeps the spelling it was given, over a real
    /// temporary dir; `fail_renames` makes the first renames fail.
    struct FoldingFs {
        folds: bool,
        fail_renames: std::cell::Cell<usize>,
        fail_copies: std::cell::Cell<usize>,
    }

    impl FoldingFs {
        fn resolve(&self, path: &Path) -> Option<PathBuf> {
            let above = path.parent()?;
            let parent = if std::fs::symlink_metadata(above).is_ok() { above.to_owned() } else { self.resolve(above)? };
            let wanted = path.file_name()?.to_string_lossy().to_lowercase();
            std::fs::read_dir(&parent).ok()?.flatten().map(|entry| entry.file_name()).find_map(|name| {
                let same = if self.folds { name.to_string_lossy().to_lowercase() == wanted } else { name == path.file_name()? };
                same.then(|| parent.join(name))
            })
        }
    }

    impl Fs for FoldingFs {
        fn entry(&self, path: &Path) -> Option<bool> {
            RealFs.entry(&self.resolve(path)?)
        }
        fn is_symlink(&self, path: &Path) -> bool {
            self.resolve(path).is_some_and(|path| RealFs.is_symlink(&path))
        }
        fn canonical(&self, path: &Path) -> Option<PathBuf> {
            self.resolve(path)
        }
        fn copy_dir(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            if self.fail_copies.get() > 0 {
                self.fail_copies.set(self.fail_copies.get() - 1);
                // A copy that dies half way leaves a partial folder behind.
                std::fs::create_dir(to)?;
                return Err(std::io::Error::other("copy refused"));
            }
            RealFs.copy_dir(from, to)
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            if self.fail_renames.get() > 0 {
                self.fail_renames.set(self.fail_renames.get() - 1);
                return Err(std::io::Error::other("rename refused"));
            }
            let from = self.resolve(from).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
            match self.resolve(to) {
                Some(existing) if existing != from => Err(std::io::ErrorKind::AlreadyExists.into()),
                _ => std::fs::rename(from, to),
            }
        }
    }

    fn disk(folds: bool) -> FoldingFs {
        FoldingFs { folds, fail_renames: std::cell::Cell::new(0), fail_copies: std::cell::Cell::new(0) }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    fn folder(dir: &Path, name: &str, file: &str, text: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join(file), text).unwrap();
    }

    fn read(dir: &Path, name: &str, file: &str) -> String {
        std::fs::read_to_string(dir.join(name).join(file)).unwrap()
    }

    #[test]
    fn a_fresh_downloads_exports_to_the_lowercase_folder() {
        let downloads = tempfile::tempdir().unwrap();
        assert_eq!(exports_dir_in(&disk(false), downloads.path()), downloads.path().join("tablex"));
        assert!(names(downloads.path()).is_empty(), "nothing is created before an export");
    }

    #[test]
    fn the_old_exports_folder_is_renamed_with_its_files() {
        let downloads = tempfile::tempdir().unwrap();
        folder(downloads.path(), "TableX", "users.csv", "old export");
        assert_eq!(exports_dir_in(&disk(false), downloads.path()), downloads.path().join("tablex"));
        assert_eq!(names(downloads.path()), ["tablex"]);
        assert_eq!(read(downloads.path(), "tablex", "users.csv"), "old export");
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn with_both_exports_folders_the_new_one_wins_and_the_old_is_untouched() {
        let downloads = tempfile::tempdir().unwrap();
        folder(downloads.path(), "TableX", "old.csv", "old");
        folder(downloads.path(), "tablex", "new.csv", "new");
        assert_eq!(exports_dir_in(&disk(false), downloads.path()), downloads.path().join("tablex"));
        assert_eq!(names(downloads.path()), ["TableX", "tablex"]);
        assert_eq!(read(downloads.path(), "TableX", "old.csv"), "old");
        assert_eq!(read(downloads.path(), "tablex", "new.csv"), "new");
    }

    #[test]
    fn under_a_data_dir_override_or_in_tests_the_old_exports_folder_is_not_touched() {
        let downloads = tempfile::tempdir().unwrap();
        folder(downloads.path(), "TableX", "users.csv", "old export");
        let data = tempfile::tempdir().unwrap();
        for fs in [disk(false), disk(true)] {
            // `TABLEX_DATA_DIR` set: a folder under it, and Downloads is not even looked at.
            let under = exports_dir_for(Some(data.path().to_owned()), Some(downloads.path().to_owned()), true, &fs);
            assert_eq!(under, Some(data.path().join("exports")));
            // No data dir but not allowed to adopt (unit tests): the lowercase name, nothing renamed.
            let plain = exports_dir_for(None, Some(downloads.path().to_owned()), false, &fs);
            assert_eq!(plain, Some(downloads.path().join("tablex")));
            assert_eq!(names(downloads.path()), ["TableX"]);
            assert_eq!(read(downloads.path(), "TableX", "users.csv"), "old export");
        }
        assert!(names(data.path()).is_empty());
        // Adopting stays what it was where it is allowed.
        let adopted = exports_dir_for(None, Some(downloads.path().to_owned()), true, &disk(false));
        assert_eq!(adopted, Some(downloads.path().join("tablex")));
        assert_eq!(names(downloads.path()), ["tablex"]);
        assert_eq!(exports_dir_for(None, None, true, &disk(false)), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_old_exports_folder_that_is_a_symlink_is_never_renamed_nor_its_target() {
        for folds in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let downloads = root.path().join("Downloads");
            std::fs::create_dir(&downloads).unwrap();
            folder(root.path(), "Elsewhere", "users.csv", "kept");
            std::os::unix::fs::symlink(root.path().join("Elsewhere"), downloads.join("TableX")).unwrap();
            let target = exports_dir_in(&disk(folds), &downloads);
            // The link keeps its name (a case-insensitive disk resolves `tablex` to it as well); its target keeps its name.
            assert_eq!(target, if folds { downloads.join("tablex") } else { downloads.join("TableX") });
            assert_eq!(names(&downloads), ["TableX"]);
            assert_eq!(names(root.path()), ["Downloads", "Elsewhere"]);
            assert_eq!(read(root.path(), "Elsewhere", "users.csv"), "kept");
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn a_half_copy_left_by_a_crash_is_removed_by_the_next_attempt() {
        let root = tempfile::tempdir().unwrap();
        folder(root.path(), "TableX", "state.json", "{}");
        std::fs::create_dir(root.path().join("TableX/snowflake")).unwrap();
        std::fs::write(root.path().join("TableX/snowflake/a.json"), "1").unwrap();
        // Another process id's leftover, as a crash leaves it, and an unrelated hidden folder.
        folder(&root.path().join("tablex"), ".snowflake-copy-1", "half", "x");
        folder(&root.path().join("tablex"), ".other", "kept", "x");
        let path = adopt_legacy(&disk(false), &root.path().join("TableX/snowflake"), &root.path().join("tablex/snowflake"), Mode::CopyDir);
        assert_eq!(path, root.path().join("tablex/snowflake"));
        assert_eq!(names(&root.path().join("tablex")), [".other", "snowflake"]);
        assert_eq!(read(&root.path().join("tablex"), "snowflake", "a.json"), "1");
    }

    #[test]
    fn only_the_new_exports_folder_is_left_alone() {
        let downloads = tempfile::tempdir().unwrap();
        folder(downloads.path(), "tablex", "new.csv", "new");
        assert_eq!(exports_dir_in(&disk(false), downloads.path()), downloads.path().join("tablex"));
        assert_eq!(names(downloads.path()), ["tablex"]);
    }

    #[test]
    fn a_failed_rename_keeps_the_old_folder_as_the_exports_target() {
        let downloads = tempfile::tempdir().unwrap();
        folder(downloads.path(), "TableX", "users.csv", "old export");
        let failing = disk(false);
        failing.fail_renames.set(1);
        assert_eq!(exports_dir_in(&failing, downloads.path()), downloads.path().join("TableX"));
        assert_eq!(read(downloads.path(), "TableX", "users.csv"), "old export");
        // The next ask (the disk works again) finishes the move.
        assert_eq!(exports_dir_in(&failing, downloads.path()), downloads.path().join("tablex"));
        assert_eq!(read(downloads.path(), "tablex", "users.csv"), "old export");
    }

    #[test]
    fn a_file_named_like_the_old_folder_is_not_moved() {
        let downloads = tempfile::tempdir().unwrap();
        std::fs::write(downloads.path().join("TableX"), "not ours").unwrap();
        assert_eq!(exports_dir_in(&disk(false), downloads.path()), downloads.path().join("tablex"));
        assert_eq!(names(downloads.path()), ["TableX"]);
    }

    #[test]
    fn on_a_case_insensitive_disk_the_old_spelling_is_renamed_through_a_temporary_name() {
        let downloads = tempfile::tempdir().unwrap();
        folder(downloads.path(), "TableX", "users.csv", "old export");
        assert_eq!(exports_dir_in(&disk(true), downloads.path()), downloads.path().join("tablex"));
        assert_eq!(names(downloads.path()), ["tablex"], "the disk now spells it in lowercase, no temporary left");
        assert_eq!(read(downloads.path(), "tablex", "users.csv"), "old export");
        // Done once: a second ask finds nothing to do.
        assert_eq!(exports_dir_in(&disk(true), downloads.path()), downloads.path().join("tablex"));
        assert_eq!(names(downloads.path()), ["tablex"]);
    }

    #[test]
    fn a_case_insensitive_disk_with_the_lowercase_spelling_is_untouched() {
        let downloads = tempfile::tempdir().unwrap();
        folder(downloads.path(), "tablex", "users.csv", "export");
        assert_eq!(exports_dir_in(&disk(true), downloads.path()), downloads.path().join("tablex"));
        assert_eq!(names(downloads.path()), ["tablex"]);
    }

    #[test]
    fn a_failed_second_step_of_the_case_change_puts_the_folder_back() {
        let downloads = tempfile::tempdir().unwrap();
        folder(downloads.path(), "TableX", "users.csv", "old export");
        // Only the second rename (the temporary name to the lowercase one) is refused.
        struct SecondFails(FoldingFs, std::cell::Cell<usize>);
        impl Fs for SecondFails {
            fn entry(&self, path: &Path) -> Option<bool> {
                self.0.entry(path)
            }
            fn is_symlink(&self, path: &Path) -> bool {
                self.0.is_symlink(path)
            }
            fn canonical(&self, path: &Path) -> Option<PathBuf> {
                self.0.canonical(path)
            }
            fn copy_dir(&self, from: &Path, to: &Path) -> std::io::Result<()> {
                self.0.copy_dir(from, to)
            }
            fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
                self.1.set(self.1.get() + 1);
                if self.1.get() == 2 {
                    return Err(std::io::Error::other("second step refused"));
                }
                self.0.rename(from, to)
            }
        }
        let fs = SecondFails(disk(true), std::cell::Cell::new(0));
        assert_eq!(exports_dir_in(&fs, downloads.path()), downloads.path().join("tablex"));
        assert_eq!(names(downloads.path()), ["TableX"], "put back under its old spelling");
        assert_eq!(read(downloads.path(), "TableX", "users.csv"), "old export");
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn a_config_file_moves_and_a_config_folder_is_copied_into_the_config_dir() {
        let root = tempfile::tempdir().unwrap();
        let (legacy, current) = (root.path().join("TableX"), root.path().join("tablex"));
        let item = |name: &str, dir: bool, fs: &dyn Fs| {
            let mode = if dir { Mode::CopyDir } else { Mode::MoveFile };
            adopt_legacy(fs, &legacy.join(name), &current.join(name), mode)
        };
        // Old only: the file moves (the config dir does not exist yet and is made), the folder is copied.
        std::fs::create_dir_all(legacy.join("snowflake")).unwrap();
        std::fs::write(legacy.join("snowflake/worker.json"), "{\"version\":1,\"worker_id\":17}").unwrap();
        std::fs::write(legacy.join("grid-copy-default.json"), "\"csv\"").unwrap();
        assert_eq!(item("grid-copy-default.json", false, &disk(false)), current.join("grid-copy-default.json"));
        assert_eq!(std::fs::read_to_string(current.join("grid-copy-default.json")).unwrap(), "\"csv\"");
        assert!(!legacy.join("grid-copy-default.json").exists());
        assert_eq!(item("snowflake", true, &disk(false)), current.join("snowflake"));
        // An older version still finds its worker id where it looked.
        for place in [&legacy, &current] {
            assert_eq!(std::fs::read_to_string(place.join("snowflake/worker.json")).unwrap(), "{\"version\":1,\"worker_id\":17}");
        }
        assert_eq!(names(&current), ["grid-copy-default.json", "snowflake"], "no temporary copy is left");
        // New only (a second start): nothing to do.
        assert_eq!(item("snowflake", true, &disk(false)), current.join("snowflake"));
        // Both: the new one wins, the old one stays for the user to look at.
        std::fs::write(legacy.join("grid-copy-default.json"), "\"tsv\"").unwrap();
        assert_eq!(item("grid-copy-default.json", false, &disk(false)), current.join("grid-copy-default.json"));
        assert_eq!(std::fs::read_to_string(current.join("grid-copy-default.json")).unwrap(), "\"csv\"");
        assert_eq!(std::fs::read_to_string(legacy.join("grid-copy-default.json")).unwrap(), "\"tsv\"");
    }

    #[test]
    fn a_config_item_on_a_case_insensitive_disk_is_not_renamed() {
        // macOS / Windows: `<config dir>/TableX` and the config dir `tablex` are the same folder, with the
        // database and the socket in it: the spelling stays, the file is where the new path says.
        let root = tempfile::tempdir().unwrap();
        folder(root.path(), "TableX", "grid-copy-default.json", "\"csv\"");
        let path = adopt_legacy(
            &disk(true),
            &root.path().join("TableX/grid-copy-default.json"),
            &root.path().join("tablex/grid-copy-default.json"),
            Mode::MoveFile,
        );
        assert_eq!(path, root.path().join("tablex/grid-copy-default.json"));
        assert_eq!(names(root.path()), ["TableX"]);
        assert_eq!(read(root.path(), "TableX", "grid-copy-default.json"), "\"csv\"");
    }

    /// The config dir of the v0.1.14 set (`fixtures/compat/v0.1.14/config/TableX`, what 0.1.14 wrote under the
    /// brand-cased name): the file is moved to the lowercase folder, the folder is copied and the old one stays
    /// for a version that still looks there.
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn the_config_dir_of_v0_1_14_is_adopted_under_the_lowercase_name() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/compat/v0.1.14/config/TableX");
        let root = tempfile::tempdir().unwrap();
        RealFs.copy_dir(&fixture, &root.path().join("TableX")).unwrap();
        let (old, new) = (root.path().join("TableX"), root.path().join("tablex"));

        let file = adopt_legacy(&disk(false), &old.join("grid-copy-default.json"), &new.join("grid-copy-default.json"), Mode::MoveFile);
        assert_eq!(file, new.join("grid-copy-default.json"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), std::fs::read_to_string(fixture.join("grid-copy-default.json")).unwrap());
        assert!(!old.join("grid-copy-default.json").exists(), "a file is moved");

        let worker = adopt_legacy(&disk(false), &old.join("snowflake"), &new.join("snowflake"), Mode::CopyDir);
        assert_eq!(worker, new.join("snowflake"));
        assert_eq!(read(&new, "snowflake", "worker.json"), std::fs::read_to_string(fixture.join("snowflake/worker.json")).unwrap());
        assert_eq!(read(&old, "snowflake", "worker.json"), read(&new, "snowflake", "worker.json"), "a folder is copied: 0.1.14 still finds its own");
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn a_failed_move_of_a_config_item_keeps_reading_the_old_one() {
        let root = tempfile::tempdir().unwrap();
        folder(root.path(), "TableX", "grid-copy-default.json", "\"csv\"");
        let failing = disk(false);
        failing.fail_renames.set(1);
        let old = root.path().join("TableX/grid-copy-default.json");
        let path = adopt_legacy(&failing, &old, &root.path().join("tablex/grid-copy-default.json"), Mode::MoveFile);
        assert_eq!(path, old);
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "\"csv\"");
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn a_failed_copy_of_a_config_folder_keeps_reading_the_old_one_and_leaves_no_half_copy() {
        let root = tempfile::tempdir().unwrap();
        let (old, new) = (root.path().join("TableX/snowflake"), root.path().join("tablex/snowflake"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("worker.json"), "{\"version\":1,\"worker_id\":17}").unwrap();
        let failing = disk(false);
        failing.fail_copies.set(1);
        assert_eq!(adopt_legacy(&failing, &old, &new, Mode::CopyDir), old);
        assert_eq!(std::fs::read_to_string(old.join("worker.json")).unwrap(), "{\"version\":1,\"worker_id\":17}");
        assert_eq!(names(&root.path().join("tablex")), Vec::<String>::new(), "neither the folder nor a partial copy");
        // A failing last step (the rename into place) is the same.
        failing.fail_renames.set(1);
        assert_eq!(adopt_legacy(&failing, &old, &new, Mode::CopyDir), old);
        assert!(names(&root.path().join("tablex")).is_empty());
        // The disk works again: the copy is made.
        assert_eq!(adopt_legacy(&failing, &old, &new, Mode::CopyDir), new);
        assert_eq!(std::fs::read_to_string(new.join("worker.json")).unwrap(), "{\"version\":1,\"worker_id\":17}");
    }

    #[cfg(unix)]
    #[test]
    fn a_copied_config_folder_keeps_its_private_modes() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let (old, new) = (root.path().join("TableX/snowflake"), root.path().join("tablex/snowflake"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("worker.json"), "{}").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(old.join("worker.json"), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(adopt_legacy(&disk(false), &old, &new, Mode::CopyDir), new);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&new), mode(&new.join("worker.json"))), (0o700, 0o600));
    }

    /// The migration against the Mac's real disk (APFS, case-insensitive by default), no fake: the
    /// spelling is read from the parent's listing, never from a stat that folds the case. A
    /// case-sensitive volume must pass too, with the case-sensitive outcome.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_lowercase_migration_on_the_real_disk() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let probe = tempfile::tempdir().unwrap();
        std::fs::write(probe.path().join("a"), "").unwrap();
        let folds = probe.path().join("A").exists();
        eprintln!("real disk branch: {}", if folds { "case-insensitive" } else { "case-sensitive" });
        let no_temporaries = |dir: &Path| assert!(names(dir).iter().all(|name| !name.starts_with(".tablex-case-")), "{:?}", names(dir));

        // Old spelling with files (and a subfolder): renamed, contents intact, no temporary name left.
        let downloads = tempfile::tempdir().unwrap();
        folder(downloads.path(), "TableX", "users.csv", "old export");
        std::fs::create_dir(downloads.path().join("TableX/sub")).unwrap();
        std::fs::write(downloads.path().join("TableX/sub/deep.csv"), "deep").unwrap();
        let inode = std::fs::metadata(downloads.path().join("TableX")).unwrap().ino();
        // Explicit inputs: no `TABLEX_DATA_DIR` or `cfg!(test)` short-circuit, only the temporary dir.
        assert_eq!(exports_dir_for(None, Some(downloads.path().to_owned()), true, &RealFs), Some(downloads.path().join("tablex")));
        assert_eq!(names(downloads.path()), ["tablex"], "the disk spells it in lowercase");
        no_temporaries(downloads.path());
        assert_eq!(read(downloads.path(), "tablex", "users.csv"), "old export");
        assert_eq!(read(downloads.path(), "tablex/sub", "deep.csv"), "deep");
        assert_eq!(std::fs::metadata(downloads.path().join("tablex")).unwrap().ino(), inode, "the same folder, renamed");
        // A second run does nothing.
        assert_eq!(exports_dir_in(&RealFs, downloads.path()), downloads.path().join("tablex"));
        assert_eq!(names(downloads.path()), ["tablex"]);
        assert_eq!(std::fs::metadata(downloads.path().join("tablex")).unwrap().ino(), inode);

        // Already lowercase: untouched.
        let downloads = tempfile::tempdir().unwrap();
        folder(downloads.path(), "tablex", "users.csv", "export");
        let inode = std::fs::metadata(downloads.path().join("tablex")).unwrap().ino();
        assert_eq!(exports_dir_in(&RealFs, downloads.path()), downloads.path().join("tablex"));
        assert_eq!(names(downloads.path()), ["tablex"]);
        assert_eq!(std::fs::metadata(downloads.path().join("tablex")).unwrap().ino(), inode);
        assert_eq!(read(downloads.path(), "tablex", "users.csv"), "export");

        // A symlink named `TableX`: neither it nor its target is renamed.
        let root = tempfile::tempdir().unwrap();
        let downloads = root.path().join("Downloads");
        std::fs::create_dir(&downloads).unwrap();
        folder(root.path(), "Elsewhere", "users.csv", "kept");
        std::os::unix::fs::symlink(root.path().join("Elsewhere"), downloads.join("TableX")).unwrap();
        assert_eq!(exports_dir_in(&RealFs, &downloads), if folds { downloads.join("tablex") } else { downloads.join("TableX") });
        assert_eq!(names(&downloads), ["TableX"]);
        assert!(std::fs::symlink_metadata(downloads.join("TableX")).unwrap().is_symlink());
        assert_eq!(std::fs::read_link(downloads.join("TableX")).unwrap(), root.path().join("Elsewhere"));
        assert_eq!(names(root.path()), ["Downloads", "Elsewhere"]);
        assert_eq!(read(root.path(), "Elsewhere", "users.csv"), "kept");

        // Both spellings as separate folders (case-sensitive volumes only): the new one wins, the old stays.
        if !folds {
            let downloads = tempfile::tempdir().unwrap();
            folder(downloads.path(), "TableX", "old.csv", "old");
            folder(downloads.path(), "tablex", "new.csv", "new");
            assert_eq!(exports_dir_in(&RealFs, downloads.path()), downloads.path().join("tablex"));
            assert_eq!(names(downloads.path()), ["TableX", "tablex"]);
            assert_eq!(read(downloads.path(), "TableX", "old.csv"), "old");
        }

        // A config file under the same folder keeps the spelling (on a folding disk the config dir is the
        // data dir) and is where the new path says; on a case-sensitive one it moves.
        let root = tempfile::tempdir().unwrap();
        folder(root.path(), "TableX", "grid-copy-default.json", "\"csv\"");
        let new = root.path().join("tablex/grid-copy-default.json");
        assert_eq!(adopt_legacy(&RealFs, &root.path().join("TableX/grid-copy-default.json"), &new, Mode::MoveFile), new);
        assert_eq!(names(root.path()), [if folds { "TableX" } else { "tablex" }]);
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "\"csv\"");

        // The snowflake folder copied into a real dir keeps its private modes.
        let root = tempfile::tempdir().unwrap();
        let (old, new) = (root.path().join("TableX/snowflake"), root.path().join("config/snowflake"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("worker.json"), "{}").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(old.join("worker.json"), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(adopt_legacy(&RealFs, &old, &new, Mode::CopyDir), new);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&new), mode(&new.join("worker.json"))), (0o700, 0o600));
        assert_eq!(names(&root.path().join("config")), ["snowflake"], "no temporary copy is left");
        assert_eq!(std::fs::read_to_string(old.join("worker.json")).unwrap(), "{}");
    }
}
