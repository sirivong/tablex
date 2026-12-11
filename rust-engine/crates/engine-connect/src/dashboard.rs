//! User dashboards: a grid of widgets, each a saved read query with a view, kept as plain files.
//!
//! One TOML file per dashboard, `format = 1`:
//!
//! ```toml
//! format = 1
//! name = "Sales"
//! refresh = "1m"                 # off (or absent), 30s, 1m, 5m, 15m
//!
//! [[filter]]
//! name = "region"               # a widget's query writes :region (SQL) or ${region} (MongoDB, Redis)
//! type = "choice"               # text, number, date, date_range (:name_from and :name_to), choice
//! default = "EU"
//! choices = ["EU", "US"]
//!
//! [[widget]]
//! id = "w1"
//! title = "Orders per day"
//! connection = "<connection id, or the slug of a project connection>"
//! database = "shop"
//! query = "SELECT day, count(*) AS orders FROM orders WHERE region = :region GROUP BY day"
//! view = "line"                 # number, line, bar, area, pie, table
//! limit = 10000
//! refresh = ""                  # empty: follows the dashboard; or off, 30s, 1m, 5m, 15m
//! [widget.columns]
//! x = "day"
//! y = ["orders"]
//! [widget.layout]
//! x = 0
//! y = 0
//! w = 6
//! h = 4
//! ```
//!
//! Where the files are: `dashboards/` of a project folder, `Projects/General/Dashboards/` of the app's data folder
//! otherwise (see [`Store`]). A key this version does not know is kept when the file is written again, at every
//! level; a file of a newer `format` opens read-only and is never written; a file that does not parse is listed as
//! broken and is never written over. Comments in a file are not kept when the app saves it.
//!
//! This module is the file side only (no windows, no queries): the app draws and runs the dashboards, `tablex-mcp`
//! lists and reads their definitions.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// The format this build writes and reads fully.
pub const FORMAT: u32 = 1;
/// The folder of a project that holds its dashboards.
pub const PROJECT_DIR: &str = "dashboards";
/// The folder of the app's own data (`Projects/General/`) that holds the dashboards of no project.
pub const GENERAL_DIR: &str = "Dashboards";
/// Columns of the grid.
pub const GRID_COLUMNS: u32 = 12;
/// Most widgets and filters one dashboard has.
pub const MAX_WIDGETS: usize = 64;
pub const MAX_FILTERS: usize = 16;
/// Most dashboards one folder lists.
pub const MAX_FILES: usize = 500;
/// Largest file read.
pub const MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Rows a widget keeps unless it says otherwise, and the most it may ask for.
pub const DEFAULT_LIMIT: u32 = 10_000;
pub const MAX_LIMIT: u32 = 100_000;

/// The views of a widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Number,
    Line,
    Bar,
    Area,
    Pie,
    Table,
}

impl View {
    pub const ALL: [Self; 6] = [Self::Number, Self::Line, Self::Bar, Self::Area, Self::Pie, Self::Table];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Number => "number",
            Self::Line => "line",
            Self::Bar => "bar",
            Self::Area => "area",
            Self::Pie => "pie",
            Self::Table => "table",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|view| view.as_str() == text)
    }
}

/// The types of a filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterKind {
    Text,
    Number,
    Date,
    DateRange,
    Choice,
}

impl FilterKind {
    pub const ALL: [Self; 5] = [Self::Text, Self::Number, Self::Date, Self::DateRange, Self::Choice];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::Date => "date",
            Self::DateRange => "date_range",
            Self::Choice => "choice",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }
}

/// How often something reloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Every {
    Off,
    S30,
    M1,
    M5,
    M15,
}

impl Every {
    pub const ALL: [Self; 5] = [Self::Off, Self::S30, Self::M1, Self::M5, Self::M15];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::S30 => "30s",
            Self::M1 => "1m",
            Self::M5 => "5m",
            Self::M15 => "15m",
        }
    }

    /// An empty text is `Off`; a word this version does not know is `None`.
    pub fn parse(text: &str) -> Option<Self> {
        if text.is_empty() {
            return Some(Self::Off);
        }
        Self::ALL.into_iter().find(|every| every.as_str() == text)
    }

    pub fn seconds(self) -> Option<u64> {
        match self {
            Self::Off => None,
            Self::S30 => Some(30),
            Self::M1 => Some(60),
            Self::M5 => Some(300),
            Self::M15 => Some(900),
        }
    }
}

type Extra = BTreeMap<String, toml::Value>;

fn first_format() -> u32 {
    FORMAT
}

fn default_limit() -> u32 {
    DEFAULT_LIMIT
}

fn is_default_limit(limit: &u32) -> bool {
    *limit == DEFAULT_LIMIT
}

/// A dashboard, as its file says it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dashboard {
    #[serde(default = "first_format")]
    pub format: u32,
    #[serde(default)]
    pub name: String,
    /// `off` (or empty), `30s`, `1m`, `5m`, `15m`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub refresh: String,
    #[serde(default, rename = "filter", skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<Filter>,
    #[serde(default, rename = "widget", skip_serializing_if = "Vec::is_empty")]
    pub widgets: Vec<Widget>,
    /// Keys this version does not know: kept when the file is written again.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A value the widgets' queries share.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Filter {
    /// What a query writes: `:name`, `${name}`. A date range is `name_from` and `name_to`.
    pub name: String,
    /// `text`, `number`, `date`, `date_range`, `choice`.
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// A date range is `YYYY-MM-DD..YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub default: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// One tile of the grid: a read query and how it is shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Widget {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    /// A saved connection's id; in a project, the slug of one of the project's connections.
    #[serde(default)]
    pub connection: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub database: String,
    /// SQL, a MongoDB `find` / `aggregate` script, or a Redis command.
    #[serde(default)]
    pub query: String,
    /// `number`, `line`, `bar`, `area`, `pie`, `table`.
    #[serde(default)]
    pub view: String,
    #[serde(default = "default_limit", skip_serializing_if = "is_default_limit")]
    pub limit: u32,
    /// Empty: follows the dashboard; else `off`, `30s`, `1m`, `5m`, `15m`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub refresh: String,
    #[serde(default)]
    pub columns: Columns,
    #[serde(default)]
    pub layout: Layout,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Which columns of the answer a view draws (names; empty: the view picks).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Columns {
    /// The category or time column.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub x: String,
    /// The value columns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub y: Vec<String>,
    /// One series per value of this column.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub group: String,
    /// The column of a number view.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub value: String,
    /// `none`, `count`, `sum`, `avg`, `min`, `max`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub aggregate: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Where a widget sits, in grid cells: `x` and `w` count columns ([`GRID_COLUMNS`]), `y` and `h` rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    #[serde(default)]
    pub x: u32,
    #[serde(default)]
    pub y: u32,
    #[serde(default = "default_w")]
    pub w: u32,
    #[serde(default = "default_h")]
    pub h: u32,
    #[serde(flatten)]
    pub extra: Extra,
}

fn default_w() -> u32 {
    6
}

fn default_h() -> u32 {
    4
}

impl Default for Layout {
    fn default() -> Self {
        Self { x: 0, y: 0, w: default_w(), h: default_h(), extra: Extra::new() }
    }
}

impl Widget {
    /// A widget with a fresh id, drawn as a table until the user picks a view.
    pub fn new(title: &str) -> Self {
        Self {
            id: new_id(),
            title: title.to_owned(),
            connection: String::new(),
            database: String::new(),
            query: String::new(),
            view: View::Table.as_str().to_owned(),
            limit: DEFAULT_LIMIT,
            refresh: String::new(),
            columns: Columns::default(),
            layout: Layout::default(),
            extra: Extra::new(),
        }
    }

    /// The view; a word this version does not know is a table.
    pub fn view_kind(&self) -> View {
        View::parse(&self.view).unwrap_or(View::Table)
    }

    /// How often the widget reloads on its own: `None` follows the dashboard.
    pub fn own_refresh(&self) -> Option<Every> {
        if self.refresh.is_empty() {
            None
        } else {
            Some(Every::parse(&self.refresh).unwrap_or(Every::Off))
        }
    }

    /// The rows it may ask for: at least one, at most [`MAX_LIMIT`].
    pub fn row_limit(&self) -> u32 {
        self.limit.clamp(1, MAX_LIMIT)
    }
}

impl Filter {
    pub fn new(name: &str, kind: FilterKind) -> Self {
        Self { name: name.to_owned(), kind: kind.as_str().to_owned(), label: String::new(), default: String::new(), choices: Vec::new(), extra: Extra::new() }
    }

    /// The type; a word this version does not know is text.
    pub fn filter_kind(&self) -> FilterKind {
        FilterKind::parse(&self.kind).unwrap_or(FilterKind::Text)
    }
}

/// A short id for a widget: unique within a file for all practical purposes.
pub fn new_id() -> String {
    let id = Uuid::new_v4().to_simple().to_string();
    format!("w{}", &id[..8])
}

/// Why a dashboard could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashboardError {
    /// The file is not a dashboard this version can read; it is left as it is.
    Unreadable(String),
    /// The file is of a newer format than this version writes.
    Newer(u32),
    /// The name is empty or cannot make a file name.
    BadName,
    Missing,
    Io(String),
}

impl std::fmt::Display for DashboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(why) => write!(f, "the dashboard file cannot be read: {why}"),
            Self::Newer(format) => write!(f, "the dashboard is of a newer format ({format}): it is open read-only"),
            Self::BadName => f.write_str("the dashboard needs a name"),
            Self::Missing => f.write_str("the dashboard is not there"),
            Self::Io(why) => write!(f, "the dashboard file cannot be written: {why}"),
        }
    }
}

impl std::error::Error for DashboardError {}

impl Dashboard {
    pub fn new(name: &str) -> Self {
        Self { format: FORMAT, name: name.trim().to_owned(), refresh: String::new(), filters: Vec::new(), widgets: Vec::new(), extra: Extra::new() }
    }

    pub fn parse(text: &str) -> Result<Self, DashboardError> {
        let dashboard: Self = toml::from_str(text).map_err(|error| DashboardError::Unreadable(error.to_string()))?;
        if dashboard.widgets.len() > MAX_WIDGETS || dashboard.filters.len() > MAX_FILTERS {
            return Err(DashboardError::Unreadable(format!("more than {MAX_WIDGETS} widgets or {MAX_FILTERS} filters")));
        }
        Ok(dashboard)
    }

    pub fn to_toml(&self) -> Result<String, DashboardError> {
        toml::to_string(self).map_err(|error| DashboardError::Io(error.to_string()))
    }

    /// A file of a newer format: shown, never written.
    pub fn read_only(&self) -> bool {
        self.format > FORMAT
    }

    /// The dashboard's own reload: `Off` when absent or not a word of this version.
    pub fn every(&self) -> Every {
        Every::parse(&self.refresh).unwrap_or(Every::Off)
    }

    /// How often `widget` reloads: its own choice, else the dashboard's.
    pub fn effective_every(&self, widget: &Widget) -> Every {
        widget.own_refresh().unwrap_or_else(|| self.every())
    }
}

/// One file of a [`Store`].
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Ok { slug: String, dashboard: Box<Dashboard> },
    /// The file is there and cannot be read: listed with the reason, never written.
    Broken { slug: String, error: DashboardError },
}

impl Entry {
    pub fn slug(&self) -> &str {
        match self {
            Self::Ok { slug, .. } | Self::Broken { slug, .. } => slug,
        }
    }

    /// The name shown in a list: the dashboard's, else the file's.
    pub fn name(&self) -> &str {
        match self {
            Self::Ok { slug, dashboard } if dashboard.name.trim().is_empty() => slug,
            Self::Ok { dashboard, .. } => &dashboard.name,
            Self::Broken { slug, .. } => slug,
        }
    }
}

/// A folder of dashboard files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    dir: PathBuf,
}

/// A file name for a dashboard called `name`: lowercase ASCII letters, digits and dashes (`dashboard` when none is left).
pub fn slugify(name: &str) -> String {
    let slug = crate::project::slugify(name);
    if slug.is_empty() {
        "dashboard".to_owned()
    } else {
        slug
    }
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The store of a project folder.
    pub fn of_project(root: &Path) -> Self {
        Self::new(root.join(PROJECT_DIR))
    }

    /// The store of the app's data folder (`<data>/Projects/General/Dashboards`).
    pub fn general(data_dir: &Path) -> Self {
        Self::new(data_dir.join("Projects").join("General").join(GENERAL_DIR))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, slug: &str) -> Result<PathBuf, DashboardError> {
        if slug.is_empty() || slug.contains(['/', '\\', ':', '\0']) || slug.starts_with('.') {
            return Err(DashboardError::BadName);
        }
        Ok(self.dir.join(format!("{slug}.toml")))
    }

    fn check_dir(&self) -> Result<(), DashboardError> {
        if std::fs::symlink_metadata(&self.dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(DashboardError::Io("the dashboards folder is a symlink".into()));
        }
        Ok(())
    }

    fn read_file(path: &Path) -> Result<Dashboard, DashboardError> {
        use std::io::Read;
        let meta = std::fs::symlink_metadata(path).map_err(|error| if error.kind() == std::io::ErrorKind::NotFound { DashboardError::Missing } else { DashboardError::Unreadable(error.to_string()) })?;
        if !meta.is_file() {
            return Err(DashboardError::Unreadable("not a plain file".into()));
        }
        let mut text = String::new();
        std::fs::File::open(path)
            .and_then(|file| file.take(MAX_BYTES + 1).read_to_string(&mut text))
            .map_err(|error| DashboardError::Unreadable(error.to_string()))?;
        if text.len() as u64 > MAX_BYTES {
            return Err(DashboardError::Unreadable("the file is too large".into()));
        }
        Dashboard::parse(&text)
    }

    /// The dashboards of the folder by file name; a folder that is not there lists none.
    pub fn list(&self) -> Vec<Entry> {
        if self.check_dir().is_err() {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(&self.dir) else { return Vec::new() };
        let mut slugs: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "toml"))
            .filter_map(|entry| entry.path().file_stem().and_then(|stem| stem.to_str()).map(str::to_owned))
            .collect();
        slugs.sort();
        slugs.truncate(MAX_FILES);
        slugs
            .into_iter()
            .map(|slug| match self.path(&slug).and_then(|path| Self::read_file(&path)) {
                Ok(dashboard) => Entry::Ok { slug, dashboard: Box::new(dashboard) },
                Err(error) => Entry::Broken { slug, error },
            })
            .collect()
    }

    pub fn load(&self, slug: &str) -> Result<Dashboard, DashboardError> {
        self.check_dir()?;
        Self::read_file(&self.path(slug)?)
    }

    fn write(path: &Path, text: &str, new_file: bool) -> Result<(), DashboardError> {
        let io = |error: std::io::Error| DashboardError::Io(error.to_string());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        if new_file {
            // `create_new`: two saves of the same name never share a file.
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(io)?;
            return file.write_all(text.as_bytes()).and_then(|()| file.sync_all()).map_err(|error| {
                let _ = std::fs::remove_file(path);
                io(error)
            });
        }
        let temp = path.with_extension(format!("{}.tmp", Uuid::new_v4().to_simple()));
        std::fs::write(&temp, text).map_err(io)?;
        std::fs::rename(&temp, path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            io(error)
        })
    }

    /// Makes a new file for `dashboard` and returns its slug (the name's, with `-2`, `-3`... when taken).
    pub fn create(&self, dashboard: &Dashboard) -> Result<String, DashboardError> {
        self.check_dir()?;
        if dashboard.name.trim().is_empty() {
            return Err(DashboardError::BadName);
        }
        if dashboard.read_only() {
            return Err(DashboardError::Newer(dashboard.format));
        }
        let text = dashboard.to_toml()?;
        let base = slugify(&dashboard.name);
        for attempt in 1..=1000 {
            let slug = if attempt == 1 { base.clone() } else { format!("{base}-{attempt}") };
            match Self::write(&self.path(&slug)?, &text, true) {
                Ok(()) => return Ok(slug),
                Err(DashboardError::Io(_)) if self.path(&slug)?.exists() => continue,
                Err(error) => return Err(error),
            }
        }
        Err(DashboardError::Io("no free file name".into()))
    }

    /// Writes `dashboard` over the file `slug`. Refused when the file is there and cannot be read (it is not
    /// overwritten) or is of a newer format than this version writes.
    pub fn save(&self, slug: &str, dashboard: &Dashboard) -> Result<(), DashboardError> {
        self.check_dir()?;
        let path = self.path(slug)?;
        match Self::read_file(&path) {
            Ok(on_disk) if on_disk.read_only() => return Err(DashboardError::Newer(on_disk.format)),
            Ok(_) | Err(DashboardError::Missing) => {}
            Err(error) => return Err(error),
        }
        if dashboard.read_only() {
            return Err(DashboardError::Newer(dashboard.format));
        }
        Self::write(&path, &dashboard.to_toml()?, false)
    }

    /// A copy under a new name; returns its slug.
    pub fn duplicate(&self, slug: &str, name: &str) -> Result<String, DashboardError> {
        let mut copy = self.load(slug)?;
        if copy.read_only() {
            // A newer file is read here, never copied as if it were of this format.
            return Err(DashboardError::Newer(copy.format));
        }
        copy.name = name.trim().to_owned();
        for widget in &mut copy.widgets {
            widget.id = new_id();
        }
        self.create(&copy)
    }

    pub fn delete(&self, slug: &str) -> Result<(), DashboardError> {
        self.check_dir()?;
        let path = self.path(slug)?;
        std::fs::remove_file(&path).map_err(|error| if error.kind() == std::io::ErrorKind::NotFound { DashboardError::Missing } else { DashboardError::Io(error.to_string()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
format = 1
name = "Sales"
refresh = "1m"
future_root = "kept"

[[filter]]
name = "region"
type = "choice"
default = "EU"
choices = ["EU", "US"]
future_filter = 3

[[widget]]
id = "w1"
title = "Orders per day"
connection = "c1"
database = "shop"
query = "SELECT day, count(*) AS orders FROM orders WHERE region = :region GROUP BY day"
view = "line"
future_widget = { a = 1 }
[widget.columns]
x = "day"
y = ["orders"]
future_columns = true
[widget.layout]
x = 0
y = 0
w = 6
h = 4
future_layout = "x"
"#;

    #[test]
    fn a_file_round_trips_and_every_unknown_key_survives() {
        let dashboard = Dashboard::parse(SAMPLE).unwrap();
        assert_eq!(dashboard.name, "Sales");
        assert_eq!(dashboard.every(), Every::M1);
        assert_eq!(dashboard.filters[0].filter_kind(), FilterKind::Choice);
        assert_eq!(dashboard.widgets[0].view_kind(), View::Line);
        assert_eq!(dashboard.widgets[0].row_limit(), DEFAULT_LIMIT);
        let again = Dashboard::parse(&dashboard.to_toml().unwrap()).unwrap();
        assert_eq!(again, dashboard);
        let text = dashboard.to_toml().unwrap();
        for key in ["future_root", "future_filter", "future_widget", "future_columns", "future_layout"] {
            assert!(text.contains(key), "{key} was dropped:\n{text}");
        }
    }

    #[test]
    fn a_word_this_version_does_not_know_reads_as_a_default_and_is_written_back() {
        let dashboard = Dashboard::parse("name = \"x\"\n[[widget]]\nview = \"radar\"\nrefresh = \"2h\"\n[[filter]]\nname = \"f\"\ntype = \"slider\"\n").unwrap();
        assert_eq!(dashboard.widgets[0].view_kind(), View::Table);
        assert_eq!(dashboard.widgets[0].own_refresh(), Some(Every::Off));
        assert_eq!(dashboard.filters[0].filter_kind(), FilterKind::Text);
        let text = dashboard.to_toml().unwrap();
        assert!(text.contains("radar") && text.contains("2h") && text.contains("slider"), "{text}");
    }

    #[test]
    fn a_file_of_a_newer_format_is_read_only_and_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        std::fs::write(dir.path().join("future.toml"), "format = 2\nname = \"Later\"\nnew_thing = 1\n").unwrap();
        let loaded = store.load("future").unwrap();
        assert!(loaded.read_only());
        assert_eq!(store.save("future", &loaded), Err(DashboardError::Newer(2)));
        // Even a dashboard of this format is not written over a newer file.
        assert_eq!(store.save("future", &Dashboard::new("Mine")), Err(DashboardError::Newer(2)));
        assert_eq!(store.duplicate("future", "Copy"), Err(DashboardError::Newer(2)));
        assert_eq!(std::fs::read_to_string(dir.path().join("future.toml")).unwrap(), "format = 2\nname = \"Later\"\nnew_thing = 1\n");
    }

    #[test]
    fn a_file_that_does_not_parse_is_listed_as_broken_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        std::fs::write(dir.path().join("broken.toml"), "name = \"unfinished\n[[widget\n").unwrap();
        let entries = store.list();
        assert!(matches!(entries.as_slice(), [Entry::Broken { slug, error: DashboardError::Unreadable(_) }] if slug == "broken"));
        assert!(matches!(store.save("broken", &Dashboard::new("New")), Err(DashboardError::Unreadable(_))));
        assert_eq!(std::fs::read_to_string(dir.path().join("broken.toml")).unwrap(), "name = \"unfinished\n[[widget\n");
        // A wrong type inside a widget is a parse failure too.
        std::fs::write(dir.path().join("typed.toml"), "[[widget]]\nlimit = \"many\"\n").unwrap();
        assert!(matches!(store.load("typed"), Err(DashboardError::Unreadable(_))));
    }

    #[test]
    fn create_save_duplicate_delete_and_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("nested").join("dashboards"));
        assert!(store.list().is_empty());
        let mut sales = Dashboard::new("Sales  Q1");
        sales.widgets.push(Widget::new("Orders"));
        let slug = store.create(&sales).unwrap();
        assert_eq!(slug, "sales-q1");
        // The same name again gets another file.
        assert_eq!(store.create(&sales).unwrap(), "sales-q1-2");
        assert_eq!(store.create(&Dashboard::new("")), Err(DashboardError::BadName));
        sales.refresh = "5m".into();
        store.save(&slug, &sales).unwrap();
        assert_eq!(store.load(&slug).unwrap().every(), Every::M5);
        let copy = store.duplicate(&slug, "Sales copy").unwrap();
        let copied = store.load(&copy).unwrap();
        assert_eq!(copied.name, "Sales copy");
        assert_ne!(copied.widgets[0].id, sales.widgets[0].id, "a copy's widgets have ids of their own");
        assert_eq!(store.list().iter().map(Entry::slug).collect::<Vec<_>>(), ["sales-copy", "sales-q1", "sales-q1-2"]);
        store.delete(&slug).unwrap();
        assert_eq!(store.delete(&slug), Err(DashboardError::Missing));
        assert_eq!(store.load("../escape"), Err(DashboardError::BadName));
        assert_eq!(store.load(".hidden"), Err(DashboardError::BadName));
    }

    #[test]
    fn the_general_store_lives_beside_the_saved_scripts() {
        let store = Store::general(Path::new("/data/tablex"));
        assert_eq!(store.dir(), Path::new("/data/tablex/Projects/General/Dashboards"));
        assert_eq!(Store::of_project(Path::new("/work/team")).dir(), Path::new("/work/team/dashboards"));
    }

    #[test]
    fn a_dashboard_with_too_many_widgets_is_refused() {
        let mut text = String::new();
        for _ in 0..=MAX_WIDGETS {
            text.push_str("[[widget]]\n");
        }
        assert!(matches!(Dashboard::parse(&text), Err(DashboardError::Unreadable(_))));
    }
}
