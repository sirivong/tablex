//! The typed application settings (`<config dir>/tablex/settings.json`).
//!
//! `Settings` is plain data: sections as structs, `#[serde(default)]`
//! everywhere, unknown fields ignored. The rest of the app reads it through the
//! cheap `Arc<Settings>` snapshot on `AppRoot`; nothing here touches the disk
//! except [`store`]. [`registry`] describes every setting once (title, kind,
//! default, getter / setter) and drives the Settings page, its search and the
//! reset buttons.

pub mod connection;
pub mod registry;
pub mod store;

use crate::sidebar_preferences::{ConnectionSort, TabGroupBy};
use engine_ai::Effort;
use engine_connect::profile::{AgentLevel, ApprovalLevel, ApprovalRoute};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Schema version written by this build. Bump it together with a new
/// migration in [`store`].
pub const SCHEMA_VERSION: u32 = 7;

/// A closed set of named values a setting can take (`Select` options).
pub trait Choice: Copy + PartialEq + 'static {
    /// `(stored id, label)` in display order. Ids equal the serde names.
    const OPTIONS: &'static [(&'static str, &'static str)];
    fn id(self) -> &'static str;
    fn from_id(id: &str) -> Option<Self>;
}

macro_rules! impl_choice {
    ($name:ident { $($variant:ident => ($id:literal, $label:literal)),+ $(,)? }) => {
        impl Choice for $name {
            const OPTIONS: &'static [(&'static str, &'static str)] = &[$(($id, $label)),+];
            fn id(self) -> &'static str {
                match self { $(Self::$variant => $id),+ }
            }
            fn from_id(id: &str) -> Option<Self> {
                match id { $($id => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

macro_rules! choice_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => ($id:literal, $label:literal)),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),+ }
        impl_choice!($name { $($variant => ($id, $label)),+ });
    };
}

impl_choice!(ConnectionSort {
    Manual => ("manual", "Manual"),
    Ascending => ("ascending", "Name A-Z"),
    Descending => ("descending", "Name Z-A"),
});

impl_choice!(TabGroupBy {
    None => ("none", "Do not group"),
    Connection => ("connection", "Connection"),
    Database => ("database", "Database"),
});

choice_enum!(
    /// What the editor's Run executes.
    RunScope {
        Current => ("current", "Current statement"),
        Selection => ("selection", "Selection (else everything)"),
        All => ("all", "Whole script"),
    }
);

choice_enum!(
    /// Where a query tab shows its results beside the editor (a tab can also move them to a tab
    /// or a window of their own).
    ResultsPosition {
        Below => ("below", "Below the editor"),
        Right => ("right", "Right of the editor"),
    }
);

choice_enum!(
    /// Where the Error Log opens: the bottom or the right side of the main area, a tab of its own,
    /// a floating panel or a window of its own. The Error Log header's position button changes it as
    /// well. In the file it is two keys (see [`Appearance::error_log`]).
    ErrorLogPlace {
        Bottom => ("bottom", "Bottom"),
        Right => ("right", "Right"),
        Tab => ("tab", "In a tab of its own"),
        Popup => ("popup", "Popup"),
        Window => ("window", "In a window of its own"),
    }
);

choice_enum!(
    /// The places of the Error Log that are part of the main window: the value of
    /// `appearance.error_log_place`, the only ones releases before the floating places read.
    ErrorLogDock {
        Bottom => ("bottom", "Bottom"),
        Right => ("right", "Right"),
        Tab => ("tab", "In a tab of its own"),
    }
);

choice_enum!(
    /// Where the Query History tab shows the selected entry: beside the list (right), under it
    /// (bottom), as a floating panel or in a window of its own. The pane's position button changes it.
    HistoryDetailPlace {
        Right => ("right", "Right"),
        Bottom => ("bottom", "Bottom"),
        Popup => ("popup", "Popup"),
        Window => ("window", "In a window of its own"),
    }
);

choice_enum!(
    /// The places of the Error Log that float: the value of `appearance.error_log_float`.
    ErrorLogFloat {
        Popup => ("popup", "Popup"),
        Window => ("window", "In a window of its own"),
    }
);

choice_enum!(
    /// What a script run does when a statement fails.
    OnScriptError {
        Stop => ("stop", "Stop at the failing statement"),
        Continue => ("continue", "Run the remaining statements"),
    }
);

choice_enum!(
    /// The case Format SQL gives keywords. `Keep` leaves them as typed.
    KeywordCase {
        Upper => ("upper", "UPPER CASE"),
        Lower => ("lower", "lower case"),
        Keep => ("keep", "As typed"),
    }
);

choice_enum!(
    /// Which formatter Format SQL runs.
    FormatterChoice {
        BuiltIn => ("built_in", "Built-in"),
        Sqruff => ("sqruff", "SQL Formatter (sqruff)"),
        External => ("external", "External command"),
    }
);

choice_enum!(
    /// The Vim mode an editor starts in when it opens or Vim is switched on.
    VimDefaultMode {
        Normal => ("normal", "Normal"),
        Insert => ("insert", "Insert"),
    }
);

choice_enum!(
    /// When Vim's register and the system clipboard are the same: Always (every delete, change and
    /// yank writes it, `p` reads it), on a yank only, or never.
    VimClipboard {
        Always => ("always", "Always"),
        OnYank => ("on_yank", "On yank"),
        Never => ("never", "Never"),
    }
);

choice_enum!(
    /// How boolean cells are drawn.
    BooleanDisplay {
        Text => ("text", "Text"),
        Checkbox => ("checkbox", "Checkbox"),
    }
);

choice_enum!(
    /// Date-time cell format.
    DateTimeFormat {
        Source => ("source", "As returned by the database"),
        Iso => ("iso", "YYYY-MM-DD HH:MM:SS"),
        IsoMillis => ("iso_millis", "YYYY-MM-DD HH:MM:SS.mmm"),
    }
);

choice_enum!(
    /// The date-time patterns of the page: [`DateTimeFormat`] and one more. In the file the extra
    /// one is a key of its own (`datetime_offset`, see [`Results::datetime_pattern`]), so a release
    /// that does not know it still reads `datetime_format` (a value it lacks would make it set the
    /// whole file aside).
    DateTimePattern {
        Source => ("source", "As returned by the database"),
        Iso => ("iso", "YYYY-MM-DD HH:MM:SS"),
        IsoMillis => ("iso_millis", "YYYY-MM-DD HH:MM:SS.mmm"),
        WithOffset => ("with_offset", "YYYY-MM-DD HH:MM:SS with offset"),
    }
);

choice_enum!(
    /// Text form of binary cells.
    BinaryDisplay {
        Hex => ("hex", "Hexadecimal"),
        Base64 => ("base64", "Base64"),
    }
);

choice_enum!(
    /// Default extended-JSON flavour of MongoDB documents.
    MongoJsonMode {
        Relaxed => ("relaxed", "Relaxed"),
        Canonical => ("canonical", "Canonical"),
    }
);

choice_enum!(
    /// Format of a plain copy (matches the grid's copy-format names).
    CopyDefault {
        Smart => ("smart", "Smart"),
        Raw => ("raw", "Raw values"),
        Tsv => ("tsv", "TSV"),
        TsvWithHeaders => ("tsv_with_headers", "TSV with headers"),
        Csv => ("csv", "CSV"),
        CsvWithHeaders => ("csv_with_headers", "CSV with headers"),
        Json => ("json", "JSON"),
        Markdown => ("markdown", "Markdown"),
    }
);

impl_choice!(Effort {
    Low => ("low", "Low"),
    Medium => ("medium", "Medium"),
    High => ("high", "High"),
    XHigh => ("xhigh", "Extra high"),
    Max => ("max", "Max"),
});

/// The levels a global default can take: all of them, up to Read and write (which applies to every
/// connection that is not of a production type and sets no level itself).
impl Choice for AgentLevel {
    const OPTIONS: &'static [(&'static str, &'static str)] = &[
        (AgentLevel::Off.id(), AgentLevel::Off.label()),
        (AgentLevel::Schema.id(), AgentLevel::Schema.label()),
        (AgentLevel::Read.id(), AgentLevel::Read.label()),
        (AgentLevel::ReadWrite.id(), AgentLevel::ReadWrite.label()),
    ];
    fn id(self) -> &'static str {
        AgentLevel::id(self)
    }
    fn from_id(id: &str) -> Option<Self> {
        AgentLevel::from_id(id)
    }
}

/// The levels the global "Ask before agent changes" takes: every change, schema changes and dangerous
/// ones, or only dangerous ones (the default). `never` is for a connection type, a folder or a
/// connection, never for everything.
impl Choice for ApprovalLevel {
    const OPTIONS: &'static [(&'static str, &'static str)] = &[
        (ApprovalLevel::Every.id(), "Every change"),
        (ApprovalLevel::SchemaAndDangerous.id(), "Schema changes and dangerous ones"),
        (ApprovalLevel::Dangerous.id(), "Dangerous changes only"),
    ];
    fn id(self) -> &'static str {
        ApprovalLevel::id(self)
    }
    fn from_id(id: &str) -> Option<Self> {
        ApprovalLevel::from_id(id).filter(|level| *level != ApprovalLevel::Never)
    }
}

/// "Ask for agent approvals in": where `tablex-mcp` puts a question (see [`ApprovalRoute`]).
impl Choice for ApprovalRoute {
    const OPTIONS: &'static [(&'static str, &'static str)] = &[
        (ApprovalRoute::ClientThenApp.id(), "Client, then app"),
        (ApprovalRoute::AppOnly.id(), "Only the app"),
        (ApprovalRoute::ClientOnly.id(), "Only the client"),
    ];
    fn id(self) -> &'static str {
        ApprovalRoute::id(self)
    }
    fn from_id(id: &str) -> Option<Self> {
        ApprovalRoute::from_id(id)
    }
}

/// "Longest wait for an approval": how long `tablex-mcp` keeps a question about a change open
/// before it takes it back. The file holds the minutes (`ai.approval_wait_minutes`, `0` for no
/// limit); see [`AiSettings::approval_wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalWait {
    Five,
    Ten,
    Fifteen,
    Thirty,
    NoLimit,
}

impl_choice!(ApprovalWait {
    Five => ("5", "5 minutes"),
    Ten => ("10", "10 minutes"),
    Fifteen => ("15", "15 minutes"),
    Thirty => ("30", "30 minutes"),
    NoLimit => ("none", "No limit"),
});

impl ApprovalWait {
    fn minutes(self) -> u32 {
        match self {
            Self::Five => 5,
            Self::Ten => 10,
            Self::Fifteen => 15,
            Self::Thirty => 30,
            Self::NoLimit => 0,
        }
    }
}

/// Who answers the assistant's questions. The API key (account = the id), the model and the
/// address are kept for each one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AiProvider {
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible,
    #[serde(rename = "ollama")]
    Ollama,
}

impl_choice!(AiProvider {
    Anthropic => ("anthropic", "Anthropic"),
    OpenAi => ("openai", "OpenAI"),
    OpenAiCompatible => ("openai_compatible", "OpenAI-compatible"),
    Ollama => ("ollama", "Ollama"),
});

impl AiProvider {
    pub const ALL: [Self; 4] = [
        Self::Anthropic,
        Self::OpenAi,
        Self::OpenAiCompatible,
        Self::Ollama,
    ];

    /// The name the Settings select and the assistant panel show.
    pub fn label(self) -> &'static str {
        Self::OPTIONS
            .iter()
            .find(|(id, _)| *id == self.id())
            .map_or("", |(_, label)| *label)
    }

    /// The flavor of the OpenAI wire this provider speaks; `None` for Anthropic's own API.
    pub fn flavor(self) -> Option<engine_ai::Flavor> {
        match self {
            Self::Anthropic => None,
            Self::OpenAi => Some(engine_ai::Flavor::OpenAi),
            Self::OpenAiCompatible => Some(engine_ai::Flavor::Compatible),
            Self::Ollama => Some(engine_ai::Flavor::Ollama),
        }
    }

    /// Whether the assistant cannot start without a saved API key (the engine's rule per flavor).
    pub fn requires_key(self) -> bool {
        self.flavor().is_none_or(engine_ai::Flavor::requires_key)
    }

    /// The model a new setup starts with; only Anthropic has one, the others ask to choose.
    pub fn default_model(self) -> &'static str {
        match self {
            Self::Anthropic => engine_ai::DEFAULT_MODEL,
            _ => "",
        }
    }

    /// The address a new setup starts with; empty for a compatible server, which can be anywhere.
    pub fn default_base_url(self) -> &'static str {
        match self.flavor() {
            None => crate::ai::DEFAULT_BASE_URL,
            Some(flavor) => flavor.default_base_url().unwrap_or_default(),
        }
    }
}

choice_enum!(
    /// What double-clicking a table or view in the navigator opens.
    TableOpenAction {
        Data => ("data", "Open data"),
        Properties => ("properties", "Open properties"),
        Diagram => ("diagram", "Open diagram"),
    }
);

choice_enum!(
    /// What double-clicking a connection in the navigator does.
    ConnectionDoubleClick {
        Expand => ("expand", "Expand or collapse"),
        Connect => ("connect", "Connect or disconnect"),
        NewQuery => ("new_query", "Open a new SQL editor"),
    }
);

choice_enum!(
    /// Which tabs come back after a restart.
    RestoreTabs {
        All => ("all", "All tabs"),
        Pinned => ("pinned", "Pinned tabs only"),
        None => ("none", "None"),
    }
);

choice_enum!(
    /// The color theme; `System` follows the OS appearance live.
    ThemeChoice {
        Dark => ("dark", "Dark"),
        Light => ("light", "Light"),
        System => ("system", "System (follow the OS)"),
    }
);

choice_enum!(
    /// The interface language; `System` follows the OS preferred language (Vietnamese, Simplified Chinese or English).
    LanguageChoice {
        System => ("system", "System (follow the OS)"),
        En => ("en", "English"),
        Vi => ("vi", "Tiếng Việt"),
        Zh => ("zh", "简体中文 (Beta)"),
    }
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    /// Dark, Light, or follow the OS.
    pub theme: ThemeChoice,
    /// Interface language (a file without it follows the OS).
    pub language: LanguageChoice,
    /// Whole-UI zoom factor (needs the layout to stop using fixed pixels).
    pub ui_scale: f32,
    /// Interface font family; empty = the system UI font.
    pub interface_font: String,
    /// Result grid font family; empty = the interface font.
    pub grid_font: String,
    pub grid_font_size: f32,
    /// Editor font family; empty = the platform monospace font.
    pub editor_font: String,
    pub editor_font_size: f32,
    /// Default "Group tabs by" of the tab bar.
    pub tab_group_by: TabGroupBy,
    /// Default "Show tabs in a second row".
    pub tab_rows: bool,
    /// "Shorten tab titles": drop the `@database` suffix.
    pub compact_tab_titles: bool,
    /// Debug metric in the status bar; on by default only in debug builds.
    pub show_fps: bool,
    /// Where the docked Error Log opens (the status bar icon and its shortcut); with a floating
    /// place picked (`error_log_float`), where it goes back to.
    pub error_log_place: ErrorLogDock,
    /// A floating place picked for the Error Log (popup, window). A separate key, so a release
    /// that only knows the docked places still reads `error_log_place` (a value it does not know
    /// would make it set the whole file aside); it shows the docked place then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_log_float: Option<ErrorLogFloat>,
    /// Where the Query History tab shows the selected entry; absent for the default (right). A key
    /// of its own that no earlier release has: they skip it, and never read a value they lack.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_detail_place: Option<HistoryDetailPlace>,
}

impl Appearance {
    /// Where the Query History tab shows the selected entry.
    pub fn history_detail(&self) -> HistoryDetailPlace {
        self.history_detail_place.unwrap_or(HistoryDetailPlace::Right)
    }

    /// Where the Error Log opens.
    pub fn error_log(&self) -> ErrorLogPlace {
        match self.error_log_float {
            Some(ErrorLogFloat::Popup) => ErrorLogPlace::Popup,
            Some(ErrorLogFloat::Window) => ErrorLogPlace::Window,
            None => self.error_log_docked(),
        }
    }

    /// The docked place: where the Error Log opens, or goes back to from a floating place.
    pub fn error_log_docked(&self) -> ErrorLogPlace {
        match self.error_log_place {
            ErrorLogDock::Bottom => ErrorLogPlace::Bottom,
            ErrorLogDock::Right => ErrorLogPlace::Right,
            ErrorLogDock::Tab => ErrorLogPlace::Tab,
        }
    }

    /// A floating place leaves the docked one as it is.
    pub fn set_error_log(&mut self, place: ErrorLogPlace) {
        self.error_log_float = match place {
            ErrorLogPlace::Popup => Some(ErrorLogFloat::Popup),
            ErrorLogPlace::Window => Some(ErrorLogFloat::Window),
            ErrorLogPlace::Bottom | ErrorLogPlace::Right | ErrorLogPlace::Tab => None,
        };
        match place {
            ErrorLogPlace::Bottom => self.error_log_place = ErrorLogDock::Bottom,
            ErrorLogPlace::Right => self.error_log_place = ErrorLogDock::Right,
            ErrorLogPlace::Tab => self.error_log_place = ErrorLogDock::Tab,
            ErrorLogPlace::Popup | ErrorLogPlace::Window => {}
        }
    }
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::Dark,
            language: LanguageChoice::System,
            ui_scale: 1.0,
            interface_font: String::new(),
            grid_font: String::new(),
            grid_font_size: 12.0,
            editor_font: String::new(),
            editor_font_size: 13.0,
            tab_group_by: TabGroupBy::None,
            tab_rows: false,
            compact_tab_titles: false,
            show_fps: cfg!(any(debug_assertions, feature = "perf-diagnostics")),
            error_log_place: ErrorLogDock::Bottom,
            error_log_float: None,
            history_detail_place: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorSettings {
    pub line_numbers: bool,
    pub soft_wrap: bool,
    pub tab_size: u32,
    /// Auto-close brackets and quotes.
    pub auto_close: bool,
    /// Underline the tables and columns of the statement under the caret that the cached schema does not have.
    pub live_diagnostics: bool,
    /// A Space typed after a keyword recases it (to [`Self::format_keyword_case`]).
    pub recase_keywords_on_space: bool,
    /// Basic Vim keys in the query editors; a tab's own switch overrides it for that tab.
    pub vim_mode: bool,
    /// Vim: the mode an editor starts in.
    pub vim_default_mode: VimDefaultMode,
    /// Vim: how the register and the system clipboard are tied.
    pub vim_clipboard: VimClipboard,
    /// Vim: two keys typed in Insert mode that leave it (`jk`); empty = none.
    pub vim_escape_sequence: String,
    /// Vim: milliseconds the second key of the escape sequence may take.
    pub vim_escape_timeout: u32,
    /// Vim: milliseconds a yanked text stays highlighted; 0 = not at all.
    pub vim_highlight_yank: u32,
    /// Vim: whether it takes the Ctrl chords (Ctrl-R, Ctrl-D, Ctrl-U, Ctrl-[).
    pub vim_ctrl_keys: bool,
    /// Vim: a search ignores the case of letters.
    pub vim_ignore_case: bool,
    /// Vim: with ignore case, a search with a capital letter is case sensitive again.
    pub vim_smart_case: bool,
    pub autocomplete_auto_trigger: bool,
    pub autocomplete_insert_space: bool,
    pub autocomplete_max_items: u32,
    pub highlight_current_statement: bool,
    pub run_scope: RunScope,
    /// Where a query tab's results sit beside its editor, until the tab picks another place.
    pub results_position: ResultsPosition,
    /// A script of several statements: what a failing statement does to the rest.
    pub on_script_error: OnScriptError,
    /// Ask for the value of `:name` / `${name}` parameters before running.
    pub parameters: bool,
    /// Result tabs a script run keeps; statements past it still run and appear in Statistics.
    pub max_result_tabs: u32,
    /// Global switch on top of the driver's own confirmation of dangerous
    /// statements: off runs them without asking.
    pub confirm_dangerous: bool,
    /// A confirmation of an `UPDATE` / `DELETE` also reads how many rows it will change (and the
    /// first few of them) before the user answers.
    pub preview_affected_rows: bool,
    pub confirm_unsaved_close: bool,
    /// Format SQL: the case of keywords.
    pub format_keyword_case: KeywordCase,
    /// Format SQL: spaces per indent level; 0 follows [`Self::tab_size`].
    pub format_indent: u32,
    /// Format SQL: blank lines after a statement's `;`.
    pub format_lines_between_statements: u32,
    /// Format SQL: the formatter. The built-in one is the default; the others run as separate
    /// processes.
    pub formatter: FormatterChoice,
    /// Format SQL, external command: the program (a name looked up on PATH, or a full path).
    pub format_external_program: String,
    /// Format SQL, external command: its arguments, split on blanks (quote an argument with
    /// spaces); `{dialect}` and `{language}` stand for the connection's dialect.
    pub format_external_args: String,
    /// Format SQL, external command: the exit codes that count as success, separated by commas
    /// (`0,1` for a linter that exits 1 when it left something unfixed).
    pub format_external_exit_codes: String,
    /// Format SQL: seconds a tool or external command may take before it is stopped.
    pub format_timeout: u32,
}

impl EditorSettings {
    /// What Format SQL does with these settings. `context` is what only the open tab knows.
    pub fn sql_formatter(&self, context: crate::sql_format::FormatContext) -> crate::sql_format::SqlFormatter {
        use crate::sql_format::{BuiltInOptions, ExternalOptions, SqlFormatter, ToolOptions};
        let indent = if self.format_indent == 0 { self.tab_size } else { self.format_indent };
        let indent = indent.clamp(1, 16) as u8;
        let timeout = std::time::Duration::from_secs(u64::from(self.format_timeout.clamp(1, 600)));
        match self.formatter {
            FormatterChoice::BuiltIn => SqlFormatter::BuiltIn(BuiltInOptions {
                keyword_case: self.format_keyword_case,
                indent,
                lines_between_statements: self.format_lines_between_statements.min(5) as u8,
            }),
            FormatterChoice::Sqruff => SqlFormatter::Tool(ToolOptions {
                context,
                keyword_case: self.format_keyword_case,
                indent,
                timeout,
            }),
            FormatterChoice::External => SqlFormatter::External(ExternalOptions {
                context,
                program: self.format_external_program.trim().to_owned(),
                args: self.format_external_args.clone(),
                exit_codes: self.format_external_exit_codes.clone(),
                timeout,
            }),
        }
    }
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            line_numbers: true,
            soft_wrap: false,
            tab_size: 2,
            auto_close: true,
            live_diagnostics: true,
            recase_keywords_on_space: false,
            vim_mode: false,
            vim_default_mode: VimDefaultMode::Normal,
            vim_clipboard: VimClipboard::OnYank,
            vim_escape_sequence: String::new(),
            vim_escape_timeout: 300,
            vim_highlight_yank: 200,
            vim_ctrl_keys: true,
            vim_ignore_case: true,
            vim_smart_case: true,
            autocomplete_auto_trigger: true,
            autocomplete_insert_space: false,
            autocomplete_max_items: 50,
            highlight_current_statement: false,
            // Run / Ctrl+Enter runs the statement at the cursor (or the selection); Run Script
            // (Option+X) runs everything.
            run_scope: RunScope::Current,
            results_position: ResultsPosition::Below,
            on_script_error: OnScriptError::Stop,
            parameters: true,
            max_result_tabs: 20,
            confirm_dangerous: true,
            preview_affected_rows: true,
            confirm_unsaved_close: false,
            format_keyword_case: KeywordCase::Upper,
            format_indent: 0,
            format_lines_between_statements: 1,
            formatter: FormatterChoice::BuiltIn,
            format_external_program: String::new(),
            format_external_args: String::new(),
            format_external_exit_codes: "0".into(),
            format_timeout: 10,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportDefaults {
    pub delimiter: String,
    pub header: bool,
    pub null_text: String,
    /// Target folder; empty = the platform downloads folder.
    pub folder: String,
    /// An XLSX export gets a second sheet with the SQL that made the result.
    pub xlsx_sql_sheet: bool,
    /// An XLSX export writes the columns' comments as its header row (the name where a column has none).
    pub xlsx_comment_headers: bool,
}

impl Default for ExportDefaults {
    fn default() -> Self {
        Self {
            delimiter: ",".into(),
            header: true,
            null_text: String::new(),
            folder: String::new(),
            xlsx_sql_sheet: false,
            xlsx_comment_headers: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Results {
    /// Rows per page of a new tab.
    pub page_size: u32,
    pub null_text: String,
    pub right_align_numbers: bool,
    pub show_row_numbers: bool,
    /// The share of NULLs of the loaded rows beside each column's type in the grid header.
    pub show_null_share: bool,
    pub column_width_default: u32,
    pub column_width_min: u32,
    pub column_width_max: u32,
    /// Size columns from a sample of their values instead of the default.
    pub auto_size_columns: bool,
    pub boolean_display: BooleanDisplay,
    pub datetime_format: DateTimeFormat,
    /// "With offset" is picked: the pattern with the offset. Written only when on, so an earlier
    /// release never meets the key; `datetime_format` then holds `source`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub datetime_offset: bool,
    /// The zone date-times that are instants are shown in: empty (as the database returns them),
    /// `UTC`, `local` or an IANA name (see `time_zone::Zone`).
    pub datetime_zone: String,
    pub binary_display: BinaryDisplay,
    pub binary_preview_max: u32,
    pub mongo_json_mode: MongoJsonMode,
    pub default_copy_format: CopyDefault,
    pub export: ExportDefaults,
    /// Draw OpenStreetMap tiles under a map of geometry in SRID 4326 / 3857. Off: the map never touches the network.
    pub map_osm_tiles: bool,
    /// An Explain plan opens as a Diagram instead of the Tree (the switch of the plan viewer remembers it). Written only
    /// when on, so an earlier release never meets the key; it has no row on the Settings page.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub plan_diagram: bool,
}

impl Results {
    /// The date-time pattern the page shows.
    pub fn datetime_pattern(&self) -> DateTimePattern {
        match (self.datetime_offset, self.datetime_format) {
            (true, _) => DateTimePattern::WithOffset,
            (false, DateTimeFormat::Source) => DateTimePattern::Source,
            (false, DateTimeFormat::Iso) => DateTimePattern::Iso,
            (false, DateTimeFormat::IsoMillis) => DateTimePattern::IsoMillis,
        }
    }

    pub fn set_datetime_pattern(&mut self, pattern: DateTimePattern) {
        self.datetime_offset = pattern == DateTimePattern::WithOffset;
        self.datetime_format = match pattern {
            DateTimePattern::Source | DateTimePattern::WithOffset => DateTimeFormat::Source,
            DateTimePattern::Iso => DateTimeFormat::Iso,
            DateTimePattern::IsoMillis => DateTimeFormat::IsoMillis,
        };
    }
}

impl Default for Results {
    fn default() -> Self {
        Self {
            page_size: crate::query::DEFAULT_OUTPUT_LIMIT as u32,
            null_text: "NULL".into(),
            right_align_numbers: true,
            show_row_numbers: true,
            show_null_share: true,
            column_width_default: 160,
            column_width_min: 60,
            column_width_max: 480,
            auto_size_columns: false,
            boolean_display: BooleanDisplay::Text,
            datetime_format: DateTimeFormat::Source,
            datetime_offset: false,
            datetime_zone: String::new(),
            binary_display: BinaryDisplay::Hex,
            binary_preview_max: 64,
            mongo_json_mode: MongoJsonMode::Relaxed,
            default_copy_format: CopyDefault::Smart,
            export: ExportDefaults::default(),
            map_osm_tiles: false,
            plan_diagram: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuerySettings {
    /// Seconds a query may run; 0 = no limit.
    pub query_timeout_secs: u32,
    /// Seconds to wait for a connection; 0 = the driver default.
    pub connect_timeout_secs: u32,
    /// Idle seconds before an open connection is checked for life; 0 = never checked.
    pub keep_alive_secs: u32,
    /// Backup and restore: the native client tools to run. Empty = look for the tool (PATH, then the
    /// places each operating system installs it).
    pub pg_dump_path: String,
    pub pg_restore_path: String,
    pub mysqldump_path: String,
    pub mariadb_dump_path: String,
    pub mongodump_path: String,
    pub mongorestore_path: String,
    pub gbak_path: String,
    /// Every run is put in the Query History (off: nothing new is recorded; what is there stays).
    pub history_record: bool,
    /// Days a run stays in the Query History; older ones are deleted at start. 0 = forever.
    pub history_keep_days: u32,
}

impl Default for QuerySettings {
    fn default() -> Self {
        Self {
            query_timeout_secs: 0,
            connect_timeout_secs: 0,
            keep_alive_secs: engine_connect::profile::DEFAULT_KEEP_ALIVE_SECS,
            pg_dump_path: String::new(),
            pg_restore_path: String::new(),
            mysqldump_path: String::new(),
            mariadb_dump_path: String::new(),
            mongodump_path: String::new(),
            mongorestore_path: String::new(),
            gbak_path: String::new(),
            history_record: true,
            history_keep_days: 90,
        }
    }
}

impl QuerySettings {
    /// The tool paths for Backup and Restore.
    pub fn tool_paths(&self) -> crate::backup::tools::ToolPaths {
        crate::backup::tools::ToolPaths {
            pg_dump: self.pg_dump_path.clone(),
            pg_restore: self.pg_restore_path.clone(),
            mysqldump: self.mysqldump_path.clone(),
            mariadb_dump: self.mariadb_dump_path.clone(),
            mongodump: self.mongodump_path.clone(),
            mongorestore: self.mongorestore_path.clone(),
            gbak: self.gbak_path.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Navigation {
    pub connection_sort: ConnectionSort,
    /// Sidebar search also crawls unloaded catalogs ("global search").
    pub global_search: bool,
    pub show_system_objects: bool,
    pub table_double_click: TableOpenAction,
    /// A single click on a table opens it (instead of only selecting it).
    pub single_click_opens: bool,
    pub restore_tabs: RestoreTabs,
    pub open_data_tabs_next_to_active: bool,
    pub navigator_page_size: u32,
    /// What double-clicking a connection does (a single click then only selects it).
    pub connection_double_click: ConnectionDoubleClick,
    /// A connection made from the tree, the palette or a double-click opens its first level.
    pub expand_on_connect: bool,
    /// The tree lists the connections under a section per database type.
    pub group_by_driver: bool,
    /// Which tree nodes are open comes back after a restart (for the connections that reconnect).
    pub restore_tree_state: bool,
    /// Table rows show an estimate of their rows and size (read lazily, one catalog query per folder).
    pub show_table_stats: bool,
    /// Resting the pointer on a connection, table, collection or key of the sidebar shows its details in a card. Off: no card
    /// and no read (Space still opens it).
    #[serde(deserialize_with = "on_unless_false")]
    pub show_hover_details: bool,
    /// PostgreSQL lists the partitions of a partitioned table under it (its Partitions folder) and not among the tables.
    pub partitions_under_table: bool,
}

impl Default for Navigation {
    fn default() -> Self {
        Self {
            connection_sort: ConnectionSort::Manual,
            global_search: false,
            show_system_objects: true,
            table_double_click: TableOpenAction::Data,
            single_click_opens: false,
            restore_tabs: RestoreTabs::All,
            open_data_tabs_next_to_active: false,
            navigator_page_size: 200,
            connection_double_click: ConnectionDoubleClick::Expand,
            expand_on_connect: false,
            group_by_driver: false,
            restore_tree_state: true,
            show_table_stats: false,
            show_hover_details: true,
            partitions_under_table: true,
        }
    }
}

/// A switch that is on unless the file says `false`: a value this build cannot read never costs the file.
fn on_unless_false<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    Ok(serde_json::Value::deserialize(deserializer)?.as_bool().unwrap_or(true))
}

/// What is kept for one provider: its model and its address.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderEntry {
    /// The provider's model id; empty until one is chosen (Anthropic starts with a default).
    pub model: String,
    /// The provider's address; `https://`, or `http://` to this machine only.
    pub base_url: String,
}

impl ProviderEntry {
    fn defaults(provider: AiProvider) -> Self {
        Self {
            model: provider.default_model().to_owned(),
            base_url: provider.default_base_url().to_owned(),
        }
    }
}

/// `ai.providers.<id>`: one entry per provider, so switching never hands one provider's model id or
/// address to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiProviders {
    pub anthropic: ProviderEntry,
    pub openai: ProviderEntry,
    pub openai_compatible: ProviderEntry,
    pub ollama: ProviderEntry,
}

impl Default for AiProviders {
    fn default() -> Self {
        Self {
            anthropic: ProviderEntry::defaults(AiProvider::Anthropic),
            openai: ProviderEntry::defaults(AiProvider::OpenAi),
            openai_compatible: ProviderEntry::defaults(AiProvider::OpenAiCompatible),
            ollama: ProviderEntry::defaults(AiProvider::Ollama),
        }
    }
}

impl AiProviders {
    pub fn entry(&self, provider: AiProvider) -> &ProviderEntry {
        match provider {
            AiProvider::Anthropic => &self.anthropic,
            AiProvider::OpenAi => &self.openai,
            AiProvider::OpenAiCompatible => &self.openai_compatible,
            AiProvider::Ollama => &self.ollama,
        }
    }

    pub fn entry_mut(&mut self, provider: AiProvider) -> &mut ProviderEntry {
        match provider {
            AiProvider::Anthropic => &mut self.anthropic,
            AiProvider::OpenAi => &mut self.openai,
            AiProvider::OpenAiCompatible => &mut self.openai_compatible,
            AiProvider::Ollama => &mut self.ollama,
        }
    }
}

/// The two fields a schema-4 file kept at the top of `ai`; read once, moved under Anthropic by the
/// 4 -> 5 migration, never written.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LegacyAi {
    #[serde(default, skip_serializing)]
    model: Option<String>,
    #[serde(default, skip_serializing)]
    base_url: Option<String>,
}

/// The AI assistant. The API key is **not** here: it lives in the OS credential store
/// (`ai::keys`), never in this file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSettings {
    pub provider: AiProvider,
    /// Model and address of each provider.
    pub providers: AiProviders,
    /// How much the model thinks (`output_config.effort`).
    pub effort: Effort,
    /// Let Anthropic re-run a request its safety checks declined on a fallback model (the other
    /// providers have no such thing).
    pub fallback: bool,
    /// Keep finished conversations as files on this computer (History). They can hold query
    /// results. Off stops writing; it deletes nothing.
    pub keep_conversations: bool,
    /// **Deprecated**, no control in the app. It was the switch "Let MCP clients run changes"; from
    /// schema 7 the access level alone decides (and `ask_every_change` says whether a plain change
    /// is asked about). The app keeps writing `true` so that an older `tablex-mcp` paired with this
    /// app still allows writes on a connection set to Read and write; a new `tablex-mcp` ignores it
    /// in a file of schema 7 or later. A file without the key reads `false` (what the switch's
    /// default was), so the 6 -> 7 migration can tell "was off" from "was on".
    #[serde(default = "switch_was_off")]
    pub mcp_writes: bool,
    /// `ai.skills_off`: the names of the assistant's skills switched off in Settings. A skill
    /// that is not named here is on.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub skills_off: BTreeSet<String>,
    /// "Default agent access": the level of every connection that sets none itself and is not of a
    /// production type, up to `read_write`. Off by default; `tablex-mcp` reads it from this file.
    pub agent_access: AgentLevel,
    /// **Mirror of [`approval_route`](Self::approval_route)** for an older `tablex-mcp`, which knows
    /// only this switch: `true` when the route is the app only. Kept in step by the setter and on load;
    /// an older `tablex-mcp` would still put a card in the app under "only in the MCP client", which asks
    /// more, never less. A file without the key reads off.
    pub approve_in_app_only: bool,
    /// **Mirror of [`agent_changes_level`](Self::agent_changes_level)** for an older `tablex-mcp`,
    /// which knows only this switch: `true` when the global level is `every`. An older `tablex-mcp` ignores
    /// the levels of a connection, its folder and its type, so it asks at least as often as the
    /// user's levels would (never less). A file without the key reads off.
    pub ask_every_change: bool,
    /// `ai.agent_changes`, "Ask before agent changes": the global level (`every`, `schema_and_dangerous`;
    /// `dangerous` is the default and no key). Kept as the file has it, so a value this build does
    /// not know (a newer one's, or a typo) reads as `every` and stays in the file until the user
    /// picks a level. `tablex-mcp` reads it from this file; a file without it has the older toggle
    /// (`ask_every_change`) instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_changes: Option<serde_json::Value>,
    /// `ai.approvals_in`, "Ask for agent approvals in": `app_only` or `client_only` (`client_then_app`
    /// is the default and no key). Kept as the file has it, like [`agent_changes`](Self::agent_changes);
    /// a value this build does not know reads as `app_only`. `tablex-mcp` reads it from this file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approvals_in: Option<serde_json::Value>,
    /// `ai.approval_wait_minutes`, "Longest wait for an approval": the minutes (5, 10, 15 or 30;
    /// `0` for no limit) `tablex-mcp` keeps a question about a change open. Kept as the file has it,
    /// like [`mcp_tools`](Self::mcp_tools): a file without the key means 10 minutes, and a value this
    /// build does not know (a newer one's choice) is read as 10 and stays in the file until the
    /// user picks one. `tablex-mcp` reads it from this file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_wait_minutes: Option<serde_json::Value>,
    /// Set by the 6 -> 7 migration when the old switch was off: the next start tells the user, once,
    /// which connections MCP clients may now ask to change (`app/access_notice`), and clears it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub access_notice_pending: bool,
    /// `ai.mcp_tools`: the tools `tablex-mcp` offers (a list of names; absent offers every tool).
    /// No control in the app: the user edits the file, and the app keeps what it finds there, as it
    /// is (a value that is not a list is kept too: the MCP server reads it as "no tool").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_tools: Option<serde_json::Value>,
    /// `ai.mcp_databases`: connection id or name to the databases agents may use on it. Kept like
    /// [`mcp_tools`](Self::mcp_tools).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_databases: Option<serde_json::Value>,
    #[serde(flatten)]
    legacy: LegacyAi,
}

fn switch_was_off() -> bool {
    false
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            provider: AiProvider::Anthropic,
            providers: AiProviders::default(),
            effort: Effort::Medium,
            fallback: true,
            keep_conversations: true,
            mcp_writes: true,
            skills_off: BTreeSet::new(),
            agent_access: AgentLevel::Off,
            approve_in_app_only: false,
            ask_every_change: false,
            agent_changes: None,
            approvals_in: None,
            approval_wait_minutes: None,
            access_notice_pending: false,
            mcp_tools: None,
            mcp_databases: None,
            legacy: LegacyAi::default(),
        }
    }
}

impl AiSettings {
    /// The global "Ask before agent changes" level as `tablex-mcp` applies it (see
    /// `engine_connect::profile::agent_changes_level`).
    pub fn agent_changes_level(&self) -> ApprovalLevel {
        self.agent_changes
            .as_ref()
            .map_or(ApprovalLevel::Dangerous, engine_connect::profile::agent_changes_level)
    }

    /// The user's choice. `dangerous` is the default: no key, so a file never written to stays as it was.
    pub fn set_agent_changes_level(&mut self, level: ApprovalLevel) {
        self.agent_changes = (level != ApprovalLevel::Dangerous).then(|| level.id().into());
        self.ask_every_change = level == ApprovalLevel::Every;
    }

    /// Where approvals are asked, as `tablex-mcp` applies it.
    pub fn approval_route(&self) -> ApprovalRoute {
        self.approvals_in
            .as_ref()
            .map_or(ApprovalRoute::ClientThenApp, engine_connect::profile::approval_route_of)
    }

    /// The user's choice. Approving only in the app does not trust the client with a plain change
    /// either: while the user has not moved the level off its default it becomes `every` (the user can
    /// lower it after).
    pub fn set_approval_route(&mut self, route: ApprovalRoute) {
        self.approvals_in = (route != ApprovalRoute::ClientThenApp).then(|| route.id().into());
        self.approve_in_app_only = route == ApprovalRoute::AppOnly;
        if route == ApprovalRoute::AppOnly && self.agent_changes.is_none() {
            self.set_agent_changes_level(ApprovalLevel::Every);
        }
    }

    /// [`set_approval_route`](Self::set_approval_route) without moving the level (an agent's change,
    /// which says exactly what it changes).
    pub fn set_approval_route_only(&mut self, route: ApprovalRoute) {
        self.approvals_in = (route != ApprovalRoute::ClientThenApp).then(|| route.id().into());
        self.approve_in_app_only = route == ApprovalRoute::AppOnly;
    }

    /// Brings the two mirrors in step with the values they stand for (after a load).
    pub(super) fn sync_approval_mirrors(&mut self) {
        self.ask_every_change = self.agent_changes_level() == ApprovalLevel::Every;
        self.approve_in_app_only = self.approval_route() == ApprovalRoute::AppOnly;
    }

    /// The limit as the page shows it: what `tablex-mcp` applies (the choice the file has, else 10 minutes).
    pub fn approval_wait(&self) -> ApprovalWait {
        match engine_connect::profile::approval_wait_minutes(self.approval_wait_minutes.as_ref()) {
            None => ApprovalWait::NoLimit,
            Some(5) => ApprovalWait::Five,
            Some(15) => ApprovalWait::Fifteen,
            Some(30) => ApprovalWait::Thirty,
            Some(_) => ApprovalWait::Ten,
        }
    }

    /// The default (10 minutes) is no key at all, like a setting that was never changed.
    pub fn set_approval_wait(&mut self, wait: ApprovalWait) {
        self.approval_wait_minutes = (wait != ApprovalWait::Ten).then(|| wait.minutes().into());
    }

    /// The selected provider's model and address.
    pub fn selected(&self) -> &ProviderEntry {
        self.providers.entry(self.provider)
    }

    pub fn selected_mut(&mut self) -> &mut ProviderEntry {
        self.providers.entry_mut(self.provider)
    }

    /// 4 -> 5: the model and address of a schema-4 file belong to Anthropic, its only provider.
    pub(super) fn adopt_legacy(&mut self) {
        let LegacyAi { model, base_url } = std::mem::take(&mut self.legacy);
        if let Some(model) = model {
            self.providers.anthropic.model = model;
        }
        if let Some(base_url) = base_url {
            self.providers.anthropic.base_url = base_url;
        }
    }

    /// Forgets the old top-level fields of a file that is at the current version already.
    pub(super) fn drop_legacy(&mut self) {
        self.legacy = LegacyAi::default();
    }

    /// Puts back what a hand-edited file made unusable, for each provider: an empty Anthropic
    /// model, an address the API key must not be sent to.
    pub fn normalize(&mut self) {
        for provider in AiProvider::ALL {
            let entry = self.providers.entry_mut(provider);
            if provider == AiProvider::Anthropic && entry.model.trim().is_empty() {
                entry.model = provider.default_model().to_owned();
            }
            if crate::ai::base_url_problem(provider, &entry.base_url).is_some() {
                entry.base_url = provider.default_base_url().to_owned();
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Updates {
    /// Ask GitHub once a day, on launch, whether a newer tablex exists.
    pub check_automatically: bool,
}

impl Default for Updates {
    fn default() -> Self {
        Self { check_automatically: true }
    }
}

/// Settings > Security. The master password itself is not a setting (it is a file next to the app
/// database, see `engine_connect::vault`); only how long it stays unlocked is.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SecuritySettings {
    /// Lock the saved passwords after this many minutes in which no saved secret was used; 0 never.
    pub auto_lock_minutes: u32,
}

impl SecuritySettings {
    /// The choices of the idle lock, in minutes (0 = never).
    pub const AUTO_LOCK_CHOICES: [u32; 5] = [0, 5, 15, 30, 60];

    /// `None` when the idle lock is off.
    pub fn auto_lock(&self) -> Option<std::time::Duration> {
        (self.auto_lock_minutes > 0).then(|| std::time::Duration::from_secs(u64::from(self.auto_lock_minutes) * 60))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub schema_version: u32,
    pub appearance: Appearance,
    pub editor: EditorSettings,
    pub results: Results,
    pub query: QuerySettings,
    pub navigation: Navigation,
    pub ai: AiSettings,
    pub updates: Updates,
    pub security: SecuritySettings,
    /// Development / Test / Production plus the user's own (see [`connection`]).
    pub connection_types: Vec<connection::ConnectionType>,
    /// Keyboard shortcut overrides: action id (`workspace.close_tab`) to its
    /// chords in gpui's keystroke form (`secondary-shift-k`). An absent id
    /// keeps the default chords; an empty list unbinds the action. Ids the app
    /// does not know (a newer or older build wrote them) are kept and ignored.
    pub shortcuts: BTreeMap<String, Vec<String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            appearance: Appearance::default(),
            editor: EditorSettings::default(),
            results: Results::default(),
            query: QuerySettings::default(),
            navigation: Navigation::default(),
            ai: AiSettings::default(),
            updates: Updates::default(),
            security: SecuritySettings::default(),
            connection_types: connection::ConnectionType::builtins(),
            shortcuts: BTreeMap::new(),
        }
    }
}

impl Settings {
    #[cfg(test)]
    /// Query timeout as a `Duration`; `None` when unlimited.
    pub fn query_timeout(&self) -> Option<std::time::Duration> {
        (self.query.query_timeout_secs > 0)
            .then(|| std::time::Duration::from_secs(u64::from(self.query.query_timeout_secs)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip_through_json() {
        let settings = Settings::default();
        let json = serde_json::to_string_pretty(&settings).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, settings);
        assert_eq!(back.schema_version, SCHEMA_VERSION);
    }

    #[test]
    fn modified_values_round_trip() {
        let mut settings = Settings::default();
        settings.results.null_text = "∅".into();
        settings.results.show_null_share = false;
        settings.results.page_size = 1000;
        settings.editor.run_scope = RunScope::Current;
        settings.navigation.restore_tabs = RestoreTabs::Pinned;
        settings.appearance.tab_group_by = TabGroupBy::Database;
        let back: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(back, settings);
    }

    #[test]
    fn missing_and_unknown_fields_fall_back_to_defaults() {
        let json = r#"{
            "schema_version": 1,
            "future_section": {"anything": [1, 2, 3]},
            "results": {"null_text": "-", "mystery": true},
            "editor": {"soft_wrap": true}
        }"#;
        let settings: Settings = serde_json::from_str(json).unwrap();
        assert_eq!(settings.results.null_text, "-");
        assert!(settings.results.show_null_share, "a file from before the setting has it on");
        assert!(settings.editor.soft_wrap);
        // Everything not mentioned keeps its default.
        assert_eq!(settings.results.page_size, Results::default().page_size);
        assert_eq!(settings.editor.tab_size, EditorSettings::default().tab_size);
        assert_eq!(settings.navigation, Navigation::default());
        let empty: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, Settings::default());
    }

    fn assert_serde_names_match<C: Choice + Serialize + std::fmt::Debug>() {
        for (id, _) in C::OPTIONS {
            let value = C::from_id(id).unwrap_or_else(|| panic!("{id} has no variant"));
            assert_eq!(value.id(), *id);
            assert_eq!(serde_json::to_value(value).unwrap(), serde_json::json!(id));
        }
        assert!(C::from_id("no-such-option").is_none());
    }

    #[test]
    fn choice_ids_match_their_serde_names() {
        assert_serde_names_match::<ConnectionSort>();
        assert_serde_names_match::<AgentLevel>();
        assert_serde_names_match::<TabGroupBy>();
        assert_serde_names_match::<RunScope>();
        assert_serde_names_match::<OnScriptError>();
        assert_serde_names_match::<ResultsPosition>();
        assert_serde_names_match::<ErrorLogPlace>();
        assert_serde_names_match::<ErrorLogDock>();
        assert_serde_names_match::<ErrorLogFloat>();
        assert_serde_names_match::<HistoryDetailPlace>();
        assert_serde_names_match::<KeywordCase>();
        assert_serde_names_match::<FormatterChoice>();
        assert_serde_names_match::<VimDefaultMode>();
        assert_serde_names_match::<VimClipboard>();
        assert_serde_names_match::<BooleanDisplay>();
        assert_serde_names_match::<DateTimeFormat>();
        assert_serde_names_match::<DateTimePattern>();
        assert_serde_names_match::<BinaryDisplay>();
        assert_serde_names_match::<MongoJsonMode>();
        assert_serde_names_match::<CopyDefault>();
        assert_serde_names_match::<TableOpenAction>();
        assert_serde_names_match::<RestoreTabs>();
        assert_serde_names_match::<ConnectionDoubleClick>();
        assert_serde_names_match::<Effort>();
        assert_serde_names_match::<AiProvider>();
    }

    #[test]
    fn the_ai_section_defaults_and_round_trips_without_a_key() {
        let defaults = AiSettings::default();
        assert_eq!(defaults.provider, AiProvider::Anthropic);
        assert_eq!(defaults.selected().model, "claude-opus-5-5");
        assert_eq!(defaults.effort, Effort::Medium);
        assert!(defaults.fallback);
        assert_eq!(defaults.selected().base_url, "https://api.anthropic.com");
        // The new providers start with their address and no model; a compatible server has neither.
        let providers = &defaults.providers;
        assert_eq!(providers.openai.base_url, "https://api.openai.com/v1");
        assert_eq!(providers.ollama.base_url, "http://localhost:11434/v1");
        assert_eq!(providers.openai_compatible, ProviderEntry::default());
        assert!([&providers.openai, &providers.ollama]
            .iter()
            .all(|entry| entry.model.is_empty()));
        let mut settings = Settings::default();
        settings.ai.effort = Effort::XHigh;
        settings.ai.fallback = false;
        settings.ai.provider = AiProvider::Ollama;
        settings.ai.selected_mut().model = "qwen3:8b".into();
        settings.ai.providers.anthropic.model = "claude-haiku-5-5".into();
        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains(r#""effort":"xhigh""#), "{json}");
        assert!(json.contains(r#""provider":"ollama""#), "{json}");
        assert!(!json.to_lowercase().contains("api_key") && !json.contains("sk-"));
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.ai, settings.ai);
        assert_eq!(back, settings);
    }

    #[test]
    fn model_and_address_are_kept_per_provider() {
        let mut ai = AiSettings::default();
        ai.selected_mut().model = "claude-haiku-5-5".into();
        ai.provider = AiProvider::OpenAi;
        assert_eq!(
            ai.selected().model,
            "",
            "OpenAI does not inherit Anthropic's model"
        );
        assert_eq!(ai.selected().base_url, "https://api.openai.com/v1");
        ai.selected_mut().model = "gpt-x".into();
        ai.provider = AiProvider::Anthropic;
        assert_eq!(ai.selected().model, "claude-haiku-5-5");
        for provider in AiProvider::ALL {
            ai.provider = provider;
            assert_eq!(ai.selected(), ai.providers.entry(provider));
        }
    }

    #[test]
    fn the_key_rule_follows_the_engine_flavor() {
        assert!(AiProvider::Anthropic.requires_key());
        assert!(AiProvider::OpenAi.requires_key());
        assert!(!AiProvider::OpenAiCompatible.requires_key());
        assert!(!AiProvider::Ollama.requires_key());
        for provider in AiProvider::ALL {
            if let Some(flavor) = provider.flavor() {
                assert_eq!(provider.requires_key(), flavor.requires_key());
                assert_eq!(
                    Some(provider.default_base_url()).filter(|url| !url.is_empty()),
                    flavor.default_base_url()
                );
            }
        }
    }

    #[test]
    fn a_hand_edited_ai_section_is_repaired_on_load() {
        let mut ai = AiSettings::default();
        ai.providers.anthropic.model = "  ".into();
        ai.providers.anthropic.base_url = "http://api.example.com".into();
        ai.providers.openai.base_url = "ftp://example.com".into();
        ai.providers.openai_compatible.base_url = "http://api.example.com".into();
        ai.providers.ollama.base_url = String::new();
        ai.normalize();
        assert_eq!(ai, AiSettings::default());
        let mut local = AiSettings::default();
        local.providers.anthropic.base_url = "http://localhost:8080".into();
        local.providers.openai_compatible.base_url = "http://127.0.0.1:1234/v1".into();
        local.providers.openai.model = "gpt-x".into();
        local.normalize();
        assert_eq!(local.providers.anthropic.base_url, "http://localhost:8080");
        assert_eq!(
            local.providers.openai_compatible.base_url,
            "http://127.0.0.1:1234/v1"
        );
        assert_eq!(local.providers.openai.model, "gpt-x");
        // Only Anthropic has a model to fall back to; the others are left for the user to choose.
        local.providers.openai.model = " ".into();
        local.normalize();
        assert_eq!(local.providers.openai.model, " ");
    }

    #[test]
    fn the_update_check_is_on_by_default_and_the_choice_is_kept() {
        let mut settings = Settings::default();
        assert!(settings.updates.check_automatically);
        // A file written before the setting existed keeps the default.
        let old: Settings = serde_json::from_str(r#"{"editor": {"soft_wrap": true}}"#).unwrap();
        assert!(old.updates.check_automatically);
        settings.updates.check_automatically = false;
        let back: Settings = serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert!(!back.updates.check_automatically);
    }

    #[test]
    fn timeouts_zero_means_none() {
        let mut settings = Settings::default();
        assert_eq!(settings.query_timeout(), None);
        settings.query.query_timeout_secs = 30;
        assert_eq!(
            settings.query_timeout(),
            Some(std::time::Duration::from_secs(30))
        );
    }
}
