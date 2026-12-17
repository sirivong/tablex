//! Trino DDL. Not transactional: Trino has no transaction a statement of every connector joins, so a change-set runs statement by
//! statement and stops at the first error, and what ran stays applied.
//!
//! A table lives in a connector, and the connector decides what it can do: a `memory` table takes `ALTER TABLE ... ADD COLUMN`, an
//! Iceberg one also renames and drops columns, and neither has an index, a primary key or a foreign key. What a connector refuses it
//! says itself (`This connector does not support ...`), and the message is shown as it is. What the language has no word for is refused
//! here with a message: no default value (Trino's `DEFAULT` is not in `CREATE TABLE`), no `SET NOT NULL`, no key, no index, no
//! identity. Names are quoted with `"…"`; a table is `"schema"."table"` in the catalog the statement runs in (the navigator's database).

use super::{
    ident, literal, objects, table_sql, type_operand, type_sql, Change, ColumnSpec, DdlCapabilities, DdlDialect, DdlError,
    ForeignKeySpec, NamespaceKind, ObjectCapabilities, TableId,
};
use crate::sql_table::SqlDialect;

pub(super) struct Trino;

fn refuse(what: &str) -> DdlError {
    DdlError::Unsupported(format!("Trino has no {what} to change from here; a connector that has them takes them in a SQL tab."))
}

impl Trino {
    /// `"name" type [NOT NULL] [COMMENT 'x']`
    fn column_definition(&self, column: &ColumnSpec) -> Result<String, DdlError> {
        if column.auto_increment {
            return Err(DdlError::Unsupported(format!("Trino has no identity column ({}).", column.name)));
        }
        if column.default.as_deref().is_some_and(|default| !default.trim().is_empty()) {
            return Err(DdlError::Unsupported(format!("Trino cannot give the column {} a default value.", column.name)));
        }
        let mut sql = format!("{} {}", ident(self, "column", &column.name)?, type_sql(self, &column.data_type)?);
        if !column.nullable {
            sql.push_str(" NOT NULL");
        }
        if let Some(comment) = column.comment.as_deref().filter(|comment| !comment.is_empty()) {
            sql.push_str(&format!(" COMMENT {}", literal(self, comment)));
        }
        Ok(sql)
    }

    fn comment_on_column(&self, table: &TableId, column: &str, comment: &str) -> Result<String, DdlError> {
        let value = if comment.is_empty() { "NULL".to_owned() } else { literal(self, comment) };
        Ok(format!("COMMENT ON COLUMN {}.{} IS {value}", table_sql(self, table)?, ident(self, "column", column)?))
    }
}

impl DdlDialect for Trino {
    fn flavor(&self) -> super::Flavor {
        super::Flavor::Trino
    }

    fn label(&self) -> &'static str {
        "Trino"
    }

    fn quoting(&self) -> SqlDialect {
        SqlDialect::TRINO
    }

    fn transactional(&self) -> bool {
        false
    }

    fn schema_is_database(&self) -> bool {
        false
    }

    /// What a name may be is the connector's to say.
    fn max_identifier_length(&self) -> Option<usize> {
        None
    }

    /// Trino folds every name to lower case: `Orders` and `orders` are one table.
    fn name_rules(&self) -> super::NameRules {
        super::NameRules::IGNORE_CASE
    }

    fn capabilities(&self) -> DdlCapabilities {
        DdlCapabilities { indexes: false, foreign_keys: false, primary_key_edit: false, column_comments: true, alter_column: true }
    }

    fn object_capabilities(&self) -> ObjectCapabilities {
        ObjectCapabilities {
            drop_cascade: false,
            truncate_statement: true,
            truncate_options: false,
            drop_list: false,
            truncate_list: false,
            rename_view: true,
            materialized_views: true,
            create_namespace: &[NamespaceKind::Schema],
            drop_namespace: &[NamespaceKind::Schema],
            rename_namespace: &[NamespaceKind::Schema],
        }
    }

    fn common_types(&self) -> &'static [&'static str] {
        &[
            "integer",
            "bigint",
            "smallint",
            "tinyint",
            "decimal(18, 2)",
            "double",
            "real",
            "varchar",
            "varchar(255)",
            "char(1)",
            "boolean",
            "date",
            "time(3)",
            "timestamp(3)",
            "timestamp(3) with time zone",
            "varbinary",
            "uuid",
            "json",
            "array(varchar)",
        ]
    }

    fn statements(&self, change: &Change, _inline: &[ForeignKeySpec]) -> Result<Vec<String>, DdlError> {
        Ok(match change {
            Change::CreateTable { table, columns, primary_key, comment } => {
                if columns.is_empty() {
                    return Err(DdlError::Invalid(format!("Table {table} has no column.")));
                }
                if !primary_key.is_empty() {
                    return Err(refuse("primary key"));
                }
                let definitions = columns.iter().map(|column| self.column_definition(column)).collect::<Result<Vec<_>, _>>()?;
                let comment = match comment.as_deref().filter(|comment| !comment.is_empty()) {
                    Some(comment) => format!("\nCOMMENT {}", literal(self, comment)),
                    None => String::new(),
                };
                vec![format!("CREATE TABLE {} (\n  {}\n){comment}", table_sql(self, table)?, definitions.join(",\n  "))]
            }
            Change::DropTable { table, cascade } => vec![objects::drop_statement(self, "TABLE", table, *cascade)?],
            Change::DropView { table, materialized, cascade } => {
                vec![objects::drop_statement(self, objects::view_keyword(self, *materialized)?, table, *cascade)?]
            }
            Change::RenameTable { table, to } => {
                let target = TableId { schema: table.schema.clone(), name: to.clone() };
                objects::checked_name(self, "table", to)?;
                vec![format!("ALTER TABLE {} RENAME TO {}", table_sql(self, table)?, table_sql(self, &target)?)]
            }
            Change::RenameView { table, to, materialized } => {
                let keyword = objects::view_keyword(self, *materialized)?;
                objects::checked_name(self, "view", to)?;
                let target = TableId { schema: table.schema.clone(), name: to.clone() };
                vec![format!("ALTER {keyword} {} RENAME TO {}", table_sql(self, table)?, table_sql(self, &target)?)]
            }
            Change::TruncateTable { table, restart_identity, cascade } => objects::truncate_statements(self, table, *restart_identity, *cascade)?,
            Change::CreateNamespace { kind, name } => objects::create_namespace(self, *kind, name)?,
            Change::DropNamespace { kind, name, cascade } => objects::drop_namespace(self, *kind, name, *cascade)?,
            Change::RenameNamespace { kind, name, to } => {
                objects::rename_namespace(self, *kind, name, to, |keyword, from, to| format!("ALTER {keyword} {from} RENAME TO {to}"))?
            }
            Change::AddColumn { table, column } => {
                vec![format!("ALTER TABLE {} ADD COLUMN {}", table_sql(self, table)?, self.column_definition(column)?)]
            }
            Change::DropColumn { table, column } => {
                vec![format!("ALTER TABLE {} DROP COLUMN {}", table_sql(self, table)?, ident(self, "column", column)?)]
            }
            Change::RenameColumn { table, from, to } => vec![format!(
                "ALTER TABLE {} RENAME COLUMN {} TO {}",
                table_sql(self, table)?,
                ident(self, "column", from)?,
                objects::checked_name(self, "column", to)?
            )],
            Change::AlterColumn { table, from, to } => {
                let head = format!("ALTER TABLE {} ALTER COLUMN {}", table_sql(self, table)?, ident(self, "column", &to.name)?);
                let clean = |default: &Option<String>| default.as_deref().map(str::trim).filter(|default| !default.is_empty()).map(str::to_owned);
                if clean(&from.default) != clean(&to.default) {
                    return Err(DdlError::Unsupported(format!("Trino cannot give or take away a default value ({table}.{}).", to.name)));
                }
                if from.auto_increment != to.auto_increment {
                    return Err(DdlError::Unsupported(format!("Trino has no identity column ({table}.{}).", to.name)));
                }
                if from.nullable && !to.nullable {
                    return Err(DdlError::Unsupported(format!(
                        "Trino can make a column nullable (DROP NOT NULL) but not NOT NULL again ({table}.{}): add a column that is, copy the values and drop this one.",
                        to.name
                    )));
                }
                let mut statements = Vec::new();
                if from.data_type.trim() != to.data_type.trim() {
                    statements.push(format!("{head} SET DATA TYPE {}", type_operand(self, &from.data_type, &to.data_type)?));
                }
                if !from.nullable && to.nullable {
                    statements.push(format!("{head} DROP NOT NULL"));
                }
                if from.comment.as_deref().unwrap_or("") != to.comment.as_deref().unwrap_or("") {
                    statements.push(self.comment_on_column(table, &to.name, to.comment.as_deref().unwrap_or(""))?);
                }
                statements
            }
            Change::SetPrimaryKey { .. } => return Err(refuse("primary key")),
            Change::CreateIndex { .. } | Change::DropIndex { .. } => return Err(refuse("index")),
            Change::AddForeignKey { .. } | Change::DropForeignKey { .. } => return Err(refuse("foreign key")),
            Change::SyncRows { statements, .. } => return Ok(statements.clone()),
            Change::CopyRows { .. } => return super::duplicate::copy_rows_statements(self, change),
            Change::Account(account) => return self.account_statements(account, crate::sql_account::Reveal::Redacted),
            Change::Partition(partition) => return self.partition_statements(partition),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::connections::ConnectionKind;

    fn dialect() -> &'static dyn DdlDialect {
        dialect_for(ConnectionKind::Trino).expect("Trino has a DDL dialect")
    }

    fn column(name: &str, data_type: &str, nullable: bool) -> ColumnSpec {
        ColumnSpec { name: name.into(), data_type: data_type.into(), nullable, ..ColumnSpec::default() }
    }

    fn sql(change: Change) -> Vec<String> {
        dialect().statements(&change, &[]).expect("statements")
    }

    fn refused(change: Change) -> String {
        dialect().statements(&change, &[]).expect_err("is refused").to_string()
    }

    fn table() -> TableId {
        TableId::new(Some("sales"), "orders")
    }

    #[test]
    fn create_table_has_not_null_comments_and_no_key() {
        let mut note = column("note", "varchar(40)", true);
        note.comment = Some("it's free text".into());
        assert_eq!(
            sql(Change::CreateTable { table: table(), columns: vec![column("id", "bigint", false), note], primary_key: vec![], comment: Some("Orders".into()) }),
            ["CREATE TABLE \"sales\".\"orders\" (\n  \"id\" bigint NOT NULL,\n  \"note\" varchar(40) COMMENT 'it''s free text'\n)\nCOMMENT 'Orders'"]
        );
        assert!(refused(Change::CreateTable { table: table(), columns: vec![column("id", "bigint", false)], primary_key: vec!["id".into()], comment: None }).contains("primary key"));
        let mut with_default = column("qty", "integer", true);
        with_default.default = Some("0".into());
        assert!(refused(Change::AddColumn { table: table(), column: with_default }).contains("default"));
        let mut identity = column("id", "bigint", false);
        identity.auto_increment = true;
        assert!(refused(Change::AddColumn { table: table(), column: identity }).contains("identity"));
    }

    #[test]
    fn columns_are_added_dropped_renamed_and_altered_one_clause_at_a_time() {
        assert_eq!(sql(Change::AddColumn { table: table(), column: column("qty", "integer", true) }), ["ALTER TABLE \"sales\".\"orders\" ADD COLUMN \"qty\" integer"]);
        assert_eq!(sql(Change::DropColumn { table: table(), column: "qty".into() }), ["ALTER TABLE \"sales\".\"orders\" DROP COLUMN \"qty\""]);
        assert_eq!(
            sql(Change::RenameColumn { table: table(), from: "a".into(), to: "b".into() }),
            ["ALTER TABLE \"sales\".\"orders\" RENAME COLUMN \"a\" TO \"b\""]
        );
        let alter = |from: ColumnSpec, to: ColumnSpec| sql(Change::AlterColumn { table: table(), from, to });
        let head = "ALTER TABLE \"sales\".\"orders\" ALTER COLUMN \"qty\"";
        let plain = column("qty", "integer", true);
        assert_eq!(alter(plain.clone(), column("qty", "bigint", true)), [format!("{head} SET DATA TYPE bigint")]);
        assert_eq!(alter(column("qty", "integer", false), plain.clone()), [format!("{head} DROP NOT NULL")]);
        let mut commented = plain.clone();
        commented.comment = Some("pieces".into());
        assert_eq!(alter(plain.clone(), commented.clone()), ["COMMENT ON COLUMN \"sales\".\"orders\".\"qty\" IS 'pieces'"]);
        assert_eq!(alter(commented, plain.clone()), ["COMMENT ON COLUMN \"sales\".\"orders\".\"qty\" IS NULL"]);
        assert!(alter(plain.clone(), plain.clone()).is_empty());
        // What Trino cannot say is refused, and says what to do instead.
        let err = |from: ColumnSpec, to: ColumnSpec| dialect().statements(&Change::AlterColumn { table: table(), from, to }, &[]).unwrap_err().to_string();
        assert!(err(plain.clone(), column("qty", "integer", false)).contains("NOT NULL"));
        let mut defaulted = plain.clone();
        defaulted.default = Some("1".into());
        assert!(err(plain, defaulted).contains("default"));
    }

    #[test]
    fn objects_are_dropped_renamed_and_emptied_and_keys_and_indexes_are_refused() {
        assert_eq!(sql(Change::DropTable { table: table(), cascade: false }), ["DROP TABLE \"sales\".\"orders\""]);
        assert_eq!(sql(Change::DropView { table: table(), materialized: true, cascade: false }), ["DROP MATERIALIZED VIEW \"sales\".\"orders\""]);
        assert_eq!(sql(Change::RenameTable { table: table(), to: "o2".into() }), ["ALTER TABLE \"sales\".\"orders\" RENAME TO \"sales\".\"o2\""]);
        assert_eq!(
            sql(Change::RenameView { table: table(), to: "v2".into(), materialized: false }),
            ["ALTER VIEW \"sales\".\"orders\" RENAME TO \"sales\".\"v2\""]
        );
        assert_eq!(sql(Change::TruncateTable { table: table(), restart_identity: false, cascade: false }), ["TRUNCATE TABLE \"sales\".\"orders\""]);
        assert_eq!(sql(Change::CreateNamespace { kind: NamespaceKind::Schema, name: "s2".into() }), ["CREATE SCHEMA \"s2\""]);
        assert_eq!(sql(Change::DropNamespace { kind: NamespaceKind::Schema, name: "s2".into(), cascade: false }), ["DROP SCHEMA \"s2\""]);
        assert_eq!(
            sql(Change::RenameNamespace { kind: NamespaceKind::Schema, name: "s2".into(), to: "s3".into() }),
            ["ALTER SCHEMA \"s2\" RENAME TO \"s3\""]
        );
        assert!(refused(Change::DropTable { table: table(), cascade: true }).contains("CASCADE"));
        assert!(refused(Change::CreateNamespace { kind: NamespaceKind::Database, name: "d".into() }).contains("schema"));
        assert!(refused(Change::SetPrimaryKey { table: table(), columns: vec!["id".into()], previous: None }).contains("primary key"));
        assert!(refused(Change::CreateIndex { table: table(), index: IndexSpec { name: "ix".into(), columns: vec!["a".into()], unique: false } }).contains("index"));
        assert!(refused(Change::DropForeignKey { table: table(), name: "fk".into() }).contains("foreign key"));
    }

    #[test]
    fn names_are_quoted_a_quote_is_doubled_and_a_change_set_is_not_one_transaction() {
        let hostile = TableId::new(Some("s"), "o\"; DROP TABLE x; --");
        assert_eq!(sql(Change::DropTable { table: hostile, cascade: false }), ["DROP TABLE \"s\".\"o\"\"; DROP TABLE x; --\""]);
        let d = dialect();
        assert!(!d.transactional() && !d.schema_is_database());
        assert!(widens(Flavor::Trino, "integer", "bigint"));
        assert!(!widens(Flavor::Trino, "bigint", "integer"));
        assert!(widens(Flavor::Trino, "varchar(10)", "varchar"));
        assert!(widens(Flavor::Trino, "decimal(10,2)", "decimal(12,2)"));
        assert!(widens(Flavor::Trino, "real", "double"));
        assert!(widens(Flavor::Trino, "date", "timestamp(3)"));
        assert!(widens(Flavor::Trino, "timestamp(3)", "timestamp(6)"));
        assert!(!widens(Flavor::Trino, "timestamp(3) with time zone", "timestamp(3)"));
    }
}
