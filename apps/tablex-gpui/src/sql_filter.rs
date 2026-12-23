//! Structured filter builder of `sqlTable` tabs (the "Filter" popover).
//!
//! A builder filter is a list of rules (`column  mode  value`) that is turned
//! into one SQL `WHERE` fragment. The fragment is written into the tab's WHERE
//! field and applied like any hand-typed one, so the builder adds no query
//! path of its own: paging, refresh and the fragment validator
//! (`crate::sql_table::validate_fragment`) all stay as they are.
//!
//! Semantics:
//!
//! * rules are skipped when disabled or incomplete (empty column / value);
//! * conjunctions fold left-to-right, each rule carrying the AND/OR that joins
//!   it to the previous one (`(a) AND (b)` then `((a) AND (b)) OR (c)`); here a
//!   pair of parentheses is only emitted where the operator changes, which is
//!   the same grouping with less noise;
//! * `In` / `Not in` split the value on commas / newlines (quote aware), an
//!   unquoted `null` item adds an `IS NULL` branch;
//! * "blank" means NULL or empty string, but only for text-like columns (a
//!   numeric column cannot hold `''`, and `n = ''` is a type error in
//!   PostgreSQL), so it degrades to `IS NULL` there.
//!
//! # Literal safety
//!
//! Values are user text spliced into SQL, so every literal is rendered by
//! [`sql_string_literal`] / [`literal`]:
//!
//! * strings are `'...'` with `'` doubled. PostgreSQL and SQLite treat a
//!   backslash as an ordinary character (`standard_conforming_strings` is on
//!   by default since 9.1), so they never get backslash escapes. MySQL
//!   treats `\` as an escape inside strings, so there it is doubled too;
//! * a number is emitted bare only when the value matches a strict numeric
//!   literal (`[+-]digits[.digits][e[+-]digits]`) and the column is numeric
//!   (or its type is unknown); anything else is quoted;
//! * `LIKE` patterns escape `%`, `_` and the escape character itself with an
//!   explicit `ESCAPE '!'` (one approach for the dialects, independent of the
//!   dialect's default LIKE escape), except on ClickHouse, which has no such
//!   clause and takes a backslash;
//! * a NUL character is rejected (PostgreSQL cannot store it in text);
//! * "contains" (`LIKE`) is a text operator: on a column that is not text it
//!   is written over the column cast to text, in the engine's own syntax
//!   ([`TextCast`]), and over an array column as a match of its elements. A
//!   text column keeps the plain `LIKE`, so its index can still be used.

use crate::connections::ConnectionKind;
use crate::sql_table::SqlDialect;
use serde::{Deserialize, Serialize};

/// Character that escapes `%` and `_` in generated `LIKE` patterns.
pub(crate) const LIKE_ESCAPE: char = '!';

/// How an engine reads a column as text for a `LIKE`, and matches the elements of an array. The
/// dialect flags cannot tell the engines apart (SQLite's and SQL Server's are the same, as are
/// Oracle's and Db2's), so it comes from the connection's kind ([`Self::for_connection`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextCast {
    /// `LIKE` takes any operand (SQLite converts it).
    None,
    /// `col::text`; an array is matched with `'v' = ANY(col)`.
    Postgres,
    /// `CAST(col AS VARCHAR)`; an array is read as its text.
    DuckDb,
    /// `CAST(col AS CHAR)`.
    MySql,
    /// `CAST(col AS NVARCHAR(MAX))`.
    SqlServer,
    /// `TO_CHAR(col)`.
    Oracle,
    /// `VARCHAR(col)`.
    Db2,
    /// `CAST(col AS VARCHAR(255))`.
    Firebird,
    /// `toString(col)`; an array is matched with `has(col, v)`.
    ClickHouse,
    /// `CAST(col AS VARCHAR)`; an array is matched with `contains(col, v)`. Trino compares only what has the same type, so a date or
    /// a time is written as a typed literal (`DATE '2024-01-31'`, see [`trino_temporal`]).
    Trino,
    /// CQL: no cast and no `LIKE` over a column, no `OR`, no `NULL` test and no `BETWEEN`: the rules are limited to `=`, `<`, `<=`, `>`, `>=`
    /// and `IN`, joined by AND ([`cql_refusal`]). A `uuid` and a blob are bare (a quoted one is refused), a timestamp carries its zone.
    Cql,
    /// DynamoDB's PartiQL: `contains` and `begins_with` instead of `LIKE` (and no `ends_with`), `NOT (…)` around a negated
    /// `BETWEEN` or `IN`, `IS MISSING` for an attribute an item lacks, bytes bare as `0x` + hex.
    PartiQl,
}

impl TextCast {
    /// The cast of `kind`'s engine; a kind with no cast of its own (PostgreSQL and the engines that
    /// speak it) follows what the driver advertises.
    pub fn for_connection(kind: ConnectionKind, dialect: SqlDialect) -> Self {
        match kind {
            ConnectionKind::Sqlite => Self::None,
            ConnectionKind::Mysql | ConnectionKind::Mariadb => Self::MySql,
            ConnectionKind::Mssql => Self::SqlServer,
            ConnectionKind::Oracle => Self::Oracle,
            ConnectionKind::Db2 => Self::Db2,
            ConnectionKind::Firebird => Self::Firebird,
            ConnectionKind::Clickhouse => Self::ClickHouse,
            ConnectionKind::Duckdb => Self::DuckDb,
            ConnectionKind::Trino => Self::Trino,
            ConnectionKind::Cassandra => Self::Cql,
            ConnectionKind::Dynamodb => Self::PartiQl,
            _ => Self::of_flags(dialect),
        }
    }

    /// What the dialect flags say, for a dialect whose engine is not known: `LIKE` takes text only
    /// (PostgreSQL) or anything.
    pub fn of_flags(dialect: SqlDialect) -> Self {
        if dialect.partiql {
            Self::PartiQl
        } else if dialect.like_requires_text_cast {
            Self::Postgres
        } else {
            Self::None
        }
    }

    /// `col` (of `kind`) as text.
    fn text(self, col: &str, kind: SqlFilterColumnKind) -> String {
        match self {
            Self::None | Self::Cql | Self::PartiQl => col.to_string(),
            Self::Postgres => format!("{col}::text"),
            Self::Trino if kind == SqlFilterColumnKind::Json => format!("json_format({col})"),
            Self::DuckDb | Self::Trino => format!("CAST({col} AS VARCHAR)"),
            Self::MySql => format!("CAST({col} AS CHAR)"),
            // A legacy `datetime` casts to `Jan 31 2024 10:00AM`; style 121 is ISO for every date and time type.
            Self::SqlServer if kind == SqlFilterColumnKind::Temporal => {
                format!("CONVERT(NVARCHAR(MAX), {col}, 121)")
            }
            Self::SqlServer => format!("CAST({col} AS NVARCHAR(MAX))"),
            Self::Oracle => format!("TO_CHAR({col})"),
            Self::Db2 => format!("VARCHAR({col})"),
            Self::Firebird => format!("CAST({col} AS VARCHAR(255))"),
            Self::ClickHouse => format!("toString({col})"),
        }
    }

    /// The character that escapes `%` and `_` in a pattern: written with `ESCAPE` everywhere, except
    /// on ClickHouse, which has no such clause and always takes a backslash.
    fn like_escape(self) -> char {
        if self == Self::ClickHouse {
            '\\'
        } else {
            LIKE_ESCAPE
        }
    }

    /// Whether a column of unknown type is cast too. Only where it always was: elsewhere the column
    /// is most likely text, and a cast would keep its index from being used.
    fn casts_unknown(self) -> bool {
        self == Self::Postgres
    }

    /// The test that `value` (a literal) is among the elements of the array `col`; `None` where the
    /// engine has none (the array is then matched as its text).
    fn element_match(self, col: &str, value: &str) -> Option<String> {
        match self {
            Self::Postgres => Some(format!("{value} = ANY({col})")),
            Self::ClickHouse => Some(format!("has({col}, {value})")),
            Self::Trino => Some(format!("contains({col}, {value})")),
            _ => None,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SqlFilterMode {
    #[default]
    Equals,
    NotEquals,
    IsNull,
    IsNotNull,
    IsBlank,
    IsNotBlank,
    Like,
    NotLike,
    BeginsWith,
    EndsWith,
    LessThan,
    LessThanOrEqual,
    GreaterThan,
    GreaterThanOrEqual,
    In,
    NotIn,
    Between,
    NotBetween,
    /// DynamoDB only: the item has no such attribute, or has it (see [`Self::offered`]).
    IsMissing,
    IsNotMissing,
}

impl SqlFilterMode {
    /// Menu order.
    pub const ALL: [Self; 18] = [
        Self::Equals,
        Self::NotEquals,
        Self::IsNull,
        Self::IsNotNull,
        Self::IsBlank,
        Self::IsNotBlank,
        Self::Like,
        Self::NotLike,
        Self::BeginsWith,
        Self::EndsWith,
        Self::LessThan,
        Self::LessThanOrEqual,
        Self::GreaterThan,
        Self::GreaterThanOrEqual,
        Self::In,
        Self::NotIn,
        Self::Between,
        Self::NotBetween,
    ];

    /// The modes a connection is offered, in menu order.
    pub fn offered(cast: TextCast) -> Vec<Self> {
        let mut modes = Self::ALL.to_vec();
        if cast == TextCast::PartiQl {
            modes.retain(|mode| *mode != Self::EndsWith);
            let after_null = modes.iter().position(|mode| *mode == Self::IsNotNull).map_or(0, |at| at + 1);
            modes.splice(after_null..after_null, [Self::IsMissing, Self::IsNotMissing]);
        }
        modes
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::IsMissing => "Is missing",
            Self::IsNotMissing => "Is not missing",
            Self::Equals => "Equals",
            Self::NotEquals => "Not equals",
            Self::IsNull => "Is NULL",
            Self::IsNotNull => "Is not NULL",
            Self::IsBlank => "Is blank",
            Self::IsNotBlank => "Is not blank",
            Self::Like => "Contains (LIKE)",
            Self::NotLike => "Not contains",
            Self::BeginsWith => "Begins with",
            Self::EndsWith => "Ends with",
            Self::LessThan => "<",
            Self::LessThanOrEqual => "<=",
            Self::GreaterThan => ">",
            Self::GreaterThanOrEqual => ">=",
            Self::In => "In list",
            Self::NotIn => "Not in list",
            Self::Between => "Between",
            Self::NotBetween => "Not between",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        Self::offered(TextCast::PartiQl).into_iter().chain([Self::EndsWith]).find(|mode| mode.label() == label)
    }

    pub fn needs_value(self) -> bool {
        !matches!(
            self,
            Self::IsNull | Self::IsNotNull | Self::IsBlank | Self::IsNotBlank | Self::IsMissing | Self::IsNotMissing
        )
    }

    pub fn uses_list(self) -> bool {
        matches!(self, Self::In | Self::NotIn)
    }

    pub fn uses_range(self) -> bool {
        matches!(self, Self::Between | Self::NotBetween)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SqlFilterConjunction {
    #[default]
    And,
    Or,
}

impl SqlFilterConjunction {
    pub fn label(self) -> &'static str {
        match self {
            Self::And => "AND",
            Self::Or => "OR",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::And => Self::Or,
            Self::Or => Self::And,
        }
    }
}

/// How a column's values are written as literals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlFilterColumnKind {
    /// No type known (column not in the result / catalog).
    Unknown,
    Text,
    Number,
    Boolean,
    Temporal,
    /// uuid, binary: always quoted, never blank-compared to `''`.
    Other,
    /// json: as `Other`, and Trino reads it as text with `json_format` (a `CAST` fails on an object or an array).
    Json,
    /// An array column (`integer[]`, `Array(String)`); `numeric` when its elements are numbers.
    Array { numeric: bool },
}

impl SqlFilterColumnKind {
    /// Whether `col = ''` is meaningful (so "blank" includes the empty string).
    fn holds_empty_string(self) -> bool {
        matches!(self, Self::Text | Self::Unknown)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SqlFilterRule {
    /// Stable per tab; keys the rule's editors.
    pub id: u64,
    pub column: String,
    pub mode: SqlFilterMode,
    /// Value, range start, or the raw comma / newline list.
    pub value: String,
    /// Range end (Between / Not between).
    pub end_value: String,
    /// Joins this rule to the previous one (ignored for the first rule).
    pub conjunction: SqlFilterConjunction,
    pub disabled: bool,
}

impl Default for SqlFilterRule {
    fn default() -> Self {
        Self {
            id: 0,
            column: String::new(),
            mode: SqlFilterMode::Equals,
            value: String::new(),
            end_value: String::new(),
            conjunction: SqlFilterConjunction::And,
            disabled: false,
        }
    }
}

impl SqlFilterRule {
    /// Whether the rule contributes a condition.
    pub fn is_complete(&self) -> bool {
        if self.column.is_empty() {
            return false;
        }
        if !self.mode.needs_value() {
            return true;
        }
        if self.mode.uses_list() {
            return !split_list(&self.value).is_empty();
        }
        if self.mode.uses_range() {
            return !self.value.trim().is_empty() && !self.end_value.trim().is_empty();
        }
        !self.value.trim().is_empty()
    }

    pub fn is_active(&self) -> bool {
        !self.disabled && self.is_complete()
    }
}

/// Per-tab builder state. Not serialized as a unit: the session stores `rules`
/// and `generated_where` as two plain fields.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SqlFilterState {
    pub rules: Vec<SqlFilterRule>,
    /// The WHERE text the builder last wrote (`Apply`). `None` before the first
    /// Apply and after the WHERE field was cleared; used to detect a manual edit.
    pub generated_where: Option<String>,
}

impl SqlFilterState {
    pub fn from_saved(rules: Vec<SqlFilterRule>, generated_where: Option<String>) -> Self {
        let mut state = Self {
            rules,
            generated_where,
        };
        // Old / hand-edited files: guarantee unique non-zero ids.
        let mut seen = std::collections::HashSet::new();
        let mut next = state.next_id();
        for rule in &mut state.rules {
            if rule.id == 0 || !seen.insert(rule.id) {
                rule.id = next;
                next += 1;
                seen.insert(rule.id);
            }
        }
        state
    }

    fn next_id(&self) -> u64 {
        self.rules.iter().map(|rule| rule.id).max().unwrap_or(0) + 1
    }

    /// Appends a blank rule on `column`; returns its id.
    pub fn add_rule(&mut self, column: impl Into<String>) -> u64 {
        let id = self.next_id();
        self.rules.push(SqlFilterRule {
            id,
            column: column.into(),
            ..Default::default()
        });
        id
    }

    pub fn ensure_rule(&mut self, column: impl Into<String>) {
        if self.rules.is_empty() {
            self.add_rule(column);
        }
    }

    pub fn rule_mut(&mut self, id: u64) -> Option<&mut SqlFilterRule> {
        self.rules.iter_mut().find(|rule| rule.id == id)
    }

    pub fn remove_rule(&mut self, id: u64) {
        self.rules.retain(|rule| rule.id != id);
    }

    /// Moves rule `id` so it sits at `target_index` (clamped) of the list.
    pub fn move_rule(&mut self, id: u64, target_index: usize) -> bool {
        let Some(from) = self.rules.iter().position(|rule| rule.id == id) else {
            return false;
        };
        let to = target_index.min(self.rules.len() - 1);
        if from == to {
            return false;
        }
        let rule = self.rules.remove(from);
        self.rules.insert(to, rule);
        true
    }

    /// Rules that contribute to the generated WHERE.
    pub fn active_count(&self) -> usize {
        self.rules.iter().filter(|rule| rule.is_active()).count()
    }
}

/// Splits a raw list value on commas and newlines, honouring `'..'` / `".."`
/// quoting. Items are trimmed, empty items dropped; the flag says the item was
/// quoted (a quoted `null` is the text "null", not NULL).
fn split_list(raw: &str) -> Vec<(String, bool)> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(open) = quote {
            current.push(ch);
            if ch == open {
                if chars.peek() == Some(&open) {
                    current.push(open);
                    chars.next();
                } else {
                    quote = None;
                }
            }
            continue;
        }
        match ch {
            '\'' | '"' if current.trim().is_empty() => {
                quote = Some(ch);
                current.push(ch);
            }
            ',' | '\n' | '\r' => items.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    items.push(current);
    items
        .into_iter()
        .filter_map(|token| {
            let text = token.trim();
            if text.is_empty() {
                return None;
            }
            Some(match unquote(text) {
                Some(unquoted) => (unquoted, true),
                None => (text.to_string(), false),
            })
        })
        .collect()
}

/// The text inside one pair of matching `'..'` / `".."` quotes, with each
/// doubled quote un-doubled (`'O''Brien'` is `O'Brien`); `None` when `text`
/// (already trimmed) is not quoted. The one rule behind single values and list
/// items, so the same typing gives the same literal in both.
fn unquote(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let (first, last) = (chars.next()?, text.chars().last()?);
    if text.len() >= 2 && (first == '\'' || first == '"') && first == last {
        let doubled = format!("{first}{first}");
        Some(text[1..text.len() - 1].replace(&doubled, &first.to_string()))
    } else {
        None
    }
}

/// `text` without one pair of matching surrounding quotes (see [`unquote`]).
fn unwrap_quotes(text: &str) -> String {
    let text = text.trim();
    unquote(text).unwrap_or_else(|| text.to_string())
}

/// `[+-]digits[.digits][(e|E)[+-]digits]` (at least one digit before the
/// exponent). Deliberately narrower than the SQL grammar: no `inf`, `nan`,
/// hex or underscores, so a bare emission can never be anything but a number.
pub fn is_numeric_literal(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        index += 1;
    }
    let digits = |from: usize| bytes[from..].iter().take_while(|b| b.is_ascii_digit()).count();
    let int = digits(index);
    index += int;
    let mut frac = 0;
    if bytes.get(index) == Some(&b'.') {
        frac = digits(index + 1);
        index += 1 + frac;
    }
    if int + frac == 0 {
        return false;
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let exp = digits(index);
        if exp == 0 {
            return false;
        }
        index += exp;
    }
    index == bytes.len()
}

/// `'...'` with quotes doubled (and backslashes doubled for MySQL); `N'...'` on SQL Server when the text is not ASCII.
pub fn sql_string_literal(dialect: SqlDialect, text: &str) -> String {
    let quote = dialect.string_quote;
    let mut out = String::with_capacity(text.len() + 3);
    if dialect.national_strings && !text.is_ascii() {
        out.push('N');
    }
    out.push(quote);
    for ch in text.chars() {
        if ch == quote {
            out.push(quote);
        } else if ch == '\\' && dialect.backslash_escapes {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push(quote);
    out
}

/// SQL Server's `N'…'` whatever the text holds, for what it reads as `nvarchar`: an argument of a procedure or of
/// `OBJECT_ID`, a `LIKE` pattern over a cast column.
pub fn sql_national_literal(text: &str) -> String {
    let mut out = sql_string_literal(SqlDialect { national_strings: false, ..SqlDialect::MSSQL }, text);
    out.insert(0, 'N');
    out
}

/// Literal for a user-typed comparison value (quotes around it are optional).
pub fn literal(dialect: SqlDialect, kind: SqlFilterColumnKind, raw: &str) -> String {
    literal_of(dialect, kind, &unwrap_quotes(raw))
}

/// [`literal`] for the engine whose cast to text is `cast`: Trino writes a date, a time and a timestamp as typed literals.
fn literal_for(dialect: SqlDialect, cast: TextCast, kind: SqlFilterColumnKind, raw: &str) -> String {
    literal_of_for(dialect, cast, kind, &unwrap_quotes(raw))
}

fn literal_of_for(dialect: SqlDialect, cast: TextCast, kind: SqlFilterColumnKind, text: &str) -> String {
    match (cast, kind) {
        (TextCast::Cql, SqlFilterColumnKind::Other) if is_uuid(text) || is_hex_bytes(text) => text.trim().to_owned(),
        (TextCast::PartiQl, SqlFilterColumnKind::Other) if is_hex_bytes(text) => text.trim().to_owned(),
        (TextCast::Cql, SqlFilterColumnKind::Temporal) => cql_timestamp(text).unwrap_or_else(|| sql_string_literal(dialect, text)),
        (TextCast::Trino, SqlFilterColumnKind::Temporal) => trino_temporal(text).unwrap_or_else(|| sql_string_literal(dialect, text)),
        _ => literal_of(dialect, kind, text),
    }
}

/// `8-4-4-4-12` hex digits: a `uuid` or `timeuuid`, which CQL takes bare.
fn is_uuid(text: &str) -> bool {
    let text = text.trim();
    text.len() == 36 && text.bytes().enumerate().all(|(at, byte)| if matches!(at, 8 | 13 | 18 | 23) { byte == b'-' } else { byte.is_ascii_hexdigit() })
}

/// `0x` and an even number of hex digits: a blob, bare in CQL.
fn is_hex_bytes(text: &str) -> bool {
    let text = text.trim();
    text.strip_prefix("0x").is_some_and(|hex| !hex.is_empty() && hex.len() % 2 == 0 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// `2024-01-31 10:00:00.5` as `'2024-01-31 10:00:00.5+0000'`: a bare one is read in the server's own time zone, and the app shows the UTC
/// wall time. A text that has a zone, or no time, is left as it is (`None`).
fn cql_timestamp(text: &str) -> Option<String> {
    let text = text.trim();
    let (date, clock) = text.split_once([' ', 'T'])?;
    let digits = |part: &str, count: usize| part.len() == count && part.bytes().all(|byte| byte.is_ascii_digit());
    let mut day = date.split('-');
    let day_ok = matches!((day.next(), day.next(), day.next(), day.next()), (Some(y), Some(m), Some(d), None) if digits(y, 4) && digits(m, 2) && digits(d, 2));
    let (whole, fraction) = clock.split_once('.').map_or((clock, None), |(whole, fraction)| (whole, Some(fraction)));
    let mut time = whole.split(':');
    let time_ok = matches!((time.next(), time.next(), time.next(), time.next()), (Some(h), Some(m), s, None) if digits(h, 2) && digits(m, 2) && s.is_none_or(|s| digits(s, 2)))
        && fraction.is_none_or(|fraction| !fraction.is_empty() && fraction.len() <= 9 && fraction.bytes().all(|byte| byte.is_ascii_digit()));
    (day_ok && time_ok).then(|| format!("'{date} {clock}+0000'"))
}

/// Why CQL cannot take `rules` as a filter, `None` when it can: its `WHERE` takes `=`, `<`, `<=`, `>`, `>=` and `IN` on a key or an indexed
/// column joined by AND (`ALLOW FILTERING` is added for the rest); no `OR`, `LIKE` over a column, `NULL` test, `NOT` or `BETWEEN`.
pub fn cql_refusal(rules: &[SqlFilterRule]) -> Option<String> {
    for (index, rule) in rules.iter().filter(|rule| rule.is_active()).enumerate() {
        if index > 0 && rule.conjunction == SqlFilterConjunction::Or {
            return Some("CQL has no OR: join the rules with AND".to_owned());
        }
        match rule.mode {
            SqlFilterMode::Equals
            | SqlFilterMode::LessThan
            | SqlFilterMode::LessThanOrEqual
            | SqlFilterMode::GreaterThan
            | SqlFilterMode::GreaterThanOrEqual
            | SqlFilterMode::Between => {}
            SqlFilterMode::In => {
                if split_list(&rule.value).iter().any(|(item, quoted)| !quoted && item.eq_ignore_ascii_case("null")) {
                    return Some("CQL has no NULL in a list: a column without a value is not matched".to_owned());
                }
            }
            mode => return Some(format!("CQL cannot filter with \"{}\": use =, <, <=, >, >=, In list or Between", mode.label())),
        }
    }
    None
}

/// `2024-01-31` as `DATE '2024-01-31'`, `10:00:00` as `TIME '10:00:00'`, `2024-01-31 10:00:00.5 +07:00` (or with a `T`, or a zone
/// name) as `TIMESTAMP '2024-01-31 10:00:00.5 +07:00'`: Trino refuses `date_column > '2024-01-31'`. `None` for text that is none of
/// them (it is then a quoted string, and the server says what it thinks of it).
fn trino_temporal(text: &str) -> Option<String> {
    let text = text.trim();
    let digits = |part: &str, count: usize| part.len() == count && part.bytes().all(|byte| byte.is_ascii_digit());
    let is_date = |part: &str| {
        let mut fields = part.split('-');
        matches!((fields.next(), fields.next(), fields.next(), fields.next()), (Some(y), Some(m), Some(d), None) if digits(y, 4) && digits(m, 2) && digits(d, 2))
    };
    // `hh:mm`, `hh:mm:ss` or `hh:mm:ss.fraction`.
    let is_time = |part: &str| {
        let (whole, fraction) = part.split_once('.').map_or((part, None), |(whole, fraction)| (whole, Some(fraction)));
        let mut fields = whole.split(':');
        let (hour, minute, second) = (fields.next(), fields.next(), fields.next());
        fields.next().is_none()
            && hour.is_some_and(|hour| digits(hour, 2))
            && minute.is_some_and(|minute| digits(minute, 2))
            && second.is_none_or(|second| digits(second, 2))
            && fraction.is_none_or(|fraction| second.is_some() && !fraction.is_empty() && fraction.len() <= 12 && fraction.bytes().all(|byte| byte.is_ascii_digit()))
    };
    if is_date(text) {
        return Some(format!("DATE '{text}'"));
    }
    if is_time(text) {
        return Some(format!("TIME '{text}'"));
    }
    let (date, rest) = text.split_once([' ', 'T'])?;
    let rest = rest.trim_start();
    let clock_len = rest.find(|ch: char| !(ch.is_ascii_digit() || ch == ':' || ch == '.')).unwrap_or(rest.len());
    let (clock, zone) = rest.split_at(clock_len);
    let zone = zone.trim();
    let zone_ok = zone.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"/_+-:".contains(&byte));
    (is_date(date) && is_time(clock) && zone_ok).then(|| if zone.is_empty() { format!("TIMESTAMP '{date} {clock}'") } else { format!("TIMESTAMP '{date} {clock} {zone}'") })
}

fn literal_of(dialect: SqlDialect, kind: SqlFilterColumnKind, text: &str) -> String {
    match kind {
        SqlFilterColumnKind::Number | SqlFilterColumnKind::Unknown if is_numeric_literal(text) => {
            text.to_string()
        }
        SqlFilterColumnKind::Boolean if text.eq_ignore_ascii_case("true") => "TRUE".into(),
        SqlFilterColumnKind::Boolean if text.eq_ignore_ascii_case("false") => "FALSE".into(),
        _ => sql_string_literal(dialect, text),
    }
}

/// `%`, `_` and the escape character escaped for use inside a LIKE pattern.
pub(crate) fn escape_like(text: &str) -> String {
    escape_like_with(text, LIKE_ESCAPE)
}

/// [`escape_like`] with `escape` as the escape character.
pub(crate) fn escape_like_with(text: &str, escape: char) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '%' | '_') || ch == escape {
            out.push(escape);
        }
        out.push(ch);
    }
    out
}

fn like_condition(
    dialect: SqlDialect,
    cast: TextCast,
    kind: SqlFilterColumnKind,
    column: &str,
    negated: bool,
    (prefix, suffix): (&str, &str),
    value: &str,
) -> String {
    // LIKE is a text operator (PostgreSQL: `integer ~~ unknown` fails; ClickHouse and Db2 refuse a
    // number; a date reads in the server's own format): any other column goes through the cast.
    let subject = match kind {
        SqlFilterColumnKind::Text => column.to_string(),
        SqlFilterColumnKind::Unknown if !cast.casts_unknown() => column.to_string(),
        _ => cast.text(column, kind),
    };
    let escape = cast.like_escape();
    let pattern = format!("{prefix}{}{suffix}", escape_like_with(&unwrap_quotes(value), escape));
    // ClickHouse has no ESCAPE clause: its backslash is the escape of every pattern.
    let clause = if cast == TextCast::ClickHouse {
        String::new()
    } else {
        format!(" ESCAPE {}", sql_string_literal(dialect, &escape.to_string()))
    };
    format!(
        "{subject} {}LIKE {}{clause}",
        if negated { "NOT " } else { "" },
        sql_string_literal(dialect, &pattern),
    )
}

/// "Contains" / "does not contain": over an array column, a test of its elements where the engine
/// has one; otherwise a `LIKE` (over the column cast to text unless it is text).
fn contains_condition(
    dialect: SqlDialect,
    cast: TextCast,
    kind: SqlFilterColumnKind,
    column: &str,
    negated: bool,
    value: &str,
) -> String {
    if let SqlFilterColumnKind::Array { numeric } = kind {
        // PostgreSQL takes an untyped literal for any element type; ClickHouse and Trino need the element's.
        let element = if numeric && matches!(cast, TextCast::ClickHouse | TextCast::Trino) {
            literal(dialect, SqlFilterColumnKind::Number, value)
        } else {
            sql_string_literal(dialect, &unwrap_quotes(value))
        };
        if let Some(found) = cast.element_match(column, &element) {
            return if negated { format!("NOT ({found})") } else { found };
        }
    }
    like_condition(dialect, cast, kind, column, negated, ("%", "%"), value)
}

/// The condition of one rule, `None` when it is not [`SqlFilterRule::is_active`]. `LIKE` follows the
/// dialect's flags, as for a connection that is not known; [`rule_condition_with`] says which engine's
/// cast to use.
#[cfg(test)]
pub fn rule_condition(
    dialect: SqlDialect,
    kind: SqlFilterColumnKind,
    rule: &SqlFilterRule,
) -> Option<String> {
    rule_condition_with(dialect, TextCast::of_flags(dialect), kind, rule)
}

/// [`rule_condition`] for an engine whose cast to text is `cast`.
pub fn rule_condition_with(
    dialect: SqlDialect,
    cast: TextCast,
    kind: SqlFilterColumnKind,
    rule: &SqlFilterRule,
) -> Option<String> {
    if !rule.is_active() {
        return None;
    }
    let column = dialect.quote(&rule.column);
    let col = column.as_str();
    let value = || literal_for(dialect, cast, kind, &rule.value);
    let compare = |operator: &str| format!("{col} {operator} {}", value());
    Some(match rule.mode {
        SqlFilterMode::IsMissing => format!("{col} IS MISSING"),
        SqlFilterMode::IsNotMissing => format!("{col} IS NOT MISSING"),
        SqlFilterMode::Like | SqlFilterMode::NotLike if cast == TextCast::PartiQl => {
            // An element of a set is of the set's own type; everything else is matched as text.
            let element = match kind {
                SqlFilterColumnKind::Array { numeric: true } => literal(dialect, SqlFilterColumnKind::Number, &rule.value),
                _ => sql_string_literal(dialect, &unwrap_quotes(&rule.value)),
            };
            let not = if rule.mode == SqlFilterMode::NotLike { "NOT " } else { "" };
            format!("{not}contains({col}, {element})")
        }
        SqlFilterMode::BeginsWith if cast == TextCast::PartiQl => {
            format!("begins_with({col}, {})", sql_string_literal(dialect, &unwrap_quotes(&rule.value)))
        }
        SqlFilterMode::Equals => compare("="),
        SqlFilterMode::NotEquals => compare("<>"),
        SqlFilterMode::LessThan => compare("<"),
        SqlFilterMode::LessThanOrEqual => compare("<="),
        SqlFilterMode::GreaterThan => compare(">"),
        SqlFilterMode::GreaterThanOrEqual => compare(">="),
        SqlFilterMode::IsNull => format!("{col} IS NULL"),
        SqlFilterMode::IsNotNull => format!("{col} IS NOT NULL"),
        SqlFilterMode::IsBlank if kind.holds_empty_string() => {
            format!("({col} IS NULL OR {col} = '')")
        }
        SqlFilterMode::IsBlank => format!("{col} IS NULL"),
        SqlFilterMode::IsNotBlank if kind.holds_empty_string() => {
            format!("({col} IS NOT NULL AND {col} <> '')")
        }
        SqlFilterMode::IsNotBlank => format!("{col} IS NOT NULL"),
        SqlFilterMode::Like => contains_condition(dialect, cast, kind, col, false, &rule.value),
        SqlFilterMode::NotLike => contains_condition(dialect, cast, kind, col, true, &rule.value),
        SqlFilterMode::BeginsWith => {
            like_condition(dialect, cast, kind, col, false, ("", "%"), &rule.value)
        }
        SqlFilterMode::EndsWith => {
            like_condition(dialect, cast, kind, col, false, ("%", ""), &rule.value)
        }
        SqlFilterMode::In | SqlFilterMode::NotIn => {
            let negated = rule.mode == SqlFilterMode::NotIn;
            let mut has_null = false;
            let mut literals: Vec<String> = Vec::new();
            for (item, quoted) in split_list(&rule.value) {
                if !quoted && item.eq_ignore_ascii_case("null") {
                    has_null = true;
                    continue;
                }
                let literal = literal_of_for(dialect, cast, kind, &item);
                if !literals.contains(&literal) {
                    literals.push(literal);
                }
            }
            let list = literals.join(", ");
            match (negated, literals.is_empty(), has_null) {
                (true, false, false) if cast == TextCast::PartiQl => format!("NOT ({col} IN ({list}))"),
                (true, false, true) if cast == TextCast::PartiQl => format!("({col} IS NOT NULL AND NOT ({col} IN ({list})))"),
                (false, false, false) => format!("{col} IN ({list})"),
                (false, false, true) => format!("({col} IS NULL OR {col} IN ({list}))"),
                (false, true, _) => format!("{col} IS NULL"),
                (true, false, false) => format!("{col} NOT IN ({list})"),
                (true, false, true) => {
                    format!("({col} IS NOT NULL AND {col} NOT IN ({list}))")
                }
                (true, true, _) => format!("{col} IS NOT NULL"),
            }
        }
        SqlFilterMode::Between if cast == TextCast::Cql => {
            format!("{col} >= {} AND {col} <= {}", value(), literal_for(dialect, cast, kind, &rule.end_value))
        }
        SqlFilterMode::NotBetween if cast == TextCast::PartiQl => {
            format!("NOT ({col} BETWEEN {} AND {})", value(), literal_for(dialect, cast, kind, &rule.end_value))
        }
        SqlFilterMode::Between | SqlFilterMode::NotBetween => format!(
            "{col} {}BETWEEN {} AND {}",
            if rule.mode == SqlFilterMode::NotBetween {
                "NOT "
            } else {
                ""
            },
            value(),
            literal_for(dialect, cast, kind, &rule.end_value),
        ),
    })
}

/// WHERE fragment (no keyword) for all active rules; empty when none is.
#[cfg(test)]
pub fn build_where(
    dialect: SqlDialect,
    rules: &[SqlFilterRule],
    kind_of: impl Fn(&str) -> SqlFilterColumnKind,
) -> Result<String, String> {
    build_where_with(dialect, TextCast::of_flags(dialect), rules, kind_of)
}

/// [`build_where`] for an engine whose cast to text is `cast`.
pub fn build_where_with(
    dialect: SqlDialect,
    cast: TextCast,
    rules: &[SqlFilterRule],
    kind_of: impl Fn(&str) -> SqlFilterColumnKind,
) -> Result<String, String> {
    if cast == TextCast::Cql {
        if let Some(refusal) = cql_refusal(rules) {
            return Err(refusal);
        }
    }
    if cast == TextCast::PartiQl && rules.iter().any(|rule| rule.is_active() && rule.mode == SqlFilterMode::EndsWith) {
        return Err("DynamoDB has no \"ends with\": use \"Contains\" or \"Begins with\"".to_owned());
    }
    for rule in rules.iter().filter(|rule| rule.is_active()) {
        let has_nul = rule.value.contains('\0') || rule.end_value.contains('\0');
        if has_nul {
            return Err(format!(
                "Filter value for \"{}\" contains a NUL character",
                rule.column
            ));
        }
    }
    // DynamoDB's PartiQL has no binary literal: the driver sends a binary value only for a `WHERE` it reads itself, which is
    // conditions joined by `AND`, none of them negated.
    let mut active = rules.iter().filter(|rule| rule.is_active());
    let all_and = rules.iter().filter(|rule| rule.is_active()).skip(1).all(|rule| rule.conjunction == SqlFilterConjunction::And);
    let negated = |mode| matches!(mode, SqlFilterMode::NotIn | SqlFilterMode::NotBetween | SqlFilterMode::NotLike);
    if cast == TextCast::PartiQl
        && (!all_and || rules.iter().any(|rule| rule.is_active() && negated(rule.mode)))
        && active.any(|rule| kind_of(&rule.column) == SqlFilterColumnKind::Other && rule.value.split(',').chain([rule.end_value.as_str()]).any(is_hex_bytes))
    {
        return Err("DynamoDB's PartiQL has no binary literal: a binary value filters only in conditions joined by AND, none of them negated".to_owned());
    }
    let conditions: Vec<(SqlFilterConjunction, String)> = rules
        .iter()
        .filter_map(|rule| {
            rule_condition_with(dialect, cast, kind_of(&rule.column), rule)
                .map(|condition| (rule.conjunction, condition))
        })
        .collect();
    let multiple = conditions.len() > 1;
    let mut result = String::new();
    let mut last: Option<SqlFilterConjunction> = None;
    for (index, (conjunction, condition)) in conditions.into_iter().enumerate() {
        // `x BETWEEN a AND b AND y` reads badly; fence it when combined (CQL has none: its range is two comparisons, which need no fence).
        // DynamoDB's driver reads an `AND` chain itself and takes no parentheses in one.
        let condition = if multiple && condition.contains(" BETWEEN ") && !(cast == TextCast::PartiQl && all_and) {
            format!("({condition})")
        } else {
            condition
        };
        if index == 0 {
            result = condition;
            continue;
        }
        if last.is_some_and(|previous| previous != conjunction) {
            result = format!("({result})");
        }
        result = format!("{result} {} {condition}", conjunction.label());
        last = Some(conjunction);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    const POSTGRES: SqlDialect = SqlDialect::POSTGRES;
    const SQLITE: SqlDialect = SqlDialect::SQLITE;
    const MYSQL: SqlDialect = SqlDialect::MYSQL;
    use SqlFilterColumnKind as Kind;

    fn rule(column: &str, mode: SqlFilterMode, value: &str) -> SqlFilterRule {
        SqlFilterRule {
            id: 1,
            column: column.into(),
            mode,
            value: value.into(),
            ..Default::default()
        }
    }

    fn cond(dialect: SqlDialect, kind: Kind, column: &str, mode: SqlFilterMode, v: &str) -> String {
        rule_condition(dialect, kind, &rule(column, mode, v)).expect("complete rule")
    }

    /// Every mode against every dialect: the documented SQL table.
    #[test]
    fn every_mode_per_dialect() {
        use SqlFilterMode::*;
        // (mode, value, text-column SQL, number-column SQL) with `"c"` quoting for
        // PG/SQLite and backticks for MySQL substituted from the `Q` marker.
        let cases: [(SqlFilterMode, &str, &str, &str); 14] = [
            (Equals, "7", "Q = '7'", "Q = 7"),
            (NotEquals, "7", "Q <> '7'", "Q <> 7"),
            (LessThan, "7", "Q < '7'", "Q < 7"),
            (LessThanOrEqual, "7", "Q <= '7'", "Q <= 7"),
            (GreaterThan, "7", "Q > '7'", "Q > 7"),
            (GreaterThanOrEqual, "7", "Q >= '7'", "Q >= 7"),
            (IsNull, "", "Q IS NULL", "Q IS NULL"),
            (IsNotNull, "", "Q IS NOT NULL", "Q IS NOT NULL"),
            (IsBlank, "", "(Q IS NULL OR Q = '')", "Q IS NULL"),
            (IsNotBlank, "", "(Q IS NOT NULL AND Q <> '')", "Q IS NOT NULL"),
            (In, "1, 2,\n'x'", "Q IN ('1', '2', 'x')", "Q IN (1, 2, 'x')"),
            (NotIn, "1,2", "Q NOT IN ('1', '2')", "Q NOT IN (1, 2)"),
            (Between, "1", "Q BETWEEN '1' AND '9'", "Q BETWEEN 1 AND 9"),
            (NotBetween, "1", "Q NOT BETWEEN '1' AND '9'", "Q NOT BETWEEN 1 AND 9"),
        ];
        for dialect in [POSTGRES, SQLITE, MYSQL] {
            let q = dialect.quote("c");
            for (mode, value, text_sql, number_sql) in cases {
                let mut r = rule("c", mode, value);
                r.end_value = "9".into();
                let text = rule_condition(dialect, Kind::Text, &r).unwrap();
                assert_eq!(text, text_sql.replace('Q', &q), "{dialect:?} {mode:?} text");
                let number = rule_condition(dialect, Kind::Number, &r).unwrap();
                assert_eq!(number, number_sql.replace('Q', &q), "{dialect:?} {mode:?} number");
            }
        }
    }

    #[test]
    fn a_quoted_single_value_and_a_quoted_list_item_are_unquoted_the_same_way() {
        use SqlFilterMode::*;
        for dialect in [POSTGRES, SQLITE, MYSQL] {
            // `'O''Brien'` is the text O'Brien: one literal, not four quotes.
            let single = cond(dialect, Kind::Text, "n", Equals, "'O''Brien'");
            assert_eq!(single, format!("{} = 'O''Brien'", dialect.quote("n")));
            let list = cond(dialect, Kind::Text, "n", In, "'O''Brien', plain");
            assert_eq!(list, format!("{} IN ('O''Brien', 'plain')", dialect.quote("n")));
            // The double-quoted spelling un-doubles its own quote.
            let double = cond(dialect, Kind::Text, "n", Equals, r#""say ""hi""""#);
            assert_eq!(double, format!(r#"{} = 'say "hi"'"#, dialect.quote("n")));
            // LIKE reads the same text.
            let like = cond(dialect, Kind::Text, "n", BeginsWith, "'O''B'");
            assert!(like.contains("'O''B%'"), "{like}");
        }
        // Unquoted text and a lone quote are untouched.
        assert_eq!(unquote("O'Brien"), None);
        assert_eq!(unquote("'"), None);
        assert_eq!(unquote("''").as_deref(), Some(""));
    }

    #[test]
    fn dynamodb_filters_are_written_in_partiql() {
        use SqlFilterMode::*;
        let dialect = SqlDialect::DYNAMODB;
        assert_eq!(TextCast::for_connection(ConnectionKind::Dynamodb, dialect), TextCast::PartiQl);
        let say = |kind, mode, value: &str, end: &str| {
            let rule = SqlFilterRule { column: "a".into(), mode, value: value.into(), end_value: end.into(), ..SqlFilterRule::default() };
            rule_condition_with(dialect, TextCast::PartiQl, kind, &rule).unwrap()
        };
        assert_eq!(say(Kind::Text, Like, "it's 50%", ""), "contains(\"a\", 'it''s 50%')");
        assert_eq!(say(Kind::Text, NotLike, "x", ""), "NOT contains(\"a\", 'x')");
        assert_eq!(say(Kind::Array { numeric: true }, Like, "7", ""), "contains(\"a\", 7)");
        assert_eq!(say(Kind::Other, Like, "7", ""), "contains(\"a\", '7')");
        assert_eq!(say(Kind::Text, BeginsWith, "ab", ""), "begins_with(\"a\", 'ab')");
        assert_eq!(say(Kind::Text, IsMissing, "", ""), "\"a\" IS MISSING");
        assert_eq!(say(Kind::Text, IsNotMissing, "", ""), "\"a\" IS NOT MISSING");
        assert_eq!(say(Kind::Text, IsNull, "", ""), "\"a\" IS NULL");
        assert_eq!(say(Kind::Number, NotIn, "1, 2", ""), "NOT (\"a\" IN (1, 2))");
        assert_eq!(say(Kind::Number, NotBetween, "1", "5"), "NOT (\"a\" BETWEEN 1 AND 5)");
        assert_eq!(say(Kind::Other, Equals, "0x0aff", ""), "\"a\" = 0x0aff");
        assert_eq!(say(Kind::Boolean, Equals, "true", ""), "\"a\" = TRUE");

        // No `ends_with` there; the two modes of a missing attribute are offered to DynamoDB only.
        let offered = SqlFilterMode::offered(TextCast::PartiQl);
        assert!(offered.contains(&IsMissing) && offered.contains(&IsNotMissing) && !offered.contains(&EndsWith));
        assert_eq!(SqlFilterMode::offered(TextCast::MySql), SqlFilterMode::ALL);
        for mode in offered {
            assert_eq!(SqlFilterMode::from_label(mode.label()), Some(mode));
        }
        let ends = SqlFilterRule { column: "a".into(), mode: EndsWith, value: "x".into(), ..SqlFilterRule::default() };
        assert!(build_where_with(dialect, TextCast::PartiQl, &[ends], |_| Kind::Text).unwrap_err().contains("ends with"));
        // A binary value has no literal there: only the driver's own reading of an `AND` chain can send it.
        let rule = |column: &str, mode, value: &str, end: &str, conjunction| SqlFilterRule { column: column.into(), mode, value: value.into(), end_value: end.into(), conjunction, ..SqlFilterRule::default() };
        let kinds = |column: &str| if column == "raw" { Kind::Other } else { Kind::Number };
        let and = SqlFilterConjunction::And;
        let chain = [rule("raw", SqlFilterMode::Equals, "0x0aff", "", and), rule("n", SqlFilterMode::Between, "1", "2", and)];
        assert_eq!(build_where_with(dialect, TextCast::PartiQl, &chain, kinds).unwrap(), "\"raw\" = 0x0aff AND \"n\" BETWEEN 1 AND 2");
        for rules in [
            vec![rule("n", SqlFilterMode::Equals, "1", "", and), rule("raw", SqlFilterMode::Equals, "0x0aff", "", SqlFilterConjunction::Or)],
            vec![rule("raw", SqlFilterMode::NotIn, "0x0a, 0x0b", "", and)],
        ] {
            assert!(build_where_with(dialect, TextCast::PartiQl, &rules, kinds).unwrap_err().contains("binary"), "{rules:?}");
        }
    }

    #[test]
    fn a_backslash_follows_the_sessions_escape_mode() {
        use SqlFilterMode::*;
        let strict = SqlDialect {
            backslash_escapes: false,
            ..MYSQL
        };
        assert_eq!(cond(MYSQL, Kind::Text, "p", Equals, r"a\b"), r"`p` = 'a\\b'");
        assert_eq!(cond(strict, Kind::Text, "p", Equals, r"a\b"), r"`p` = 'a\b'");
        assert_eq!(sql_string_literal(MYSQL, r"a\b"), r"'a\\b'");
        assert_eq!(sql_string_literal(strict, r"a\b"), r"'a\b'");
    }

    #[test]
    fn like_modes_escape_wildcards_with_one_explicit_escape_character() {
        use SqlFilterMode::*;
        for dialect in [POSTGRES, SQLITE, MYSQL] {
            let q = dialect.quote("name");
            assert_eq!(
                cond(dialect, Kind::Text, "name", Like, "50%_off!"),
                format!("{q} LIKE '%50!%!_off!!%' ESCAPE '!'")
            );
            assert_eq!(
                cond(dialect, Kind::Text, "name", NotLike, "a"),
                format!("{q} NOT LIKE '%a%' ESCAPE '!'")
            );
            assert_eq!(
                cond(dialect, Kind::Text, "name", BeginsWith, "ab"),
                format!("{q} LIKE 'ab%' ESCAPE '!'")
            );
            assert_eq!(
                cond(dialect, Kind::Text, "name", EndsWith, "ab"),
                format!("{q} LIKE '%ab' ESCAPE '!'")
            );
        }
        // PostgreSQL: LIKE needs text, so a non-text column is cast; others are not.
        assert_eq!(
            cond(POSTGRES, Kind::Number, "id", Like, "1"),
            "\"id\"::text LIKE '%1%' ESCAPE '!'"
        );
        assert_eq!(
            cond(SQLITE, Kind::Number, "id", Like, "1"),
            "\"id\" LIKE '%1%' ESCAPE '!'"
        );
        assert_eq!(
            cond(MYSQL, Kind::Number, "id", Like, "1"),
            "`id` LIKE '%1%' ESCAPE '!'"
        );
    }

    /// Every engine with the cast of its own kind, as the builder gets them from the connection.
    fn engines() -> [(&'static str, SqlDialect, TextCast); 10] {
        let for_kind = |kind, dialect| TextCast::for_connection(kind, dialect);
        [
            ("postgres", POSTGRES, for_kind(ConnectionKind::Postgres, POSTGRES)),
            ("mysql", MYSQL, for_kind(ConnectionKind::Mysql, MYSQL)),
            ("mssql", SqlDialect::MSSQL, for_kind(ConnectionKind::Mssql, SqlDialect::MSSQL)),
            ("oracle", SqlDialect::ORACLE, for_kind(ConnectionKind::Oracle, SqlDialect::ORACLE)),
            ("db2", SqlDialect::DB2, for_kind(ConnectionKind::Db2, SqlDialect::DB2)),
            ("firebird", SqlDialect::FIREBIRD, for_kind(ConnectionKind::Firebird, SqlDialect::FIREBIRD)),
            ("trino", SqlDialect::TRINO, for_kind(ConnectionKind::Trino, SqlDialect::TRINO)),
            ("sqlite", SQLITE, for_kind(ConnectionKind::Sqlite, SQLITE)),
            ("duckdb", POSTGRES, for_kind(ConnectionKind::Duckdb, POSTGRES)),
            ("clickhouse", SqlDialect::CLICKHOUSE, for_kind(ConnectionKind::Clickhouse, SqlDialect::CLICKHOUSE)),
        ]
    }

    fn cond_with(
        (dialect, cast): (SqlDialect, TextCast),
        kind: Kind,
        mode: SqlFilterMode,
        value: &str,
    ) -> String {
        rule_condition_with(dialect, cast, kind, &rule("c", mode, value)).expect("complete rule")
    }

    #[test]
    fn contains_casts_a_non_text_column_to_text_in_each_engines_syntax() {
        use SqlFilterMode::{Like, NotLike};
        // (engine, the column as text); SQL Server reads a date or time in ISO (style 121), not as its `datetime` casts.
        let text_of = |name: &str, q: &str, kind: Kind| match name {
            "postgres" => format!("{q}::text"),
            "mysql" => format!("CAST({q} AS CHAR)"),
            "mssql" if kind == Kind::Temporal => format!("CONVERT(NVARCHAR(MAX), {q}, 121)"),
            "mssql" => format!("CAST({q} AS NVARCHAR(MAX))"),
            "oracle" => format!("TO_CHAR({q})"),
            "db2" => format!("VARCHAR({q})"),
            "firebird" => format!("CAST({q} AS VARCHAR(255))"),
            "sqlite" => q.to_string(),
            "trino" if kind == Kind::Json => format!("json_format({q})"),
            "duckdb" | "trino" => format!("CAST({q} AS VARCHAR)"),
            "clickhouse" => format!("toString({q})"),
            other => panic!("{other}"),
        };
        // ClickHouse has no ESCAPE clause (a syntax error there): its patterns escape with a backslash.
        let escape = |name: &str| if name == "clickhouse" { "" } else { " ESCAPE '!'" };
        for (name, dialect, cast) in engines() {
            let q = dialect.quote("c");
            let tail = escape(name);
            // Integers, numerics, dates and timestamps, uuid, json, booleans: all but the text column.
            for kind in [Kind::Number, Kind::Temporal, Kind::Boolean, Kind::Other, Kind::Json] {
                assert_eq!(
                    cond_with((dialect, cast), kind, Like, "7"),
                    format!("{} LIKE '%7%'{tail}", text_of(name, &q, kind)),
                    "{name} {kind:?}"
                );
                assert_eq!(
                    cond_with((dialect, cast), kind, NotLike, "7"),
                    format!("{} NOT LIKE '%7%'{tail}", text_of(name, &q, kind)),
                    "{name} {kind:?}"
                );
            }
            // A text column keeps the plain LIKE: its index can still be used.
            assert_eq!(
                cond_with((dialect, cast), Kind::Text, Like, "ab"),
                format!("{q} LIKE '%ab%'{tail}"),
                "{name} text"
            );
            assert_eq!(
                cond_with((dialect, cast), Kind::Text, SqlFilterMode::BeginsWith, "ab"),
                format!("{q} LIKE 'ab%'{tail}"),
                "{name} text"
            );
            // The cast is part of Begins with / Ends with too.
            assert_eq!(
                cond_with((dialect, cast), Kind::Number, SqlFilterMode::BeginsWith, "1"),
                format!("{} LIKE '1%'{tail}", text_of(name, &q, Kind::Number)),
                "{name} begins"
            );
        }
        // A column of unknown type is cast only where it always was (PostgreSQL).
        for (name, dialect, cast) in engines() {
            let q = dialect.quote("c");
            let expected = if name == "postgres" { format!("{q}::text") } else { q.clone() };
            assert_eq!(
                cond_with((dialect, cast), Kind::Unknown, Like, "x"),
                format!("{expected} LIKE '%x%'{}", escape(name)),
                "{name} unknown"
            );
        }
    }

    /// ClickHouse takes a backslash as the escape of its patterns (and of its string literals, so it is doubled
    /// in the text); the others say theirs with ESCAPE.
    #[test]
    fn clickhouse_escapes_a_pattern_with_a_backslash_and_no_escape_clause() {
        use SqlFilterMode::{BeginsWith, Like};
        let clickhouse = (SqlDialect::CLICKHOUSE, TextCast::ClickHouse);
        assert_eq!(cond_with(clickhouse, Kind::Text, Like, r"50%_off\"), r"`c` LIKE '%50\\%\\_off\\\\%'");
        assert_eq!(cond_with(clickhouse, Kind::Number, BeginsWith, "1_"), r"toString(`c`) LIKE '1\\_%'");
        // MySQL, spelling its backslashes the same way, still says ESCAPE.
        assert_eq!(
            cond_with((MYSQL, TextCast::MySql), Kind::Text, Like, r"50%_off\"),
            r"`c` LIKE '%50!%!_off\\%' ESCAPE '!'"
        );
    }

    /// CQL takes `=`, `<`, `<=`, `>`, `>=`, `IN` and a range joined by AND; a `uuid` and a blob are bare and a timestamp has its zone.
    #[test]
    fn cql_takes_comparisons_and_in_with_bare_uuids_and_zoned_timestamps_and_refuses_the_rest() {
        use SqlFilterMode::{Between, Equals, GreaterThanOrEqual, In, IsNull, Like, NotEquals};
        let cql = (SqlDialect::CASSANDRA, TextCast::Cql);
        let on = |kind, mode, value: &str| cond_with(cql, kind, mode, value);
        assert_eq!(on(Kind::Number, Equals, "5"), "\"c\" = 5");
        assert_eq!(on(Kind::Text, Equals, "it's"), "\"c\" = 'it''s'");
        assert_eq!(on(Kind::Other, Equals, "123e4567-e89b-12d3-a456-426614174000"), "\"c\" = 123e4567-e89b-12d3-a456-426614174000");
        assert_eq!(on(Kind::Other, Equals, "0x0a0b"), "\"c\" = 0x0a0b");
        assert_eq!(on(Kind::Other, Equals, "127.0.0.1"), "\"c\" = '127.0.0.1'");
        assert_eq!(on(Kind::Other, In, "123e4567-e89b-12d3-a456-426614174000, 'x'"), "\"c\" IN (123e4567-e89b-12d3-a456-426614174000, 'x')");
        assert_eq!(on(Kind::Temporal, GreaterThanOrEqual, "2024-01-31 10:00:00.5"), "\"c\" >= '2024-01-31 10:00:00.5+0000'");
        assert_eq!(on(Kind::Temporal, Equals, "2024-01-31"), "\"c\" = '2024-01-31'");
        assert_eq!(on(Kind::Temporal, Equals, "2024-01-31 10:00:00+0100"), "\"c\" = '2024-01-31 10:00:00+0100'");
        // A range is two comparisons: CQL has no BETWEEN.
        let range = SqlFilterRule { column: "c".into(), mode: Between, value: "1".into(), end_value: "9".into(), ..SqlFilterRule::default() };
        assert_eq!(rule_condition_with(cql.0, cql.1, Kind::Number, &range).unwrap(), "\"c\" >= 1 AND \"c\" <= 9");
        let build = |rules: &[SqlFilterRule]| build_where_with(cql.0, cql.1, rules, |_| Kind::Number);
        assert_eq!(build(&[rule("a", Equals, "1"), rule("b", In, "1, 2")]).unwrap(), "\"a\" = 1 AND \"b\" IN (1, 2)");
        assert!(build(&[rule("a", Like, "x")]).unwrap_err().contains("CQL cannot filter"));
        assert!(build(&[rule("a", NotEquals, "1")]).is_err() && build(&[rule("a", IsNull, "")]).is_err());
        assert!(build(&[rule("a", In, "1, null")]).unwrap_err().contains("NULL"));
        let mut or = rule("b", Equals, "2");
        or.conjunction = SqlFilterConjunction::Or;
        assert!(build(&[rule("a", Equals, "1"), or.clone()]).unwrap_err().contains("OR"));
        // The first rule's own join is not read, and an inactive rule is not judged.
        let mut first = rule("a", Equals, "1");
        first.conjunction = SqlFilterConjunction::Or;
        assert!(build(&[first]).is_ok());
        let mut off = rule("a", Like, "x");
        off.disabled = true;
        assert_eq!(build(&[off, rule("b", Equals, "2")]).unwrap(), "\"b\" = 2");
        assert_eq!(TextCast::for_connection(ConnectionKind::Cassandra, SqlDialect::CASSANDRA), TextCast::Cql);
    }

    /// Trino compares only what has the same type: a date, a time and a timestamp are typed literals, a number is bare.
    #[test]
    fn trino_writes_dates_times_and_timestamps_as_typed_literals() {
        use SqlFilterMode::{Between, Equals, GreaterThan, In};
        let trino = (SqlDialect::TRINO, TextCast::Trino);
        let on = |kind, mode, value: &str| cond_with(trino, kind, mode, value);
        assert_eq!(on(Kind::Temporal, GreaterThan, "2024-01-31"), "\"c\" > DATE '2024-01-31'");
        assert_eq!(on(Kind::Temporal, Equals, "'2024-01-31 10:00'"), "\"c\" = TIMESTAMP '2024-01-31 10:00'");
        assert_eq!(on(Kind::Temporal, Equals, "2024-01-31T10:00:00.25"), "\"c\" = TIMESTAMP '2024-01-31 10:00:00.25'");
        assert_eq!(on(Kind::Temporal, Equals, "2024-01-31 10:00:00 +07:00"), "\"c\" = TIMESTAMP '2024-01-31 10:00:00 +07:00'");
        assert_eq!(on(Kind::Temporal, Equals, "2024-01-31 10:00:00 Asia/Tokyo"), "\"c\" = TIMESTAMP '2024-01-31 10:00:00 Asia/Tokyo'");
        assert_eq!(on(Kind::Temporal, Equals, "10:00:00"), "\"c\" = TIME '10:00:00'");
        assert_eq!(on(Kind::Temporal, In, "2024-01-31, 2024-02-01"), "\"c\" IN (DATE '2024-01-31', DATE '2024-02-01')");
        let rule = SqlFilterRule { column: "c".into(), mode: Between, value: "2024-01-01".into(), end_value: "2024-12-31".into(), ..SqlFilterRule::default() };
        assert_eq!(rule_condition_with(trino.0, trino.1, Kind::Temporal, &rule).unwrap(), "\"c\" BETWEEN DATE '2024-01-01' AND DATE '2024-12-31'");
        // Text that is none of them, and any quote in it, stays a quoted string (the server says what it thinks).
        assert_eq!(on(Kind::Temporal, Equals, "yesterday"), "\"c\" = 'yesterday'");
        assert_eq!(on(Kind::Temporal, Equals, "2024-01-31' OR 1=1 --"), "\"c\" = '2024-01-31'' OR 1=1 --'");
        assert_eq!(on(Kind::Temporal, Equals, "2024-01-31 10:00:00 UTC'; DROP"), "\"c\" = '2024-01-31 10:00:00 UTC''; DROP'");
        // Numbers and text are as everywhere.
        assert_eq!(on(Kind::Number, Equals, "5"), "\"c\" = 5");
        assert_eq!(on(Kind::Text, Equals, "2024-01-31"), "\"c\" = '2024-01-31'");
        // Other engines keep the plain string.
        assert_eq!(cond_with((POSTGRES, TextCast::Postgres), Kind::Temporal, GreaterThan, "2024-01-31"), "\"c\" > '2024-01-31'");
    }

    #[test]
    fn contains_on_an_array_matches_its_elements_where_the_engine_can() {
        use SqlFilterMode::{Like, NotLike};
        let text_array = Kind::Array { numeric: false };
        let number_array = Kind::Array { numeric: true };
        for (name, dialect, cast) in engines() {
            let q = dialect.quote("c");
            let on = |kind, mode, value: &str| cond_with((dialect, cast), kind, mode, value);
            match name {
                // `= ANY` takes an untyped literal, so a quoted '5' fits an integer[] and a text[].
                "postgres" => {
                    assert_eq!(on(text_array, Like, "a'b"), format!("'a''b' = ANY({q})"));
                    assert_eq!(on(number_array, Like, "5"), format!("'5' = ANY({q})"));
                    assert_eq!(on(text_array, NotLike, "x"), format!("NOT ('x' = ANY({q}))"));
                }
                // ClickHouse's `has` needs the element's own type.
                "clickhouse" => {
                    assert_eq!(on(text_array, Like, "a'b"), format!("has({q}, 'a''b')"));
                    assert_eq!(on(number_array, Like, "5"), format!("has({q}, 5)"));
                    assert_eq!(on(number_array, Like, "x"), format!("has({q}, 'x')"));
                    assert_eq!(on(text_array, NotLike, "5"), format!("NOT (has({q}, '5'))"));
                }
                // `contains` needs the element's own type, as ClickHouse's `has` does.
                "trino" => {
                    assert_eq!(on(text_array, Like, "a'b"), format!("contains({q}, 'a''b')"));
                    assert_eq!(on(number_array, Like, "5"), format!("contains({q}, 5)"));
                    assert_eq!(on(text_array, NotLike, "5"), format!("NOT (contains({q}, '5'))"));
                }
                // No element test: the array is read as its text.
                _ => {
                    let like = on(text_array, Like, "x");
                    assert!(like.ends_with("LIKE '%x%' ESCAPE '!'"), "{name}: {like}");
                    assert!(like.contains(&q), "{name}: {like}");
                    // SQLite's LIKE reads any value as text; the others cast.
                    assert_eq!(like == format!("{q} LIKE '%x%' ESCAPE '!'"), name == "sqlite", "{name}: {like}");
                }
            }
        }
        // Begins with / Ends with on an array are not an element match: they stay a LIKE over its text.
        assert_eq!(
            cond_with((POSTGRES, TextCast::Postgres), text_array, SqlFilterMode::BeginsWith, "a"),
            "\"c\"::text LIKE 'a%' ESCAPE '!'"
        );
    }

    #[test]
    fn a_dialect_alone_casts_only_where_it_says_like_needs_text() {
        // `rule_condition` has no connection: it follows the flag, as it did before the engines had a cast.
        assert_eq!(TextCast::of_flags(POSTGRES), TextCast::Postgres);
        for dialect in [SQLITE, MYSQL, SqlDialect::MSSQL, SqlDialect::ORACLE, SqlDialect::CLICKHOUSE] {
            assert_eq!(TextCast::of_flags(dialect), TextCast::None);
        }
        // Engines that speak PostgreSQL's dialect (and any kind with no cast of its own) keep its cast.
        assert_eq!(TextCast::for_connection(ConnectionKind::Postgres, POSTGRES), TextCast::Postgres);
        assert_eq!(TextCast::for_connection(ConnectionKind::Mongodb, POSTGRES), TextCast::Postgres);
    }

    #[test]
    fn in_list_handles_null_quotes_duplicates_and_empty_items() {
        use SqlFilterMode::*;
        assert_eq!(
            cond(POSTGRES, Kind::Text, "s", In, "null, 'a,b', \"it's\", a, a,, "),
            "(\"s\" IS NULL OR \"s\" IN ('a,b', 'it''s', 'a'))"
        );
        assert_eq!(
            cond(POSTGRES, Kind::Text, "s", NotIn, "NULL,a"),
            "(\"s\" IS NOT NULL AND \"s\" NOT IN ('a'))"
        );
        assert_eq!(cond(POSTGRES, Kind::Text, "s", In, "null"), "\"s\" IS NULL");
        assert_eq!(cond(POSTGRES, Kind::Text, "s", NotIn, "null"), "\"s\" IS NOT NULL");
        // A quoted null is the text "null".
        assert_eq!(cond(POSTGRES, Kind::Text, "s", In, "'null'"), "\"s\" IN ('null')");
    }

    #[test]
    fn literals_follow_the_column_type() {
        use SqlFilterMode::{Equals, GreaterThan};
        assert_eq!(cond(POSTGRES, Kind::Number, "n", Equals, "-12.5e3"), "\"n\" = -12.5e3");
        // Not a strict number: quoted, never bare.
        for bad in ["1 OR 1=1", "0x10", "1_000", "inf", "NaN", "1e", ".", "--1", "1.2.3", "٣"] {
            assert_eq!(
                cond(POSTGRES, Kind::Number, "n", Equals, bad),
                format!("\"n\" = '{bad}'"),
                "{bad}"
            );
        }
        assert_eq!(cond(POSTGRES, Kind::Text, "s", Equals, "12"), "\"s\" = '12'");
        assert_eq!(cond(POSTGRES, Kind::Unknown, "s", Equals, "12"), "\"s\" = 12");
        assert_eq!(cond(POSTGRES, Kind::Unknown, "s", Equals, "ab"), "\"s\" = 'ab'");
        assert_eq!(cond(POSTGRES, Kind::Boolean, "b", Equals, "TRUE"), "\"b\" = TRUE");
        assert_eq!(cond(SQLITE, Kind::Boolean, "b", Equals, "false"), "\"b\" = FALSE");
        assert_eq!(cond(POSTGRES, Kind::Boolean, "b", Equals, "yes"), "\"b\" = 'yes'");
        assert_eq!(
            cond(POSTGRES, Kind::Temporal, "t", GreaterThan, "2024-01-01"),
            "\"t\" > '2024-01-01'"
        );
        // Surrounding matching quotes are optional.
        assert_eq!(cond(POSTGRES, Kind::Text, "s", Equals, "'abc'"), "\"s\" = 'abc'");
        assert_eq!(cond(POSTGRES, Kind::Number, "n", Equals, "'5'"), "\"n\" = 5");
        // Blank on a non-text column never compares with ''.
        assert_eq!(
            cond(POSTGRES, Kind::Temporal, "t", SqlFilterMode::IsBlank, ""),
            "\"t\" IS NULL"
        );
        assert_eq!(cond(POSTGRES, Kind::Other, "u", SqlFilterMode::IsNotBlank, ""), "\"u\" IS NOT NULL");
    }

    #[test]
    fn disabled_and_incomplete_rules_are_skipped() {
        use SqlFilterMode::*;
        let mut disabled = rule("a", Equals, "1");
        disabled.disabled = true;
        assert_eq!(rule_condition(POSTGRES, Kind::Text, &disabled), None);
        for incomplete in [
            rule("a", Equals, "  "),
            rule("", Equals, "1"),
            rule("a", In, " , ,"),
            rule("a", Between, "1"),
            SqlFilterRule {
                end_value: "2".into(),
                ..rule("a", Between, "")
            },
        ] {
            assert!(!incomplete.is_complete(), "{incomplete:?}");
            assert_eq!(rule_condition(POSTGRES, Kind::Text, &incomplete), None);
        }
        assert!(rule("a", IsNull, "").is_complete());
        let sql = build_where(POSTGRES, &[disabled, rule("b", IsNull, "")], |_| Kind::Text).unwrap();
        assert_eq!(sql, "\"b\" IS NULL");
        assert_eq!(build_where(POSTGRES, &[], |_| Kind::Text).unwrap(), "");
    }

    #[test]
    fn conjunctions_fold_left_without_redundant_parentheses() {
        use SqlFilterConjunction::{And, Or};
        use SqlFilterMode::*;
        let with = |column: &str, mode, value: &str, conjunction| SqlFilterRule {
            conjunction,
            ..rule(column, mode, value)
        };
        let build = |rules: &[SqlFilterRule]| build_where(POSTGRES, rules, |_| Kind::Text).unwrap();
        let (a, b, c) = (
            with("a", Equals, "1", And),
            with("b", Equals, "2", And),
            with("c", Equals, "3", And),
        );
        assert_eq!(build(std::slice::from_ref(&a)), "\"a\" = '1'");
        assert_eq!(
            build(&[a.clone(), b.clone(), c.clone()]),
            "\"a\" = '1' AND \"b\" = '2' AND \"c\" = '3'"
        );
        let b_or = SqlFilterRule { conjunction: Or, ..b.clone() };
        let c_or = SqlFilterRule { conjunction: Or, ..c.clone() };
        assert_eq!(
            build(&[a.clone(), b_or.clone(), c_or.clone()]),
            "\"a\" = '1' OR \"b\" = '2' OR \"c\" = '3'"
        );
        // a AND b OR c  ==  ((a) AND (b)) OR (c)
        assert_eq!(
            build(&[a.clone(), b.clone(), c_or.clone()]),
            "(\"a\" = '1' AND \"b\" = '2') OR \"c\" = '3'"
        );
        // a OR b AND c  ==  ((a) OR (b)) AND (c)
        assert_eq!(
            build(&[a.clone(), b_or, c.clone()]),
            "(\"a\" = '1' OR \"b\" = '2') AND \"c\" = '3'"
        );
        // Skipped rules do not take part in the fold (their conjunction is dropped).
        let skipped = SqlFilterRule { disabled: true, ..b };
        assert_eq!(
            build(&[a, skipped, c_or]),
            "\"a\" = '1' OR \"c\" = '3'"
        );
        // BETWEEN is fenced when combined, bare when alone.
        let mut between = rule("n", Between, "1");
        between.end_value = "2".into();
        assert_eq!(build(&[between.clone()]), "\"n\" BETWEEN '1' AND '2'");
        assert_eq!(
            build(&[between, with("b", Equals, "2", And)]),
            "(\"n\" BETWEEN '1' AND '2') AND \"b\" = '2'"
        );
    }

    /// Nasty values yield fragments that pass the table-tab validator and in
    /// which the user text stays inside one string literal.
    #[test]
    fn nasty_values_stay_inside_a_literal_and_pass_the_fragment_validator() {
        let nasty = [
            "'",
            "''",
            "O'Reilly",
            "a' OR '1'='1",
            "x'; DROP TABLE orders; --",
            "-- comment",
            "/* c */",
            ";",
            "100%",
            "snake_case",
            "back\\slash",
            "end\\",
            "\\'",
            "!escape!",
            "\"quoted\"",
            "`tick`",
            "(",
            ")",
            "日本語 ünïcödé 🎉",
            "line1 line2",
            "tab\there",
        ];
        for (_, dialect, cast) in engines() {
            for kind in [
                Kind::Text,
                Kind::Number,
                Kind::Unknown,
                Kind::Boolean,
                Kind::Temporal,
                Kind::Other,
                Kind::Array { numeric: false },
                Kind::Array { numeric: true },
            ] {
                for mode in SqlFilterMode::ALL {
                    for value in nasty {
                        let mut r = rule("na\"me`x", mode, value);
                        r.end_value = value.into();
                        let Some(sql) = rule_condition_with(dialect, cast, kind, &r) else {
                            continue; // e.g. a list of nothing
                        };
                        crate::sql_table::validate_fragment(dialect, "WHERE", &sql)
                            .unwrap_or_else(|e| panic!("{dialect:?} {kind:?} {mode:?} {value:?}: {e}\n{sql}"));
                        // Outside string literals the SQL contains no user text.
                        let outside = strip_string_literals(&sql);
                        for needle in ["DROP", "OR '1'", "comment", "日本語", "line1"] {
                            assert!(!outside.contains(needle), "{needle} leaked: {sql}");
                        }
                    }
                }
            }
        }
    }

    /// SQL with every `'...'` literal (with `''`) removed.
    fn strip_string_literals(sql: &str) -> String {
        let mut out = String::new();
        let mut chars = sql.chars().peekable();
        let mut in_string = false;
        while let Some(ch) = chars.next() {
            if in_string {
                if ch == '\'' {
                    if chars.peek() == Some(&'\'') {
                        chars.next();
                    } else {
                        in_string = false;
                    }
                }
            } else if ch == '\'' {
                in_string = true;
            } else {
                out.push(ch);
            }
        }
        out
    }

    #[test]
    fn string_literal_escaping_per_dialect() {
        assert_eq!(sql_string_literal(POSTGRES, "a'b\\c"), "'a''b\\c'");
        assert_eq!(sql_string_literal(SQLITE, "a'b\\c"), "'a''b\\c'");
        assert_eq!(sql_string_literal(MYSQL, "a'b\\c"), "'a''b\\\\c'");
        assert_eq!(sql_string_literal(POSTGRES, ""), "''");
    }

    /// SQL Server converts a literal without `N` to the database's code page, and what that page lacks becomes `?`.
    /// ASCII stays without it (`N` on an ASCII key of a `VARCHAR` column can stop an index seek).
    #[test]
    fn sql_server_text_outside_ascii_is_a_national_literal_and_no_other_engine_writes_one() {
        let mssql = SqlDialect::for_kind(ConnectionKind::Mssql);
        for (text, literal) in [
            ("Đặng", "N'Đặng'"),
            ("東京", "N'東京'"),
            ("🙂", "N'🙂'"),
            ("it's Đặng", "N'it''s Đặng'"),
            ("Dang", "'Dang'"),
            ("it's", "'it''s'"),
            ("", "''"),
        ] {
            assert_eq!(sql_string_literal(mssql, text), literal, "{text:?}");
        }
        for kind in ConnectionKind::ALL.into_iter().filter(|kind| *kind != ConnectionKind::Mssql) {
            assert_eq!(sql_string_literal(SqlDialect::for_kind(kind), "Đặng 東京 🙂"), "'Đặng 東京 🙂'", "{kind:?}");
        }
    }

    #[test]
    fn sql_server_filters_on_text_outside_ascii_compare_national_literals() {
        use SqlFilterMode::{BeginsWith, Between, Equals, In, Like, NotEquals};
        let mssql = SqlDialect::MSSQL;
        let cast = TextCast::SqlServer;
        let condition = |mode, value: &str, end: &str| {
            let mut rule = rule("c", mode, value);
            rule.end_value = end.into();
            rule_condition_with(mssql, cast, Kind::Text, &rule).expect("complete rule")
        };
        assert_eq!(condition(Equals, "Đặng", ""), "\"c\" = N'Đặng'");
        assert_eq!(condition(NotEquals, "'東京'", ""), "\"c\" <> N'東京'");
        assert_eq!(condition(Equals, "Dang", ""), "\"c\" = 'Dang'");
        assert_eq!(condition(In, "Đặng, Dang, 🙂", ""), "\"c\" IN (N'Đặng', 'Dang', N'🙂')");
        assert_eq!(condition(Between, "a", "東京"), "\"c\" BETWEEN 'a' AND N'東京'");
        assert!(condition(Like, "Đặng", "").contains(" LIKE N'%Đặng%' ESCAPE '!'"), "{}", condition(Like, "Đặng", ""));
        assert!(condition(BeginsWith, "Da", "").contains(" LIKE 'Da%' ESCAPE '!'"), "{}", condition(BeginsWith, "Da", ""));
        assert_eq!(sql_national_literal("it's Đặng"), "N'it''s Đặng'", "one prefix, whatever the text");
        assert_eq!(sql_national_literal("Dang"), "N'Dang'");
    }

    #[test]
    fn nul_characters_are_rejected() {
        let rules = [rule("a", SqlFilterMode::Equals, "x\0y")];
        let error = build_where(POSTGRES, &rules, |_| Kind::Text).unwrap_err();
        assert!(error.contains("NUL"), "{error}");
    }

    #[test]
    fn numeric_literal_grammar() {
        for ok in ["0", "7", "-7", "+7", "7.5", ".5", "7.", "1e5", "1E-5", "-1.5e+10"] {
            assert!(is_numeric_literal(ok), "{ok}");
        }
        for bad in ["", "-", "+", ".", "e5", "1e", "1e+", "1 ", " 1", "1,5", "0x1", "1f"] {
            assert!(!is_numeric_literal(bad), "{bad:?}");
        }
    }

    #[test]
    fn state_manages_rules_and_moves() {
        let mut state = SqlFilterState::default();
        let a = state.add_rule("a");
        let b = state.add_rule("b");
        let c = state.add_rule("c");
        assert_eq!((a, b, c), (1, 2, 3));
        assert!(state.move_rule(c, 0));
        assert_eq!(
            state.rules.iter().map(|r| r.column.as_str()).collect::<Vec<_>>(),
            ["c", "a", "b"]
        );
        assert!(state.move_rule(c, 99), "clamped to the end");
        assert_eq!(state.rules.last().unwrap().id, c);
        assert!(!state.move_rule(c, 2), "already there");
        assert!(!state.move_rule(42, 0));
        state.remove_rule(b);
        assert_eq!(state.rules.len(), 2);
        // Ids never collide with surviving rules.
        assert_eq!(state.add_rule("d"), c + 1);
        // from_saved repairs zero / duplicate ids.
        let fixed = SqlFilterState::from_saved(
            vec![
                SqlFilterRule { id: 0, ..Default::default() },
                SqlFilterRule { id: 5, ..Default::default() },
                SqlFilterRule { id: 5, ..Default::default() },
            ],
            None,
        );
        let mut ids: Vec<u64> = fixed.rules.iter().map(|r| r.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 3);
        assert!(!ids.contains(&0));
    }

    #[test]
    fn rules_round_trip_through_json_and_old_files_default() {
        let mut r = rule("c", SqlFilterMode::NotBetween, "1");
        r.end_value = "2".into();
        r.conjunction = SqlFilterConjunction::Or;
        r.disabled = true;
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"not-between\"") && json.contains("\"or\""), "{json}");
        assert_eq!(serde_json::from_str::<SqlFilterRule>(&json).unwrap(), r);
        let sparse: SqlFilterRule = serde_json::from_str(r#"{"id":3,"column":"x"}"#).unwrap();
        assert_eq!(sparse.mode, SqlFilterMode::Equals);
        assert!(!sparse.disabled);
    }

    #[test]
    fn mode_labels_are_unique_and_round_trip() {
        for mode in SqlFilterMode::ALL {
            assert_eq!(SqlFilterMode::from_label(mode.label()), Some(mode));
        }
        let labels: std::collections::HashSet<_> =
            SqlFilterMode::ALL.iter().map(|mode| mode.label()).collect();
        assert_eq!(labels.len(), SqlFilterMode::ALL.len());
        assert_eq!(SqlFilterMode::from_label("nope"), None);
    }

}
