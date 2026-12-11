//! What the live tests of the sample database (`live_employee.rs`) and of a plain user (`live_user.rs`) share.
//! `live.rs` has its own copies of the small helpers: it predates this module.

#![allow(dead_code)]

use engine_driver_api::{NavigatorNode, PageColumn};
use engine_driver_conformance::build_release_dylib;
use engine_driver_conformance::fixtures::FirebirdFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use serde_json::{json, Value};
use std::path::Path;

/// The URI the environment variable `name` holds.
pub fn env_uri(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name} (see the header of tests/live.rs)"))
}

/// The driver, loaded for a database these tests must not change: the fixture's own setup (its `cf_seq`
/// procedure) is not made there, and a user that may not create objects does not have to.
pub fn load(uri: &str) -> Ctx<'static> {
    let dylib = build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_firebird", &[])
        .expect("build the driver");
    Ctx::load_bare(&dylib, uri, &FirebirdFixture).expect("load the driver")
}

pub fn ok<T>(result: Result<T, Failure>) -> T {
    match result {
        Ok(value) => value,
        Err(Failure::Fail(message) | Failure::Skip(message)) => panic!("{message}"),
    }
}

/// The code, the retryable flag and the message of a rejection.
pub fn rejected<T: std::fmt::Debug>(result: Result<T, engine_driver_host::LoaderError>) -> (String, bool, String) {
    match result {
        Err(engine_driver_host::LoaderError::DriverRejected { code, message, retryable }) => (code, retryable, message),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

/// The server's major version.
pub fn major(conn: &mut Conn<'_>) -> u32 {
    ok(conn.scalar("SELECT RDB$GET_CONTEXT('SYSTEM', 'ENGINE_VERSION') FROM RDB$DATABASE"))
        .split('.')
        .next()
        .and_then(|major| major.parse().ok())
        .expect("a version")
}

/// What the navigator calls the database of the connection.
pub fn database_of(conn: &mut Conn<'_>) -> String {
    use engine_driver_conformance::SqlFixture;
    ok(conn.scalar(&FirebirdFixture.current_database_query())).trim().to_owned()
}

/// Every node of one kind (`None`: tables and views), page after page of `limit` nodes.
pub fn list(conn: &mut Conn<'_>, database: &str, kind: Option<&str>, limit: u64) -> Vec<NavigatorNode> {
    let mut payload = json!({ "database": database });
    if let Some(kind) = kind {
        payload["kind"] = json!(kind);
    }
    let mut nodes = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = conn
            .nav(&json!({"parent": null, "database": database, "payload": payload, "cursor": cursor, "limit": limit}))
            .unwrap_or_else(|error| panic!("listing {kind:?}: {error:?}"));
        nodes.extend(page.nodes);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return nodes,
        }
    }
}

pub fn labels(nodes: &[NavigatorNode]) -> Vec<&str> {
    nodes.iter().map(|node| node.label.as_str()).collect()
}

/// The columns of the table or view `object`, through its node.
pub fn columns_of(conn: &mut Conn<'_>, database: &str, object: &str) -> Vec<NavigatorNode> {
    conn.nav(&json!({"parent": null, "database": database, "payload": {"database": database, "object": object}, "cursor": null, "limit": 0}))
        .unwrap_or_else(|error| panic!("the columns of {object}: {error:?}"))
        .nodes
}

/// A page as the tests read it: its columns, the text of its cells by row, and whether more rows follow.
pub type Page = (Vec<PageColumn>, Vec<Vec<String>>, bool);

/// The text of every cell of `sql`'s first page of `limit` rows.
pub fn page_of(conn: &mut Conn<'_>, sql: &str, limit: u64) -> Result<Page, engine_driver_host::LoaderError> {
    let page = conn.open_page(sql, 0, limit, false)?;
    let width = page.columns.len() as u64;
    let mut rows = vec![vec![String::new(); page.columns.len()]; page.row_count as usize];
    if page.row_count > 0 && width > 0 {
        let batch = conn.session.render_cell_batch(page.page_id, 0, page.row_count, 0, width).expect("render the page");
        assert_eq!(batch.cell_count(), page.row_count * width, "every cell of `{sql}` renders");
        for index in 0..batch.cell_count() {
            if let Some(cell) = batch.cell(index) {
                rows[cell.row as usize][cell.column as usize] = cell.text;
            }
        }
    }
    let _ = conn.session.release_page(page.page_id);
    Ok((page.columns, rows, page.flags.truncated))
}

/// A mutation on `table`, the way the app sends one.
pub fn mutate(
    conn: &mut Conn<'_>,
    table: &str,
    kind: &str,
    payload: Value,
) -> Result<engine_driver_api::MutationResult, engine_driver_host::LoaderError> {
    let operation = conn.session.begin_operation().unwrap();
    conn.session.mutate(&engine_driver_api::MutationRequest {
        operation_id: operation.id(),
        kind: kind.into(),
        database: None,
        object: Some(table.to_owned()),
        identity: Value::Null,
        payload,
    })
}

/// The statement as a name of the catalog needs it: quoted.
pub fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
