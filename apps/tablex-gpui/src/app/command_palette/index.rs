//! Pure palette index: flat, pre-folded entries grouped into segments.
//!
//! Every searchable string is folded (lower-cased, one char in -> one char
//! out) once when the segment is built, together with two cheap pre-filters:
//! a word-start bitset for word-prefix / initials matching and a character
//! bloom mask that lets the ranker reject most entries with one AND. Nothing
//! here touches gpui, so the whole module is unit-testable and benchmarkable.

use super::super::tab_bar::TabIcon;
use super::commands::StaticAction;
use crate::navigator::NavigatorNodeId;
use std::path::PathBuf;

/// What an entry is; drives the icon, the badge, the result section and the
/// tie-break bias between otherwise equal matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Kind {
    Tab,
    Action,
    Connection,
    Script,
    Pipeline,
    Database,
    Schema,
    Table,
    View,
    Collection,
    /// A function or procedure ("Go to object" only).
    Routine,
    /// A NATS stream, Key-Value bucket or Object store.
    Nats,
}

impl Kind {
    /// Short badge shown at the right end of a row.
    #[cfg(test)]
    pub(super) fn badge(self) -> &'static str {
        match self {
            Self::Tab => "Tab",
            Self::Action => "Action",
            Self::Connection => "Connection",
            Self::Script => "Script",
            Self::Pipeline => "Pipeline",
            Self::Database => "Database",
            Self::Schema => "Schema",
            Self::Table => "Table",
            Self::View => "View",
            Self::Collection => "Collection",
            Self::Routine => "Routine",
            Self::Nats => "NATS",
        }
    }

    /// `badge` in the interface language (what a row shows; `badge` is the stable name).
    pub(super) fn badge_text(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::Tab => t!("command_palette.badge_tab"),
            Self::Action => t!("command_palette.badge_action"),
            Self::Connection => t!("command_palette.badge_connection"),
            Self::Script => t!("command_palette.badge_script"),
            Self::Pipeline => t!("command_palette.badge_pipeline"),
            Self::Database => t!("command_palette.badge_database"),
            Self::Schema => t!("command_palette.badge_schema"),
            Self::Table => t!("command_palette.badge_table"),
            Self::View => t!("command_palette.badge_view"),
            Self::Collection => t!("command_palette.badge_collection"),
            Self::Routine => t!("command_palette.badge_routine"),
            Self::Nats => "NATS".into(),
        }
    }

    /// Section heading of the results list.
    pub(super) fn section(self) -> &'static str {
        match self {
            Self::Tab => "Open Tabs",
            Self::Action => "Actions",
            Self::Connection => "Connections",
            Self::Script => "Saved Scripts",
            Self::Pipeline => "Saved Pipelines",
            Self::Database => "Databases",
            Self::Schema => "Schemas",
            Self::Table => "Tables",
            Self::View => "Views",
            Self::Collection => "Collections",
            Self::Routine => "Routines",
            Self::Nats => "NATS",
        }
    }

    /// Tie-break only (always below one tier step): at equal match quality,
    /// what is already open or one keystroke away wins over catalog objects.
    pub(super) fn bias(self) -> i32 {
        match self {
            Self::Tab => 6,
            Self::Action => 5,
            Self::Connection => 4,
            Self::Script | Self::Pipeline => 3,
            Self::Database | Self::Schema => 2,
            Self::Table | Self::View | Self::Collection | Self::Routine | Self::Nats => 0,
        }
    }
}

/// Owned, index-independent description of what activating an entry does, so
/// "Recent" survives index rebuilds. Resolved against live `AppRoot` state at
/// activation time (a stale target degrades to a no-op there).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Command {
    ActivateTab(u64),
    OpenConnection(String),
    /// Database / schema / table / view / Mongo collection or database
    /// navigator node: tables and collections open their tab, databases and
    /// schemas are revealed in the sidebar.
    Node(NavigatorNodeId),
    OpenSavedSql { connection: String, path: PathBuf },
    OpenSavedPipeline { connection: String, id: String },
    Run(StaticAction),
    /// Secondary action (⌘↵) on a database / schema entry: its ER diagram.
    Diagram(NavigatorNodeId),
    /// Secondary action (Shift+Enter) on a database / schema entry: a New
    /// Query scoped to the node.
    NewQuery(NavigatorNodeId),
}

/// Strings shared by many entries (one connection / database / schema).
pub(super) struct Scope {
    /// Secondary row text ("connection · database.schema").
    pub(super) detail: Box<str>,
    /// The action's shortcut, shown in a slot of its own at the right of the row (empty: none).
    pub(super) shortcut: Box<str>,
    folded: Box<str>,
    word_starts: WordStarts,
    mask: u64,
    connection: Box<str>,
    database: Box<str>,
    schema: Box<str>,
}

impl Scope {
    pub(super) fn folded(&self) -> &str {
        &self.folded
    }

    pub(super) fn word_starts(&self) -> &WordStarts {
        &self.word_starts
    }
}

pub(super) struct Entry {
    pub(super) kind: Kind,
    icon: u8,
    scope: u32,
    pub(super) title: Box<str>,
    /// Empty when `title` is already its own folded form (the common case:
    /// lower-case ASCII identifiers), which halves the catalog's allocations.
    folded: Box<str>,
    word_starts: WordStarts,
    /// Characters of the folded title and of its scope's search text.
    mask: u64,
    /// `None` for SQL catalog entries, whose command is derived from
    /// `scope` + `title` so 50k objects do not each own four id strings.
    command: Option<Box<Command>>,
}

impl Entry {
    pub(super) fn folded(&self) -> &str {
        if self.folded.is_empty() {
            &self.title
        } else {
            &self.folded
        }
    }

    pub(super) fn word_starts(&self) -> &WordStarts {
        &self.word_starts
    }

    pub(super) fn scope_ix(&self) -> usize {
        self.scope as usize
    }

    pub(super) fn mask(&self) -> u64 {
        self.mask
    }
}

/// A contiguous block of entries that is rebuilt (or reused) as a unit.
#[derive(Default)]
pub(super) struct Segment {
    pub(super) entries: Vec<Entry>,
    scopes: Vec<Scope>,
    icons: Vec<TabIcon>,
}

impl Segment {
    pub(super) fn scopes(&self) -> &[Scope] {
        &self.scopes
    }

    pub(super) fn scope(&self, entry: &Entry) -> &Scope {
        &self.scopes[entry.scope as usize]
    }

    pub(super) fn icon(&self, entry: &Entry) -> TabIcon {
        self.icons[usize::from(entry.icon)]
    }

    pub(super) fn detail(&self, entry: &Entry) -> &str {
        &self.scope(entry).detail
    }

    pub(super) fn shortcut(&self, entry: &Entry) -> &str {
        &self.scope(entry).shortcut
    }

    /// What activating `entry` does.
    pub(super) fn command(&self, entry: &Entry) -> Command {
        if let Some(command) = &entry.command {
            return (**command).clone();
        }
        let scope = self.scope(entry);
        let connection = scope.connection.to_string();
        let title = entry.title.to_string();
        Command::Node(match entry.kind {
            Kind::Database => NavigatorNodeId::Database {
                connection,
                database: title,
            },
            Kind::Schema => NavigatorNodeId::Schema {
                connection,
                database: scope.database.to_string(),
                schema: title,
            },
            // Table / view (collections and the rest carry their own command).
            _ => NavigatorNodeId::Object {
                connection,
                database: scope.database.to_string(),
                schema: scope.schema.to_string(),
                object: title,
            },
        })
    }
}

/// The searchable snapshot the ranker walks: at most a handful of segments.
#[derive(Default)]
pub(super) struct Index {
    pub(super) segments: Vec<std::sync::Arc<Segment>>,
}

impl Index {
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.segments.iter().map(|segment| segment.entries.len()).sum()
    }
}

/// Incremental constructor for one [`Segment`].
#[derive(Default)]
pub(super) struct SegmentBuilder {
    segment: Segment,
}

impl SegmentBuilder {
    pub(super) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(super) fn with_capacity(entries: usize) -> Self {
        let mut builder = Self::default();
        builder.segment.entries.reserve(entries);
        builder
    }

    fn icon(&mut self, icon: TabIcon) -> u8 {
        let position = self
            .segment
            .icons
            .iter()
            .position(|known| *known == icon)
            .unwrap_or_else(|| {
                self.segment.icons.push(icon);
                self.segment.icons.len() - 1
            });
        u8::try_from(position).unwrap_or(0)
    }

    /// Registers search/display context. `search` is extra matched-only text
    /// (action keywords); `detail` is shown and matched.
    pub(super) fn scope(
        &mut self,
        detail: &str,
        search: &str,
        connection: &str,
        database: &str,
        schema: &str,
    ) -> u32 {
        // Catalog objects arrive grouped by schema: reuse the previous scope.
        if search.is_empty() {
            if let Some(last) = self.segment.scopes.last() {
                if &*last.detail == detail
                    && &*last.connection == connection
                    && &*last.database == database
                    && &*last.schema == schema
                {
                    return (self.segment.scopes.len() - 1) as u32;
                }
            }
        }
        let mut text = String::with_capacity(detail.len() + search.len() + 1);
        text.push_str(detail);
        if !search.is_empty() {
            text.push(' ');
            text.push_str(search);
        }
        let folded = Folded::new(&text);
        let id = self.segment.scopes.len() as u32;
        self.segment.scopes.push(Scope {
            detail: detail.into(),
            shortcut: Box::default(),
            folded: folded.text(&text).into(),
            word_starts: folded.word_starts,
            mask: folded.mask,
            connection: connection.into(),
            database: database.into(),
            schema: schema.into(),
        });
        id
    }

    /// The shortcut of the entries that use `scope` (an action's own scope).
    pub(super) fn set_shortcut(&mut self, scope: u32, shortcut: &str) {
        self.segment.scopes[scope as usize].shortcut = shortcut.into();
    }

    pub(super) fn push(
        &mut self,
        kind: Kind,
        icon: TabIcon,
        scope: u32,
        title: &str,
        command: Option<Command>,
    ) {
        let folded = Folded::new(title);
        let icon = self.icon(icon);
        let scope_mask = self.segment.scopes[scope as usize].mask;
        self.segment.entries.push(Entry {
            kind,
            icon,
            scope,
            title: title.into(),
            folded: folded.text.map(String::into_boxed_str).unwrap_or_default(),
            word_starts: folded.word_starts,
            mask: folded.mask | scope_mask,
            command: command.map(Box::new),
        });
    }

    pub(super) fn finish(self) -> Segment {
        self.segment
    }
}

/// Folded text plus the pre-filters derived from it.
pub(super) struct Folded {
    /// `None` when the text is already its own folded form (no allocation).
    text: Option<String>,
    pub(super) word_starts: WordStarts,
    pub(super) mask: u64,
}

/// Where the words of a folded text start: bit `i % 64` of word `i / 64` is set when a word starts
/// at folded byte offset `i`. The first 64 bytes live inline; a longer text (a scope's keywords
/// follow its long detail) keeps the rest in `tail`, which short texts never allocate.
#[derive(Default)]
pub(super) struct WordStarts {
    head: u64,
    #[allow(clippy::box_collection)] // one thin pointer in each of the 50k entries
    tail: Option<Box<Vec<u64>>>,
}

impl WordStarts {
    fn insert(&mut self, offset: usize) {
        if offset < 64 {
            self.head |= 1 << offset;
            return;
        }
        let tail = self.tail.get_or_insert_with(Default::default);
        let word = offset / 64 - 1;
        if tail.len() <= word {
            tail.resize(word + 1, 0);
        }
        tail[word] |= 1 << (offset % 64);
    }

    pub(super) fn contains(&self, offset: usize) -> bool {
        let word = match offset / 64 {
            0 => self.head,
            n => self.tail.as_ref().and_then(|tail| tail.get(n - 1)).copied().unwrap_or(0),
        };
        word & (1 << (offset % 64)) != 0
    }

    /// How many words start (a popcount for a short text: this runs per entry per keystroke).
    pub(super) fn count(&self) -> usize {
        self.head.count_ones() as usize
            + self.tail.as_ref().map_or(0, |tail| tail.iter().map(|word| word.count_ones() as usize).sum())
    }

    /// The offsets, ascending.
    pub(super) fn offsets(&self) -> impl Iterator<Item = usize> + '_ {
        self.words().flat_map(|(base, mut word)| {
            std::iter::from_fn(move || {
                (word != 0).then(|| {
                    let offset = base + word.trailing_zeros() as usize;
                    word &= word - 1;
                    offset
                })
            })
        })
    }

    fn words(&self) -> impl Iterator<Item = (usize, u64)> + '_ {
        std::iter::once(self.head)
            .chain(self.tail.iter().flat_map(|tail| tail.iter().copied()))
            .enumerate()
            .map(|(n, word)| (n * 64, word))
    }

    #[cfg(test)]
    pub(super) fn head(&self) -> u64 {
        self.head
    }
}

impl Folded {
    pub(super) fn new(text: &str) -> Self {
        let mut word_starts = WordStarts::default();
        let mut mask = 0u64;
        let mut offset = 0usize;
        let mut changed = false;
        let mut previous: Option<char> = None;
        for original in text.chars() {
            let starts_word = original.is_alphanumeric()
                && previous.is_none_or(|prev| {
                    !prev.is_alphanumeric() || (prev.is_lowercase() && original.is_uppercase())
                });
            if starts_word {
                word_starts.insert(offset);
            }
            let c = fold_char(original);
            changed |= c != original;
            mask |= char_bit(c);
            offset += c.len_utf8();
            previous = Some(original);
        }
        Self {
            text: changed.then(|| text.chars().map(fold_char).collect()),
            word_starts,
            mask,
        }
    }

    /// The folded text, borrowing `original` when nothing changed.
    pub(super) fn text<'a>(&'a self, original: &'a str) -> &'a str {
        self.text.as_deref().unwrap_or(original)
    }
}

/// Lower-case a char and drop its diacritics ("Cài" -> "cai", "Đóng" -> "dong"), without ever
/// changing the char count (multi-char lowercase expansions keep the original), so folded char
/// `i` is original char `i`.
pub(in crate::app) fn fold_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    let mut lower = c.to_lowercase();
    let single = match (lower.next(), lower.next()) {
        (Some(single), None) => single,
        _ => return c,
    };
    match single {
        // Strokes and bars are not marks: NFD leaves these letters whole.
        'đ' => return 'd',
        'ø' => return 'o',
        'ł' => return 'l',
        'ħ' => return 'h',
        _ => {}
    }
    // NFD splits a letter into its base and combining marks; the base alone is the folded char.
    // (Decomposing one char is allocation-free: a table lookup.)
    let mut parts = icu_normalizer::DecomposingNormalizer::new_nfd().normalize_iter(std::iter::once(single));
    match parts.next() {
        Some(base) if parts.all(|mark| ('\u{300}'..='\u{36f}').contains(&mark)) => base,
        _ => single,
    }
}

/// Bloom bit of a folded char: exact for `a-z0-9`, hashed otherwise.
pub(super) fn char_bit(c: char) -> u64 {
    let bit = match c {
        'a'..='z' => c as u32 - 'a' as u32,
        '0'..='9' => 26 + c as u32 - '0' as u32,
        other => 36 + other as u32 % 28,
    };
    1 << bit
}

/// What the connected connections offer the action list.
#[derive(Clone, Copy, Default)]
pub(super) struct ConnectedOffers {
    /// Some connection is connected (Disconnect All).
    pub(super) any: bool,
    /// The selected / active connection can reconnect (Reconnect).
    pub(super) reconnect: bool,
    /// The tree has bookmarks (Go to Bookmark).
    pub(super) bookmarks: bool,
    /// The master password is on and tablex is unlocked (Lock now).
    pub(super) can_lock: bool,
    /// The master password is on and tablex is locked (Unlock tablex).
    pub(super) can_unlock: bool,
    /// The statement under the caret of the active MongoDB script is one aggregation call.
    pub(super) script_aggregate: bool,
}

/// Builds the icon-bearing entries of the static action list.
pub(super) fn actions_segment(
    shortcuts: &super::super::shortcuts::Overrides,
    asks: super::super::assistant::EditorAsks,
    explain: bool,
    sql_editor: bool,
    connections: ConnectedOffers,
) -> Segment {
    let mut builder = SegmentBuilder::new();
    let english = crate::i18n::code() == "en";
    for action in StaticAction::ALL {
        // The assistant's editor actions are listed where the active tab offers them.
        let offered = match action {
            StaticAction::ExplainQuery | StaticAction::OptimiseQuery => asks.explain,
            StaticAction::FixQuery => asks.fix,
            StaticAction::ReconnectConnection => connections.reconnect,
            StaticAction::DisconnectAll => connections.any,
            StaticAction::GoToBookmark => connections.bookmarks,
            StaticAction::LockNow => connections.can_lock,
            StaticAction::UnlockNow => connections.can_unlock,
            StaticAction::OpenInAggregationBuilder | StaticAction::SaveScriptAsPipeline => connections.script_aggregate,
            StaticAction::ExplainPlan | StaticAction::ExplainPlanAnalyze => explain,
            StaticAction::FormatSql
            | StaticAction::Text(_)
            | StaticAction::LocateInSidebar
            | StaticAction::AddSnippetFromSelection
            | StaticAction::CompareSelectionWithClipboard
            | StaticAction::SaveSqlFileAs
            | StaticAction::CommitTransaction
            | StaticAction::RollbackTransaction
            | StaticAction::ToggleAutoCommit => sql_editor,
            _ => true,
        };
        if !offered {
            continue;
        }
        // Outside English the English title stays searchable too (built here, once per open, not per keystroke).
        let keywords = if english {
            std::borrow::Cow::Borrowed(action.keywords())
        } else {
            format!("{} {}", action.title_in("en"), action.keywords()).into()
        };
        let scope = builder.scope(&action.detail(), &keywords, "", "", "");
        if let Some(hint) = action.hint(shortcuts) {
            builder.set_shortcut(scope, &hint);
        }
        builder.push(
            Kind::Action,
            action.icon(),
            scope,
            &action.title(),
            Some(Command::Run(action)),
        );
    }
    builder.finish()
}

/// A section heading (`Kind::section` or "Recent") in the interface language.
pub(super) fn section_text(title: &str) -> std::borrow::Cow<'_, str> {
    match title {
        "Recent" => t!("command_palette.section_recent"),
        "Open Tabs" => t!("command_palette.section_tabs"),
        "Actions" => t!("command_palette.section_actions"),
        "Connections" => t!("command_palette.section_connections"),
        "Saved Scripts" => t!("command_palette.section_scripts"),
        "Saved Pipelines" => t!("command_palette.section_pipelines"),
        "Databases" => t!("command_palette.section_databases"),
        "Schemas" => t!("command_palette.section_schemas"),
        "Tables" => t!("command_palette.section_tables"),
        "Views" => t!("command_palette.section_views"),
        "Collections" => t!("command_palette.section_collections"),
        "Routines" => t!("command_palette.section_routines"),
        other => std::borrow::Cow::Borrowed(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_headings_and_badges_follow_the_interface_language() {
        for kind in [Kind::Tab, Kind::Action, Kind::Connection, Kind::Script, Kind::Pipeline, Kind::Database, Kind::Schema, Kind::Table, Kind::View, Kind::Collection, Kind::Routine, Kind::Nats] {
            assert_eq!(kind.badge_text(), kind.badge(), "English reads as the stable name");
            assert_eq!(section_text(kind.section()), kind.section());
        }
        assert_eq!(section_text("Recent"), "Recent");
        crate::i18n::set(crate::i18n::Locale::Vi);
        let (actions, action, recent) = (section_text("Actions").into_owned(), Kind::Action.badge_text().into_owned(), section_text("Recent").into_owned());
        let placeholder = t!("command_palette.search_placeholder").into_owned();
        let goto = t!("command_palette.goto_placeholder").into_owned();
        crate::i18n::set(crate::i18n::Locale::En);
        assert_eq!((actions.as_str(), action.as_str(), recent.as_str()), ("Thao tác", "Thao tác", "Gần đây"));
        assert!(placeholder != "Search tabs, tables, connections, actions…" && goto != "Go to table, view, function, collection…");
        // A heading no build knows keeps its text.
        assert_eq!(section_text("Something else"), "Something else");
    }

    #[test]
    fn folded_text_keeps_char_count_and_marks_word_starts() {
        let original = "userAccounts_v2 İx";
        let folded = Folded::new(original);
        assert_eq!(folded.text(original).chars().count(), original.chars().count());
        assert_eq!(folded.text(original), "useraccounts_v2 İx");
        // u(0) A(4) v(13)? "userAccounts_v2" -> offsets 0, 4, 13
        let expected = (1u64 << 0) | (1 << 4) | (1 << 13) | (1 << 16);
        assert_eq!(folded.word_starts.head(), expected);
    }

    #[test]
    fn folding_drops_diacritics_one_char_for_one_char() {
        for (original, folded) in [
            ("Cài đặt", "cai dat"),
            ("Đóng", "dong"),
            ("ĐÓNG TẤT CẢ", "dong tat ca"),
            ("Mở tệp dữ liệu", "mo tep du lieu"),
            ("Café Müller", "cafe muller"),
            ("Łódź Øresund", "lodz oresund"),
            ("İx", "İx"),
            ("日本語", "日本語"),
            ("naïve ß", "naive ß"),
        ] {
            let result = Folded::new(original);
            assert_eq!(result.text(original), folded);
            assert_eq!(result.text(original).chars().count(), original.chars().count(), "{original}");
        }
    }

    #[test]
    fn word_starts_past_the_first_64_bytes_are_kept() {
        let text = format!("{} keyword erd", "x".repeat(70));
        let starts = Folded::new(&text).word_starts;
        let at = |needle: &str| text.find(needle).unwrap();
        assert!(starts.contains(0) && starts.contains(at("keyword")) && starts.contains(at("erd")));
        assert!(!starts.contains(at("eyword")) && !starts.contains(1));
        assert_eq!(starts.count(), 3);
        assert_eq!(starts.offsets().collect::<Vec<_>>(), [0, at("keyword"), at("erd")]);
        // A short text allocates no tail.
        assert!(Folded::new("short title").word_starts.tail.is_none());
    }

    #[test]
    fn lower_case_ascii_titles_share_their_folded_form() {
        let mut builder = SegmentBuilder::new();
        let scope = builder.scope("pg", "", "c", "", "");
        let plain = TabIcon::Plain("icons/table.svg");
        builder.push(Kind::Table, plain, scope, "orders", None);
        builder.push(Kind::Table, plain, scope, "OrderItems", None);
        let segment = builder.finish();
        assert!(segment.entries[0].folded.is_empty());
        assert_eq!(segment.entries[0].folded(), "orders");
        assert_eq!(segment.entries[1].folded(), "orderitems");
        // One icon / one scope are interned across entries.
        assert_eq!(segment.icons.len(), 1);
        assert_eq!(segment.scopes.len(), 1);
    }

    #[test]
    fn sql_catalog_commands_are_derived_from_scope_and_title() {
        let mut builder = SegmentBuilder::new();
        let plain = TabIcon::Plain("icons/table.svg");
        let scope = builder.scope("pg · app.public", "", "c1", "app", "public");
        builder.push(Kind::Table, plain, scope, "users", None);
        let segment = builder.finish();
        assert_eq!(
            segment.command(&segment.entries[0]),
            Command::Node(NavigatorNodeId::Object {
                connection: "c1".into(),
                database: "app".into(),
                schema: "public".into(),
                object: "users".into(),
            })
        );
    }
}
