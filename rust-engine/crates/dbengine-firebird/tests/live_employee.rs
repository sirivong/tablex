//! Live tests of the driver against Firebird's own example database, `employee.fdb`: the domains, the
//! array and computed columns, the check constraints, the selectable and executable procedures, the
//! generators and the exceptions that a database of a real application has and the small tables of
//! `live.rs` do not. The example is not in the official Docker images; the `examples/empbuild` folder
//! of the matching Firebird release (the Linux tarball) has it. Copy it to the data folder of the server
//! of the test (the example of a Firebird 4 does not open on a Firebird 3):
//!
//! ```text
//! docker cp employee.fdb <container>:/var/lib/firebird/data/employee.fdb
//! docker exec -u root <container> chown firebird:firebird /var/lib/firebird/data/employee.fdb
//! TABLEX_TEST_FIREBIRD_EMPLOYEE_URI='firebird://SYSDBA:<password>@127.0.0.1:3050//var/lib/firebird/data/employee.fdb' \
//!   TABLEX_TEST_FIREBIRD_URI='firebird://SYSDBA:<password>@127.0.0.1:3050//var/lib/firebird/data/test.fdb' \
//!   cargo test -p dbengine-firebird --test live_employee -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The tests change nothing in the example (what they write runs in a transaction that is rolled back, or
//! in tables of their own that are dropped); `TABLEX_TEST_FIREBIRD_URI` (another database of the server)
//! is where the DDL the driver prints is run again.

mod common;

use common::*;
use engine_driver_conformance::harness::{Conn, Ctx};
use serde_json::{json, Value};

const EMPLOYEE_URI: &str = "TABLEX_TEST_FIREBIRD_EMPLOYEE_URI";

/// The tables of the example and what is in them (Firebird 3, 4 and 5 all ship this).
const TABLES: [(&str, u64); 10] = [
    ("COUNTRY", 26),
    ("CUSTOMER", 15),
    ("DEPARTMENT", 22),
    ("EMPLOYEE", 104),
    ("EMPLOYEE_PROJECT", 92),
    ("JOB", 52),
    ("PROJECT", 16),
    ("PROJ_DEPT_BUDGET", 24),
    ("SALARY_HISTORY", 49),
    ("SALES", 33),
];
const PROCEDURES: [&str; 10] = [
    "ADD_EMP_PROJ", "ALL_LANGS", "DELETE_EMPLOYEE", "DEPT_BUDGET", "GET_EMP_PROJ", "MAIL_LABEL", "ORG_CHART", "SHIP_ORDER", "SHOW_LANGS",
    "SUB_TOT_BUDGET",
];
const TRIGGERS: [&str; 4] = ["POST_NEW_ORDER", "SAVE_SALARY_CHANGE", "SET_CUST_NO", "SET_EMP_NO"];
const EXCEPTIONS: [&str; 5] = ["CUSTOMER_CHECK", "CUSTOMER_ON_HOLD", "ORDER_ALREADY_SHIPPED", "REASSIGN_SALES", "UNKNOWN_EMP_ID"];
const DOMAINS: [&str; 15] = [
    "ADDRESSLINE", "BUDGET", "COUNTRYNAME", "CUSTNO", "DEPTNO", "EMPNO", "FIRSTNAME", "JOBCODE", "JOBGRADE", "LASTNAME", "PHONENUMBER",
    "PONUMBER", "PRODTYPE", "PROJNO", "SALARY",
];

fn connect<'a>(ctx: &'a Ctx<'a>) -> (Conn<'a>, String) {
    let mut conn = ok(ctx.connect());
    let database = database_of(&mut conn);
    assert!(database.ends_with("employee.fdb"), "the example database, not {database}");
    (conn, database)
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_EMPLOYEE_URI (the example database of Firebird)"]
fn every_node_of_the_navigator_of_the_example_loads() {
    let ctx = load(&env_uri(EMPLOYEE_URI));
    let (mut conn, database) = connect(&ctx);
    let version = major(&mut conn);

    // Tables and views, in pages of three nodes: no repeat, no gap, the same as one page.
    let relations = list(&mut conn, &database, None, 0);
    let paged = list(&mut conn, &database, None, 3);
    assert_eq!(labels(&relations), labels(&paged));
    for (table, _) in TABLES {
        assert!(relations.iter().any(|node| node.kind == "table" && node.label == table), "table {table}");
    }
    assert!(relations.iter().any(|node| node.kind == "view" && node.label == "PHONE_LIST"));
    assert_eq!(relations.len(), TABLES.len() + 1, "{:?}", labels(&relations));
    for kind in ["procedure", "trigger", "sequence", "domain", "exception", "function", "package", "system_table"] {
        let all = list(&mut conn, &database, Some(kind), 0);
        let paged = list(&mut conn, &database, Some(kind), 4);
        assert_eq!(labels(&all), labels(&paged), "{kind} in pages");
        let expected: &[&str] = match kind {
            "procedure" => &PROCEDURES,
            "trigger" => &TRIGGERS,
            "sequence" => &["CUST_NO_GEN", "EMP_NO_GEN"],
            "exception" => &EXCEPTIONS,
            "function" | "package" => &[],
            "domain" => &DOMAINS,
            _ => continue,
        };
        assert_eq!(labels(&all), expected, "{kind}");
    }
    assert_eq!(labels(&list(&mut conn, &database, Some("domain"), 0)), DOMAINS, "no domain of the system among them");
    let system = list(&mut conn, &database, Some("system_table"), 0);
    assert!(system.iter().any(|node| node.label == "RDB$RELATIONS") && system.iter().any(|node| node.label == "MON$ATTACHMENTS"));
    assert!(system.iter().all(|node| node.kind == "system_table"));

    // The columns of every table and view, through its node, and as the catalog counts them.
    for node in &relations {
        let columns = columns_of(&mut conn, &database, &node.label);
        let counted: i64 = ok(conn.scalar(&format!("SELECT COUNT(*) FROM RDB$RELATION_FIELDS WHERE RDB$RELATION_NAME = '{}'", node.label))).parse().unwrap();
        assert_eq!(columns.len() as i64, counted, "the columns of {}", node.label);
        assert!(columns.iter().all(|column| column.kind == "column" && !column.label.is_empty() && column.subtitle.as_deref().is_some_and(|t| !t.is_empty())), "{}", node.label);
        // The node's own payload names the object, as the app echoes it.
        let echoed = conn.nav(&json!({"parent": node.id, "database": database, "payload": node.payload, "cursor": null, "limit": 0})).unwrap();
        assert_eq!(echoed.nodes.len(), columns.len(), "the payload of {}", node.label);
    }
    // The columns of every system table, too.
    for node in &system {
        assert!(!columns_of(&mut conn, &database, &node.label).is_empty(), "{}", node.label);
    }
    let employee = columns_of(&mut conn, &database, "EMPLOYEE");
    let subtitle = |name: &str| employee.iter().find(|column| column.label == name).and_then(|column| column.subtitle.clone()).unwrap_or_default();
    assert_eq!(subtitle("EMP_NO"), "EMPNO");
    assert_eq!(subtitle("HIRE_DATE"), "TIMESTAMP");
    assert_eq!(subtitle("PHONE_EXT"), "VARCHAR(4)");
    let job = columns_of(&mut conn, &database, "JOB");
    let language = job.iter().find(|column| column.label == "LANGUAGE_REQ").expect("the array column");
    assert_eq!(language.subtitle.as_deref(), Some("VARCHAR(15)[1:5]"), "an array of five names");

    // The columns of the whole database, for the completion of the editor: in pages, every table and view.
    let mut seen: Vec<(String, String)> = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = conn
            .nav(&json!({"parent": null, "database": database, "payload": {"database": database, "columns": true}, "cursor": cursor, "limit": 25}))
            .unwrap();
        assert!(page.nodes.len() <= 25);
        for node in &page.nodes {
            assert_eq!(node.kind, "column");
            let table = node.payload["object"].as_str().expect("the table of the column").to_owned();
            seen.push((table, node.label.clone()));
        }
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    let mut expected = 0;
    for node in &relations {
        expected += columns_of(&mut conn, &database, &node.label).len();
    }
    assert_eq!(seen.len(), expected, "the columns of every table and view, once each");
    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), seen.len());
    assert!(seen.contains(&("EMPLOYEE".into(), "FULL_NAME".into())) && seen.contains(&("PHONE_LIST".into(), "PHONE_NO".into())));

    // Every node that has a description gives one, and none is empty.
    for node in list(&mut conn, &database, Some("procedure"), 0)
        .into_iter()
        .chain(list(&mut conn, &database, Some("trigger"), 0))
        .chain(list(&mut conn, &database, Some("sequence"), 0))
        .chain(list(&mut conn, &database, Some("domain"), 0))
        .chain(list(&mut conn, &database, Some("exception"), 0))
    {
        let described = conn.describe(&node.payload).unwrap_or_else(|error| panic!("{} {}: {error:?}", node.kind, node.label));
        let source = described["source"].as_str().unwrap_or_default();
        assert!(!source.trim().is_empty() && source.contains(&node.label), "{} {}: {source}", node.kind, node.label);
    }
    eprintln!("Firebird {version}: {} tables and views, {} procedures walked", relations.len(), PROCEDURES.len());
}

/// The DDL of the table or view `name`, and the whole description.
fn describe_relation(conn: &mut Conn<'_>, database: &str, name: &str) -> (String, Value) {
    let described = conn
        .describe(&json!({"database": database, "object": name}))
        .unwrap_or_else(|error| panic!("describe {name}: {error:?}"));
    (described["ddl"].as_str().unwrap_or_default().to_owned(), described)
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_EMPLOYEE_URI (the example database of Firebird)"]
fn the_ddl_of_every_object_of_the_example_is_there_and_looks_right() {
    let ctx = load(&env_uri(EMPLOYEE_URI));
    let (mut conn, database) = connect(&ctx);
    for node in list(&mut conn, &database, None, 0) {
        let (ddl, described) = describe_relation(&mut conn, &database, &node.label);
        assert!(!ddl.trim().is_empty(), "{}", node.label);
        let head = if node.kind == "view" { "CREATE VIEW " } else { "CREATE TABLE " };
        assert!(ddl.starts_with(&format!("{head}\"{}\"", node.label)), "{}: {ddl}", node.label);
        assert!(ddl.trim_end().ends_with(';') || ddl.contains(";\n"), "{}", node.label);
        // Every column is in the text, with the type the navigator names (a domain by its name).
        for column in columns_of(&mut conn, &database, &node.label) {
            assert!(ddl.contains(&format!("\"{}\"", column.label)), "{} of {}", column.label, node.label);
        }
        if node.kind == "table" {
            assert!(described["keys"].as_array().is_some_and(|keys| keys.iter().any(|key| key["kind"] == "primary_key")), "{} has a key", node.label);
        }
    }
    // The domains the columns use are named, not unfolded; a computed column has its expression; an array
    // has its bounds before its character set; the checks of the table are in it, whole.
    let (employee, described) = describe_relation(&mut conn, &database, "EMPLOYEE");
    for part in [
        "\"EMP_NO\" EMPNO NOT NULL",
        "\"FIRST_NAME\" FIRSTNAME NOT NULL",
        "\"SALARY\" SALARY",
        "\"FULL_NAME\" COMPUTED BY (last_name || ', ' || first_name)",
        "CONSTRAINT \"INTEG_27\" PRIMARY KEY (\"EMP_NO\")",
        "FOREIGN KEY (\"JOB_CODE\", \"JOB_GRADE\", \"JOB_COUNTRY\") REFERENCES \"JOB\" (\"JOB_CODE\", \"JOB_GRADE\", \"JOB_COUNTRY\")",
        "CREATE INDEX \"NAMEX\" ON \"EMPLOYEE\" (\"LAST_NAME\", \"FIRST_NAME\");",
    ] {
        assert!(employee.contains(part), "{part} in {employee}");
    }
    // The check that reads another table keeps its lines (a text with a line break in it is one constraint).
    assert!(employee.contains("CHECK ( salary >= (SELECT min_salary FROM job WHERE") && employee.contains("job.job_country = employee.job_country))"), "{employee}");
    let checks = described["keys"].as_array().unwrap().iter().filter(|key| key["kind"] == "check").count();
    assert_eq!(checks, 1);
    let (job, _) = describe_relation(&mut conn, &database, "JOB");
    assert!(job.contains("\"LANGUAGE_REQ\" VARCHAR(15)[1:5] CHARACTER SET NONE,"), "{job}");
    assert!(job.contains("CHECK (min_salary < max_salary)") && job.contains("\"JOB_REQUIREMENT\" BLOB SUB_TYPE TEXT"), "{job}");
    let (budget, _) = describe_relation(&mut conn, &database, "PROJ_DEPT_BUDGET");
    assert!(budget.contains("\"QUART_HEAD_CNT\" INTEGER[1:4]") && budget.contains("CHECK (FISCAL_YEAR >= 1993)"), "{budget}");
    let (sales, _) = describe_relation(&mut conn, &database, "SALES");
    assert!(sales.contains("\"AGED\" COMPUTED BY (ship_date - order_date)") && sales.matches("CHECK (").count() >= 9, "{sales}");
    let (view, described) = describe_relation(&mut conn, &database, "PHONE_LIST");
    assert!(view.starts_with("CREATE VIEW \"PHONE_LIST\" (\"EMP_NO\", ") && view.contains("FROM employee, department"), "{view}");
    assert!(described["keys"].is_null() && described["indexes"].is_null(), "a view has no keys");
    // A system table has a description, too.
    for name in ["RDB$RELATIONS", "RDB$FIELDS", "MON$ATTACHMENTS", "MON$STATEMENTS"] {
        let (ddl, described) = describe_relation(&mut conn, &database, name);
        assert!(!ddl.is_empty() && !described["columns"].as_array().unwrap().is_empty(), "{name}");
    }

    // The routines, triggers, domains, generators and exceptions: each in the statement that makes it.
    let source = |conn: &mut Conn<'_>, kind: &str, name: &str| -> String {
        conn.describe(&json!({"database": database, "kind": kind, "name": name})).unwrap_or_else(|e| panic!("{kind} {name}: {e:?}"))["source"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let procedure = source(&mut conn, "procedure", "DEPT_BUDGET");
    assert!(procedure.starts_with("CREATE OR ALTER PROCEDURE DEPT_BUDGET (DNO CHAR(3)") && procedure.contains("RETURNS (TOT DECIMAL(12,2))"), "{procedure}");
    assert!(procedure.contains("SUSPEND") && procedure.contains("FOR SELECT dept_no\n\t\tFROM department\n\t\tWHERE head_dept = :dno"), "{procedure}");
    let procedure = source(&mut conn, "procedure", "SHOW_LANGS");
    assert!(procedure.contains("(CODE VARCHAR(5)") && procedure.contains("GRADE SMALLINT") && procedure.contains("RETURNS (LANGUAGES VARCHAR(15)"), "{procedure}");
    assert!(source(&mut conn, "trigger", "SET_EMP_NO").contains("GEN_ID(emp_no_gen, 1)") || source(&mut conn, "trigger", "SET_EMP_NO").contains("gen_id(emp_no_gen, 1)"));
    let trigger = source(&mut conn, "trigger", "SAVE_SALARY_CHANGE");
    assert!(trigger.starts_with("CREATE OR ALTER TRIGGER SAVE_SALARY_CHANGE FOR EMPLOYEE\nACTIVE AFTER UPDATE POSITION 0\n"), "{trigger}");
    let domain = source(&mut conn, "domain", "SALARY");
    assert!(domain.starts_with("CREATE DOMAIN SALARY AS NUMERIC(10,2)") && domain.contains("DEFAULT 0") && domain.contains("CHECK (VALUE > 0)"), "{domain}");
    let domain = source(&mut conn, "domain", "DEPTNO");
    assert!(domain.starts_with("CREATE DOMAIN DEPTNO AS CHAR(3)") && domain.contains("CHECK"), "{domain}");
    assert_eq!(source(&mut conn, "exception", "REASSIGN_SALES"), "CREATE EXCEPTION REASSIGN_SALES 'Reassign the sales records before deleting this employee.';");
    assert!(source(&mut conn, "sequence", "EMP_NO_GEN").starts_with("CREATE SEQUENCE EMP_NO_GEN"));
}

/// What the catalog says of a table and its keys, to compare the example with what its DDL builds: the
/// columns' types (a domain by its name), their nullability, and how many constraints and indexes there are.
/// The length and character set of a computed column are the database's (the default one differs).
fn shape_of(conn: &mut Conn<'_>, table: &str) -> Vec<String> {
    let mut shape = ok(conn.rows(&format!(
        "SELECT rf.RDB$FIELD_NAME || ' ' || f.RDB$FIELD_TYPE || ' ' || COALESCE(f.RDB$FIELD_SUB_TYPE, 0) || ' ' || COALESCE(f.RDB$FIELD_SCALE, 0) || ' ' || \
         CASE WHEN f.RDB$COMPUTED_SOURCE IS NULL THEN f.RDB$FIELD_LENGTH || ' ' || COALESCE(f.RDB$CHARACTER_SET_ID, 0) ELSE '-' END || ' ' || \
         COALESCE(f.RDB$DIMENSIONS, 0) || ' ' || \
         CASE WHEN f.RDB$FIELD_NAME STARTING WITH 'RDB$' THEN '' ELSE f.RDB$FIELD_NAME END || ' ' || \
         CASE WHEN COALESCE(rf.RDB$NULL_FLAG, f.RDB$NULL_FLAG, 0) = 1 THEN 'NOT NULL' ELSE 'NULL' END || ' ' || \
         CASE WHEN f.RDB$COMPUTED_SOURCE IS NULL THEN '' ELSE 'COMPUTED' END \
         FROM RDB$RELATION_FIELDS rf JOIN RDB$FIELDS f ON f.RDB$FIELD_NAME = rf.RDB$FIELD_SOURCE \
         WHERE rf.RDB$RELATION_NAME = '{table}' ORDER BY rf.RDB$FIELD_POSITION"
    )))
    .into_iter()
    .map(|row| row.into_iter().next().unwrap_or_default())
    .collect::<Vec<_>>();
    for kind in ["PRIMARY KEY", "UNIQUE", "FOREIGN KEY", "CHECK"] {
        let count = ok(conn.scalar(&format!(
            "SELECT COUNT(*) FROM RDB$RELATION_CONSTRAINTS WHERE RDB$RELATION_NAME = '{table}' AND RDB$CONSTRAINT_TYPE = '{kind}'"
        )));
        shape.push(format!("{kind}: {count}"));
    }
    // The indexes that are not a constraint's (those are counted above).
    shape.push(format!(
        "indexes: {}",
        ok(conn.scalar(&format!(
            "SELECT COUNT(*) FROM RDB$INDICES i WHERE i.RDB$RELATION_NAME = '{table}' AND NOT EXISTS \
             (SELECT 1 FROM RDB$RELATION_CONSTRAINTS rc WHERE rc.RDB$INDEX_NAME = i.RDB$INDEX_NAME)"
        )))
    ));
    shape
}

/// A `CREATE TABLE` without its foreign keys, and the `ALTER TABLE` statements that add them: two tables
/// may point at each other, so no order of plain `CREATE TABLE` statements runs.
fn without_foreign_keys(ddl: &str) -> (String, Vec<String>) {
    let table = ddl.lines().next().and_then(|line| line.strip_prefix("CREATE TABLE ")).and_then(|rest| rest.split(' ').next()).unwrap_or_default();
    let (mut kept, mut keys): (Vec<&str>, Vec<String>) = (Vec::new(), Vec::new());
    for line in ddl.lines() {
        if line.starts_with("  CONSTRAINT ") && line.contains(" FOREIGN KEY (") {
            keys.push(format!("ALTER TABLE {table} ADD {};", line.trim().trim_end_matches(',')));
        } else {
            kept.push(line);
        }
    }
    // The last line of the list that is left lost the lines after it: it has no comma now.
    let close = kept.iter().position(|line| *line == ");").expect("the end of the column list");
    let last = close - 1;
    let fixed = kept[last].trim_end_matches(',').to_owned();
    let mut text = String::new();
    for (index, line) in kept.iter().enumerate() {
        text.push_str(if index == last { &fixed } else { line });
        text.push('\n');
    }
    (text, keys)
}

/// Runs each statement until all have run; one that fails is tried again after the others (a table whose
/// check reads another one, a procedure that calls another). Panics with the errors when none runs.
fn run_in_any_order(conn: &mut Conn<'_>, mut waiting: Vec<String>) {
    while !waiting.is_empty() {
        let before = waiting.len();
        let mut errors = Vec::new();
        waiting.retain(|ddl| match conn.exec(ddl) {
            Ok(()) => false,
            Err(failure) => {
                errors.push(format!("{ddl}\n{failure:?}"));
                true
            }
        });
        assert!(waiting.len() < before, "these did not run: {errors:?}");
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_EMPLOYEE_URI and TABLEX_TEST_FIREBIRD_URI (another database of the server)"]
fn the_ddl_of_the_example_runs_again_and_builds_the_same_tables() {
    let ctx = load(&env_uri(EMPLOYEE_URI));
    let (mut conn, database) = connect(&ctx);
    let other = load(&env_uri("TABLEX_TEST_FIREBIRD_URI"));
    let mut target = ok(other.connect());

    let source = |conn: &mut Conn<'_>, kind: &str| -> Vec<String> {
        list(conn, &database, Some(kind), 0)
            .iter()
            .map(|node| conn.describe(&node.payload).unwrap_or_else(|error| panic!("{kind} {}: {error:?}", node.label))["source"].as_str().unwrap().to_owned())
            .collect()
    };
    let (mut tables, mut keys, mut views) = (Vec::new(), Vec::new(), Vec::new());
    for node in list(&mut conn, &database, None, 0) {
        // The server names a constraint `INTEG_<n>`: the other database has tables of its own with such names.
        let (ddl, _) = describe_relation(&mut conn, &database, &node.label);
        let ddl = ddl.replace("\"INTEG_", "\"REPLAY_");
        if node.kind == "view" {
            views.push(ddl);
        } else {
            let (create, alter) = without_foreign_keys(&ddl);
            tables.push(create);
            keys.extend(alter);
        }
    }
    // Everything runs in one transaction of the other database, which is rolled back at the end: the
    // names of the example (and of its constraints) never stay in the server's test database.
    ok(target.exec("SET TRANSACTION"));
    for kind in ["exception", "sequence", "domain"] {
        run_in_any_order(&mut target, source(&mut conn, kind));
    }
    run_in_any_order(&mut target, tables.into_iter().chain(views).collect());
    run_in_any_order(&mut target, keys);
    run_in_any_order(&mut target, source(&mut conn, "procedure"));
    run_in_any_order(&mut target, source(&mut conn, "trigger"));
    // What was built is what the example is.
    for (table, _) in TABLES {
        assert_eq!(shape_of(&mut target, table), shape_of(&mut conn, table), "the shape of {table}");
    }
    // Every routine, trigger, exception, generator and domain of the example is there (the other database
    // has objects of its own besides).
    for (what, name) in [
        ("RDB$PROCEDURES", "RDB$PROCEDURE_NAME"),
        ("RDB$TRIGGERS", "RDB$TRIGGER_NAME"),
        ("RDB$EXCEPTIONS", "RDB$EXCEPTION_NAME"),
        ("RDB$GENERATORS", "RDB$GENERATOR_NAME"),
        ("RDB$FIELDS", "RDB$FIELD_NAME"),
    ] {
        let names = |conn: &mut Conn<'_>| -> Vec<String> {
            ok(conn.rows(&format!("SELECT {name} FROM {what} WHERE COALESCE(RDB$SYSTEM_FLAG, 0) = 0 AND {name} NOT STARTING WITH 'RDB$' ORDER BY 1")))
                .into_iter()
                .map(|row| row[0].trim().to_owned())
                .collect()
        };
        let built = names(&mut target);
        let wanted = names(&mut conn);
        assert!(!wanted.is_empty(), "{what}");
        assert!(wanted.iter().all(|name| built.contains(name)), "{what}: {wanted:?} in {built:?}");
    }
    ok(target.exec("ROLLBACK"));
    assert_eq!(ok(target.scalar("SELECT COUNT(*) FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = 'EMPLOYEE'")), "0", "nothing stayed");
}

/// The first page of a table or view as the app opens it: every column, in the order of the catalog.
fn open_relation(conn: &mut Conn<'_>, name: &str, limit: u64) -> (Vec<engine_driver_api::PageColumn>, Vec<Vec<String>>, bool) {
    page_of(conn, &format!("SELECT * FROM {}", quoted(name)), limit).unwrap_or_else(|error| panic!("open {name}: {error:?}"))
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_EMPLOYEE_URI (the example database of Firebird)"]
fn the_data_of_every_table_and_view_of_the_example_opens_with_the_right_types() {
    let ctx = load(&env_uri(EMPLOYEE_URI));
    let (mut conn, database) = connect(&ctx);
    let version = major(&mut conn);
    for (table, count) in TABLES.iter().copied().chain([("PHONE_LIST", 104)]) {
        let (columns, rows, truncated) = open_relation(&mut conn, table, 1000);
        assert_eq!((rows.len() as u64, truncated), (count, false), "{table}");
        // The page has the columns the navigator lists, in the same order, each with a type.
        let listed = columns_of(&mut conn, &database, table);
        assert_eq!(columns.iter().map(|column| column.name.as_str()).collect::<Vec<_>>(), labels(&listed), "{table}");
        assert!(columns.iter().all(|column| !column.data_type.is_empty() && !column.data_type.starts_with("TYPE ")), "{table}: {columns:?}");
        // A page of ten, then the next ten: the paging of a table, with and without an order.
        let (_, first, more) = open_relation(&mut conn, table, 10);
        assert_eq!((first.len(), more), (10, count > 10), "{table}");
        let paged = conn.open_page(&format!("SELECT * FROM {} ORDER BY 1", quoted(table)), 10, 10, false).unwrap();
        assert_eq!(paged.row_count, (count - 10).min(10), "{table} second page");
        let _ = conn.session.release_page(paged.page_id);
    }
    let types = |table: &str| -> std::collections::HashMap<String, String> {
        open_relation(&mut ok(ctx.connect()), table, 1).0.into_iter().map(|column| (column.name, column.data_type)).collect()
    };
    let cell = |conn: &mut Conn<'_>, sql: &str| ok(conn.scalar(sql));

    // Domains show their base type; computed columns their value; NUMERIC and DECIMAL their scale.
    let employee = types("EMPLOYEE");
    assert_eq!(employee["EMP_NO"], "SMALLINT");
    // The server describes a result column by its storage (a 64-bit number with a scale), not by the declared precision.
    assert_eq!(employee["SALARY"], "NUMERIC(18,2)");
    assert_eq!(employee["HIRE_DATE"], "TIMESTAMP");
    assert_eq!(employee["DEPT_NO"], "CHAR(3) CHARACTER SET NONE");
    assert_eq!(employee["FULL_NAME"], "VARCHAR(37) CHARACTER SET NONE");
    assert_eq!(cell(&mut conn, "SELECT FULL_NAME FROM EMPLOYEE WHERE EMP_NO = 2"), "Nelson, Robert");
    assert_eq!(cell(&mut conn, "SELECT SALARY FROM EMPLOYEE WHERE EMP_NO = 2"), "105900.00");
    assert_eq!(cell(&mut conn, "SELECT HIRE_DATE FROM EMPLOYEE WHERE EMP_NO = 2"), "1988-12-28T00:00:00");
    // CHAR(3) keeps its padding in the column, as the server stores it.
    assert_eq!(cell(&mut conn, "SELECT DEPT_NO FROM EMPLOYEE WHERE EMP_NO = 2").trim_end(), "600");
    assert_eq!(types("DEPARTMENT")["BUDGET"], "DECIMAL(18,2)");
    assert_eq!(cell(&mut conn, "SELECT BUDGET FROM DEPARTMENT WHERE DEPT_NO = '000'"), "1000000.00");
    assert_eq!(types("SALES")["TOTAL_VALUE"], "DECIMAL(9,2)");
    assert_eq!(types("SALES")["DISCOUNT"], "FLOAT");
    assert_eq!(types("SALES")["AGED"], "NUMERIC(18,9)");
    assert_eq!(types("SALARY_HISTORY")["NEW_SALARY"], "DOUBLE PRECISION");
    assert_eq!(types("SALARY_HISTORY")["PERCENT_CHANGE"], "DOUBLE PRECISION");
    // A computed column that is NULL (no ship date) and a number that is not.
    assert_eq!(cell(&mut conn, "SELECT AGED FROM SALES WHERE SHIP_DATE IS NULL ROWS 1"), "NULL");
    assert_eq!(cell(&mut conn, "SELECT COUNT(*) FROM SALES WHERE AGED IS NOT NULL"), cell(&mut conn, "SELECT COUNT(*) FROM SALES WHERE SHIP_DATE IS NOT NULL"));

    // Blobs: a text blob is its text, whole; a NULL one is NULL.
    assert_eq!(types("PROJECT")["PROJ_DESC"], "BLOB SUB_TYPE TEXT");
    let description = cell(&mut conn, "SELECT PROJ_DESC FROM PROJECT WHERE PROJ_ID = 'VBASE'");
    assert!(description.starts_with("Design a video data base management system for"), "{description}");
    assert!(description.contains("\ncontrolling on-demand video distribution.") && !description.contains('\u{fffd}'), "{description}");
    assert_eq!(types("JOB")["JOB_REQUIREMENT"], "BLOB SUB_TYPE TEXT");
    let requirement = cell(&mut conn, "SELECT JOB_REQUIREMENT FROM JOB WHERE JOB_CODE = 'Admin' AND JOB_GRADE = 4 AND JOB_COUNTRY = 'USA'");
    assert!(requirement.len() > 20, "{requirement}");

    // Arrays: the page shows a marker where there is an array, and NULL where there is none; it never fails.
    assert_eq!(types("JOB")["LANGUAGE_REQ"], "ARRAY", "the result has no more to say of an array; the navigator names its type");
    assert_eq!(types("PROJ_DEPT_BUDGET")["QUART_HEAD_CNT"], "ARRAY");
    let (columns, rows, _) = open_relation(&mut conn, "JOB", 1000);
    let at = columns.iter().position(|column| column.name == "LANGUAGE_REQ").unwrap();
    let cells: Vec<&str> = rows.iter().map(|row| row[at].as_str()).collect();
    assert!(cells.iter().all(|cell| *cell == "NULL" || *cell == "[ARRAY]"), "{cells:?}");
    assert!(cells.contains(&"[ARRAY]") && cells.contains(&"NULL"), "{cells:?}");
    assert_eq!(cells.iter().filter(|cell| **cell == "[ARRAY]").count() as i64, cell(&mut conn, "SELECT COUNT(*) FROM JOB WHERE LANGUAGE_REQ IS NOT NULL").parse::<i64>().unwrap());
    let (columns, rows, _) = open_relation(&mut conn, "PROJ_DEPT_BUDGET", 1000);
    let at = columns.iter().position(|column| column.name == "QUART_HEAD_CNT").unwrap();
    assert!(rows.iter().all(|row| row[at] == "[ARRAY]" || row[at] == "NULL") && rows.iter().any(|row| row[at] == "[ARRAY]"));
    // An element of an array is read in a statement (the way to see what an array holds).
    assert_eq!(cell(&mut conn, "SELECT LANGUAGE_REQ[1] FROM JOB WHERE JOB_CODE = 'SRep' AND JOB_GRADE = 4 AND JOB_COUNTRY = 'England'").trim(), "English");
    assert_eq!(cell(&mut conn, "SELECT QUART_HEAD_CNT[1] FROM PROJ_DEPT_BUDGET WHERE FISCAL_YEAR = 1994 AND PROJ_ID = 'VBASE' AND DEPT_NO = '100'"), "1");

    // Dates, doubles and the odd characters of the sample.
    assert_eq!(types("SALES")["ORDER_DATE"], "TIMESTAMP");
    assert_eq!(cell(&mut conn, "SELECT ORDER_DATE FROM SALES WHERE PO_NUMBER = 'V91E0210'"), "1991-03-04T00:00:00");
    assert_eq!(cell(&mut conn, "SELECT DISCOUNT FROM SALES WHERE PO_NUMBER = 'V91E0210'"), "0.1");
    assert_eq!(cell(&mut conn, "SELECT TOTAL_VALUE FROM SALES WHERE PO_NUMBER = 'V91E0210'"), "5000.00");
    assert_eq!(cell(&mut conn, "SELECT AGED FROM SALES WHERE PO_NUMBER = 'V91E0210'"), "1.000000000");
    // The system tables open too: the catalog's blobs (BLR, sources) and the monitoring tables.
    for table in ["RDB$RELATIONS", "RDB$FIELDS", "RDB$PROCEDURES", "RDB$TRIGGERS", "RDB$FUNCTIONS", "RDB$DEPENDENCIES", "MON$DATABASE", "MON$ATTACHMENTS", "MON$STATEMENTS", "MON$TRANSACTIONS", "MON$CALL_STACK", "MON$IO_STATS", "MON$RECORD_STATS", "MON$CONTEXT_VARIABLES", "MON$MEMORY_USAGE", "RDB$CHARACTER_SETS", "RDB$COLLATIONS", "RDB$ROLES", "RDB$TYPES"] {
        let (columns, rows, _) = open_relation(&mut conn, table, 200);
        assert!(!columns.is_empty() && !rows.is_empty() || table.ends_with("CALL_STACK") || table.ends_with("CONTEXT_VARIABLES") || table == "RDB$ROLES" || table == "RDB$FUNCTIONS", "{table}");
    }
    // Every system table, to the last: the columns of each read in a page of one row, whatever their types.
    for node in list(&mut conn, &database, Some("system_table"), 0) {
        let (columns, _, _) = page_of(&mut conn, &format!("SELECT * FROM {}", quoted(&node.label)), 3).unwrap_or_else(|error| panic!("{}: {error:?}", node.label));
        assert!(columns.iter().all(|column| !column.data_type.starts_with("TYPE ")), "{}: {columns:?}", node.label);
    }
    eprintln!("Firebird {version}: every table, view and system table opened");
}

/// The message of a statement the server refused.
fn refusal(conn: &mut Conn<'_>, sql: &str) -> String {
    let (_, _, message) = rejected(conn.run(sql));
    message
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_EMPLOYEE_URI (the example database of Firebird)"]
fn the_procedures_of_the_example_run_with_their_arguments_and_say_what_the_server_says() {
    let ctx = load(&env_uri(EMPLOYEE_URI));
    let (mut conn, database) = connect(&ctx);
    let rows = |conn: &mut Conn<'_>, sql: &str| -> (Vec<String>, Vec<Vec<String>>) {
        let (columns, rows, _) = page_of(conn, sql, 1000).unwrap_or_else(|error| panic!("{sql}: {error:?}"));
        (columns.into_iter().map(|column| column.name).collect(), rows)
    };

    // The selectable procedures, with the arguments the sample is made for.
    let (names, budget) = rows(&mut conn, "SELECT * FROM DEPT_BUDGET('100')");
    assert_eq!((names, budget), (vec!["TOT".to_owned()], vec![vec!["7900000.00".to_owned()]]));
    let (names, totals) = rows(&mut conn, "SELECT * FROM SUB_TOT_BUDGET('100')");
    assert_eq!(names, ["TOT_BUDGET", "AVG_BUDGET", "MIN_BUDGET", "MAX_BUDGET"]);
    assert_eq!(totals, [["3800000.00", "760000.00", "500000.00", "1500000.00"]]);
    let (names, chart) = rows(&mut conn, "SELECT * FROM ORG_CHART");
    assert_eq!(names, ["HEAD_DEPT", "DEPARTMENT", "MNGR_NAME", "TITLE", "EMP_CNT"]);
    assert_eq!(chart.len(), 22);
    assert_eq!(chart[0][0], "NULL", "the head of the company has no head department");
    assert!(chart[0][1].starts_with("Corporate Headquarters") && chart[0][2].starts_with("Bender, Oliver H."), "{:?}", chart[0]);
    let (_, projects) = rows(&mut conn, "SELECT * FROM GET_EMP_PROJ(4)");
    assert_eq!(projects.iter().map(|row| row[0].trim()).collect::<Vec<_>>(), ["VBASE", "MAPDB"]);
    let (names, label) = rows(&mut conn, "SELECT * FROM MAIL_LABEL(1001)");
    assert_eq!(names.len(), 6);
    assert!(label[0][0].starts_with("Signature Design") && label[0][1].starts_with("Dale J. Little"), "{label:?}");
    let (names, languages) = rows(&mut conn, "SELECT * FROM SHOW_LANGS('SRep', 4, 'England')");
    assert_eq!(names, ["LANGUAGES"]);
    assert_eq!(languages.iter().map(|row| row[0].trim()).collect::<Vec<_>>(), ["English", "German", "French", "", ""], "the five names of the array");
    let (_, all) = rows(&mut conn, "SELECT * FROM ALL_LANGS");
    assert_eq!(all.len().to_string(), ok(conn.scalar("SELECT COUNT(*) FROM ALL_LANGS")));
    assert!(all.len() > 100);
    // The same, by the `EXECUTE PROCEDURE` the editor also sends: a selectable procedure gives its first row.
    let (_, executed) = rows(&mut conn, "EXECUTE PROCEDURE DEPT_BUDGET '100'");
    assert_eq!(executed, [["7900000.00"]]);
    // A procedure in a join and with a filter on its output.
    let (_, joined) = rows(&mut conn, "SELECT d.DEPARTMENT, b.TOT FROM DEPARTMENT d, DEPT_BUDGET(d.DEPT_NO) b WHERE d.HEAD_DEPT = '000' ORDER BY d.DEPT_NO");
    // (DEPT_BUDGET suspends twice for a department with no sub-departments: that is the example's own logic.)
    assert_eq!(joined.len(), 4, "{joined:?}");
    assert_eq!(joined[0], ["Sales and Marketing", "7900000.00"]);

    // The procedures that do something run in a transaction that is rolled back: the example stays as it was.
    let count = |conn: &mut Conn<'_>, table: &str| ok(conn.scalar(&format!("SELECT COUNT(*) FROM {table}")));
    let (projects, employees, history) = (count(&mut conn, "EMPLOYEE_PROJECT"), count(&mut conn, "EMPLOYEE"), count(&mut conn, "SALARY_HISTORY"));
    ok(conn.exec("SET TRANSACTION"));
    // An employee on no project, and a project: the procedure adds the pair.
    let pair = ok(conn.rows("SELECT FIRST 1 e.EMP_NO, p.PROJ_ID FROM EMPLOYEE e, PROJECT p WHERE NOT EXISTS (SELECT 1 FROM EMPLOYEE_PROJECT x WHERE x.EMP_NO = e.EMP_NO AND x.PROJ_ID = p.PROJ_ID) ORDER BY 1, 2")).remove(0);
    let call = format!("EXECUTE PROCEDURE ADD_EMP_PROJ({}, '{}')", pair[0], pair[1]);
    ok(conn.exec(&call));
    assert_eq!(count(&mut conn, "EMPLOYEE_PROJECT"), (projects.parse::<i64>().unwrap() + 1).to_string());
    // A second time the key is taken: the server's own refusal, with the key and the procedure's line.
    let message = refusal(&mut conn, &call);
    assert!(message.contains("violation of PRIMARY or UNIQUE KEY constraint") && message.contains("At procedure 'ADD_EMP_PROJ'"), "{message}");
    // An employee that does not exist: the procedure turns the refusal into the exception of the example.
    assert!(refusal(&mut conn, &format!("EXECUTE PROCEDURE ADD_EMP_PROJ(9999, '{}')", pair[1])).contains("Invalid employee number or project id."));
    ok(conn.exec("EXECUTE PROCEDURE DELETE_EMPLOYEE(2)"));
    assert_eq!(count(&mut conn, "EMPLOYEE"), (employees.parse::<i64>().unwrap() - 1).to_string());
    // An employee with sales is not deleted: the exception of the example, in the server's words.
    let message = refusal(&mut conn, "EXECUTE PROCEDURE DELETE_EMPLOYEE(11)");
    assert!(message.contains("Reassign the sales records before deleting this employee."), "{message}");
    assert!(message.contains("REASSIGN_SALES") || message.contains("exception"), "{message}");
    let message = refusal(&mut conn, "EXECUTE PROCEDURE SHIP_ORDER('V91E0210')");
    assert!(message.contains("Order status is \"shipped.\""), "{message}");
    let message = refusal(&mut conn, "EXECUTE PROCEDURE SHIP_ORDER('V9336100')");
    assert!(message.contains("This customer is on hold."), "{message}");
    // The trigger of the table: a raise in the salary writes a history row, in the same transaction.
    let before: i64 = count(&mut conn, "SALARY_HISTORY").parse().unwrap();
    ok(conn.exec("UPDATE EMPLOYEE SET SALARY = SALARY * 1.1 WHERE EMP_NO = 4"));
    assert_eq!(count(&mut conn, "SALARY_HISTORY"), (before + 1).to_string());
    ok(conn.exec("ROLLBACK"));
    assert_eq!(
        [count(&mut conn, "EMPLOYEE_PROJECT"), count(&mut conn, "EMPLOYEE"), count(&mut conn, "SALARY_HISTORY")],
        [projects, employees, history.clone()],
        "nothing of it stayed"
    );
    // The statement a client writes for a procedure is the one the navigator's node names.
    for node in list(&mut conn, &database, Some("procedure"), 0) {
        let described = conn.describe(&node.payload).unwrap();
        assert!(described["source"].as_str().unwrap().contains(&node.label));
    }

    // Explain: the plan of a join, of a view, of a procedure and of an aggregate, read without running them.
    let version = major(&mut conn);
    for (sql, tables, index) in [
        ("SELECT e.FULL_NAME, d.DEPARTMENT FROM EMPLOYEE e JOIN DEPARTMENT d ON d.DEPT_NO = e.DEPT_NO WHERE e.EMP_NO = 2", &["EMPLOYEE", "DEPARTMENT"][..], true),
        (
            "SELECT c.CUSTOMER, e.LAST_NAME, s.TOTAL_VALUE FROM SALES s JOIN CUSTOMER c ON c.CUST_NO = s.CUST_NO JOIN EMPLOYEE e ON e.EMP_NO = s.SALES_REP \
             WHERE s.ORDER_STATUS = 'open' ORDER BY s.TOTAL_VALUE DESC",
            &["SALES", "CUSTOMER", "EMPLOYEE"][..],
            true,
        ),
        ("SELECT * FROM PHONE_LIST WHERE EMP_NO = 5", &["EMPLOYEE", "DEPARTMENT"][..], true),
        ("SELECT DEPT_NO, COUNT(*), MAX(SALARY) FROM EMPLOYEE GROUP BY DEPT_NO HAVING COUNT(*) > 2", &["EMPLOYEE"][..], false),
        ("SELECT * FROM DEPT_BUDGET('100')", &["DEPT_BUDGET"][..], false),
    ] {
        let plan = conn.describe(&json!({"database": database, "kind": "plan", "sql": sql})).unwrap_or_else(|error| panic!("{sql}: {error:?}"));
        let legacy = plan["legacy"].as_str().unwrap_or_else(|| panic!("a legacy plan of {sql}: {plan}"));
        assert!(legacy.starts_with("PLAN "), "{sql}: {legacy}");
        assert_eq!(plan["truncated"], false);
        // The legacy plan names the aliases of the statement; the explained one the tables, too.
        if index {
            assert!(legacy.contains("INDEX"), "{sql}: {legacy}");
        }
        let explained = plan["explained"].as_str().unwrap_or_else(|| panic!("an explained plan on Firebird {version}: {plan}"));
        assert!(explained.starts_with("Select Expression"), "{sql}: {explained}");
        for table in tables {
            assert!(explained.contains(&format!("\"{table}\"")) || explained.contains(table), "{table} in {explained}");
        }
    }
    // Explaining nothing was run: a statement that writes has a plan, and the table is as it was.
    let plan = conn.describe(&json!({"database": database, "kind": "plan", "sql": "DELETE FROM SALARY_HISTORY WHERE EMP_NO = 4"})).unwrap();
    assert!(plan["legacy"].is_string());
    assert_eq!(count(&mut conn, "SALARY_HISTORY"), history);
}

/// What the example holds, to see that a test left it as it was: the rows of every table, and sums over
/// the columns the edits touch.
fn fingerprint(conn: &mut Conn<'_>) -> Vec<String> {
    let mut prints: Vec<String> = TABLES.iter().map(|(table, _)| format!("{table}: {}", ok(conn.scalar(&format!("SELECT COUNT(*) FROM {table}"))))).collect();
    for sql in [
        "SELECT SUM(SALARY) || ' ' || COUNT(PHONE_EXT) || ' ' || MAX(PHONE_EXT) FROM EMPLOYEE",
        "SELECT MAX(CHAR_LENGTH(PROJ_DESC)) || ' ' || MIN(CHAR_LENGTH(PROJ_DESC)) FROM PROJECT",
        "SELECT MAX(JOB_TITLE) || ' ' || SUM(MAX_SALARY) FROM JOB",
        "SELECT SUM(BUDGET) FROM DEPARTMENT",
        "SELECT COUNT(*) FROM RDB$PROCEDURES",
    ] {
        prints.push(ok(conn.scalar(sql)));
    }
    prints
}

/// A statement of the example's own that fails: its message, the code of the rejection.
fn change(conn: &mut Conn<'_>, table: &str, kind: &str, payload: Value) -> (String, String) {
    let (code, _, message) = rejected(mutate(conn, table, kind, payload));
    (code, message)
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_EMPLOYEE_URI (the example database of Firebird)"]
fn edits_of_the_example_work_in_a_transaction_that_is_rolled_back_and_leave_it_as_it_was() {
    let ctx = load(&env_uri(EMPLOYEE_URI));
    let (mut conn, _) = connect(&ctx);
    let before = fingerprint(&mut conn);
    let value = |conn: &mut Conn<'_>, sql: &str| ok(conn.scalar(sql));
    ok(conn.exec("SET TRANSACTION"));

    // A row of a table with a key of one column: a phone extension, and a salary (a domain with a check; the
    // trigger of the table writes the history row).
    let history: i64 = value(&mut conn, "SELECT COUNT(*) FROM SALARY_HISTORY").parse().unwrap();
    let result = mutate(&mut conn, "EMPLOYEE", "update", json!({"op": "update", "key": {"EMP_NO": 2}, "values": {"PHONE_EXT": "9999", "SALARY": "105901.00"}})).unwrap();
    assert_eq!(result.affected_rows, 1);
    assert_eq!(value(&mut conn, "SELECT PHONE_EXT || ' ' || SALARY FROM EMPLOYEE WHERE EMP_NO = 2"), "9999 105901.00");
    assert_eq!(value(&mut conn, "SELECT COUNT(*) FROM SALARY_HISTORY").parse::<i64>().unwrap(), history + 1, "the trigger ran");
    // Key and values by the lower-case names a user types, and a CHAR(3) key (a domain).
    assert_eq!(mutate(&mut conn, "department", "update", json!({"op": "update", "key": {"dept_no": "000"}, "values": {"location": "Moon"}})).unwrap().affected_rows, 1);
    assert_eq!(value(&mut conn, "SELECT LOCATION FROM DEPARTMENT WHERE DEPT_NO = '000'"), "Moon");
    // A key of three columns (a char, a smallint, a varchar).
    let key = json!({"JOB_CODE": "CEO", "JOB_GRADE": 1, "JOB_COUNTRY": "USA"});
    assert_eq!(mutate(&mut conn, "JOB", "update", json!({"op": "update", "key": key, "values": {"JOB_TITLE": "Chief Executive"}})).unwrap().affected_rows, 1);
    assert_eq!(value(&mut conn, "SELECT JOB_TITLE FROM JOB WHERE JOB_CODE = 'CEO' AND JOB_GRADE = 1 AND JOB_COUNTRY = 'USA'"), "Chief Executive");
    // A text blob, with quotes and characters of every width.
    let text = "It's a \"new\" description: \u{e9}\u{20ac} \u{65e5}\u{672c}\n second line";
    assert_eq!(mutate(&mut conn, "PROJECT", "update", json!({"op": "update", "key": {"PROJ_ID": "VBASE"}, "values": {"PROJ_DESC": text}})).unwrap().affected_rows, 1);
    // The example's database is not UTF-8 (`CHARACTER SET NONE`): the text goes in as the connection's
    // character set and comes back the same.
    assert_eq!(value(&mut conn, "SELECT PROJ_DESC FROM PROJECT WHERE PROJ_ID = 'VBASE'"), text);
    // An insert and a delete in one batch, the key the caller gave, and a row the trigger numbers.
    let result = mutate(
        &mut conn,
        "COUNTRY",
        "batch",
        json!({"report_inserted_keys": true, "changes": [
            {"op": "insert", "values": {"COUNTRY": "Testland", "CURRENCY": "TLD"}},
            {"op": "insert", "values": {"COUNTRY": "Otherland", "CURRENCY": null}},
        ]}),
    );
    assert_eq!(code_of(&result), "mutation.failed", "CURRENCY is NOT NULL: {result:?}");
    let result = mutate(
        &mut conn,
        "COUNTRY",
        "batch",
        json!({"report_inserted_keys": true, "changes": [
            {"op": "insert", "values": {"COUNTRY": "Testland", "CURRENCY": "TLD"}},
            {"op": "insert", "values": {"COUNTRY": "Otherland", "CURRENCY": "OTH"}},
            {"op": "update", "key": {"COUNTRY": "Testland"}, "values": {"CURRENCY": "TST"}},
            {"op": "delete", "key": {"COUNTRY": "Otherland"}},
        ]}),
    )
    .unwrap();
    assert_eq!(result.affected_rows, 4);
    assert!(result.inserted_keys.iter().all(|key| key.is_empty()), "the caller gave the keys: {:?}", result.inserted_keys);
    assert_eq!(value(&mut conn, "SELECT COUNT(*) || ' ' || MAX(CURRENCY) FROM COUNTRY WHERE COUNTRY IN ('Testland', 'Otherland')"), "1 TST");
    let result = mutate(
        &mut conn,
        "CUSTOMER",
        "batch",
        json!({"report_inserted_keys": true, "changes": [{"op": "insert", "values": {"CUSTOMER": "Test & Co", "COUNTRY": "Testland"}}]}),
    )
    .unwrap();
    assert!(result.inserted_keys[0]["CUST_NO"].as_str().is_some_and(|number| number.parse::<i64>().is_ok()), "the key the trigger gave: {:?}", result.inserted_keys);
    // Rows that are not there, keys of the wrong shape, and what the server refuses: each with its reason, and
    // the transaction goes on.
    assert_eq!(change(&mut conn, "EMPLOYEE", "update", json!({"op": "update", "key": {"EMP_NO": 31337}, "values": {"PHONE_EXT": "1"}})).0, "mutation.no_rows_affected");
    assert_eq!(change(&mut conn, "EMPLOYEE", "update", json!({"op": "update", "key": {"NO_SUCH": 1}, "values": {"PHONE_EXT": "1"}})).0, "mutation.bad_request");
    assert_eq!(change(&mut conn, "EMPLOYEE", "update", json!({"op": "update", "key": {"EMP_NO": "x; DROP TABLE EMPLOYEE"}, "values": {"PHONE_EXT": "1"}})).0, "mutation.invalid_value");
    let (_, message) = change(&mut conn, "EMPLOYEE", "update", json!({"op": "update", "key": {"EMP_NO": 2}, "values": {"JOB_GRADE": 99}}));
    assert!(message.contains("validation error for column") && message.contains("JOB_GRADE"), "the domain's check: {message}");
    let (_, message) = change(&mut conn, "EMPLOYEE", "update", json!({"op": "update", "key": {"EMP_NO": 2}, "values": {"SALARY": "9999999.00"}}));
    assert!(message.contains("Operation violated CHECK constraint INTEG_30") || message.contains("CHECK constraint"), "the table's check: {message}");
    let (_, message) = change(&mut conn, "DEPARTMENT", "delete", json!({"op": "delete", "key": {"DEPT_NO": "000"}}));
    assert!(message.contains("FOREIGN KEY constraint") && message.contains("DEPARTMENT"), "a row that is pointed at: {message}");
    let (_, message) = change(&mut conn, "EMPLOYEE", "delete", json!({"op": "delete", "key": {"EMP_NO": 11}}));
    assert!(message.contains("FOREIGN KEY constraint"), "{message}");
    let (_, message) = change(&mut conn, "DEPARTMENT", "insert", json!({"op": "insert", "values": {"DEPT_NO": "000", "DEPARTMENT": "Another one"}}));
    assert!(message.contains("PRIMARY or UNIQUE KEY constraint") && message.contains("DEPT_NO"), "{message}");
    let (_, message) = change(&mut conn, "SALES", "update", json!({"op": "update", "key": {"PO_NUMBER": "V9320630"}, "values": {"ORDER_STATUS": "lost"}}));
    assert!(message.contains("CHECK constraint"), "{message}");
    // A computed column and an array cannot be written; the reason is said.
    // (Firebird 3 answers a write to one with `attempted update of read-only column @1`, naming no column.)
    let (code, message) = change(&mut conn, "EMPLOYEE", "update", json!({"op": "update", "key": {"EMP_NO": 2}, "values": {"FULL_NAME": "X"}}));
    assert_eq!(code, "mutation.value_not_editable", "{message}");
    assert!(message.contains("`FULL_NAME` is computed"), "{message}");
    let (code, message) = change(&mut conn, "JOB", "update", json!({"op": "update", "key": key, "values": {"LANGUAGE_REQ": ["English"]}}));
    assert_eq!(code, "mutation.value_not_editable", "{message}");
    assert!(message.contains("LANGUAGE_REQ"), "{message}");
    // The edits so far stand in the user's transaction.
    assert_eq!(value(&mut conn, "SELECT PHONE_EXT FROM EMPLOYEE WHERE EMP_NO = 2"), "9999");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(fingerprint(&mut conn), before, "the example is as it was");
    assert_eq!(value(&mut conn, "SELECT COUNT(*) FROM COUNTRY WHERE COUNTRY = 'Testland'"), "0");
}

/// A table of the example's database with a trigger that raises one of the example's exceptions; both are
/// dropped when the guard goes (a unique name, so a test never meets another's).
struct RaisingTable<'a> {
    ctx: &'a Ctx<'a>,
    name: String,
}

impl<'a> RaisingTable<'a> {
    fn new(ctx: &'a Ctx<'a>) -> Self {
        let name = format!("TX_T_{}", ctx.unique().to_uppercase());
        let mut conn = ok(ctx.connect());
        ok(conn.exec(&format!("CREATE TABLE {name} (ID INTEGER NOT NULL PRIMARY KEY, V VARCHAR(20))")));
        // The exception as the example declares it, and the same with a message of the trigger's own.
        ok(conn.exec(&format!(
            "CREATE TRIGGER {name}_BI FOR {name} ACTIVE BEFORE INSERT POSITION 0 AS BEGIN \
             IF (NEW.V = 'held') THEN EXCEPTION CUSTOMER_ON_HOLD; \
             IF (NEW.V = 'custom') THEN EXCEPTION CUSTOMER_ON_HOLD 'the trigger says no to ' || NEW.ID; END"
        )));
        ok(conn.exec(&format!(
            "CREATE TRIGGER {name}_BU FOR {name} ACTIVE BEFORE UPDATE POSITION 0 AS BEGIN \
             IF (NEW.V = 'bad') THEN EXCEPTION REASSIGN_SALES; END"
        )));
        ok(conn.exec(&format!(
            "CREATE TRIGGER {name}_BD FOR {name} ACTIVE BEFORE DELETE POSITION 0 AS BEGIN \
             IF (OLD.V = 'keep') THEN EXCEPTION ORDER_ALREADY_SHIPPED; END"
        )));
        Self { ctx, name }
    }
}

impl Drop for RaisingTable<'_> {
    fn drop(&mut self) {
        if let Ok(mut conn) = self.ctx.connect() {
            let _ = conn.exec(&format!("DROP TABLE {}", self.name));
        }
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_FIREBIRD_EMPLOYEE_URI (the example database of Firebird)"]
fn an_edit_that_a_trigger_refuses_shows_the_message_of_the_exception() {
    let ctx = load(&env_uri(EMPLOYEE_URI));
    let table = RaisingTable::new(&ctx);
    let t = table.name.as_str();
    let mut conn = ok(ctx.connect());
    let rows = |conn: &mut Conn<'_>| ok(conn.scalar(&format!("SELECT COUNT(*) FROM {t}")));
    // Rows that go in.
    assert_eq!(
        mutate(&mut conn, t, "batch", json!({"changes": [{"op": "insert", "values": {"ID": 1, "V": "fine"}}, {"op": "insert", "values": {"ID": 2, "V": "keep"}}]})).unwrap().affected_rows,
        2
    );
    // An insert the trigger refuses with the exception's own message; a batch with it is undone whole.
    let (code, message) = change(&mut conn, t, "insert", json!({"op": "insert", "values": {"ID": 3, "V": "held"}}));
    assert_eq!(code, "mutation.failed");
    assert!(message.contains("This customer is on hold."), "{message}");
    assert!(message.contains("CUSTOMER_ON_HOLD") && message.contains(&format!("At trigger '{t}_BI'")), "the exception and the trigger are named: {message}");
    let (_, message) = change(&mut conn, t, "insert", json!({"op": "insert", "values": {"ID": 4, "V": "custom"}}));
    assert!(message.contains("the trigger says no to 4"), "the message the trigger gave: {message}");
    let (_, message) = change(&mut conn, t, "batch", json!({"changes": [{"op": "insert", "values": {"ID": 5, "V": "fine"}}, {"op": "insert", "values": {"ID": 6, "V": "held"}}]}));
    assert!(message.contains("This customer is on hold."), "{message}");
    assert_eq!(rows(&mut conn), "2", "the batch left nothing");
    // An update and a delete the triggers refuse.
    let (_, message) = change(&mut conn, t, "update", json!({"op": "update", "key": {"ID": 1}, "values": {"V": "bad"}}));
    assert!(message.contains("Reassign the sales records before deleting this employee."), "{message}");
    assert_eq!(ok(conn.scalar(&format!("SELECT V FROM {t} WHERE ID = 1"))), "fine");
    let (_, message) = change(&mut conn, t, "delete", json!({"op": "delete", "key": {"ID": 2}}));
    assert!(message.contains("Order status is \"shipped.\""), "{message}");
    assert_eq!(rows(&mut conn), "2");
    // The same inside the user's own transaction: the refused change is undone, the earlier one stays.
    ok(conn.exec("SET TRANSACTION"));
    assert_eq!(mutate(&mut conn, t, "update", json!({"op": "update", "key": {"ID": 1}, "values": {"V": "mine"}})).unwrap().affected_rows, 1);
    let (_, message) = change(&mut conn, t, "update", json!({"op": "update", "key": {"ID": 1}, "values": {"V": "bad"}}));
    assert!(message.contains("Reassign the sales records"), "{message}");
    assert_eq!(ok(conn.scalar(&format!("SELECT V FROM {t} WHERE ID = 1"))), "mine", "the refused change is gone, the user's own stays");
    ok(conn.exec("ROLLBACK"));
    assert_eq!(ok(conn.scalar(&format!("SELECT V FROM {t} WHERE ID = 1"))), "fine");
    // A statement run by hand says the same.
    let message = refusal(&mut conn, &format!("INSERT INTO {t} VALUES (9, 'held')"));
    assert!(message.contains("This customer is on hold."), "{message}");
}

fn code_of<T: std::fmt::Debug>(result: &Result<T, engine_driver_host::LoaderError>) -> String {
    match result {
        Err(engine_driver_host::LoaderError::DriverRejected { code, .. }) => code.clone(),
        other => format!("{other:?}"),
    }
}
