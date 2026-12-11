//! The user's own stores the MCP server reads for `query_history`, `list_snippets` and `get_snippet`:
//! the traits a front end implements (the standalone server reads the app's database and
//! `snippets.json`), the plain types they exchange with the tool layer, and the dates the history
//! is filtered by. Nothing here knows about SQLite or files.

use crate::error::AgentError;
use serde::{Deserialize, Serialize};

/// One connection the history is asked about, and the databases of it when the user limited them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryScope {
    /// The connection's id as the store may have written it (the layer offers the upper- and lower-case spellings too).
    pub connection_id: String,
    /// Only runs in these databases; empty: every database.
    pub databases: Vec<String>,
}

/// What `query_history` asks the store.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HistoryQuery {
    /// Words that must all be in the statement, the collection or the error (any case).
    pub text: String,
    /// Never empty: the connections the agent may read.
    pub scopes: Vec<HistoryScope>,
    /// One of `query`, `data_change`, `schema_change`, `redis_command`.
    pub kind: Option<String>,
    /// `Some(true)`: only the runs that failed; `Some(false)`: only the ones that did not.
    pub failed: Option<bool>,
    /// Seconds since the epoch.
    pub since: Option<f64>,
    pub until: Option<f64>,
    pub limit: usize,
}

/// One run of the history, newest first. `statement` is the text as the app stored it: the app hides
/// password literals before it writes, and the layer scrubs what it returns once more.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryRecord {
    pub connection_id: String,
    /// The connection's name when the run was made.
    pub connection_name: Option<String>,
    pub database: String,
    pub collection: String,
    pub statement: String,
    pub timestamp: f64,
    pub failed: bool,
    pub error: Option<String>,
    pub duration_ms: Option<u64>,
    pub result_count: i64,
    pub kind: Option<String>,
}

/// The query history the app keeps. Read only: there is no way to write to it from here.
pub trait HistoryReader: Send + Sync {
    fn search(&self, query: &HistoryQuery) -> Result<Vec<HistoryRecord>, AgentError>;
}

/// A snippet of the SQL editor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetRecord {
    pub id: String,
    pub name: String,
    /// What is typed in the editor to find it.
    pub prefix: String,
    pub body: String,
}

/// The user's snippets (the app's `snippets.json`). Read only.
pub trait SnippetReader: Send + Sync {
    fn list(&self) -> Result<Vec<SnippetRecord>, AgentError>;
}

/// One filter of a user dashboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardFilter {
    pub name: String,
    /// `text`, `number`, `date`, `date_range` or `choice`.
    #[serde(rename = "type")]
    pub kind: String,
    pub default: String,
    pub choices: Vec<String>,
}

/// One widget of a user dashboard: its saved read query and how it is shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardWidget {
    pub id: String,
    pub title: String,
    /// A saved connection's id; in a project dashboard, the slug of one of the project's connections.
    pub connection: String,
    pub database: String,
    pub query: String,
    /// `number`, `line`, `bar`, `area`, `pie` or `table`.
    pub view: String,
    pub limit: u32,
    /// Empty: follows the dashboard.
    pub refresh: String,
    pub x: String,
    pub y: Vec<String>,
    pub group: String,
    pub value: String,
    pub aggregate: String,
    /// Place on the 12 column grid.
    pub column: u32,
    pub row: u32,
    pub width: u32,
    pub height: u32,
}

/// A user dashboard, as its file says it (the definition only: nothing is run).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardRecord {
    /// What `get_dashboard` takes: the file's name, with the project's name before it for a project's.
    pub id: String,
    pub name: String,
    pub project: Option<String>,
    /// `off`, `30s`, `1m`, `5m` or `15m`.
    pub refresh: String,
    /// The file is of a newer format than this build reads fully.
    pub newer_format: bool,
    pub filters: Vec<DashboardFilter>,
    pub widgets: Vec<DashboardWidget>,
}

/// The user's dashboards (the files of the app's data folder and of the open projects). Read only.
pub trait DashboardReader: Send + Sync {
    fn list(&self) -> Result<Vec<DashboardRecord>, AgentError>;
}

/// Seconds since the epoch of an ISO 8601 date or date and time in UTC: `2026-12-08`,
/// `2026-12-08T14:30`, `2026-12-08T14:30:05`, `2026-12-08 14:30:05Z`, `2026-12-08T14:30:05.250Z`. A
/// zone other than `Z` is not read (`None`).
pub fn parse_time(text: &str) -> Option<f64> {
    let text = text.trim();
    let text = text.strip_suffix(['Z', 'z']).unwrap_or(text);
    let (date, time) = match text.split_once(['T', 't', ' ']) {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    let mut parts = date.split('-');
    let (year, month, day) = (parts.next()?.parse::<i64>().ok()?, parts.next()?.parse::<i64>().ok()?, parts.next()?.parse::<i64>().ok()?);
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) || !(1970..=9999).contains(&year) {
        return None;
    }
    let seconds = match time {
        None => 0.0,
        Some(time) => {
            let mut parts = time.split(':');
            let hours = parts.next()?.parse::<u32>().ok()?;
            let minutes = parts.next().map_or(Some(0), |part| part.parse::<u32>().ok())?;
            let seconds = parts.next().map_or(Some(0.0), |part| part.parse::<f64>().ok())?;
            if parts.next().is_some() || hours > 23 || minutes > 59 || !(0.0..61.0).contains(&seconds) {
                return None;
            }
            f64::from(hours * 3600 + minutes * 60) + seconds
        }
    };
    // Days from civil (Howard Hinnant's algorithm).
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days as f64 * 86_400.0 + seconds)
}

/// `2026-12-08T14:30:05Z` for seconds since the epoch.
pub fn format_time(seconds: f64) -> String {
    let whole = seconds.max(0.0).floor() as i64;
    let (days, rest) = (whole.div_euclid(86_400), whole.rem_euclid(86_400));
    // Civil from days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_part + 2) / 5 + 1;
    let month = if month_part < 10 { month_part + 3 } else { month_part - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_read_as_utc_and_written_back() {
        assert_eq!(parse_time("1970-01-01"), Some(0.0));
        assert_eq!(parse_time("2024-02-29T12:30:15Z"), Some(1_709_209_815.0));
        assert_eq!(parse_time("2024-02-29 12:30"), Some(1_709_209_800.0));
        assert_eq!(parse_time("2026-12-08T14:30:05.5"), Some(1_796_740_205.5));
        for bad in ["", "2024", "2024-13-01", "2024-02-30T25:00", "yesterday", "2024-02-29T12:30:15+02:00", "2024-02-29T12:30:15:1", "1969-12-31"] {
            assert_eq!(parse_time(bad), None, "{bad:?}");
        }
        for seconds in [0.0, 951_782_400.0, 1_709_209_815.0, 1_796_740_205.0, 4_102_444_799.0] {
            assert_eq!(parse_time(&format_time(seconds)), Some(seconds), "{seconds}");
        }
        assert_eq!(format_time(1_709_209_815.0), "2024-02-29T12:30:15Z");
    }
}
