//! DynamoDB for the agent tools. A text is read by the driver's own parser (`engine_driver_kit::partiql`), so what is a
//! read, what is dangerous and what is refused cannot differ between the two. What DynamoDB does not have is refused with
//! what to use instead, and a result says how its rows were read.

use crate::access::AgentAccess;
use crate::classify::{Classified, StatementClass};
use crate::error::AgentError;
use crate::ports::ConnectionKind;
use crate::result::{Paging, QueryResult, ReadSummary, Truncation};
use crate::table::TableDescription;
use engine_driver_kit::partiql::{self, Statement};
use engine_driver_kit::sql::SqlTokenKind;
use std::time::Duration;

/// The cell of an attribute an item does not have (PartiQL's own word for it), which is not `NULL`.
pub(crate) const MISSING: &str = "MISSING";

pub(crate) const NO_TRANSACTION: &str = "DynamoDB has no interactive transaction and tablex runs no PartiQL transaction: send each statement by itself (execute_batch without use_transaction runs them one by one, not atomically)";
pub(crate) const NO_EXPLAIN: &str = "DynamoDB has no EXPLAIN: the `read` of an execute_query result says how the rows were read (a query or a scan, the index, the items read), and describe_table lists the keys and indexes a query can use";
pub(crate) const NO_ROUTINES: &str = "DynamoDB has no stored functions, procedures, triggers or events: list_tables and describe_table show what there is (tables, keys and indexes)";
pub(crate) const NO_DEPENDENCIES: &str = "object_dependencies is not applicable to DynamoDB: it has no foreign keys, views or triggers, so nothing depends on a table; describe_table lists its indexes";
pub(crate) const NO_PROCESSES: &str = "DynamoDB is a service with no sessions or running statements to list or end: a request ends with its reply (CloudWatch and CloudTrail have the account's request history)";
pub(crate) const NO_STATS: &str = "DynamoDB reports capacity, throttling and latency in CloudWatch, not through the database API: describe_table and get_ddl give a table's item count, size, billing and capacity";

/// What a column that comes from a sample says.
const SAMPLED: &str = "sampled: seen in up to 100 items, an item may lack it";
/// The most tables one `get_schema_context` reads items of.
pub(crate) const MAX_SAMPLED_TABLES: usize = 10;

/// The class of the one statement in `text`; `statements` is what a script splitter counts in a text the parser refuses. A
/// text the parser does not read is judged a write that needs approval (the driver refuses it, and [`check`] says why).
pub(crate) fn classify(text: &str, statements: usize) -> Classified {
    let mut classified = Classified {
        statements,
        class: StatementClass::Write,
        danger: None,
        schema: true,
        driver_confirms: false,
        verb: text.split_whitespace().next().unwrap_or_default().to_ascii_uppercase(),
        session_state: false,
        session_statement: None,
        unsupported_clause: None,
        blocked_function: None,
    };
    let Ok(parsed) = partiql::parse(text) else { return classified };
    classified.statements = 1;
    classified.verb = match parsed.statement {
        Statement::Select(_) => "SELECT",
        Statement::Insert => "INSERT",
        Statement::Update => "UPDATE",
        Statement::Delete => "DELETE",
        Statement::ShowTables => "SHOW",
        Statement::Describe(_) => "DESCRIBE",
        Statement::Drop(_) => "DROP",
    }
    .to_owned();
    classified.danger = parsed.statement.danger().map(str::to_owned);
    classified.schema = matches!(parsed.statement, Statement::Drop(_));
    if parsed.statement.is_read() {
        classified.class = StatementClass::Read;
    }
    classified
}

/// Why the driver would refuse `text`, said before anyone is asked about it. An empty text and several statements are
/// left to the policy, which has words for both.
pub(crate) fn check(text: &str, classified: &Classified) -> Result<(), AgentError> {
    if classified.statements != 1 {
        return Ok(());
    }
    match partiql::parse(text) {
        Ok(_) => Ok(()),
        Err(("unsupported", message)) => Err(AgentError::Unsupported(message)),
        Err((_, message)) => Err(AgentError::invalid(message)),
    }
}

/// A write the call gave up waiting for after it was sent (`timeout`: the statement timeout ended the wait). The driver
/// says of it that it may have been applied, so neither "cancelled" alone nor "give it longer" will do.
pub(crate) fn unknown_outcome(timeout: Option<Duration>) -> AgentError {
    const UNKNOWN: &str = "its outcome is unknown, it may have been applied. Read the item (or list_tables, after DROP TABLE) before you send it again";
    match timeout {
        Some(timeout) => AgentError::Limit(format!(
            "the {} s statement timeout ended the wait after the write was sent: {UNKNOWN}",
            timeout.as_secs()
        )),
        None => AgentError::driver("query.cancelled", format!("the write was cancelled after it was sent: {UNKNOWN}"), false),
    }
}

/// Whether a write that failed with `error` may have been applied all the same: [`unknown_outcome`] says so, and so does
/// the driver of a request that was sent and not answered (in the same words).
pub(crate) fn may_have_been_applied(error: &AgentError) -> bool {
    error.to_string().contains("may have been applied")
}

/// The answer to a script cancelled at its statement `at` (from 1) after `applied` of its changes took effect, with
/// `unknown` the statements before it of which that cannot be told; `current` is what the cancel said of the statement
/// itself, when it was a write on its way.
pub(crate) fn cancelled_script(at: usize, applied: usize, unknown: &[usize], current: Option<&str>) -> AgentError {
    let mut message = format!("the script was cancelled at statement {at}");
    if let Some(current) = current {
        message.push_str(&format!(": {current}"));
    }
    message.push_str(&format!(". {applied} change(s) before it were applied"));
    if !unknown.is_empty() {
        let listed: Vec<String> = unknown.iter().map(usize::to_string).collect();
        message.push_str(&format!(
            ". The outcome of statement(s) {} is unknown, they may have been applied: read the items before you send them again",
            listed.join(", ")
        ));
    }
    message.push_str(&format!(". Nothing after statement {at} ran"));
    AgentError::driver("query.cancelled", message, false)
}

/// An attribute that is a key of the table or of an index: DynamoDB declares those, and nothing else.
fn declared(description: &TableDescription, column: &str) -> bool {
    description.primary_key.iter().any(|key| key == column)
        || description.indexes.iter().any(|index| index.columns.iter().any(|key| key == column))
}

/// Says of every column that is not declared that it comes from a sample.
pub(crate) fn mark_sampled(kind: ConnectionKind, description: &mut TableDescription) {
    if kind != ConnectionKind::Dynamodb {
        return;
    }
    let mut columns = std::mem::take(&mut description.columns);
    for column in &mut columns {
        if !declared(description, &column.name) {
            column.comment = Some(SAMPLED.to_owned());
        }
    }
    description.columns = columns;
}

/// The lines a schema digest starts with: which of its attributes were sampled, for a call that named `named` tables
/// (`None`: all of them) and ran out of time before `late` of them.
pub(crate) fn schema_note(access: AgentAccess, named: Option<usize>, late: usize) -> String {
    let mut note = "-- DynamoDB declares the key attributes of tables and indexes only. ".to_owned();
    note.push_str(&match named {
        _ if access < AgentAccess::Read => "Only those are listed: the others are read from items, which needs access `read`".to_owned(),
        None => format!("Only those are listed: name up to {MAX_SAMPLED_TABLES} tables in `tables` to see the attributes sampled from their items (or use describe_table)"),
        Some(named) => {
            let mut text = "The others are from a sample of up to 100 items: an item may lack them, and the table may have more".to_owned();
            if named > MAX_SAMPLED_TABLES {
                text.push_str(&format!(". Only the first {MAX_SAMPLED_TABLES} named tables were sampled"));
            }
            text
        }
    });
    note.push('\n');
    if late > 0 {
        note.push_str(&format!("-- {late} table(s) were not described within the statement timeout: ask for them by name\n"));
    }
    note
}

/// What the driver says about a page beside its cells.
#[derive(Debug, Default)]
pub(crate) struct PageMarks {
    pub next_token: Option<String>,
    /// The page ended because of its bytes, not its rows.
    pub byte_bound: bool,
    pub read: Option<ReadSummary>,
    /// Per column, the rows with no value at all (bit `row % 8` of byte `row / 8`); empty when every row has one.
    pub missing: Vec<Vec<u8>>,
}

impl PageMarks {
    pub(crate) fn is_missing(&self, row: u64, column: usize) -> bool {
        usize::try_from(row / 8)
            .ok()
            .and_then(|byte| self.missing.get(column)?.get(byte))
            .is_some_and(|byte| byte & (1 << (row % 8)) != 0)
    }
}

/// Whether the statement has the `RETURNING` clause: the word outside texts, names and comments.
fn returning(text: &str) -> bool {
    let Some(options) = ConnectionKind::Dynamodb.lex_options() else { return false };
    engine_driver_kit::sql::token_iter(text, &options)
        .any(|token| token.kind == SqlTokenKind::Word && text[token.range].eq_ignore_ascii_case("RETURNING"))
}

/// The bitmap of `MISSING_CELLS_METADATA` (lower-case hex) as bytes.
pub(crate) fn bitmap(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2).filter_map(|at| u8::from_str_radix(hex.get(at * 2..at * 2 + 2)?, 16).ok()).collect()
}

/// Adds to `result`, the first rows of a page of `page_rows` rows read by `text` (`resumed`: from a `next_token`), what the
/// model has to know: where to read on, whether the items were scanned, whether the read stopped early, and what a missing
/// attribute looks like.
pub(crate) fn annotate(result: &mut QueryResult, text: &str, resumed: bool, marks: PageMarks, page_rows: u64) {
    let mut notes = Vec::new();
    let rows = result.row_count as u64;
    let cut = rows < page_rows;
    let mut next_token = None;
    if cut {
        // The token goes on after the last row of the driver's page: rows nobody saw would be skipped.
        let again = if resumed { ", and the next_token this call had," } else { "" };
        notes.push(format!(
            "the size limit cut this page after {rows} rows, so it has no next_token: send the statement again with execute_query and row_limit={rows}{again} (or select fewer attributes) to get one that goes on without a gap"
        ));
    } else {
        next_token = marks.next_token.clone();
    }
    let statement = partiql::parse(text).ok().map(|parsed| parsed.statement);
    if matches!(statement, Some(Statement::Insert | Statement::Update | Statement::Delete)) {
        if !result.columns.is_empty() {
            // `RETURNING`: the items returned are the ones changed.
            result.affected_rows = Some(page_rows);
        } else if result.affected_rows.is_none() && returning(text) {
            // `RETURNING` gives back the item a DELETE removed: none came back, so there was none.
            result.affected_rows = Some(0);
        } else if result.affected_rows.is_none() {
            notes.push("DynamoDB does not say whether there was an item to delete, so how many were removed is unknown (there is no affected_rows)".to_owned());
        }
    }
    let select = match statement {
        Some(Statement::Select(select)) => Some(select),
        _ => None,
    };
    match &marks.read {
        Some(read) => {
            if read.filtered && read.operation == "scan" {
                notes.push(format!(
                    "no condition made a Query, so this was a Scan: DynamoDB read {} items and dropped those that did not match. A condition with = on the partition key of the table or of an index reads far less",
                    read.scanned
                ));
            }
        }
        None => {
            if select.as_ref().is_some_and(|select| select.filtered) {
                notes.push(
                    "this PartiQL SELECT ran by ExecuteStatement, which does not report what it read: without = or IN on the partition key it scans the whole table".to_owned(),
                );
            }
        }
    }
    // A statement's page says nothing about its bound: a short page with more behind it stopped there.
    let stopped = marks.read.as_ref().map_or_else(
        || select.is_some() && result.truncated && !cut && rows < result.row_limit as u64,
        |read| read.stopped_early,
    );
    if stopped {
        notes.push("the read stopped at its bound before the page was full: few or no rows do not mean there are no more matches. Go on with execute_query and next_token".to_owned());
    } else if next_token.is_some() {
        notes.push("there may be more rows: send the same statement to execute_query with next_token to read on".to_owned());
    }
    // By the driver's marks, not by the text: an attribute may hold the word itself.
    if (0..rows).any(|row| (0..marks.missing.len()).any(|column| marks.is_missing(row, column))) {
        notes.push("MISSING marks an attribute the item does not have; NULL is an attribute of DynamoDB's NULL type".to_owned());
    }
    if cut {
        result.truncated = true;
    }
    if cut || marks.byte_bound {
        result.truncation = Some(Truncation::ByteLimit);
    }
    result.paging = Paging { next_token, read: marks.read, notes };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::classify_sql;
    use crate::table::{ColumnDescription, IndexDescription};

    /// The list the driver's own guard is tested against too.
    #[test]
    fn the_agent_judges_every_text_of_the_shared_list_as_the_driver_does() {
        let cases: &[(&str, &str)] = include!("../../engine-driver-kit/tests/data/partiql_guard.rs");
        let options = ConnectionKind::Dynamodb.lex_options().expect("lexer options");
        for &(sql, class) in cases {
            let classified = classify_sql(sql, ConnectionKind::Dynamodb, &options);
            match class {
                "read" => {
                    assert_eq!((classified.class, classified.danger.as_deref(), classified.statements), (StatementClass::Read, None, 1), "{sql}");
                    assert!(check(sql, &classified).is_ok(), "{sql}");
                }
                "write" | "dangerous" => {
                    assert_eq!((classified.class, classified.statements), (StatementClass::Write, 1), "{sql}");
                    assert_eq!(classified.danger.is_some(), class == "dangerous", "{sql}");
                    assert!(check(sql, &classified).is_ok(), "{sql}");
                }
                "refused" => {
                    assert_eq!(classified.class, StatementClass::Write, "{sql}");
                    // Refused by its own words, or by the policy for being none or several.
                    assert!(check(sql, &classified).is_err() || classified.statements != 1, "{sql}");
                }
                other => panic!("{other}"),
            }
        }
        let drop = classify_sql("DROP TABLE t", ConnectionKind::Dynamodb, &options);
        assert!(drop.schema && !classify_sql("DELETE FROM t WHERE pk=1", ConnectionKind::Dynamodb, &options).schema);
        assert_eq!(classify_sql("SELECT 1; DROP TABLE t", ConnectionKind::Dynamodb, &options).statements, 2);
        assert_eq!(classify_sql(" -- nothing", ConnectionKind::Dynamodb, &options).statements, 0);
    }

    fn column(name: &str) -> ColumnDescription {
        ColumnDescription { name: name.into(), data_type: "string".into(), nullable: true, primary_key: false, default: None, comment: None }
    }

    fn table() -> TableDescription {
        TableDescription {
            name: "t".into(),
            database: None,
            schema: None,
            columns: ["pk", "city", "note"].map(column).into(),
            primary_key: vec!["pk".into()],
            unique_columns: Vec::new(),
            indexes: vec![IndexDescription { name: "by_city".into(), columns: vec!["city".into()], unique: false, definition: None }],
            foreign_keys: Vec::new(),
            ddl: None,
            ddl_truncated: false,
        }
    }

    #[test]
    fn what_is_not_declared_is_marked_as_sampled() {
        let mut shown = table();
        mark_sampled(ConnectionKind::Dynamodb, &mut shown);
        assert_eq!(shown.columns.iter().map(|column| column.comment.is_some()).collect::<Vec<_>>(), [false, false, true]);
        let mut other = table();
        mark_sampled(ConnectionKind::Cassandra, &mut other);
        assert!(other.columns.iter().all(|column| column.comment.is_none()));
    }

    fn result(rows: &[&str], row_limit: usize, truncated: bool) -> QueryResult {
        QueryResult {
            columns: Vec::new(),
            rows: rows.iter().map(|cell| vec![(*cell).to_owned()]).collect(),
            row_count: rows.len(),
            truncated,
            truncation: truncated.then_some(Truncation::RowLimit),
            cells_truncated: 0,
            affected_rows: None,
            row_limit,
            read_only_enforced: true,
            elapsed_ms: 0,
            paging: Paging::default(),
        }
    }

    fn marks(read: Option<(&str, bool, bool)>) -> PageMarks {
        PageMarks {
            next_token: Some("tok".into()),
            read: read.map(|(operation, filtered, stopped_early)| ReadSummary {
                operation: operation.into(),
                index: None,
                filtered,
                scanned: 700,
                returned: 1,
                stopped_early,
            }),
            missing: Vec::new(),
            byte_bound: false,
        }
    }

    fn noted(result: &QueryResult, word: &str) -> bool {
        result.paging.notes.iter().any(|note| note.contains(word))
    }

    #[test]
    fn a_result_says_that_it_scanned_and_that_it_stopped() {
        let mut scanned = result(&["a"], 10, true);
        annotate(&mut scanned, "SELECT * FROM t WHERE n = 1", false, marks(Some(("scan", true, true))), 1);
        assert!(noted(&scanned, "Scan") && noted(&scanned, "700") && noted(&scanned, "stopped at its bound"), "{:?}", scanned.paging);
        assert_eq!(scanned.paging.next_token.as_deref(), Some("tok"));
        let mut query = result(&["a"], 1, true);
        annotate(&mut query, "SELECT * FROM t WHERE pk = 'a'", false, marks(Some(("query", false, false))), 1);
        assert!(!noted(&query, "Scan") && !noted(&query, "stopped") && noted(&query, "next_token"), "{:?}", query.paging);
        // A statement the driver only passes on reports nothing of its read.
        let mut passed = result(&[MISSING], 10, true);
        let mut absent = marks(None);
        absent.missing = vec![bitmap("01")];
        annotate(&mut passed, "SELECT a FROM t WHERE n = 1 OR n = 2", false, absent, 1);
        assert!(noted(&passed, "ExecuteStatement") && noted(&passed, "stopped") && noted(&passed, "MISSING"), "{:?}", passed.paging);
        // The word as a value is no missing attribute.
        let mut worded = result(&[MISSING], 10, false);
        annotate(&mut worded, "SELECT a FROM t", false, marks(None), 1);
        assert!(!noted(&worded, "NULL type"), "{:?}", worded.paging);
    }

    /// The token goes on after the driver's last row: with rows the model did not get, there is none.
    #[test]
    fn a_page_cut_by_the_size_limit_gives_no_token() {
        let mut cut = result(&["a", "b"], 10, false);
        annotate(&mut cut, "SELECT * FROM t", false, marks(Some(("scan", false, false))), 5);
        assert_eq!((cut.paging.next_token.as_deref(), cut.truncation), (None, Some(Truncation::ByteLimit)));
        assert!(cut.truncated && noted(&cut, "row_limit=2") && !noted(&cut, "this call had"), "{:?}", cut.paging);
        let mut later = result(&["a", "b"], 10, false);
        annotate(&mut later, "SELECT * FROM t", true, marks(None), 5);
        assert!(noted(&later, "row_limit=2, and the next_token this call had"), "{:?}", later.paging);
    }

    /// Fewer rows than asked because of their bytes is `byte_limit`, though every row of the driver's page is here; and a
    /// DELETE that asked for the item back and got none removed none.
    #[test]
    fn the_driver_s_byte_bound_and_an_empty_returning_delete_are_told() {
        let mut bound = result(&["a"], 10, true);
        annotate(&mut bound, "SELECT * FROM t", false, PageMarks { byte_bound: true, ..marks(None) }, 1);
        assert_eq!((bound.truncation, bound.paging.next_token.as_deref()), (Some(Truncation::ByteLimit), Some("tok")));
        for (text, removed) in [
            ("DELETE FROM t WHERE pk='a' RETURNING ALL OLD *", Some(0)),
            ("delete from t where pk='a' returning all old *", Some(0)),
            ("DELETE FROM t WHERE pk='RETURNING'", None),
            ("DELETE FROM t WHERE \"returning\"='a' -- RETURNING", None),
        ] {
            let mut gone = result(&[], 10, false);
            annotate(&mut gone, text, false, PageMarks::default(), 0);
            assert_eq!(gone.affected_rows, removed, "{text}");
            assert_eq!(noted(&gone, "unknown"), removed.is_none(), "{text}");
        }
    }

    #[test]
    fn the_bitmap_says_which_rows_have_no_value() {
        let marks = PageMarks { missing: vec![Vec::new(), bitmap("0a01")], ..PageMarks::default() };
        assert_eq!((0..10).filter(|row| marks.is_missing(*row, 1)).collect::<Vec<_>>(), [1, 3, 8]);
        assert!(!marks.is_missing(1, 0) && !marks.is_missing(1, 7) && !marks.is_missing(99, 1));
    }
}
