//! `object_dependencies`: the catalog reads of [`crate::dependencies`] run on the connection's
//! session (tablex's own statements, read-only, busy-checked and bound by the statement timeout),
//! the table's foreign keys in and out and its triggers from the driver's description, and for
//! MongoDB the views of the database from `listCollections`.

use super::*;
use crate::dependencies::{self as deps, Grade, Item, Subject};
use serde_json::json;

/// Items a call returns at most.
const MAX_ITEMS: usize = 300;
/// Rows a catalog statement reads (each statement also limits itself).
const ROWS_PER_QUERY: usize = 600;
/// Collections and views one `listCollections` reads.
const MAX_COLLECTIONS: usize = 2000;
/// Pages of `list_nodes` looked through for the object's kind.
const MAX_LOOKUP_PAGES: usize = 10;

impl ToolLayer {
    pub(super) fn object_dependencies(
        &self,
        request: ObjectDependenciesRequest,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<ObjectDependenciesResult, AgentError> {
        Self::check_not_cancelled(cancel)?;
        let (info, _) = self.authorize(ToolName::ObjectDependencies, &request.connection_id)?;
        let slot = self.open_slot(&info, trace)?;
        let kind = slot.info.kind;
        if slot.info.language == Language::Redis {
            return Err(AgentError::Unsupported(
                "object_dependencies is not applicable to Redis: keys have no definitions that refer to each other".into(),
            ));
        }
        if kind == ConnectionKind::Dynamodb {
            return Err(AgentError::Unsupported(crate::dynamodb::NO_DEPENDENCIES.into()));
        }
        if request.name.trim().is_empty() {
            return Err(AgentError::invalid("`name` is the table, view or collection; list_tables names them"));
        }
        let min = request.min_grade.unwrap_or(Grade::Possible);
        let name = clean_name(&request.name, MAX_NAME_CHARS);
        trace.statement = Some(format!("{name}{}", request.column.as_deref().map(|column| format!(".{}", clean_name(column, MAX_NAME_CHARS))).unwrap_or_default()));
        let mut notes = Vec::new();
        let (object_kind, mut items) = if slot.info.language == Language::Mongo {
            if request.column.is_some() {
                return Err(AgentError::invalid("`column` is for SQL tables and views: a MongoDB collection has no declared fields"));
            }
            self.mongo_dependencies(&request, &info, &slot, cancel, trace)?
        } else {
            Self::require_sql(&slot, ToolName::ObjectDependencies)?;
            Self::require_locked_file_access(&slot, ToolName::ObjectDependencies)?;
            self.sql_dependencies(&request, &info, &slot, cancel, trace, &mut notes)?
        };
        items.retain(|item| item.grade <= min);
        let truncated = items.len() > MAX_ITEMS;
        items.truncate(MAX_ITEMS);
        for item in &mut items {
            item.schema = clean_name(&item.schema, MAX_NAME_CHARS);
            item.name = clean_name(&item.name, MAX_NAME_CHARS);
            item.detail = clean(&slot.masks.redact(&item.detail), MAX_NAME_CHARS);
        }
        trace.rows = Some(items.len() as u64);
        Ok(ObjectDependenciesResult {
            connection_id: info.id,
            kind,
            name,
            object_kind: object_kind.to_owned(),
            column: request.column.as_deref().map(|column| clean_name(column, MAX_NAME_CHARS)),
            count: items.len(),
            items,
            truncated,
            notes,
        })
    }

    fn sql_dependencies(
        &self,
        request: &ObjectDependenciesRequest,
        info: &ConnectionInfo,
        slot: &OpenSession,
        cancel: &CancelToken,
        trace: &mut Trace,
        notes: &mut Vec<String>,
    ) -> Result<(&'static str, Vec<Item>), AgentError> {
        let kind = slot.info.kind;
        let (database, schema) = self.resolve_namespace(slot, request.database.clone(), request.schema.clone())?;
        let schema = schema.filter(|_| slot.info.supports_schemas);
        // The catalogs of MySQL, MariaDB and ClickHouse name a table by its database; the others by its schema.
        let place = (if deps::names_by_database(kind) { database.clone() } else { schema.clone().or_else(|| database.clone()) }).unwrap_or_default();
        let (object_kind, is_view) = self.kind_of_table(slot, &database, &schema, &request.name)?;
        let table = TableRef { database: database.clone(), schema: schema.clone(), name: request.name.clone() };
        // The foreign keys in and out and the triggers: the driver's own description.
        let mut items = Vec::new();
        let subject = Subject { kind, place, name: request.name.clone(), is_view, column: request.column.clone() };
        match slot.session.table_properties(&table) {
            Ok(properties) => {
                if let Some(column) = &request.column {
                    if !properties.columns.iter().any(|candidate| candidate.name.eq_ignore_ascii_case(column)) {
                        return Err(AgentError::invalid(format!("`{}` has no column named `{}`", clean_name(&request.name, MAX_NAME_CHARS), clean_name(column, MAX_NAME_CHARS))));
                    }
                }
                items.extend(deps::items_from_properties(&subject, &properties));
            }
            Err(error) => notes.push(format!("foreign keys and triggers were not read: {}", clean(&slot.masks.redact(&error.to_string()), 300))),
        }
        // Catalog reads run in the database the call named, where the engine can switch.
        let run_in = matches!(kind, ConnectionKind::PostgreSql | ConnectionKind::MySql | ConnectionKind::MariaDb | ConnectionKind::ClickHouse | ConnectionKind::Mssql)
            .then(|| database.clone())
            .flatten();
        let mut rows = Vec::new();
        for query in deps::queries(&subject)? {
            Self::check_not_cancelled(cancel)?;
            trace.statement = Some(clean(&query.sql, 300));
            match self.run_own_statement_in(info, slot, &query.sql, run_in.as_deref(), ROWS_PER_QUERY, false, cancel) {
                Ok(result) => rows.extend(result.rows),
                Err(error @ (AgentError::Cancelled | AgentError::Limit(_))) => return Err(error),
                Err(error) => match query.gap {
                    Some(gap) => notes.push(format!("{} ({})", gap.lost(), clean(&slot.masks.redact(&error.to_string()), 300))),
                    None => return Err(error),
                },
            }
        }
        items.extend(deps::items_from_rows(&subject, &rows));
        Ok((object_kind, deps::merge(items)))
    }

    /// `table`, `view` or `materialized_view` for `name`, as the navigator lists it.
    fn kind_of_table(
        &self,
        slot: &OpenSession,
        database: &Option<String>,
        schema: &Option<String>,
        name: &str,
    ) -> Result<(&'static str, bool), AgentError> {
        let mut cursor = None;
        for _ in 0..MAX_LOOKUP_PAGES {
            let page = slot.session.list_nodes(
                NodeLevel::Tables,
                &NodeQuery { database: database.clone(), schema: schema.clone(), filter: Some(name.to_owned()), cursor: cursor.take(), limit: 200 },
            )?;
            if let Some(node) = page.nodes.iter().find(|node| node.name == name) {
                return Ok(match node.kind.as_str() {
                    "view" => ("view", true),
                    "materialized_view" => ("materialized_view", true),
                    _ => ("table", false),
                });
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        Err(AgentError::driver(
            "describe.not_found",
            format!("no table or view named `{}`; list_tables names them", clean_name(name, MAX_NAME_CHARS)),
            false,
        ))
    }

    fn mongo_dependencies(
        &self,
        request: &ObjectDependenciesRequest,
        info: &ConnectionInfo,
        slot: &OpenSession,
        cancel: &CancelToken,
        trace: &mut Trace,
    ) -> Result<(&'static str, Vec<Item>), AgentError> {
        let (database, _) = self.resolve_namespace(slot, request.database.clone(), request.schema.clone())?;
        let database = database.unwrap_or_default();
        Self::check_database(Some(&database))?;
        Self::check_collection(&request.name)?;
        let command = json!({"listCollections": 1, "cursor": {"batchSize": MAX_COLLECTIONS}});
        let call = MongoCall {
            tool: ToolName::ObjectDependencies,
            connection_id: &info.id,
            database: &database,
            collection: &request.name,
            command: &command,
            dangerous: None,
            schema: false,
        };
        let listed = self.run_mongo_slot(&call, false, info, slot, cancel, trace, |target| mongo::run(target, &command))?;
        let collections: Vec<serde_json::Value> = listed
            .get_document("cursor")
            .ok()
            .and_then(|cursor| cursor.get_array("firstBatch").ok())
            .into_iter()
            .flatten()
            .map(|found| found.clone().into_relaxed_extjson())
            .collect();
        if !collections.iter().any(|found| found["name"].as_str() == Some(request.name.as_str())) {
            return Err(AgentError::driver(
                "describe.not_found",
                format!("database `{}` has no collection or view named `{}`", clean_name(&database, MAX_NAME_CHARS), clean_name(&request.name, MAX_NAME_CHARS)),
                false,
            ));
        }
        let items = deps::merge(deps::mongo_items(&database, &request.name, &collections));
        Ok(("collection", items))
    }
}
