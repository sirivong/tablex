//! Filters into queries. A dashboard's filters are typed values (text, number, date, date range, choice); a widget's query names
//! them and this module writes them in, as literals the connection's language reads as data, never as text:
//!
//! * SQL: `:name` / `${name}`, found and bound by `sql_params` (the lexer of the connection's dialect finds them, so a `:name` in a
//!   string or a comment is none; a text is quoted and escaped for the dialect, a number is checked to be one, a date is parsed
//!   and written back as `'YYYY-MM-DD'`). No driver takes bound values in a request, so the quoting there is the one barrier,
//!   and nothing of a filter is ever spliced in as it was typed.
//! * MongoDB scripts and Redis commands: `${name}`, replaced by a JSON string (MongoDB) or a quoted argument (Redis), a number as
//!   itself, an empty number or date as `null` / `""`.
//!
//! A date range `name` is two values, `name_from` and `name_to`. An empty number or date is NULL, so a query can say
//! `(:min IS NULL OR amount >= :min)`.

use crate::sql_params::{self, Value, ValueKind};
use chrono::NaiveDate;
use engine_connect::dashboard::{Filter, FilterKind};
use engine_driver_kit::sql::SqlLexOptions;
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

/// How the text of a query reads a filter.
#[derive(Clone, Copy)]
pub enum Reads<'a> {
    Sql(&'a SqlLexOptions),
    /// SQL as above, where a text that is not ASCII is `N'…'`.
    SqlServer(&'a SqlLexOptions),
    Mongo,
    Redis,
}

/// Why a query cannot be written with the filters' values. Nothing is run then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindError {
    /// The query names a value no filter gives.
    Unknown(String),
    /// A number that is not one.
    NotANumber { filter: String },
    /// A date that is not `YYYY-MM-DD`.
    NotADate { filter: String },
    /// A choice that is not one of the filter's choices.
    NotAChoice { filter: String },
    /// A text with a NUL character, which no server takes.
    Nul { filter: String },
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(name) => write!(f, "{}", t!("user_dashboard.bind_unknown", name = name)),
            Self::NotANumber { filter } => write!(f, "{}", t!("user_dashboard.bind_not_a_number", filter = filter)),
            Self::NotADate { filter } => write!(f, "{}", t!("user_dashboard.bind_not_a_date", filter = filter)),
            Self::NotAChoice { filter } => write!(f, "{}", t!("user_dashboard.bind_not_a_choice", filter = filter)),
            Self::Nul { filter } => write!(f, "{}", t!("user_dashboard.bind_nul", filter = filter)),
        }
    }
}

impl std::error::Error for BindError {}

/// A filter's name must be a plain word: it is what a query writes after `:` or inside `${}`.
pub fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_alphabetic() || first == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// What each filter starts with: its default.
pub fn defaults(filters: &[Filter]) -> BTreeMap<String, String> {
    filters.iter().map(|filter| (filter.name.clone(), filter.default.clone())).collect()
}

/// The two ends of a date range text (`a..b`); either may be empty.
pub fn split_range(text: &str) -> (&str, &str) {
    text.split_once("..").map_or((text.trim(), ""), |(from, to)| (from.trim(), to.trim()))
}

fn date(filter: &str, text: &str) -> Result<Value, BindError> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(Value { kind: ValueKind::Null, text: String::new() });
    }
    let parsed = NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| BindError::NotADate { filter: filter.to_owned() })?;
    Ok(Value { kind: ValueKind::Text, text: parsed.format("%Y-%m-%d").to_string() })
}

/// The values of the filters as `current` holds them (a filter with no entry has its default), by the name a query writes.
pub fn values(filters: &[Filter], current: &BTreeMap<String, String>) -> Result<HashMap<String, Value>, BindError> {
    let mut out = HashMap::new();
    for filter in filters {
        let text = current.get(&filter.name).map_or(filter.default.as_str(), String::as_str);
        let name = &filter.name;
        match filter.filter_kind() {
            FilterKind::Text => {
                if text.contains('\0') {
                    return Err(BindError::Nul { filter: name.clone() });
                }
                out.insert(name.clone(), Value { kind: ValueKind::Text, text: text.to_owned() });
            }
            FilterKind::Choice => {
                if !filter.choices.is_empty() && !text.is_empty() && !filter.choices.iter().any(|choice| choice == text) {
                    return Err(BindError::NotAChoice { filter: name.clone() });
                }
                out.insert(name.clone(), Value { kind: ValueKind::Text, text: text.to_owned() });
            }
            FilterKind::Number => {
                let text = text.trim();
                let value = if text.is_empty() {
                    Value { kind: ValueKind::Null, text: String::new() }
                } else if sql_params::is_number(text) {
                    Value { kind: ValueKind::Number, text: text.to_owned() }
                } else {
                    return Err(BindError::NotANumber { filter: name.clone() });
                };
                out.insert(name.clone(), value);
            }
            FilterKind::Date => {
                out.insert(name.clone(), date(name, text)?);
            }
            FilterKind::DateRange => {
                let (from, to) = split_range(text);
                out.insert(format!("{name}_from"), date(name, from)?);
                out.insert(format!("{name}_to"), date(name, to)?);
            }
        }
    }
    Ok(out)
}

/// `${name}` of a MongoDB script or a Redis command: the name and the span.
fn braced(text: &str) -> Vec<(String, Range<usize>)> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(open) = text[at..].find("${") {
        let start = at + open;
        let Some(close) = text[start + 2..].find('}') else { break };
        let name = &text[start + 2..start + 2 + close];
        if is_valid_name(name) {
            found.push((name.to_owned(), start..start + 2 + close + 1));
            at = start + 2 + close + 1;
        } else {
            at = start + 2;
        }
    }
    found
}

/// The names `query` writes, each once, in order.
pub fn referenced(query: &str, reads: Reads<'_>) -> Vec<String> {
    let mut names: Vec<String> = match reads {
        Reads::Sql(lex) | Reads::SqlServer(lex) => sql_params::find(query, lex).into_iter().map(|parameter| parameter.name).collect(),
        Reads::Mongo | Reads::Redis => braced(query).into_iter().map(|(name, _)| name).collect(),
    };
    let mut seen = std::collections::HashSet::new();
    names.retain(|name| seen.insert(name.clone()));
    names
}

/// The names of the filters `query` uses (`period_from` is the filter `period`), in the dashboard's order.
pub fn filters_used(query: &str, reads: Reads<'_>, filters: &[Filter]) -> Vec<String> {
    let names = referenced(query, reads);
    filters
        .iter()
        .filter(|filter| {
            names.iter().any(|name| {
                *name == filter.name || (filter.filter_kind() == FilterKind::DateRange && (*name == format!("{}_from", filter.name) || *name == format!("{}_to", filter.name)))
            })
        })
        .map(|filter| filter.name.clone())
        .collect()
}

fn literal(value: &Value, reads: Reads<'_>) -> String {
    match (reads, value.kind) {
        (Reads::Mongo, ValueKind::Null) => "null".to_owned(),
        (Reads::Redis, ValueKind::Null) => "\"\"".to_owned(),
        (_, ValueKind::Number) => value.text.clone(),
        (Reads::Mongo, _) => serde_json::to_string(&value.text).unwrap_or_else(|_| "\"\"".to_owned()),
        _ => {
            let mut quoted = String::with_capacity(value.text.len() + 2);
            quoted.push('"');
            for c in value.text.chars() {
                if matches!(c, '\\' | '"') {
                    quoted.push('\\');
                }
                quoted.push(c);
            }
            quoted.push('"');
            quoted
        }
    }
}

/// `query` with every name it writes replaced by the filter's value, as a literal of the connection's language.
pub fn bind(query: &str, reads: Reads<'_>, filters: &[Filter], current: &BTreeMap<String, String>) -> Result<String, BindError> {
    let values = values(filters, current)?;
    match reads {
        Reads::Sql(lex) | Reads::SqlServer(lex) => {
            let parameters = sql_params::find(query, lex);
            if let Some(unknown) = parameters.iter().find(|parameter| !values.contains_key(&parameter.name)) {
                return Err(BindError::Unknown(unknown.name.clone()));
            }
            sql_params::bind(query, &parameters, &values, lex, matches!(reads, Reads::SqlServer(_))).map_err(|error| match error {
                sql_params::BindError::Missing(name) => BindError::Unknown(name),
                sql_params::BindError::NotANumber(filter) => BindError::NotANumber { filter },
                sql_params::BindError::NulInText(filter) | sql_params::BindError::EmptyRaw(filter) => BindError::Nul { filter },
            })
        }
        Reads::Mongo | Reads::Redis => {
            let mut bound = String::with_capacity(query.len());
            let mut copied = 0;
            for (name, span) in braced(query) {
                let value = values.get(&name).ok_or_else(|| BindError::Unknown(name.clone()))?;
                bound.push_str(&query[copied..span.start]);
                bound.push_str(&literal(value, reads));
                copied = span.end;
            }
            bound.push_str(&query[copied..]);
            Ok(bound)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(name: &str, kind: FilterKind, default: &str) -> Filter {
        let mut filter = Filter::new(name, kind);
        filter.default = default.to_owned();
        filter
    }

    fn current(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(name, text)| ((*name).to_owned(), (*text).to_owned())).collect()
    }

    #[test]
    fn a_text_is_quoted_as_data_whatever_it_holds() {
        let filters = [filter("region", FilterKind::Text, "EU")];
        let lex = SqlLexOptions::postgres();
        let sql = "SELECT * FROM t WHERE region = :region AND note = ':region'";
        assert_eq!(bind(sql, Reads::Sql(&lex), &filters, &BTreeMap::new()).unwrap(), "SELECT * FROM t WHERE region = 'EU' AND note = ':region'");
        let evil = current(&[("region", "x'; DROP TABLE t; --")]);
        assert_eq!(bind("SELECT :region", Reads::Sql(&lex), &filters, &evil).unwrap(), "SELECT 'x''; DROP TABLE t; --'");
        // Where a backslash escapes, it is escaped itself.
        let mysql = SqlLexOptions::mysql();
        let slash = current(&[("region", "a\\")]);
        assert_eq!(bind("SELECT :region", Reads::Sql(&mysql), &filters, &slash).unwrap(), "SELECT 'a\\\\'");
        assert_eq!(bind("SELECT :region", Reads::Sql(&lex), &filters, &current(&[("region", "a\0b")])), Err(BindError::Nul { filter: "region".into() }));
    }

    #[test]
    fn a_text_outside_ascii_is_a_national_literal_for_sql_server_alone() {
        let filters = [filter("region", FilterKind::Text, "Đà Nẵng")];
        let lex = SqlLexOptions::postgres();
        assert_eq!(bind("SELECT :region", Reads::SqlServer(&lex), &filters, &BTreeMap::new()).unwrap(), "SELECT N'Đà Nẵng'");
        assert_eq!(bind("SELECT :region", Reads::Sql(&lex), &filters, &BTreeMap::new()).unwrap(), "SELECT 'Đà Nẵng'");
        assert_eq!(bind("SELECT :region", Reads::SqlServer(&lex), &filters, &current(&[("region", "EU")])).unwrap(), "SELECT 'EU'");
    }

    #[test]
    fn a_number_must_be_a_number_and_an_empty_one_is_null() {
        let filters = [filter("min", FilterKind::Number, "10")];
        let lex = SqlLexOptions::postgres();
        let sql = "SELECT * FROM t WHERE (:min IS NULL OR amount >= :min)";
        assert_eq!(bind(sql, Reads::Sql(&lex), &filters, &BTreeMap::new()).unwrap(), "SELECT * FROM t WHERE (10 IS NULL OR amount >= 10)");
        assert_eq!(bind(sql, Reads::Sql(&lex), &filters, &current(&[("min", "")])).unwrap(), "SELECT * FROM t WHERE (NULL IS NULL OR amount >= NULL)");
        for bad in ["1; DROP TABLE t", "0x10", "1 OR 1=1", "Infinity", "1,5"] {
            assert_eq!(bind(sql, Reads::Sql(&lex), &filters, &current(&[("min", bad)])), Err(BindError::NotANumber { filter: "min".into() }), "{bad}");
        }
    }

    #[test]
    fn a_date_is_parsed_and_a_range_is_two_values() {
        let filters = [filter("day", FilterKind::Date, "2026-03-05"), filter("period", FilterKind::DateRange, "2026-01-01..2026-01-31")];
        let lex = SqlLexOptions::postgres();
        let sql = "SELECT * FROM t WHERE d = :day AND at BETWEEN :period_from AND :period_to";
        assert_eq!(bind(sql, Reads::Sql(&lex), &filters, &BTreeMap::new()).unwrap(), "SELECT * FROM t WHERE d = '2026-03-05' AND at BETWEEN '2026-01-01' AND '2026-01-31'");
        let open = current(&[("period", "2026-02-01..")]);
        assert_eq!(bind(":period_from, :period_to", Reads::Sql(&lex), &filters, &open).unwrap(), "'2026-02-01', NULL");
        for bad in ["2026-13-01", "yesterday", "2026-01-01'; --", "01/02/2026"] {
            assert_eq!(bind(":day", Reads::Sql(&lex), &filters, &current(&[("day", bad)])), Err(BindError::NotADate { filter: "day".into() }), "{bad}");
        }
        assert_eq!(bind(":period_from", Reads::Sql(&lex), &filters, &current(&[("period", "a..b")])), Err(BindError::NotADate { filter: "period".into() }));
        // A date written another way is normalised.
        assert_eq!(bind(":day", Reads::Sql(&lex), &filters, &current(&[("day", "2026-3-5")])).unwrap(), "'2026-03-05'");
    }

    #[test]
    fn a_choice_must_be_one_of_the_choices() {
        let mut region = filter("region", FilterKind::Choice, "EU");
        region.choices = vec!["EU".into(), "US".into()];
        let lex = SqlLexOptions::postgres();
        assert_eq!(bind(":region", Reads::Sql(&lex), &[region.clone()], &current(&[("region", "US")])).unwrap(), "'US'");
        assert_eq!(bind(":region", Reads::Sql(&lex), &[region], &current(&[("region", "APAC")])), Err(BindError::NotAChoice { filter: "region".into() }));
    }

    #[test]
    fn a_name_no_filter_gives_is_an_error_and_nothing_is_written() {
        let filters = [filter("region", FilterKind::Text, "EU")];
        let lex = SqlLexOptions::postgres();
        assert_eq!(bind("SELECT :nope", Reads::Sql(&lex), &filters, &BTreeMap::new()), Err(BindError::Unknown("nope".into())));
        assert_eq!(bind("db.t.find({a: ${nope}})", Reads::Mongo, &filters, &BTreeMap::new()), Err(BindError::Unknown("nope".into())));
        // A cast, a comment and a string hold no parameter.
        assert_eq!(bind("SELECT a::int, ':nope' -- :nope\n, :region", Reads::Sql(&lex), &filters, &BTreeMap::new()).unwrap(), "SELECT a::int, ':nope' -- :nope\n, 'EU'");
    }

    #[test]
    fn mongodb_and_redis_get_a_json_string_or_a_quoted_argument() {
        let filters = [filter("region", FilterKind::Text, "EU"), filter("min", FilterKind::Number, "5"), filter("day", FilterKind::Date, "")];
        let script = "db.orders.find({region: ${region}, total: {$gte: ${min}}, at: ${day}})";
        assert_eq!(bind(script, Reads::Mongo, &filters, &BTreeMap::new()).unwrap(), "db.orders.find({region: \"EU\", total: {$gte: 5}, at: null})");
        let evil = current(&[("region", "a\"}); db.dropDatabase(); (\"")]);
        let bound = bind("db.o.find({r: ${region}})", Reads::Mongo, &filters, &evil).unwrap();
        assert_eq!(bound, "db.o.find({r: \"a\\\"}); db.dropDatabase(); (\\\"\"})");
        assert_eq!(bind("GET user:${region}:${min}", Reads::Redis, &filters, &current(&[("region", "a b\"c")])).unwrap(), "GET user:\"a b\\\"c\":5");
        assert_eq!(bind("GET ${day}", Reads::Redis, &filters, &BTreeMap::new()).unwrap(), "GET \"\"");
        // Not a name: left as it is.
        assert_eq!(bind("db.t.find({a: '${1x}'})", Reads::Mongo, &filters, &BTreeMap::new()).unwrap(), "db.t.find({a: '${1x}'})");
    }

    #[test]
    fn the_filters_a_query_uses_are_found_for_the_rerun() {
        let filters = [filter("region", FilterKind::Text, ""), filter("period", FilterKind::DateRange, ""), filter("min", FilterKind::Number, "")];
        let lex = SqlLexOptions::postgres();
        assert_eq!(filters_used("SELECT 1 WHERE r = :region AND d >= :period_from", Reads::Sql(&lex), &filters), ["region", "period"]);
        assert!(filters_used("SELECT ':region'", Reads::Sql(&lex), &filters).is_empty());
        assert_eq!(filters_used("db.t.find({n: ${min}})", Reads::Mongo, &filters), ["min"]);
        assert_eq!(referenced("${a} ${b} ${a}", Reads::Redis), ["a", "b"]);
    }

    #[test]
    fn a_filter_name_is_a_plain_word() {
        assert!(is_valid_name("region_2") && is_valid_name("_x"));
        assert!(!is_valid_name("") && !is_valid_name("2x") && !is_valid_name("a-b") && !is_valid_name("a b") && !is_valid_name("é"));
    }
}
