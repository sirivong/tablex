//! `dbengine_describe_object` (capability `metadata.table_properties`).
//!
//! Request: a `SqlObjectRef` (`{"database", "object"}`; the spelling of the name is found as the
//! navigator prints it or as a user types it, see `catalog::resolve`). A request that carries a `kind`
//! is a schema object instead (`SchemaObjectRef`, or `{"kind": "domain"|"exception", "name"}`): the
//! response is a `SchemaObjectSource`, the statement that creates the object, composed from the
//! catalog (Firebird keeps the body of a routine, not its header).
//!
//! A request `{"kind": "plan", "sql": "<statement>"}` is the plan of a statement: the server prepares
//! it (nothing is executed) and answers `{"legacy": "PLAN (...)", "explained": "Select Expression\n
//! -> ..."}`, each `null` when the server has none (the explained plan is Firebird 3 and later).
//! This is what an explain screen calls: Firebird has no `EXPLAIN` statement.
//!
//! Response for a table, view, global temporary table or system table: a serialized
//! `TableProperties`: columns, keys (primary key, unique and check constraints), foreign keys, indexes,
//! the foreign keys of other tables that point here, triggers, and the `ddl`: for a table the `CREATE
//! TABLE` rebuilt from the catalog followed by its `CREATE INDEX` statements and comments; for a view
//! the text it was created with. Errors: `describe.bad_request` (no `object`), `describe.not_found`,
//! `describe.failed`. Runs on the metadata attachment, so it never waits behind a running user query.

use crate::catalog::{self, ColumnInfo, Object, RelationKind};
use crate::conn::{int, lit, opt_text, raw_text, rows, text, Area, CatalogRow, FbConnection};
use crate::sql::{push_ident, quoted};
use engine_driver_kit::api::sql::{
    codes, ConstraintKind, SchemaObjectSource, SqlObjectRef, TableConstraint, TableForeignKey, TableIndex,
    TableProperties, TableTrigger,
};
use engine_driver_kit::BackendError;
use rsfbclient::SimpleConnection;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt::Write;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code("describe.bad_request", message)
}

fn not_found(what: &str, name: &str) -> BackendError {
    BackendError::with_code(codes::DESCRIBE_NOT_FOUND, format!("{what} `{name}` does not exist"))
}

pub(crate) fn describe_object(connection: &FbConnection, request: &Value) -> Result<Value, BackendError> {
    match request.get("kind").and_then(Value::as_str) {
        Some("plan") => {
            let sql = request
                .get("sql")
                .and_then(Value::as_str)
                .filter(|sql| !sql.trim().is_empty())
                .ok_or_else(|| bad_request("a plan needs the statement (`sql`)"))?;
            let charset = connection.config().charset.clone();
            let plan = connection.with_meta(Area::Describe, |conn| {
                // The statement may hold a `;`: the plan of the first statement is what a run would show.
                let first = crate::sql::units(sql, &crate::sql::lex_options())
                    .into_iter()
                    .next()
                    .map_or(sql, |unit| &sql[unit.range]);
                conn.statement_plan(first, &charset)
                    .map_err(|error| crate::conn::map_error(Area::Describe, conn.is_attached(), &error))
            })?;
            // `truncated`: a plan did not fit in the server's reply (64 KB) and is missing from it: not "no plan".
            Ok(json!({ "legacy": plan.legacy, "explained": plan.explained, "truncated": plan.truncated }))
        }
        Some(kind) => {
            let name = request
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| bad_request("describe needs the object's `name`"))?;
            let table = request.get("table").and_then(Value::as_str).filter(|table| !table.is_empty());
            let source = connection.with_meta(Area::Describe, |conn| source(conn, kind, name, table))?;
            let Some(source) = source else {
                return Err(not_found(kind, name));
            };
            serde_json::to_value(SchemaObjectSource { source }).map_err(|error| BackendError::new(error.to_string()))
        }
        None => {
            let object: SqlObjectRef = serde_json::from_value(request.clone())
                .map_err(|error| bad_request(format!("describe needs an object reference ({error})")))?;
            if object.object.is_empty() {
                return Err(bad_request("describe needs `object` (table or view)"));
            }
            let properties = connection.with_meta(Area::Describe, |conn| table_properties(conn, &object))?;
            let Some(properties) = properties else {
                return Err(not_found("object", &object.object));
            };
            serde_json::to_value(properties).map_err(|error| BackendError::new(error.to_string()))
        }
    }
}

/// `statement` as the text to show: one `;` at the end.
fn terminated(statement: &str) -> String {
    let statement = statement.trim().trim_end_matches(';').trim_end();
    format!("{statement};")
}

/// The name as the catalog spells it: exactly, else in upper case.
fn names_in(name: &str) -> String {
    format!("IN ({}, {})", lit(name), lit(&name.to_uppercase()))
}

/// The select list and joins that read the type of a field source: cells `base .. base + 9`.
const TYPE_COLUMNS: &str = "f.RDB$FIELD_TYPE, f.RDB$FIELD_SUB_TYPE, f.RDB$FIELD_SCALE, f.RDB$FIELD_LENGTH, \
     f.RDB$CHARACTER_LENGTH, f.RDB$FIELD_PRECISION, f.RDB$CHARACTER_SET_ID, cs.RDB$CHARACTER_SET_NAME, f.RDB$FIELD_NAME";

/// The type text of the field read with [`TYPE_COLUMNS`] at `base`: the domain's name for a domain.
fn type_of(row: &CatalogRow, base: usize) -> String {
    let field = text(row, base + 8);
    if !["RDB$", "MON$", "SEC$"].iter().any(|prefix| field.starts_with(prefix)) {
        return quote_name(&field);
    }
    catalog::display_type(
        int(row, base),
        int(row, base + 1),
        int(row, base + 2),
        int(row, base + 3),
        int(row, base + 4),
        int(row, base + 5),
        int(row, base + 6),
        opt_text(row, base + 7).as_deref(),
    )
    .2
}

/// A name as `CREATE` writes it: bare when it is what the server folds to, else quoted.
fn quote_name(name: &str) -> String {
    if !name.is_empty()
        && name.chars().next().is_some_and(|ch| ch.is_ascii_uppercase())
        && name.chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_' || ch == '$')
    {
        name.to_owned()
    } else {
        quoted(name)
    }
}

/// The source text of a function, procedure, trigger, sequence, package, domain or exception; `None`
/// when it is gone.
fn source(conn: &mut SimpleConnection, kind: &str, name: &str, table: Option<&str>) -> Result<Option<String>, BackendError> {
    let _ = table;
    let names = names_in(name);
    match kind {
        "procedure" => procedure_ddl(conn, name, &names),
        "function" => function_ddl(conn, name, &names),
        "trigger" => trigger_source(conn, &names),
        "sequence" => sequence_ddl(conn, &names),
        "package" => package_ddl(conn, &names),
        "domain" => domain_ddl(conn, &names),
        "exception" => {
            let found = rows(
                conn,
                Area::Describe,
                &format!(
                    "SELECT RDB$EXCEPTION_NAME, RDB$MESSAGE FROM RDB$EXCEPTIONS WHERE RDB$EXCEPTION_NAME {names} \
                     ORDER BY CASE WHEN RDB$EXCEPTION_NAME = {} THEN 0 ELSE 1 END ROWS 1",
                    lit(name)
                ),
            )?;
            Ok(found.first().map(|row| {
                format!("CREATE EXCEPTION {} {};", quote_name(&text(row, 0)), lit(&raw_text(row, 1).unwrap_or_default()))
            }))
        }
        other => Err(bad_request(format!("{other} objects are not described"))),
    }
}

/// `(name type, ...)` of the parameters read with [`TYPE_COLUMNS`] at cell 2 (cells: name, direction,
/// then the type; the last cell is the default source).
fn parameter_list(found: &[&CatalogRow]) -> String {
    found
        .iter()
        .map(|row| {
            let mut item = format!("{} {}", quote_name(&text(row, 0)), type_of(row, 2));
            if let Some(default) = raw_text(row, 11).map(|source| source.trim().to_owned()).filter(|source| !source.is_empty()) {
                let _ = write!(item, " {default}");
            }
            item
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn procedure_ddl(conn: &mut SimpleConnection, name: &str, names: &str) -> Result<Option<String>, BackendError> {
    let header = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT RDB$PROCEDURE_NAME, RDB$PROCEDURE_SOURCE, RDB$ENGINE_NAME, RDB$ENTRYPOINT FROM RDB$PROCEDURES \
             WHERE RDB$PROCEDURE_NAME {names} AND RDB$PACKAGE_NAME IS NULL \
             ORDER BY CASE WHEN RDB$PROCEDURE_NAME = {} THEN 0 ELSE 1 END ROWS 1",
            lit(name)
        ),
    )?;
    let Some(header) = header.first() else { return Ok(None) };
    let procedure = text(header, 0);
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT pp.RDB$PARAMETER_NAME, pp.RDB$PARAMETER_TYPE, {TYPE_COLUMNS}, pp.RDB$DEFAULT_SOURCE \
             FROM RDB$PROCEDURE_PARAMETERS pp JOIN RDB$FIELDS f ON f.RDB$FIELD_NAME = pp.RDB$FIELD_SOURCE \
             LEFT JOIN RDB$CHARACTER_SETS cs ON cs.RDB$CHARACTER_SET_ID = f.RDB$CHARACTER_SET_ID \
             WHERE pp.RDB$PROCEDURE_NAME = {} AND pp.RDB$PACKAGE_NAME IS NULL \
             ORDER BY pp.RDB$PARAMETER_TYPE, pp.RDB$PARAMETER_NUMBER",
            lit(&procedure)
        ),
    )?;
    let inputs: Vec<&CatalogRow> = found.iter().filter(|row| int(row, 1) == 0).collect();
    let outputs: Vec<&CatalogRow> = found.iter().filter(|row| int(row, 1) != 0).collect();
    let mut out = format!("CREATE OR ALTER PROCEDURE {}", quote_name(&procedure));
    if !inputs.is_empty() {
        let _ = write!(out, " ({})", parameter_list(&inputs));
    }
    if !outputs.is_empty() {
        let _ = write!(out, "\nRETURNS ({})", parameter_list(&outputs));
    }
    match raw_text(header, 1).filter(|body| !body.trim().is_empty()) {
        Some(body) => {
            let _ = write!(out, "\nAS\n{}", body.trim());
        }
        None => {
            let _ = write!(
                out,
                "\nEXTERNAL NAME {} ENGINE {}",
                lit(&opt_text(header, 3).unwrap_or_default()),
                opt_text(header, 2).unwrap_or_default()
            );
        }
    }
    Ok(Some(terminated(&out)))
}

fn function_ddl(conn: &mut SimpleConnection, name: &str, names: &str) -> Result<Option<String>, BackendError> {
    let header = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT RDB$FUNCTION_NAME, RDB$FUNCTION_SOURCE, RDB$MODULE_NAME, RDB$ENTRYPOINT, RDB$RETURN_ARGUMENT, RDB$ENGINE_NAME, RDB$DETERMINISTIC_FLAG \
             FROM RDB$FUNCTIONS WHERE RDB$FUNCTION_NAME {names} AND RDB$PACKAGE_NAME IS NULL \
             ORDER BY CASE WHEN RDB$FUNCTION_NAME = {} THEN 0 ELSE 1 END ROWS 1",
            lit(name)
        ),
    )?;
    let Some(header) = header.first() else { return Ok(None) };
    let function = text(header, 0);
    let Some(body) = raw_text(header, 1).filter(|body| !body.trim().is_empty()) else {
        return Ok(Some(format!(
            "-- function {}: external ({} entry point {}), not a PSQL function",
            quote_name(&function),
            opt_text(header, 2).or_else(|| opt_text(header, 5)).unwrap_or_default(),
            opt_text(header, 3).unwrap_or_default()
        )));
    };
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT a.RDB$ARGUMENT_NAME, a.RDB$ARGUMENT_POSITION, {TYPE_COLUMNS}, a.RDB$DEFAULT_SOURCE \
             FROM RDB$FUNCTION_ARGUMENTS a JOIN RDB$FIELDS f ON f.RDB$FIELD_NAME = a.RDB$FIELD_SOURCE \
             LEFT JOIN RDB$CHARACTER_SETS cs ON cs.RDB$CHARACTER_SET_ID = f.RDB$CHARACTER_SET_ID \
             WHERE a.RDB$FUNCTION_NAME = {} AND a.RDB$PACKAGE_NAME IS NULL ORDER BY a.RDB$ARGUMENT_POSITION",
            lit(&function)
        ),
    )?;
    let returns = int(header, 4);
    let inputs: Vec<&CatalogRow> = found.iter().filter(|row| int(row, 1) != returns).collect();
    let mut out = format!("CREATE OR ALTER FUNCTION {}", quote_name(&function));
    if !inputs.is_empty() {
        let _ = write!(out, " ({})", parameter_list(&inputs));
    }
    if let Some(row) = found.iter().find(|row| int(row, 1) == returns) {
        let _ = write!(out, "\nRETURNS {}", type_of(row, 2));
    }
    if int(header, 6) == 1 {
        out.push_str("\nDETERMINISTIC");
    }
    let _ = write!(out, "\nAS\n{}", body.trim());
    Ok(Some(terminated(&out)))
}

/// The trigger's type as `BEFORE INSERT OR UPDATE`, `AFTER DELETE`, `ON CONNECT`, ...
fn trigger_event(trigger_type: i64) -> String {
    match trigger_type {
        8192 => return "ON CONNECT".into(),
        8193 => return "ON DISCONNECT".into(),
        8194 => return "ON TRANSACTION START".into(),
        8195 => return "ON TRANSACTION COMMIT".into(),
        8196 => return "ON TRANSACTION ROLLBACK".into(),
        type_ if type_ >= 16384 => return "ON <DDL event>".into(),
        _ => {}
    }
    let code = trigger_type + 1;
    let timing = if code & 1 == 1 { "AFTER" } else { "BEFORE" };
    let events: Vec<&str> = (0..3)
        .filter_map(|slot| match (code >> (1 + 2 * slot)) & 3 {
            1 => Some("INSERT"),
            2 => Some("UPDATE"),
            3 => Some("DELETE"),
            _ => None,
        })
        .collect();
    format!("{timing} {}", events.join(" OR "))
}

/// A trigger's source without the `AS` of its header: the source a server keeps may begin with it.
fn without_leading_as(body: &str) -> &str {
    let body = body.trim();
    match body.get(..2) {
        Some(word) if word.eq_ignore_ascii_case("as") && body[2..].starts_with(char::is_whitespace) => body[2..].trim_start(),
        _ => body,
    }
}

/// `CREATE OR ALTER TRIGGER` of a trigger row: name, relation, type, sequence, inactive, source.
fn trigger_create(row: &CatalogRow) -> String {
    let mut out = format!("CREATE OR ALTER TRIGGER {}", quote_name(&text(row, 0)));
    if let Some(table) = opt_text(row, 1) {
        let _ = write!(out, " FOR {}", quote_name(&table));
    }
    let _ = write!(
        out,
        "\n{} {} POSITION {}",
        if int(row, 4) == 1 { "INACTIVE" } else { "ACTIVE" },
        trigger_event(int(row, 2)),
        int(row, 3)
    );
    match raw_text(row, 5).filter(|body| !body.trim().is_empty()) {
        Some(body) => {
            let _ = write!(out, "\nAS\n{}", without_leading_as(&body));
        }
        None => out.push_str("\n-- no source: an external trigger"),
    }
    terminated(&out)
}

const TRIGGER_COLUMNS: &str =
    "t.RDB$TRIGGER_NAME, t.RDB$RELATION_NAME, t.RDB$TRIGGER_TYPE, t.RDB$TRIGGER_SEQUENCE, t.RDB$TRIGGER_INACTIVE, t.RDB$TRIGGER_SOURCE";

fn trigger_source(conn: &mut SimpleConnection, names: &str) -> Result<Option<String>, BackendError> {
    let found = rows(
        conn,
        Area::Describe,
        &format!("SELECT {TRIGGER_COLUMNS} FROM RDB$TRIGGERS t WHERE t.RDB$TRIGGER_NAME {names} ROWS 1"),
    )?;
    Ok(found.first().map(trigger_create))
}

fn sequence_ddl(conn: &mut SimpleConnection, names: &str) -> Result<Option<String>, BackendError> {
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT RDB$GENERATOR_NAME, RDB$INITIAL_VALUE, RDB$GENERATOR_INCREMENT, RDB$DESCRIPTION FROM RDB$GENERATORS \
             WHERE RDB$GENERATOR_NAME {names} ROWS 1"
        ),
    )?;
    let Some(row) = found.first() else { return Ok(None) };
    let name = text(row, 0);
    let mut out = format!("CREATE SEQUENCE {}", quote_name(&name));
    if let Some(start) = opt_text(row, 1).filter(|start| start != "0") {
        let _ = write!(out, " START WITH {start}");
    }
    if let Some(step) = opt_text(row, 2).filter(|step| step != "1") {
        let _ = write!(out, " INCREMENT BY {step}");
    }
    out.push(';');
    // The current value is state, not definition: a comment, and the statement that restores it.
    if let Ok(current) = rows(conn, Area::Describe, &format!("SELECT GEN_ID({}, 0) FROM RDB$DATABASE", quoted(&name))) {
        if let Some(value) = current.first().and_then(|row| opt_text(row, 0)) {
            let _ = write!(out, "\n-- current value {value}: ALTER SEQUENCE {} RESTART WITH {value};", quote_name(&name));
        }
    }
    Ok(Some(out))
}

fn package_ddl(conn: &mut SimpleConnection, names: &str) -> Result<Option<String>, BackendError> {
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT RDB$PACKAGE_NAME, RDB$PACKAGE_HEADER_SOURCE, RDB$PACKAGE_BODY_SOURCE FROM RDB$PACKAGES WHERE RDB$PACKAGE_NAME {names} ROWS 1"
        ),
    )?;
    let Some(row) = found.first() else { return Ok(None) };
    let name = quote_name(&text(row, 0));
    let mut out = format!("CREATE OR ALTER PACKAGE {name}\nAS\n{}", raw_text(row, 1).unwrap_or_default().trim());
    out = terminated(&out);
    if let Some(body) = raw_text(row, 2).filter(|body| !body.trim().is_empty()) {
        let _ = write!(out, "\n\nRECREATE PACKAGE BODY {name}\nAS\n{}", body.trim());
        out = terminated(&out);
    }
    Ok(Some(out))
}

fn domain_ddl(conn: &mut SimpleConnection, names: &str) -> Result<Option<String>, BackendError> {
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT f.RDB$FIELD_NAME, f.RDB$DEFAULT_SOURCE, f.RDB$VALIDATION_SOURCE, f.RDB$NULL_FLAG, f.RDB$DESCRIPTION, {TYPE_COLUMNS}, \
               (SELECT c.RDB$COLLATION_NAME FROM RDB$COLLATIONS c WHERE c.RDB$CHARACTER_SET_ID = f.RDB$CHARACTER_SET_ID AND c.RDB$COLLATION_ID = f.RDB$COLLATION_ID) \
             FROM RDB$FIELDS f LEFT JOIN RDB$CHARACTER_SETS cs ON cs.RDB$CHARACTER_SET_ID = f.RDB$CHARACTER_SET_ID \
             WHERE f.RDB$FIELD_NAME {names} ROWS 1"
        ),
    )?;
    let Some(row) = found.first() else { return Ok(None) };
    // The type of the domain itself, not the name of the domain.
    let (_, _, with_charset) = catalog::display_type(
        int(row, 5),
        int(row, 6),
        int(row, 7),
        int(row, 8),
        int(row, 9),
        int(row, 10),
        int(row, 11),
        opt_text(row, 12).as_deref(),
    );
    let mut out = format!("CREATE DOMAIN {} AS {with_charset}", quote_name(&text(row, 0)));
    if let Some(default) = raw_text(row, 1).map(|source| source.trim().to_owned()).filter(|source| !source.is_empty()) {
        let _ = write!(out, "\n{default}");
    }
    if int(row, 3) == 1 {
        out.push_str("\nNOT NULL");
    }
    if let Some(check) = raw_text(row, 2).map(|source| source.trim().to_owned()).filter(|source| !source.is_empty()) {
        let _ = write!(out, "\n{check}");
    }
    // The collation comes last; the character set's own (named as it is) is left out.
    if let Some(collation) = opt_text(row, 14).filter(|collation| opt_text(row, 12).as_deref() != Some(collation.as_str())) {
        let _ = write!(out, "\nCOLLATE {}", quote_name(&collation));
    }
    Ok(Some(terminated(&out)))
}

/// The runs of consecutive rows that share the key of `key` (the rows arrive ordered by it).
fn grouped(found: &[CatalogRow], key: impl Fn(&CatalogRow) -> String) -> Vec<(String, std::ops::Range<usize>)> {
    let mut groups: Vec<(String, std::ops::Range<usize>)> = Vec::new();
    for (index, row) in found.iter().enumerate() {
        let key = key(row);
        match groups.last_mut() {
            Some((last, range)) if *last == key => range.end = index + 1,
            _ => groups.push((key, index..index + 1)),
        }
    }
    groups
}

/// An index with what `CREATE INDEX` needs.
struct IndexInfo {
    name: String,
    unique: bool,
    descending: bool,
    inactive: bool,
    /// The index the server made for a constraint: the constraint's DDL is enough.
    system: bool,
    keys: Vec<String>,
    expression: Option<String>,
}

impl IndexInfo {
    fn create(&self, table: &str) -> String {
        let mut out = String::from("CREATE ");
        if self.unique {
            out.push_str("UNIQUE ");
        }
        if self.descending {
            out.push_str("DESCENDING ");
        }
        out.push_str("INDEX ");
        push_ident(&mut out, &self.name);
        out.push_str(" ON ");
        push_ident(&mut out, table);
        match &self.expression {
            Some(expression) => {
                let _ = write!(out, " COMPUTED BY {expression}");
            }
            None => {
                out.push_str(" (");
                for (index, column) in self.keys.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    push_ident(&mut out, column);
                }
                out.push(')');
            }
        }
        out.push(';');
        if self.inactive {
            let _ = write!(out, "\nALTER INDEX {} INACTIVE;", quoted(&self.name));
        }
        out
    }
}

fn indexes(conn: &mut SimpleConnection, table: &str) -> Result<Vec<IndexInfo>, BackendError> {
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT i.RDB$INDEX_NAME, i.RDB$UNIQUE_FLAG, i.RDB$INDEX_TYPE, i.RDB$INDEX_INACTIVE, \
               (SELECT COUNT(*) FROM RDB$RELATION_CONSTRAINTS rc WHERE rc.RDB$INDEX_NAME = i.RDB$INDEX_NAME), \
               i.RDB$EXPRESSION_SOURCE, s.RDB$FIELD_NAME \
             FROM RDB$INDICES i LEFT JOIN RDB$INDEX_SEGMENTS s ON s.RDB$INDEX_NAME = i.RDB$INDEX_NAME \
             WHERE i.RDB$RELATION_NAME = {} ORDER BY i.RDB$INDEX_NAME, s.RDB$FIELD_POSITION",
            lit(table)
        ),
    )?;
    Ok(grouped(&found, |row| text(row, 0))
        .into_iter()
        .map(|(_, range)| {
            let group = &found[range];
            IndexInfo {
                name: text(&group[0], 0),
                unique: int(&group[0], 1) == 1,
                descending: int(&group[0], 2) == 1,
                inactive: int(&group[0], 3) == 1,
                system: int(&group[0], 4) > 0,
                keys: group.iter().filter_map(|row| opt_text(row, 6)).collect(),
                expression: raw_text(&group[0], 5).map(|source| source.trim().to_owned()).filter(|source| !source.is_empty()),
            }
        })
        .collect())
}

/// The rule of a foreign key as SQL writes it; `None` for the default (`NO ACTION`, `RESTRICT`).
fn rule(text: &str) -> Option<String> {
    match text.trim() {
        "" | "RESTRICT" | "NO ACTION" => None,
        other => Some(other.to_owned()),
    }
}

/// A foreign key as shown, and the table it points at.
struct Fk {
    key: TableForeignKey,
    parent_table: String,
}

/// The foreign keys of `table`, or (`referencing`) those of other tables that point at it.
fn foreign_keys(conn: &mut SimpleConnection, table: &str, referencing: bool) -> Result<Vec<Fk>, BackendError> {
    let filter = if referencing {
        format!("pc.RDB$RELATION_NAME = {}", lit(table))
    } else {
        format!("rc.RDB$RELATION_NAME = {}", lit(table))
    };
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT rc.RDB$CONSTRAINT_NAME, rc.RDB$RELATION_NAME, s.RDB$FIELD_NAME, rf.RDB$UPDATE_RULE, rf.RDB$DELETE_RULE, \
                    pc.RDB$RELATION_NAME, ps.RDB$FIELD_NAME \
             FROM RDB$RELATION_CONSTRAINTS rc \
             JOIN RDB$REF_CONSTRAINTS rf ON rf.RDB$CONSTRAINT_NAME = rc.RDB$CONSTRAINT_NAME \
             JOIN RDB$INDEX_SEGMENTS s ON s.RDB$INDEX_NAME = rc.RDB$INDEX_NAME \
             JOIN RDB$RELATION_CONSTRAINTS pc ON pc.RDB$CONSTRAINT_NAME = rf.RDB$CONST_NAME_UQ \
             LEFT JOIN RDB$INDEX_SEGMENTS ps ON ps.RDB$INDEX_NAME = pc.RDB$INDEX_NAME AND ps.RDB$FIELD_POSITION = s.RDB$FIELD_POSITION \
             WHERE rc.RDB$CONSTRAINT_TYPE = 'FOREIGN KEY' AND {filter} \
             ORDER BY rc.RDB$RELATION_NAME, rc.RDB$CONSTRAINT_NAME, s.RDB$FIELD_POSITION"
        ),
    )?;
    let mut keys: Vec<Fk> = Vec::new();
    let mut last: Option<(String, String)> = None;
    for row in &found {
        let identity = (text(row, 1), text(row, 0));
        if last.as_ref() != Some(&identity) {
            keys.push(Fk {
                key: TableForeignKey {
                    name: identity.1.clone(),
                    table: identity.0.clone(),
                    columns: Vec::new(),
                    referenced_table: text(row, 5),
                    referenced_columns: Vec::new(),
                    on_update: rule(&text(row, 3)),
                    on_delete: rule(&text(row, 4)),
                    definition: None,
                },
                parent_table: text(row, 5),
            });
            last = Some(identity);
        }
        let key = &mut keys.last_mut().expect("pushed above").key;
        key.columns.extend(opt_text(row, 2));
        key.referenced_columns.extend(opt_text(row, 6));
    }
    Ok(keys)
}

fn table_properties(conn: &mut SimpleConnection, object: &SqlObjectRef) -> Result<Option<TableProperties>, BackendError> {
    let Some(found) = catalog::resolve(conn, Area::Describe, &object.object)? else {
        return Ok(None);
    };
    let columns: Vec<ColumnInfo> = catalog::columns(conn, Area::Describe, &found.name)?;
    if columns.is_empty() {
        return Ok(None);
    }
    let name = found.name.as_str();
    let is_table = found.kind == RelationKind::Table;

    let mut keys: Vec<TableConstraint> = Vec::new();
    let mut foreign_keys_found: Vec<Fk> = Vec::new();
    let mut references: Vec<Fk> = Vec::new();
    let mut index_list = Vec::new();
    if is_table {
        let primary = rows(
            conn,
            Area::Describe,
            &format!(
                "SELECT rc.RDB$CONSTRAINT_NAME, rc.RDB$CONSTRAINT_TYPE, s.RDB$FIELD_NAME FROM RDB$RELATION_CONSTRAINTS rc \
                 JOIN RDB$INDEX_SEGMENTS s ON s.RDB$INDEX_NAME = rc.RDB$INDEX_NAME \
                 WHERE rc.RDB$RELATION_NAME = {} AND rc.RDB$CONSTRAINT_TYPE IN ('PRIMARY KEY', 'UNIQUE') \
                 ORDER BY rc.RDB$CONSTRAINT_NAME, s.RDB$FIELD_POSITION",
                lit(name)
            ),
        )?;
        keys.extend(grouped(&primary, |row| text(row, 0)).into_iter().map(|(constraint, range)| {
            let group = &primary[range];
            TableConstraint {
                name: constraint,
                kind: if text(&group[0], 1) == "PRIMARY KEY" { ConstraintKind::PrimaryKey } else { ConstraintKind::Unique },
                columns: group.iter().filter_map(|row| opt_text(row, 2)).collect(),
                definition: None,
            }
        }));
        // A check constraint is kept as the source of the trigger that enforces it (the insert one).
        let checks = rows(
            conn,
            Area::Describe,
            &format!(
                "SELECT rc.RDB$CONSTRAINT_NAME, t.RDB$TRIGGER_SOURCE FROM RDB$RELATION_CONSTRAINTS rc \
                 JOIN RDB$CHECK_CONSTRAINTS cc ON cc.RDB$CONSTRAINT_NAME = rc.RDB$CONSTRAINT_NAME \
                 JOIN RDB$TRIGGERS t ON t.RDB$TRIGGER_NAME = cc.RDB$TRIGGER_NAME \
                 WHERE rc.RDB$RELATION_NAME = {} AND rc.RDB$CONSTRAINT_TYPE = 'CHECK' AND t.RDB$TRIGGER_TYPE = 1 \
                 ORDER BY rc.RDB$CONSTRAINT_NAME",
                lit(name)
            ),
        )?;
        keys.extend(checks.iter().map(|row| TableConstraint {
            name: text(row, 0),
            kind: ConstraintKind::Check,
            columns: Vec::new(),
            definition: raw_text(row, 1).map(|source| source.trim().to_owned()),
        }));
        foreign_keys_found = foreign_keys(conn, name, false)?;
        references = foreign_keys(conn, name, true)?;
        index_list = indexes(conn, name)?;
    }

    // Triggers (a view may have its own).
    let trigger_rows = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT {TRIGGER_COLUMNS} FROM RDB$TRIGGERS t WHERE t.RDB$RELATION_NAME = {} AND COALESCE(t.RDB$SYSTEM_FLAG, 0) = 0 \
             ORDER BY t.RDB$TRIGGER_SEQUENCE, t.RDB$TRIGGER_NAME",
            lit(name)
        ),
    )?;
    let triggers: Vec<TableTrigger> = trigger_rows
        .iter()
        .map(|row| {
            let event = trigger_event(int(row, 2));
            let (timing, events) = event.split_once(' ').unwrap_or(("", ""));
            TableTrigger {
                name: text(row, 0),
                timing: Some(timing.to_owned()).filter(|timing| !timing.is_empty()),
                events: events.split(" OR ").filter(|event| !event.is_empty()).map(str::to_owned).collect(),
                enabled: Some(int(row, 4) != 1),
                definition: Some(trigger_create(row)),
            }
        })
        .collect();

    let comment = raw_text(
        &rows(
            conn,
            Area::Describe,
            &format!("SELECT RDB$DESCRIPTION FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = {}", lit(name)),
        )?
        .into_iter()
        .next()
        .unwrap_or_default(),
        0,
    )
    .map(|comment| comment.trim().to_owned())
    .filter(|comment| !comment.is_empty());

    let ddl = match found.kind {
        RelationKind::Table => {
            let using = constraint_indexes(conn, name)?;
            // An identity column that says nothing starts at the first value the version gives it.
            let identity_start = if columns.iter().any(|column| column.identity) {
                let version = rows(conn, Area::Describe, "SELECT RDB$GET_CONTEXT('SYSTEM', 'ENGINE_VERSION') FROM RDB$DATABASE")?;
                let major = version.first().and_then(|row| opt_text(row, 0)).and_then(|text| text.split('.').next().and_then(|major| major.parse::<u32>().ok()));
                if major.is_some_and(|major| major >= 4) {
                    "1"
                } else {
                    "0"
                }
            } else {
                "0"
            };
            Some(table_ddl(&found, &columns, &keys, &foreign_keys_found, &index_list, comment.as_deref(), &DdlExtras { using: &using, identity_start }))
        }
        RelationKind::View => {
            let view = rows(
                conn,
                Area::Describe,
                &format!("SELECT RDB$VIEW_SOURCE FROM RDB$RELATIONS WHERE RDB$RELATION_NAME = {}", lit(name)),
            )?;
            view.first().and_then(|row| raw_text(row, 0)).map(|source| {
                let mut out = String::from("CREATE VIEW ");
                push_ident(&mut out, name);
                let list = columns.iter().map(|column| quoted(&column.name)).collect::<Vec<_>>().join(", ");
                let _ = write!(out, " ({list}) AS\n{}", source.trim());
                terminated(&out)
            })
        }
        RelationKind::Virtual => None,
    };
    let ddl = ddl.or_else(|| found.system.then(|| format!("-- {name}: a system table of the server")));
    Ok(Some(TableProperties {
        columns: columns.iter().map(ColumnInfo::detail).collect(),
        keys: is_table.then_some(keys),
        foreign_keys: is_table.then(|| foreign_keys_found.into_iter().map(|fk| fk.key).collect()),
        indexes: is_table.then(|| {
            index_list
                .iter()
                .map(|index| TableIndex {
                    name: index.name.clone(),
                    columns: index.keys.clone(),
                    unique: index.unique,
                    primary: keys_primary(&index.name, &index.system),
                    method: Some(if index.descending { "DESCENDING" } else { "ASCENDING" }.to_owned()),
                    definition: (!index.system).then(|| index.create(name)),
                })
                .collect()
        }),
        references: is_table.then(|| references.into_iter().map(|fk| fk.key).collect()),
        triggers: Some(triggers),
        ddl,
    }))
}

/// A constraint's index is called `RDB$PRIMARY<n>` by default; the primary key's index is the one that
/// way and is made for a constraint.
fn keys_primary(name: &str, system: &bool) -> bool {
    *system && name.starts_with("RDB$PRIMARY")
}

/// The name the server gives a constraint that was made without one: `INTEG_<n>`.
fn generated_name(name: &str) -> bool {
    name.strip_prefix("INTEG_").is_some_and(|number| !number.is_empty() && number.chars().all(|ch| ch.is_ascii_digit()))
}

/// How a constraint line of `CREATE TABLE` starts: with its name, unless the server made the name up. A made-up name is left out
/// because the DDL is run again in another database, where `INTEG_27` is most likely a constraint already (the server refuses
/// a second one of that name); the server makes up a new name as it did for this one.
fn constraint_start(name: &str) -> String {
    let mut line = String::from("  ");
    if !generated_name(name) {
        line.push_str("CONSTRAINT ");
        push_ident(&mut line, name);
        line.push(' ');
    }
    line
}

/// The `USING INDEX` clause of each key of `table` that needs one, by constraint name.
fn constraint_indexes(conn: &mut SimpleConnection, table: &str) -> Result<HashMap<String, String>, BackendError> {
    let found = rows(
        conn,
        Area::Describe,
        &format!(
            "SELECT rc.RDB$CONSTRAINT_NAME, rc.RDB$INDEX_NAME, i.RDB$INDEX_TYPE FROM RDB$RELATION_CONSTRAINTS rc \
             JOIN RDB$INDICES i ON i.RDB$INDEX_NAME = rc.RDB$INDEX_NAME \
             WHERE rc.RDB$RELATION_NAME = {} AND rc.RDB$CONSTRAINT_TYPE IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY')",
            lit(table)
        ),
    )?;
    Ok(found
        .iter()
        .map(|row| (text(row, 0), using_index(&text(row, 0), &text(row, 1), int(row, 2) == 1)))
        .filter(|(_, clause)| !clause.is_empty())
        .collect())
}

/// The index the server makes for a constraint that names none: `RDB$PRIMARY<n>`, `RDB$FOREIGN<n>` or `RDB$<n>`.
fn generated_index_name(name: &str) -> bool {
    let digits = |rest: &str| !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit());
    name.strip_prefix("RDB$")
        .is_some_and(|rest| digits(rest) || rest.strip_prefix("PRIMARY").is_some_and(digits) || rest.strip_prefix("FOREIGN").is_some_and(digits))
}

/// ` USING [DESC] INDEX name` for a constraint whose index is not what the server makes of it: one with a name of its own (the
/// constraint's own name is the default) or a descending one. Empty for the rest.
fn using_index(constraint: &str, index: &str, descending: bool) -> String {
    if generated_index_name(index) || (index == constraint && !descending) {
        return String::new();
    }
    format!(" USING {}INDEX {}", if descending { "DESC " } else { "" }, quote_name(index))
}

/// What `table_ddl` needs besides the table's own rows.
struct DdlExtras<'a> {
    /// The `USING INDEX` clause of each constraint, by constraint name (see [`using_index`]).
    using: &'a HashMap<String, String>,
    /// The first value of an identity column that says nothing: 0 on Firebird 3, 1 on 4 and 5.
    identity_start: &'a str,
}

/// ` (START WITH n INCREMENT BY m)` of an identity column, with what is not the default.
fn identity_options(column: &ColumnInfo, default_start: &str) -> String {
    let start = column.identity_start.as_deref().filter(|start| *start != default_start);
    let step = column.identity_step.as_deref().filter(|step| *step != "1");
    let parts: Vec<String> = start
        .map(|start| format!("START WITH {start}"))
        .into_iter()
        .chain(step.map(|step| format!("INCREMENT BY {step}")))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(" "))
    }
}

/// `CREATE TABLE` rebuilt from the catalog, then the indexes and comments.
fn table_ddl(
    table: &Object,
    columns: &[ColumnInfo],
    keys: &[TableConstraint],
    foreign: &[Fk],
    indexes: &[IndexInfo],
    comment: Option<&str>,
    extras: &DdlExtras<'_>,
) -> String {
    let name = table.name.as_str();
    let mut out = String::new();
    if table.external {
        out.push_str("-- an external table: its file is not shown\n");
    }
    out.push_str("CREATE ");
    if table.temporary {
        out.push_str("GLOBAL TEMPORARY ");
    }
    out.push_str("TABLE ");
    push_ident(&mut out, name);
    out.push_str(" (\n");
    let mut lines: Vec<String> = Vec::new();
    for column in columns {
        let mut line = String::from("  ");
        push_ident(&mut line, &column.name);
        if let Some(computed) = &column.computed {
            // The catalog keeps the expression with its parentheses, and with `COMPUTED BY` before it on some servers.
            if computed.to_ascii_uppercase().starts_with("COMPUTED") {
                let _ = write!(line, " {computed}");
            } else {
                let _ = write!(line, " COMPUTED BY {computed}");
            }
        } else {
            let _ = write!(line, " {}", column.ddl_type);
            if column.identity {
                let _ = write!(
                    line,
                    " GENERATED {} AS IDENTITY{}",
                    if column.identity_always { "ALWAYS" } else { "BY DEFAULT" },
                    identity_options(column, extras.identity_start)
                );
            } else if let Some(default) = if column.domain { &column.own_default } else { &column.default } {
                // (what the domain gives is not said again)
                let _ = write!(line, " DEFAULT {default}");
            }
            if if column.domain { column.own_not_null } else { !column.nullable } {
                line.push_str(" NOT NULL");
            }
            if let Some(collation) = &column.collation {
                let _ = write!(line, " COLLATE {}", quote_name(collation));
            }
        }
        lines.push(line);
    }
    let list = |names: &[String]| names.iter().map(|column| quoted(column)).collect::<Vec<_>>().join(", ");
    for key in keys {
        let mut line = constraint_start(&key.name);
        match key.kind {
            ConstraintKind::PrimaryKey => {
                let _ = write!(line, "PRIMARY KEY ({})", list(&key.columns));
                line.push_str(extras.using.get(&key.name).map_or("", String::as_str));
            }
            ConstraintKind::Unique => {
                let _ = write!(line, "UNIQUE ({})", list(&key.columns));
                line.push_str(extras.using.get(&key.name).map_or("", String::as_str));
            }
            _ => {
                let _ = write!(line, "{}", key.definition.as_deref().unwrap_or("CHECK (/* unreadable */)"));
            }
        }
        lines.push(line);
    }
    for fk in foreign {
        let key = &fk.key;
        let mut line = constraint_start(&key.name);
        let _ = write!(line, "FOREIGN KEY ({}) REFERENCES ", list(&key.columns));
        push_ident(&mut line, &fk.parent_table);
        let _ = write!(line, " ({})", list(&key.referenced_columns));
        if let Some(rule) = &key.on_delete {
            let _ = write!(line, " ON DELETE {rule}");
        }
        if let Some(rule) = &key.on_update {
            let _ = write!(line, " ON UPDATE {rule}");
        }
        line.push_str(extras.using.get(&key.name).map_or("", String::as_str));
        lines.push(line);
    }
    out.push_str(&lines.join(",\n"));
    out.push_str("\n)");
    if table.temporary {
        out.push_str(" ON COMMIT PRESERVE ROWS");
    }
    out.push(';');
    for index in indexes.iter().filter(|index| !index.system) {
        out.push('\n');
        out.push_str(&index.create(name));
    }
    let remark = |out: &mut String, target: String, text: &str| {
        let _ = write!(out, "\nCOMMENT ON {target} IS {};", lit(text));
    };
    if let Some(comment) = comment {
        remark(&mut out, format!("TABLE {}", quoted(name)), comment);
    }
    for column in columns {
        if let Some(comment) = &column.comment {
            remark(&mut out, format!("COLUMN {}.{}", quoted(name), quoted(&column.name)), comment);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_ends_in_one_semicolon() {
        assert_eq!(terminated("CREATE VIEW v AS SELECT 1 FROM t "), "CREATE VIEW v AS SELECT 1 FROM t;");
        assert_eq!(terminated("CREATE VIEW v AS SELECT 1 FROM t;;"), "CREATE VIEW v AS SELECT 1 FROM t;");
    }

    #[test]
    fn names_are_bare_when_the_server_would_fold_them() {
        assert_eq!(quote_name("EMPLOYEE"), "EMPLOYEE");
        assert_eq!(quote_name("Employee"), "\"Employee\"");
        assert_eq!(quote_name("MY TABLE"), "\"MY TABLE\"");
        assert_eq!(quote_name("A\"B"), "\"A\"\"B\"");
    }

    #[test]
    fn a_trigger_type_names_its_timing_and_events() {
        assert_eq!(trigger_event(1), "BEFORE INSERT");
        assert_eq!(trigger_event(2), "AFTER INSERT");
        assert_eq!(trigger_event(3), "BEFORE UPDATE");
        assert_eq!(trigger_event(4), "AFTER UPDATE");
        assert_eq!(trigger_event(5), "BEFORE DELETE");
        assert_eq!(trigger_event(6), "AFTER DELETE");
        assert_eq!(trigger_event(17), "BEFORE INSERT OR UPDATE");
        assert_eq!(trigger_event(8192), "ON CONNECT");
    }

    #[test]
    fn a_trigger_source_loses_the_as_of_its_header_and_keeps_a_name_that_starts_with_it() {
        assert_eq!(without_leading_as("AS\nBEGIN\n  x = 1;\nEND"), "BEGIN\n  x = 1;\nEND");
        assert_eq!(without_leading_as("  as begin end "), "begin end");
        assert_eq!(without_leading_as("BEGIN\nEND"), "BEGIN\nEND");
        assert_eq!(without_leading_as("ASSERT_LATER = 1"), "ASSERT_LATER = 1");
        assert_eq!(without_leading_as("AS"), "AS");
    }

    #[test]
    fn a_constraint_the_server_named_is_written_without_its_name() {
        assert!(generated_name("INTEG_27") && generated_name("INTEG_1"));
        assert!(!generated_name("INTEG_") && !generated_name("INTEG_2X") && !generated_name("U_A") && !generated_name("integ_3") && !generated_name("MY_INTEG_3"));
        assert_eq!(constraint_start("INTEG_27"), "  ");
        assert_eq!(constraint_start("U_A"), "  CONSTRAINT \"U_A\" ");
        assert_eq!(constraint_start("a b"), "  CONSTRAINT \"a b\" ");
    }

    #[test]
    fn an_index_is_said_when_it_is_not_the_one_the_server_makes() {
        // The server's own names, and the constraint's own name, say nothing.
        for index in ["RDB$PRIMARY12", "RDB$FOREIGN3", "RDB$7"] {
            assert!(generated_index_name(index), "{index}");
            assert_eq!(using_index("INTEG_5", index, false), "", "{index}");
        }
        assert!(!generated_index_name("RDB$PRIMARY") && !generated_index_name("RDB$X1") && !generated_index_name("IX_RDB$1") && !generated_index_name("PRIMARY1"));
        assert_eq!(using_index("MY_UNIQUE", "MY_UNIQUE", false), "");
        // A name of its own, or a descending index.
        assert_eq!(using_index("INTEG_5", "BY_NAME", false), " USING INDEX BY_NAME");
        assert_eq!(using_index("U_A", "U_A_IX", false), " USING INDEX U_A_IX");
        assert_eq!(using_index("U_A", "U_A", true), " USING DESC INDEX U_A");
        // The server's name cannot be asked for, whatever its direction.
        assert_eq!(using_index("U_A", "RDB$4", true), "");
    }

    #[test]
    fn an_identity_says_its_start_and_step_unless_they_are_the_versions_own() {
        let identity = |start: Option<&str>, step: Option<&str>| ColumnInfo {
            name: "ID".into(),
            data_type: "BIGINT".into(),
            base_type: "BIGINT".into(),
            ddl_type: "BIGINT".into(),
            nullable: false,
            primary_key: true,
            identity: true,
            identity_always: false,
            generated: false,
            computed: None,
            default: None,
            comment: None,
            array: false,
            collation: None,
            identity_start: start.map(str::to_owned),
            identity_step: step.map(str::to_owned),
            domain: false,
            own_default: None,
            own_not_null: false,
        };
        // Firebird 3 starts at 0, 4 and 5 at 1.
        assert_eq!(identity_options(&identity(Some("0"), Some("1")), "0"), "");
        assert_eq!(identity_options(&identity(Some("1"), Some("1")), "1"), "");
        assert_eq!(identity_options(&identity(Some("100"), Some("1")), "1"), " (START WITH 100)");
        assert_eq!(identity_options(&identity(Some("1"), Some("1")), "0"), " (START WITH 1)");
        assert_eq!(identity_options(&identity(Some("1"), Some("5")), "1"), " (INCREMENT BY 5)");
        assert_eq!(identity_options(&identity(Some("7"), Some("-2")), "1"), " (START WITH 7 INCREMENT BY -2)");
        assert_eq!(identity_options(&identity(None, None), "1"), "");
    }

    #[test]
    fn rules_are_written_as_sql_and_the_default_is_left_out() {
        assert_eq!(rule("CASCADE").as_deref(), Some("CASCADE"));
        assert_eq!(rule("SET NULL").as_deref(), Some("SET NULL"));
        assert_eq!(rule("RESTRICT"), None);
        assert_eq!(rule("NO ACTION"), None);
    }

    #[test]
    fn an_index_is_created_with_its_direction_and_state() {
        let index = IndexInfo {
            name: "I\"1".into(),
            unique: true,
            descending: true,
            inactive: true,
            system: false,
            keys: vec!["A".into(), "B".into()],
            expression: None,
        };
        assert_eq!(
            index.create("T"),
            "CREATE UNIQUE DESCENDING INDEX \"I\"\"1\" ON \"T\" (\"A\", \"B\");\nALTER INDEX \"I\"\"1\" INACTIVE;"
        );
        let expression = IndexInfo {
            name: "IX".into(),
            unique: false,
            descending: false,
            inactive: false,
            system: false,
            keys: Vec::new(),
            expression: Some("(UPPER(NAME))".into()),
        };
        assert_eq!(expression.create("T"), "CREATE INDEX \"IX\" ON \"T\" COMPUTED BY (UPPER(NAME));");
    }
}
