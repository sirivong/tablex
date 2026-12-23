//! `search_schema` (and `timeout_secs`) against real servers, through the real drivers. Ignored by
//! default and gated on the environment, one URI per server:
//!
//! ```text
//! TABLEX_TEST_SEARCH_PG_URI  TABLEX_TEST_SEARCH_MYSQL_URI  TABLEX_TEST_SEARCH_MARIADB_URI
//! TABLEX_TEST_SEARCH_CLICKHOUSE_URI  TABLEX_TEST_SEARCH_MSSQL_URI  TABLEX_TEST_SEARCH_ORACLE_URI
//! cargo nextest run -p engine-agent --test live_search_schema --run-ignored only --no-capture
//! ```
//!
//! Nothing is created here: make the fixture first with the server's own client. The URI logs in
//! as a user of its own that reads everything below except `secret_payroll`.
//!
//! - Namespaces `sales` and `HR Ops`: schemas of the database `tx_shop` (PostgreSQL, SQL Server),
//!   users (Oracle), databases (MySQL, MariaDB, ClickHouse; the URI names `sales`). PostgreSQL and
//!   SQL Server also have a database `tx_other` with `dbo`/`public` table `orders(other_only)`.
//! - `HR Ops.orders(id, handled_by)`: comment `Staff copy`, `id` comment `HR identifier`.
//! - `sales.orders(id, buyer_email, note)`: comment `Every customer order (quarterly ledger)`, `id`
//!   comment `Sales identifier`, `buyer_email` (200 characters) `Address used for the receipt`.
//! - `sales`: `"Mixed Case Table"(id, "Mixed Col")`, `order_items(id, sku)`, `orderXitems(id)`,
//!   `"100%_done"(id, "pct%", a_b, aXb)`, `"100x_done"(id)`, `"o'brien"(id, "it's")`, `"say""hi"(id)`
//!   (not Oracle), `đơn_hàng(id, số_lượng)` comment `Đơn hàng của khách`, `notes_only(id, c1)` with
//!   `c1` comment `holds 50% off_code for the "gold" tier, it's literal`.
//! - `sales`, not SQL Server: `Twin(upper_side)` comment `upper twin`, `twin(lower_side)` comment
//!   `lower twin`, `cafe(plain_side)` comment `plain cafe`, `café(accent_side)` comment `accent one`.
//! - `sales.secret_payroll(id, salary_secret)`: comment `payroll figures`.
//! - `sales.v_open`: a view of `id, buyer_email` of `orders`; comment `Still open ones` and `id`
//!   comment `shown in the view` where views take comments (not MySQL, MariaDB).
//! - `sales`, 300 tables `bulk_000`..`bulk_299(id, bulk_col_01..bulk_col_19)`; `bulk_299` also
//!   `needle_last`.
//! - PostgreSQL and Oracle: materialized view `mv_totals(total_amount)` comment `Totals refreshed
//!   nightly`, column comment `Sum per buyer`.
//! - PostgreSQL: `events(id, happened)` partitioned by range into `events_p2025`, `events_p2026`,
//!   comment `Partitioned event log`.
//! - MariaDB: a sequence `sales.tx_seq` the login may read.
//! - Oracle: a user with a name in upper case, `TX_UPPER` (created unquoted), with a table
//!   `upper_only(upper_col)` the login reads.
//! - ClickHouse: view `slow_view` that sleeps 32 s (`sleepEachRow(1)`, `max_block_size = 1`).
//!   The login also needs `SELECT(query_id, user, query) ON system.processes`, to kill its own query.
//! - Oracle: function `"sales".tx_sleep(seconds)`.
//!
//! Not asked of a driver with a known limit of its own: SQL Server's ends a command after 30 s,
//! Oracle's does not interrupt `DBMS_SESSION.SLEEP` (a query that computes stands in for it), and
//! ClickHouse's needs a grant to kill a query.

mod common;

use common::{load_driver, DriverProvider};
use engine_agent::ports::{NodeLevel, NodePage, NodeQuery, RunRequest, SessionInfo, TableRef};
use engine_agent::result::QueryResult;
use engine_agent::schema::{spec, validate};
use engine_agent::table::TableDescription;
use engine_agent::testing::{connection, FakeCatalog, ScriptedApprover};
use engine_agent::{
    AgentAccess, AgentError, ApprovalDecision, CancelToken, ConnectionInfo, ConnectionKind, SecretText, Session,
    SessionProvider, ToolLayer, ToolName, ToolOutcome,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ID: &str = "live";
const BULK_TABLES: usize = 300;
const BULK_COLUMNS: usize = 19;

/// A statement the tools sent to the server, and the error it ended with.
type Ran = (String, Option<String>);

/// Records what is run: a catalog statement the server refuses is otherwise only seen as the
/// slower listing and describing.
struct Recording {
    inner: Arc<dyn Session>,
    log: Arc<Mutex<Vec<Ran>>>,
}

impl Session for Recording {
    fn info(&self) -> SessionInfo {
        self.inner.info()
    }

    fn list_nodes(&self, level: NodeLevel, query: &NodeQuery) -> Result<NodePage, AgentError> {
        self.inner.list_nodes(level, query)
    }

    fn describe_table(&self, table: &TableRef) -> Result<TableDescription, AgentError> {
        self.inner.describe_table(table)
    }

    fn describe_declared(&self, table: &TableRef) -> Result<TableDescription, AgentError> {
        self.inner.describe_declared(table)
    }

    fn run(&self, request: &RunRequest<'_>, cancel: &CancelToken) -> Result<QueryResult, AgentError> {
        let outcome = self.inner.run(request, cancel);
        let error = outcome.as_ref().err().map(|error| format!("{error:?}"));
        self.log.lock().unwrap().push((request.text.to_owned(), error));
        outcome
    }

    fn disconnect(&self) {
        self.inner.disconnect();
    }

    fn secrets(&self) -> Vec<SecretText> {
        self.inner.secrets()
    }
}

struct Provider {
    inner: Arc<DriverProvider>,
    log: Arc<Mutex<Vec<Ran>>>,
}

impl SessionProvider for Provider {
    fn open(&self, connection: &ConnectionInfo) -> Result<Arc<dyn Session>, AgentError> {
        let inner = self.inner.open(connection)?;
        Ok(Arc::new(Recording { inner, log: self.log.clone() }))
    }
}

struct Engine {
    kind: ConnectionKind,
    package: &'static str,
    features: &'static str,
    env: &'static str,
    /// `sales` and `HR Ops` are schemas of one database (else they are databases).
    schemas: bool,
    email_type: &'static str,
    view_comments: bool,
    /// Names that differ only by case or an accent can live side by side.
    twins: bool,
    double_quote: bool,
    /// The catalog shows the login a table it may not read.
    secret_visible: bool,
    /// Only in the names of the server's own tables.
    system_keyword: &'static str,
    /// A statement of 32 s.
    sleep: &'static str,
    /// What a timeout is tried on: a statement the server stops when asked. `None`: not asked.
    endless: Option<&'static str>,
    /// The driver lets a statement run past 30 s.
    raises: bool,
}

struct Live {
    engine: Engine,
    layer: ToolLayer,
    catalog: Arc<FakeCatalog>,
    log: Arc<Mutex<Vec<Ran>>>,
    /// The database that holds `sales`.
    database: String,
    failures: Vec<String>,
}

/// `schema.table.column` of a match, without what is not there.
fn key(one: &Value) -> String {
    ["schema", "table", "column"].iter().filter_map(|part| one[part].as_str()).collect::<Vec<_>>().join(".")
}

fn keys(result: &Value) -> Vec<String> {
    result["matches"].as_array().map(|all| all.iter().map(key).collect()).unwrap_or_default()
}

impl Live {
    fn check(&mut self, what: &str, ok: bool, detail: impl std::fmt::Display) {
        if !ok {
            let text = format!("{:?}: {what}: {detail}", self.engine.kind);
            eprintln!("FAILED {text}");
            self.failures.push(text);
        }
    }

    fn call(&self, tool: &str, mut args: Value) -> ToolOutcome {
        args["connection_id"] = json!(ID);
        let outcome = self.layer.call(tool, args);
        if let (ToolOutcome::Success(value), Some(tool)) = (&outcome, ToolName::parse(tool)) {
            validate(&spec(tool).output_schema, value)
                .unwrap_or_else(|error| panic!("{tool:?} output breaks its schema: {error}\n{value}"));
        }
        outcome
    }

    /// A search that succeeds with exactly one statement, the catalog one, accepted by the server.
    fn search(&mut self, args: Value) -> Value {
        self.log.lock().unwrap().clear();
        let shown = args.to_string();
        let result = match self.call("search_schema", args) {
            ToolOutcome::Success(value) => value,
            ToolOutcome::Failure(error) => {
                self.check("search_schema failed", false, format!("{shown}: {error:?}"));
                json!({"matches": [], "notes": []})
            }
        };
        let ran = self.log.lock().unwrap().clone();
        let accepted = ran.len() == 1 && ran[0].1.is_none();
        self.check("the catalog statement", accepted, format!("{shown}: {ran:#?}"));
        result
    }

    /// Where the `sales` namespace is, plus `extra`.
    fn sales(&self, extra: Value) -> Value {
        let mut args = json!({"database": self.database, "limit": 100});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        args
    }

    /// `HR Ops` only.
    fn hr(&self, keyword: &str) -> Value {
        if self.engine.schemas {
            json!({"database": self.database, "schema": "HR Ops", "keyword": keyword, "limit": 100})
        } else {
            json!({"database": "HR Ops", "keyword": keyword, "limit": 100})
        }
    }

    /// The key of a match in `namespace`.
    fn at(&self, namespace: &str, rest: &str) -> String {
        if self.engine.schemas {
            format!("{namespace}.{rest}")
        } else {
            rest.to_owned()
        }
    }

    /// A search of `args` finds exactly these matches, each once.
    fn finds(&mut self, args: Value, mut wanted: Vec<String>) -> Value {
        let shown = args.to_string();
        let result = self.search(args);
        let mut got = keys(&result);
        got.sort();
        wanted.sort();
        let same = got == wanted && result["total_matches"].as_u64() == Some(wanted.len() as u64);
        self.check("matches", same, format!("{shown}\n  wanted {wanted:?}\n  got    {got:?}\n  {result}"));
        result
    }

    fn keyword(&mut self, keyword: &str, in_sales: &[&str]) -> Value {
        let wanted = in_sales.iter().map(|rest| self.at("sales", rest)).collect();
        let args = self.sales(json!({"keyword": keyword}));
        self.finds(args, wanted)
    }

    fn field(&mut self, result: &Value, wanted: &str, field: &str, value: Value) {
        let found = result["matches"].as_array().and_then(|all| all.iter().find(|one| key(one) == wanted));
        let got = found.map(|one| one[field].clone());
        self.check("field", got.as_ref() == Some(&value), format!("{wanted} {field}: wanted {value}, got {got:?}"));
    }

    /// A view of MySQL and MariaDB copies the comment of the column it shows.
    fn view_copies_comments(&self) -> bool {
        matches!(self.engine.kind, ConnectionKind::MySql | ConnectionKind::MariaDb)
    }

    fn names_and_comments(&mut self) {
        let e = |live: &Self, rest: &str| live.at("sales", rest);
        let email = e(self, "orders.buyer_email");
        let found = self.keyword("buyer_email", &["orders.buyer_email", "v_open.buyer_email"]);
        self.field(&found, &email, "type", json!(self.engine.email_type));
        self.field(&found, &email, "matched", json!(["name"]));
        if self.engine.schemas {
            self.field(&found, &email, "schema", json!("sales"));
        }

        let orders = e(self, "orders");
        let found = self.keyword("QUARTERLY ledger", &["orders"]);
        self.field(&found, &orders, "matched", json!(["comment"]));
        self.field(&found, &orders, "comment", json!("Every customer order (quarterly ledger)"));

        let receipt: &[&str] = if self.view_copies_comments() {
            &["orders.buyer_email", "v_open.buyer_email"]
        } else {
            &["orders.buyer_email"]
        };
        let found = self.keyword("used for the RECEIPT", receipt);
        self.field(&found, &email, "matched", json!(["comment"]));
        self.field(&found, &email, "comment", json!("Address used for the receipt"));

        let view: &[&str] = if self.engine.view_comments { &["v_open"] } else { &[] };
        self.keyword("still open", view);
        let column: &[&str] = if self.engine.view_comments { &["v_open.id"] } else { &[] };
        self.keyword("shown in the view", column);
        let found = self.keyword("v_open", &["v_open"]);
        if !self.engine.view_comments {
            let name = e(self, "v_open");
            self.field(&found, &name, "comment", Value::Null);
        }
    }

    fn case_and_literals(&mut self) {
        self.keyword("mixed CASE", &["Mixed Case Table"]);
        self.keyword("MIXED col", &["Mixed Case Table.Mixed Col"]);
        let found = self.keyword("ĐƠN", &["đơn_hàng"]);
        let order = self.at("sales", "đơn_hàng");
        self.field(&found, &order, "matched", json!(["name", "comment"]));
        self.keyword("SỐ_", &["đơn_hàng.số_lượng"]);
        self.keyword("CỦA KHÁCH", &["đơn_hàng"]);

        self.keyword("0%_d", &["100%_done"]);
        self.keyword("%", &["100%_done", "100%_done.pct%", "notes_only.c1"]);
        self.keyword("order_", &["order_items"]);
        self.keyword("a_b", &["100%_done.a_b"]);
        self.keyword("'", &["o'brien", "o'brien.it's", "notes_only.c1"]);
        let quoted: &[&str] = if self.engine.double_quote { &["say\"hi", "notes_only.c1"] } else { &["notes_only.c1"] };
        self.keyword("\"", quoted);
        let found = self.keyword("50% off_code", &["notes_only.c1"]);
        let notes = self.at("sales", "notes_only.c1");
        self.field(&found, &notes, "comment", json!("holds 50% off_code for the \"gold\" tier, it's literal"));
        self.keyword("o'brien' OR '1'='1", &[]);
    }

    fn namespaces(&mut self) {
        let (orders, hr_orders) = (self.at("sales", "orders"), self.at("HR Ops", "orders"));
        let (id, hr_id) = (self.at("sales", "orders.id"), self.at("HR Ops", "orders.id"));
        if self.engine.schemas {
            let args = self.sales(json!({"keyword": "orders"}));
            let found = self.finds(args, vec![orders.clone(), hr_orders.clone()]);
            self.field(&found, &orders, "comment", json!("Every customer order (quarterly ledger)"));
            self.field(&found, &hr_orders, "comment", json!("Staff copy"));
            let args = self.sales(json!({"keyword": "identifier"}));
            let found = self.finds(args, vec![id.clone(), hr_id.clone()]);
            self.field(&found, &id, "comment", json!("Sales identifier"));
            self.field(&found, &hr_id, "comment", json!("HR identifier"));
            let found = self.finds(self.sales(json!({"keyword": "orders", "schema": "sales"})), vec![orders.clone()]);
            self.field(&found, &orders, "schema", json!("sales"));
        } else {
            let found = self.keyword("orders", &["orders"]);
            self.field(&found, &orders, "comment", json!("Every customer order (quarterly ledger)"));
            let identified: &[&str] = if self.view_copies_comments() { &["orders.id", "v_open.id"] } else { &["orders.id"] };
            let found = self.keyword("identifier", identified);
            self.field(&found, &id, "comment", json!("Sales identifier"));
            // `schema` means nothing without a schema level, and the answer says it was ignored.
            let result = self.search(self.sales(json!({"keyword": "orders", "schema": "HR Ops"})));
            let ok = keys(&result) == ["orders"] && result["notes"].to_string().contains("`schema` was ignored");
            self.check("`schema` ignored", ok, &result);
        }
        let found = self.finds(self.hr("orders"), vec![hr_orders.clone()]);
        self.field(&found, &hr_orders, "comment", json!("Staff copy"));
        self.finds(self.hr("handled_by"), vec![self.at("HR Ops", "orders.handled_by")]);
        self.finds(self.hr("buyer_email"), vec![]);
    }

    fn selected_tables(&mut self) {
        let mut wanted = vec![self.at("sales", "orders.id")];
        if self.engine.schemas {
            wanted.push(self.at("HR Ops", "orders.id"));
        }
        let args = self.sales(json!({"keyword": "id", "tables": ["orders", "nope"]}));
        let found = self.finds(args, wanted);
        self.narrowed(true);
        let notes = found["notes"].to_string();
        self.check("not found", notes.contains("not found: nope") && found["complete"] == false, &found);

        // A name with a quote cannot be written in a literal: the statement is not narrowed.
        let wanted = vec![self.at("sales", "o'brien.id"), self.at("sales", "đơn_hàng.id")];
        let args = self.sales(json!({"keyword": "id", "tables": ["o'brien", "đơn_hàng"]}));
        let found = self.finds(args, wanted);
        self.narrowed(false);
        self.check("complete with tables", found["complete"] == true, &found);

        let wanted = vec![self.at("sales", "100%_done.id"), self.at("sales", "đơn_hàng.id")];
        let args = self.sales(json!({"keyword": "id", "tables": ["100%_done", "đơn_hàng"]}));
        self.finds(args, wanted);
        self.narrowed(true);
    }

    fn narrowed(&mut self, expected: bool) {
        let ran = self.log.lock().unwrap().clone();
        // Oracle's statement has an `IN` of its own, so a name of the list is looked for after it.
        let has = ran.iter().any(|(text, _)| {
            ["IN ('orders'", "IN (N'orders'", "IN ('100%_done'", "IN (N'100%_done'"].iter().any(|list| text.contains(list))
        });
        self.check("the statement narrowed to the tables", has == expected, format!("{ran:#?}"));
    }

    fn twins(&mut self) {
        if !self.engine.twins {
            return;
        }
        let found = self.keyword("twin", &["Twin", "twin"]);
        let (upper, lower) = (self.at("sales", "Twin"), self.at("sales", "twin"));
        self.field(&found, &upper, "comment", json!("upper twin"));
        self.field(&found, &lower, "comment", json!("lower twin"));
        self.keyword("cafe", &["cafe"]);
        self.keyword("café", &["café"]);
        self.keyword("_side", &["Twin.upper_side", "twin.lower_side", "cafe.plain_side", "café.accent_side"]);
    }

    /// Tables of `sales` the login sees.
    fn sales_tables(&self) -> usize {
        let base = 10 + usize::from(self.engine.double_quote) + BULK_TABLES;
        let twins = if self.engine.twins { 4 } else { 0 };
        let extra = match self.engine.kind {
            // mv_totals, events and its two partitions.
            ConnectionKind::PostgreSql => 4,
            // mv_totals.
            ConnectionKind::Oracle => 1,
            ConnectionKind::ClickHouse => 1,
            _ => 0,
        };
        base + twins + extra + usize::from(self.engine.secret_visible)
    }

    fn limits_and_size(&mut self) {
        let total = BULK_TABLES * BULK_COLUMNS;
        for (limit, shown, raise) in [(Some(5), 5, true), (None, 30, true), (Some(1000), 100, false)] {
            let mut args = self.sales(json!({"keyword": "bulk_col"}));
            match limit {
                Some(limit) => args["limit"] = json!(limit),
                None => drop(args.as_object_mut().unwrap().remove("limit")),
            }
            let found = self.search(args);
            let notes = found["notes"].to_string();
            let ok = keys(&found).len() == shown
                && found["total_matches"] == json!(total)
                && found["complete"] == false
                && notes.contains(&format!("{total} matches, the first {shown} are shown"))
                && notes.contains("raise `limit`") == raise;
            let count = keys(&found).len();
            self.check("limit", ok, format!("{limit:?}: {count} shown, {} total, {notes}", found["total_matches"]));
        }

        let args = self.sales(json!({"keyword": "needle_last"}));
        let started = Instant::now();
        let found = self.finds(args, vec![self.at("sales", "bulk_299.needle_last")]);
        let took = started.elapsed();
        // Every schema of the database: `HR Ops.orders`, and Oracle's `TX_UPPER.upper_only`.
        let expected = self.sales_tables() + usize::from(self.engine.schemas) + usize::from(self.engine.kind == ConnectionKind::Oracle);
        eprintln!("{:?}: TIME full search over {} tables: {took:?}", self.engine.kind, found["tables_searched"]);
        self.check(
            "tables searched",
            found["tables_searched"] == json!(expected) && found["complete"] == true,
            format!("wanted {expected}: {found}"),
        );
        self.check("time", took < Duration::from_secs(20), format!("{took:?}"));
        for round in 0..2 {
            let started = Instant::now();
            self.search(self.sales(json!({"keyword": "needle_last"})));
            eprintln!("{:?}: TIME repeat {round}: {:?}", self.engine.kind, started.elapsed());
        }
    }

    fn system_schemas_and_privileges(&mut self) {
        let keyword = self.engine.system_keyword;
        self.keyword(keyword, &[]);
        for keyword in ["e", "name", "id"] {
            let found = self.search(self.sales(json!({"keyword": keyword})));
            if self.engine.schemas {
                let other: Vec<String> = found["matches"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|one| !matches!(one["schema"].as_str(), Some("sales" | "HR Ops" | "TX_UPPER")))
                    .map(key)
                    .collect();
                self.check("only the user's schemas", other.is_empty(), format!("{keyword}: {other:?}"));
            }
        }

        let table = if self.engine.kind == ConnectionKind::Oracle { "\"sales\".\"secret_payroll\"" } else { "sales.secret_payroll" };
        let read = self.call("execute_query", json!({"database": self.database, "statement": format!("SELECT * FROM {table}")}));
        eprintln!("{:?}: reading the secret table: {}", self.engine.kind, read.to_text());
        self.check("the login cannot read the table", read.is_error(), read.to_text());
        let wanted: &[&str] = if self.engine.secret_visible { &["secret_payroll.salary_secret"] } else { &[] };
        self.keyword("salary_secret", wanted);
        let wanted: &[&str] = if self.engine.secret_visible { &["secret_payroll"] } else { &[] };
        let found = self.keyword("payroll figures", wanted);
        self.check("complete beside an unreadable table", found["complete"] == true, &found);
    }

    fn engine_objects(&mut self) {
        let kind = self.engine.kind;
        if matches!(kind, ConnectionKind::PostgreSql | ConnectionKind::Oracle) {
            let found = self.keyword("refreshed NIGHTLY", &["mv_totals"]);
            let view = self.at("sales", "mv_totals");
            self.field(&found, &view, "comment", json!("Totals refreshed nightly"));
            self.keyword("sum per buyer", &["mv_totals.total_amount"]);
            self.keyword("total_amount", &["mv_totals.total_amount"]);
        }
        if kind == ConnectionKind::PostgreSql {
            // A partition is matched by its name; its columns are the parent's, and the answer says so.
            let found = self.keyword("events", &["events", "events_p2025", "events_p2026"]);
            self.field(&found, "sales.events", "comment", json!("Partitioned event log"));
            let found = self.keyword("happened", &["events.happened"]);
            let noted = found["complete"] == true && found["notes"].to_string().contains("2 partition(s) were matched by name only");
            self.check("partitions noted", noted, &found);
            // With a schema, its partitions are searched like its other tables.
            let args = self.sales(json!({"keyword": "happened", "schema": "sales"}));
            let found = self.finds(args, ["events", "events_p2025", "events_p2026"].map(|table| format!("sales.{table}.happened")).to_vec());
            self.check("nothing left to note", found["complete"] == true && found["notes"].is_null(), &found);
            // Asked for by name, it has its columns.
            let args = self.sales(json!({"keyword": "happened", "tables": ["events_p2025"]}));
            self.finds(args, vec!["sales.events_p2025.happened".into()]);
        }
        if kind == ConnectionKind::MariaDb {
            self.keyword("tx_seq", &[]);
        }
    }

    /// A name that is not there is said, not answered with a complete nothing.
    fn unknown_names(&mut self) {
        let (args, wanted) = if self.engine.schemas {
            (self.sales(json!({"keyword": "orders", "schema": "no_such_schema"})), "found in schema `no_such_schema` of database")
        } else {
            (json!({"database": "no_such_db", "keyword": "orders"}), "found in database `no_such_db`")
        };
        let found = self.finds(args, vec![]);
        let ok = found["complete"] == false && found["notes"].to_string().contains(wanted);
        self.check("an unknown name", ok, &found);
        if self.engine.kind == ConnectionKind::Oracle {
            // As `list_tables`: the user of exactly that name, else the one in upper case.
            for schema in ["TX_UPPER", "tx_upper", "Tx_Upper"] {
                let args = self.sales(json!({"keyword": "upper_col", "schema": schema}));
                let found = self.finds(args, vec!["TX_UPPER.upper_only.upper_col".into()]);
                self.check("complete", found["complete"] == true, &found);
            }
            let args = self.sales(json!({"keyword": "orders", "schema": "SALES"}));
            let found = self.finds(args, vec![]);
            self.check("no such user", found["complete"] == false, &found);
        }
    }

    fn allowed_databases(&mut self) {
        let other = if self.engine.schemas { "tx_other" } else { "HR Ops" };
        let database = self.database.clone();
        let allow = |live: &Self, names: &[&str]| {
            let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
            live.catalog.update(ID, |info| info.allowed_databases = Some(names));
            let opened = live.call("open_session", json!({}));
            assert!(!opened.is_error(), "{opened:?}");
        };
        allow(self, &[&database]);
        for args in [json!({"keyword": "orders"}), json!({"keyword": "orders", "database": other}), json!({"keyword": "orders", "database": "nope"})] {
            self.log.lock().unwrap().clear();
            let refused = self.call("search_schema", args.clone());
            let ran = self.log.lock().unwrap().len();
            self.check(
                "outside the allowed databases",
                refused.code() == Some("agent.access_denied") && ran == 0,
                format!("{args}: {ran} statements, {}", refused.to_text()),
            );
        }
        let args = self.sales(json!({"keyword": "handled_by"}));
        let wanted = if self.engine.schemas { vec![self.at("HR Ops", "orders.handled_by")] } else { vec![] };
        self.finds(args, wanted);
        // Another database of the same server (Oracle has one).
        if self.engine.kind != ConnectionKind::Oracle {
            allow(self, &[other]);
            let refused = self.call("search_schema", json!({"keyword": "orders", "database": database}));
            self.check("the first database is now refused", refused.code() == Some("agent.access_denied"), refused.to_text());
            if self.engine.schemas {
                let namespace = if self.engine.kind == ConnectionKind::Mssql { "dbo" } else { "public" };
                let args = json!({"database": other, "keyword": "orders", "limit": 100});
                self.finds(args, vec![format!("{namespace}.orders")]);
                let args = json!({"database": other, "keyword": "other_only", "limit": 100});
                self.finds(args, vec![format!("{namespace}.orders.other_only")]);
                self.finds(json!({"database": other, "keyword": "buyer_email"}), vec![]);
            } else {
                self.finds(json!({"database": other, "keyword": "orders", "limit": 100}), vec!["orders".into()]);
            }
        }
        self.catalog.update(ID, |info| info.allowed_databases = None);
        let opened = self.call("open_session", json!({}));
        assert!(!opened.is_error(), "{opened:?}");
        if self.engine.kind == ConnectionKind::Oracle {
            let found = self.search(json!({"keyword": "quarterly"}));
            self.check("the only database may be left out", keys(&found) == ["sales.orders"], &found);
        }
    }

    fn timeouts(&mut self) {
        let database = self.database.clone();
        let run = |live: &Self, statement: &str, extra: Value| {
            let mut args = json!({"database": database, "statement": statement});
            args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let started = Instant::now();
            let outcome = live.call("execute_query", args);
            let took = started.elapsed();
            eprintln!("{:?}: TIMEOUT {extra} took {took:?}: {}", live.engine.kind, outcome.to_text());
            (outcome, took)
        };
        let limits: &[(Value, u64)] = &[(json!({"timeout_secs": 3}), 3), (json!({}), 30)];
        for (extra, limit) in limits.iter().take(if self.engine.raises { 2 } else { 1 }) {
            let Some(statement) = self.engine.endless else { break };
            let (outcome, took) = run(self, statement, extra.clone());
            let text = outcome.to_text();
            let ok = outcome.code() == Some("agent.limit")
                && text.contains(&format!("cancelled after the {limit} s statement timeout"))
                && text.contains("pass `timeout_secs` (up to 600)")
                && took >= Duration::from_secs(*limit)
                && took < Duration::from_secs(limit + 8);
            self.check("a statement past the limit", ok, format!("limit {limit} s, took {took:?}: {text}"));
            // The session is usable afterwards.
            self.keyword("quarterly", &["orders"]);
            // One failure must not hide the next: a lost session is closed and opened again.
            self.call("close_session", json!({}));
            let opened = self.call("open_session", json!({}));
            assert!(!opened.is_error(), "{opened:?}");
        }
        if self.engine.raises {
            let (outcome, took) = run(self, self.engine.sleep, json!({"timeout_secs": 60}));
            self.check(
                "a raised limit",
                !outcome.is_error() && took >= Duration::from_secs(31),
                format!("took {took:?}: {}", outcome.to_text()),
            );
        }
    }
}

fn exercise(engine: Engine) {
    let Some(uri) = std::env::var(engine.env).ok() else { return };
    let drivers = DriverProvider::new(load_driver(engine.package, engine.features), &[(ID, &uri)]);
    let database = if engine.kind == ConnectionKind::Oracle {
        let session = drivers.open(&connection(ID, engine.kind, None)).expect("a session");
        let page = session.list_nodes(NodeLevel::Databases, &NodeQuery { limit: 10, ..NodeQuery::default() }).expect("databases");
        session.disconnect();
        page.nodes[0].name.clone()
    } else if engine.schemas {
        "tx_shop".to_owned()
    } else {
        "sales".to_owned()
    };
    let log = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(Provider { inner: drivers, log: log.clone() });
    let catalog = FakeCatalog::new(vec![connection(ID, engine.kind, Some(AgentAccess::ReadWrite))]);
    let layer = ToolLayer::new(catalog.clone(), provider, "live-test")
        .with_approver(ScriptedApprover::new(ApprovalDecision::Approve, true));
    let mut live = Live { engine, layer, catalog, log, database, failures: Vec::new() };
    let opened = live.call("open_session", json!({}));
    assert!(!opened.is_error(), "{opened:?}");

    live.names_and_comments();
    live.case_and_literals();
    live.namespaces();
    live.selected_tables();
    live.twins();
    live.limits_and_size();
    live.engine_objects();
    live.unknown_names();
    live.system_schemas_and_privileges();
    live.allowed_databases();
    live.timeouts();
    let failures = &live.failures;
    assert!(failures.is_empty(), "{} check(s) failed:\n{}", failures.len(), failures.join("\n"));
}

#[test]
#[ignore = "needs TABLEX_TEST_SEARCH_PG_URI"]
fn postgresql_search_schema() {
    exercise(Engine {
        kind: ConnectionKind::PostgreSql,
        package: "dbengine-postgres",
        features: "abi-v2",
        env: "TABLEX_TEST_SEARCH_PG_URI",
        schemas: true,
        email_type: "character varying(200)",
        view_comments: true,
        twins: true,
        double_quote: true,
        secret_visible: true,
        system_keyword: "relname",
        sleep: "SELECT pg_sleep(32)",
        endless: Some("SELECT pg_sleep(32)"),
        raises: true,
    });
}

#[test]
#[ignore = "needs TABLEX_TEST_SEARCH_MYSQL_URI"]
fn mysql_search_schema() {
    exercise(Engine {
        kind: ConnectionKind::MySql,
        package: "dbengine-mysql",
        features: "abi-v2",
        env: "TABLEX_TEST_SEARCH_MYSQL_URI",
        schemas: false,
        email_type: "varchar(200)",
        view_comments: false,
        twins: true,
        double_quote: true,
        secret_visible: false,
        system_keyword: "character_maximum",
        sleep: "SELECT SLEEP(32)",
        endless: Some("SELECT SLEEP(32)"),
        raises: true,
    });
}

#[test]
#[ignore = "needs TABLEX_TEST_SEARCH_MARIADB_URI"]
fn mariadb_search_schema() {
    exercise(Engine {
        kind: ConnectionKind::MariaDb,
        package: "dbengine-mariadb",
        features: "abi-v2",
        env: "TABLEX_TEST_SEARCH_MARIADB_URI",
        schemas: false,
        email_type: "varchar(200)",
        view_comments: false,
        twins: true,
        double_quote: true,
        secret_visible: false,
        system_keyword: "character_maximum",
        sleep: "SELECT SLEEP(32)",
        endless: Some("SELECT SLEEP(32)"),
        raises: true,
    });
}

#[test]
#[ignore = "needs TABLEX_TEST_SEARCH_CLICKHOUSE_URI"]
fn clickhouse_search_schema() {
    exercise(Engine {
        kind: ConnectionKind::ClickHouse,
        package: "dbengine-clickhouse",
        features: "",
        env: "TABLEX_TEST_SEARCH_CLICKHOUSE_URI",
        schemas: false,
        email_type: "String",
        view_comments: true,
        twins: true,
        double_quote: true,
        secret_visible: false,
        system_keyword: "query_duration",
        sleep: "SELECT * FROM sales.slow_view",
        endless: None,
        raises: true,
    });
}

#[test]
#[ignore = "needs TABLEX_TEST_SEARCH_MSSQL_URI"]
fn sql_server_search_schema() {
    exercise(Engine {
        kind: ConnectionKind::Mssql,
        package: "dbengine-mssql",
        features: "",
        env: "TABLEX_TEST_SEARCH_MSSQL_URI",
        schemas: true,
        email_type: "nvarchar",
        view_comments: true,
        twins: false,
        double_quote: true,
        secret_visible: false,
        system_keyword: "principal_id",
        sleep: "WAITFOR DELAY '00:00:32'",
        endless: Some("WAITFOR DELAY '00:00:32'"),
        raises: false,
    });
}

#[test]
#[ignore = "needs TABLEX_TEST_SEARCH_ORACLE_URI"]
fn oracle_search_schema() {
    exercise(Engine {
        kind: ConnectionKind::Oracle,
        package: "dbengine-oracle",
        features: "",
        env: "TABLEX_TEST_SEARCH_ORACLE_URI",
        schemas: true,
        email_type: "VARCHAR2",
        view_comments: true,
        twins: true,
        double_quote: false,
        secret_visible: false,
        system_keyword: "obj#",
        sleep: "SELECT \"sales\".tx_sleep(32) FROM dual",
        endless: Some("SELECT count(*) FROM all_objects a, all_objects b, all_objects c"),
        raises: true,
    });
}
