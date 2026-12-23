//! Amazon DynamoDB on the shared driver kit (ABI v2), over its JSON API (no AWS SDK).
//!
//! * Transport: `ureq` + rustls, every request signed with Signature Version 4 (`sign`, `http`).
//! * Connection: `dynamodb://ACCESS_KEY_ID:SECRET@region`, a profile of the AWS files, or the AWS
//!   environment variables; `?endpoint=` for DynamoDB Local or a VPC endpoint (`config`).
//! * Query: a table tab's `SELECT` is a `Query` or a `Scan` with expressions (`plan`); other PartiQL
//!   goes to `ExecuteStatement`; `SHOW TABLES`, `DESCRIBE` and `DROP TABLE` are the table commands
//!   (`engine_driver_kit::partiql`, `query`). Reads are paged by key and bounded per call.
//! * Names: there is no schema. The navigator's one `database` is the region, the tables are its
//!   tables, the columns are the keys and what a sample of items holds (`navigator`, `describe`).
//! * Values: DynamoDB's types (`value`); numbers are exact text; a missing attribute is told from a
//!   `NULL` one (`page`).
//! * Mutations: items by their whole key, conditional on what the host loaded and on a fresh read,
//!   several of them in one transaction (`mutation`).
//! * Cancel: ends the wait here at once; DynamoDB has nothing to cancel on the server.

mod config;
mod describe;
mod http;
mod mutation;
mod navigator;
mod page;
mod plan;
mod query;
mod schema;
mod sign;
mod value;

use config::Config;
use engine_driver_kit::api::{
    Capability, DriverCapabilities, MutationRequest, NavigatorPage, NavigatorRequest, QueryRequest, RowFields,
    SqlDialectInfo,
};
use engine_driver_kit::partiql as statement;
use engine_driver_kit::{
    default_inspect_row, BackendError, ConnectRequest, DriverBackend, MutationOutcome, OperationGuard, Page, QueryOutput,
};
use http::{Area, Client, Retry};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};
use value::Item;

const DRIVER: &str = "dynamodb";
/// How long a call waits for the connection while another call still holds it.
const GATE_WAIT: Duration = Duration::from_secs(30);

/// What a page remembers for `inspect_row`.
pub struct PageData {
    /// The key attributes of the table the rows are whole items of; empty when they are not, and
    /// then nothing can be edited.
    keys: Vec<String>,
    names: Vec<String>,
    items: Vec<Item>,
}

/// What one connection keeps between calls: where the pages of its statements start.
#[derive(Default)]
pub(crate) struct State {
    pub readings: Vec<query::Reading>,
}

/// One kit connection.
pub struct Connection {
    pub(crate) client: Client,
    /// Held for the whole of a query or a mutation, so those of one connection never interleave.
    gate: Mutex<()>,
    state: Mutex<State>,
    closed: AtomicBool,
}

impl Connection {
    fn new(client: Client) -> Self {
        Self { client, gate: Mutex::new(()), state: Mutex::default(), closed: AtomicBool::new(false) }
    }

    /// What ends a catalog call early: they have no operation to cancel, only the connection to close.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Calls fail with `<area>.not_connected` after a disconnect.
    pub(crate) fn check_open(&self, area: Area) -> Result<(), BackendError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(area.error("not_connected", "connection closed"));
        }
        Ok(())
    }

    /// The connection, exclusively, for one operation; `<area>.busy` after [`GATE_WAIT`].
    pub(crate) fn lock(&self, area: Area) -> Result<MutexGuard<'_, ()>, BackendError> {
        self.lock_within(area, GATE_WAIT)
    }

    fn lock_within(&self, area: Area, wait: Duration) -> Result<MutexGuard<'_, ()>, BackendError> {
        let deadline = Instant::now() + wait;
        let mut pause = Duration::from_millis(1);
        loop {
            match self.gate.try_lock() {
                Ok(guard) => return Ok(guard),
                // The gate guards no data of its own.
                Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(area
                        .error("busy", "the connection is busy with another statement that has not finished; try again")
                        .retryable())
                }
            }
        }
    }

    /// Never held across a request.
    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The capabilities the driver advertises: exactly what it implements.
fn capabilities() -> DriverCapabilities {
    let mut capabilities = DriverCapabilities::new(
        DRIVER,
        "DynamoDB",
        [
            Capability::Navigator,
            Capability::QuerySql,
            Capability::QueryArrowCData,
            Capability::OperationCancel,
            Capability::MutationInsert,
            Capability::MutationUpdate,
            Capability::MutationDelete,
            Capability::MutationBatch,
            Capability::MetadataTableProperties,
            Capability::QueryReadOnly,
        ]
        .map(|capability| capability.as_str().to_owned())
        .into(),
    );
    capabilities.uri_schemes = vec![DRIVER.into()];
    capabilities.editors = vec!["sql".into()];
    capabilities.navigator_kinds = navigator::NAVIGATOR_KINDS.map(String::from).into();
    capabilities.sql_dialect = Some(SqlDialectInfo {
        identifier_quote: "\"".into(),
        string_literal_quote: "'".into(),
        supports_schemas: false,
        database_qualified_names: false,
        like_requires_text_cast: false,
        string_backslash_escapes: false,
        double_quote_identifiers: true,
        bracket_identifiers: false,
    });
    capabilities
}

/// The DynamoDB backend.
struct DynamoDb;

impl DriverBackend for DynamoDb {
    type Connection = Connection;
    type PageContext = Option<PageData>;
    /// A cancel is what the kit records: the waiting request looks at it.
    type Canceller = ();

    fn capabilities() -> DriverCapabilities {
        capabilities()
    }

    fn connect(request: &ConnectRequest) -> Result<Connection, BackendError> {
        let client = Client::new(Config::parse(&request.uri)?);
        // Asks the server, so that a wrong key or address fails the connect.
        match client.call("ListTables", &serde_json::json!({"Limit": 1}), Retry::Read, &|| false) {
            Ok(_) => {}
            // The signature was accepted: an account may use its tables without listing them all.
            Err(error) if error.code() == "AccessDeniedException" => {}
            Err(error) => return Err(BackendError::with_code("connect.failed", error.to_string())),
        }
        Ok(Connection::new(client))
    }

    fn shutdown() {
        http::join_workers();
    }

    fn disconnect(connection: &Connection) {
        connection.closed.store(true, Ordering::Release);
    }

    fn list_nav_nodes(connection: &Connection, request: &NavigatorRequest) -> Result<NavigatorPage, BackendError> {
        navigator::list_nav_nodes(connection, request)
    }

    fn open_query(
        connection: &Connection,
        request: &QueryRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<QueryOutput<Option<PageData>>, BackendError> {
        query::open_query(connection, request, operation)
    }

    fn canceller(_connection: &Connection) -> Result<(), BackendError> {
        Ok(())
    }

    /// A row of a table knows its item: its identity is the key, and what JSON text can write back
    /// (and is no key) can be edited, an attribute it does not have too.
    fn inspect_row(page: &Page<Option<PageData>>, row: usize) -> Result<RowFields, BackendError> {
        let mut fields = default_inspect_row::<Self>(page, row);
        let Some(data) = &page.context else {
            return Ok(fields);
        };
        let Some(item) = data.items.get(row) else {
            return Ok(fields);
        };
        let mut identity = serde_json::Map::new();
        for (field, name) in fields.fields.iter_mut().zip(&data.names) {
            let attribute = item.get(name);
            let key = data.keys.contains(name);
            // Binary as `0x` + hex, the form an edit takes back; a missing attribute shows nothing.
            field.value = attribute
                .and_then(value::text)
                .map_or(serde_json::Value::Null, |text| serde_json::Value::String(text.into_owned()));
            field.display_text = match (field.value.as_str(), attribute) {
                (Some(text), _) => text.to_owned(),
                (None, Some(_)) => "NULL".to_owned(),
                (None, None) => String::new(),
            };
            field.editable = !data.keys.is_empty() && !key && !attribute.is_some_and(value::nests_typed);
            if key {
                identity.insert(name.clone(), field.value.clone());
            }
        }
        fields.mutation_identity = serde_json::Value::Object(identity);
        Ok(fields)
    }

    fn mutate(
        connection: &Connection,
        request: &MutationRequest,
        operation: &mut OperationGuard<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        mutation::mutate(connection, request, operation)
    }

    fn describe_object(connection: &Connection, request: &serde_json::Value) -> Result<serde_json::Value, BackendError> {
        describe::describe_object(connection, request)
    }
}

engine_driver_kit::export_driver!(DynamoDb; cancel_operation, mutate, describe_object);

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::ExportedSymbols;

    #[test]
    fn waiting_for_a_busy_connection_gives_up_instead_of_blocking_forever() {
        let connection = Connection::new(Client::new(http::test_server::config("127.0.0.1:9")));
        let holder = connection.lock(Area::Query).expect("lock");
        let error = connection.lock_within(Area::Mutation, Duration::from_millis(100)).expect_err("busy");
        assert_eq!(error.code.as_deref(), Some("mutation.busy"));
        assert!(error.retryable);
        drop(holder);
        assert!(connection.lock_within(Area::Query, Duration::from_millis(100)).is_ok());
    }

    #[test]
    fn a_disconnect_ends_a_listing_the_server_does_not_answer() {
        let (address, server) = http::test_server::serve(vec![(0, String::new())]);
        let connection = Connection::new(Client::new(http::test_server::config(&address)));
        let request = NavigatorRequest { parent: None, database: Some("us-east-1".into()), payload: None, cursor: None, limit: 0 };
        let started = Instant::now();
        let error = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                DynamoDb::disconnect(&connection);
            });
            DynamoDb::list_nav_nodes(&connection, &request).expect_err("cancelled")
        });
        assert_eq!(error.code.as_deref(), Some("navigator.cancelled"), "{}", error.message);
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        drop(server);
    }

    #[test]
    fn capabilities_match_the_exported_symbols() {
        let capabilities = capabilities();
        ExportedSymbols::CANCEL_OPERATION
            .union(ExportedSymbols::MUTATE)
            .union(ExportedSymbols::DESCRIBE_OBJECT)
            .validate(&capabilities)
            .expect("exports exactly what is advertised");
        assert_eq!(capabilities.driver, "dynamodb");
        assert_eq!(capabilities.uri_schemes, ["dynamodb"]);
        assert!(capabilities.has(Capability::MutationBatch) && capabilities.has(Capability::QueryReadOnly));
        assert!(!capabilities.has(Capability::DatabaseCreate) && !capabilities.has(Capability::QueryRunToEnd));
    }
}
