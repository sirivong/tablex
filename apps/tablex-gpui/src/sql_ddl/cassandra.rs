//! Cassandra and ScyllaDB DDL (CQL). Not transactional: a change-set runs statement by statement and stops at the first error.
//!
//! A table lives in a keyspace (the navigator's database, which a [`TableId`] carries as its schema) and always has a primary key: its
//! first column is the partition key and the others, in order, are the clustering columns. What CQL cannot change is refused with a
//! message: a column's type, a name that is not a key column, a primary key of a table that exists, a foreign key, a NOT NULL, a
//! default, an identity. A keyspace is made with a replication strategy, which is a statement of its own, so keyspaces are made and
//! dropped in a SQL tab.

use super::{
    ident, literal, objects, table_sql, type_sql, Change, ColumnSpec, DdlCapabilities, DdlDialect, DdlError, ForeignKeySpec,
    ObjectCapabilities, TableId,
};
use crate::sql_table::SqlDialect;

pub(super) struct Cassandra;

fn refuse(what: &str) -> DdlError {
    DdlError::Unsupported(format!("CQL cannot change {what} from here; a table's definition is made once, and a SQL tab takes the statements it does have."))
}

impl Cassandra {
    /// `"name" type`: a column holds NULL unless it is in the key, and has no default and no identity.
    fn column_definition(&self, column: &ColumnSpec) -> Result<String, DdlError> {
        if column.auto_increment {
            return Err(DdlError::Unsupported(format!("CQL has no identity column ({}).", column.name)));
        }
        if column.default.as_deref().is_some_and(|default| !default.trim().is_empty()) {
            return Err(DdlError::Unsupported(format!("CQL cannot give the column {} a default value.", column.name)));
        }
        Ok(format!("{} {}", ident(self, "column", &column.name)?, type_sql(self, &column.data_type)?))
    }
}

impl DdlDialect for Cassandra {
    fn flavor(&self) -> super::Flavor {
        super::Flavor::Cassandra
    }

    fn label(&self) -> &'static str {
        "Cassandra"
    }

    fn quoting(&self) -> SqlDialect {
        SqlDialect::CASSANDRA
    }

    fn transactional(&self) -> bool {
        false
    }

    /// A table is `"keyspace"."table"`: the keyspace is the navigator's database.
    fn schema_is_database(&self) -> bool {
        true
    }

    /// A keyspace or a table name has at most 48 characters.
    fn max_identifier_length(&self) -> Option<usize> {
        Some(48)
    }

    /// CQL folds an unquoted name to lower case, and the app always quotes: names are exact.
    fn capabilities(&self) -> DdlCapabilities {
        DdlCapabilities { indexes: true, foreign_keys: false, primary_key_edit: false, column_comments: false, alter_column: false }
    }

    fn object_capabilities(&self) -> ObjectCapabilities {
        ObjectCapabilities {
            drop_cascade: false,
            truncate_statement: true,
            truncate_options: false,
            drop_list: false,
            truncate_list: false,
            rename_view: false,
            materialized_views: true,
            create_namespace: &[],
            drop_namespace: &[],
            rename_namespace: &[],
        }
    }

    fn common_types(&self) -> &'static [&'static str] {
        &[
            "text",
            "int",
            "bigint",
            "smallint",
            "tinyint",
            "varint",
            "decimal",
            "double",
            "float",
            "boolean",
            "uuid",
            "timeuuid",
            "timestamp",
            "date",
            "time",
            "blob",
            "inet",
            "list<text>",
            "set<text>",
            "map<text, text>",
        ]
    }

    fn statements(&self, change: &Change, _inline: &[ForeignKeySpec]) -> Result<Vec<String>, DdlError> {
        Ok(match change {
            Change::CreateTable { table, columns, primary_key, comment } => {
                if columns.is_empty() {
                    return Err(DdlError::Invalid(format!("Table {table} has no column.")));
                }
                if primary_key.is_empty() {
                    return Err(DdlError::Invalid(format!(
                        "Table {table} needs a primary key: a CQL table has none by default. The first key column is the partition key, the others are clustering columns."
                    )));
                }
                let mut definitions = columns.iter().map(|column| self.column_definition(column)).collect::<Result<Vec<_>, _>>()?;
                let key = primary_key.iter().map(|name| ident(self, "column", name)).collect::<Result<Vec<_>, _>>()?;
                definitions.push(format!("PRIMARY KEY ({})", key.join(", ")));
                let comment = match comment.as_deref().filter(|comment| !comment.is_empty()) {
                    Some(comment) => format!("\nWITH comment = {}", literal(self, comment)),
                    None => String::new(),
                };
                vec![format!("CREATE TABLE {} (\n  {}\n){comment}", table_sql(self, table)?, definitions.join(",\n  "))]
            }
            Change::DropTable { table, cascade } => vec![objects::drop_statement(self, "TABLE", table, *cascade)?],
            Change::DropView { table, materialized: true, cascade } => {
                vec![objects::drop_statement(self, "MATERIALIZED VIEW", table, *cascade)?]
            }
            Change::DropView { .. } | Change::RenameView { .. } => return Err(refuse("a view (CQL has materialized views only, and no rename)")),
            Change::RenameTable { .. } => return Err(refuse("the name of a table")),
            Change::TruncateTable { table, restart_identity, cascade } => objects::truncate_statements(self, table, *restart_identity, *cascade)?,
            Change::CreateNamespace { .. } | Change::DropNamespace { .. } | Change::RenameNamespace { .. } => {
                return Err(DdlError::Unsupported("A keyspace is made with a replication strategy, and dropped with its data: write CREATE KEYSPACE or DROP KEYSPACE in a SQL tab.".into()))
            }
            Change::AddColumn { table, column } => {
                vec![format!("ALTER TABLE {} ADD {}", table_sql(self, table)?, self.column_definition(column)?)]
            }
            Change::DropColumn { table, column } => {
                vec![format!("ALTER TABLE {} DROP {}", table_sql(self, table)?, ident(self, "column", column)?)]
            }
            Change::RenameColumn { .. } => return Err(refuse("the name of a column (only a key column can be renamed, and not from here)")),
            Change::AlterColumn { table, from, to } => {
                let clean = |default: &Option<String>| default.as_deref().map(str::trim).filter(|default| !default.is_empty()).map(str::to_owned);
                if from.data_type.trim() != to.data_type.trim() {
                    return Err(refuse(&format!("the type of a column ({table}.{}); add a column of the type, copy the values and drop this one", to.name)));
                }
                if clean(&from.default) != clean(&to.default) || from.auto_increment != to.auto_increment || from.nullable != to.nullable {
                    return Err(DdlError::Unsupported(format!("CQL has no default, identity or NOT NULL to change ({table}.{}).", to.name)));
                }
                Vec::new()
            }
            Change::SetPrimaryKey { .. } => return Err(refuse("the primary key of a table")),
            Change::CreateIndex { table, index } => {
                let [column] = index.columns.as_slice() else {
                    return Err(DdlError::Unsupported("A CQL secondary index covers one column.".into()));
                };
                if index.unique {
                    return Err(DdlError::Unsupported("A CQL secondary index is not unique: a unique value is a primary key.".into()));
                }
                objects::checked_name(self, "index", &index.name)?;
                vec![format!("CREATE INDEX {} ON {} ({})", ident(self, "index", &index.name)?, table_sql(self, table)?, ident(self, "column", column)?)]
            }
            Change::DropIndex { table, name } => {
                let keyspace = TableId { schema: table.schema.clone(), name: name.clone() };
                vec![format!("DROP INDEX {}", table_sql(self, &keyspace)?)]
            }
            Change::AddForeignKey { .. } | Change::DropForeignKey { .. } => return Err(refuse("a foreign key (CQL has none)")),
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
        dialect_for(ConnectionKind::Cassandra).expect("Cassandra has a DDL dialect")
    }

    fn column(name: &str, data_type: &str) -> ColumnSpec {
        ColumnSpec { name: name.into(), data_type: data_type.into(), nullable: true, ..ColumnSpec::default() }
    }

    fn sql(change: Change) -> Vec<String> {
        dialect().statements(&change, &[]).expect("statements")
    }

    fn refused(change: Change) -> String {
        dialect().statements(&change, &[]).expect_err("is refused").to_string()
    }

    fn table() -> TableId {
        TableId::new(Some("shop"), "orders")
    }

    #[test]
    fn a_table_is_created_with_its_key_and_a_table_without_one_is_refused() {
        assert_eq!(
            sql(Change::CreateTable {
                table: table(),
                columns: vec![column("tenant", "int"), column("placed", "timestamp"), column("note", "text")],
                primary_key: vec!["tenant".into(), "placed".into()],
                comment: Some("it's".into()),
            }),
            ["CREATE TABLE \"shop\".\"orders\" (\n  \"tenant\" int,\n  \"placed\" timestamp,\n  \"note\" text,\n  PRIMARY KEY (\"tenant\", \"placed\")\n)\nWITH comment = 'it''s'"]
        );
        assert!(refused(Change::CreateTable { table: table(), columns: vec![column("a", "int")], primary_key: vec![], comment: None }).contains("primary key"));
        let mut defaulted = column("qty", "int");
        defaulted.default = Some("0".into());
        assert!(refused(Change::AddColumn { table: table(), column: defaulted }).contains("default"));
    }

    #[test]
    fn columns_indexes_and_objects_take_the_statements_cql_has_and_refuse_the_rest() {
        assert_eq!(sql(Change::AddColumn { table: table(), column: column("qty", "int") }), ["ALTER TABLE \"shop\".\"orders\" ADD \"qty\" int"]);
        assert_eq!(sql(Change::DropColumn { table: table(), column: "qty".into() }), ["ALTER TABLE \"shop\".\"orders\" DROP \"qty\""]);
        assert_eq!(sql(Change::DropTable { table: table(), cascade: false }), ["DROP TABLE \"shop\".\"orders\""]);
        assert_eq!(sql(Change::DropView { table: table(), materialized: true, cascade: false }), ["DROP MATERIALIZED VIEW \"shop\".\"orders\""]);
        assert_eq!(sql(Change::TruncateTable { table: table(), restart_identity: false, cascade: false }), ["TRUNCATE TABLE \"shop\".\"orders\""]);
        assert_eq!(
            sql(Change::CreateIndex { table: table(), index: IndexSpec { name: "by_note".into(), columns: vec!["note".into()], unique: false } }),
            ["CREATE INDEX \"by_note\" ON \"shop\".\"orders\" (\"note\")"]
        );
        assert_eq!(sql(Change::DropIndex { table: table(), name: "by_note".into() }), ["DROP INDEX \"shop\".\"by_note\""]);
        assert!(sql(Change::AlterColumn { table: table(), from: column("qty", "int"), to: column("qty", "int") }).is_empty());
        assert!(refused(Change::AlterColumn { table: table(), from: column("qty", "int"), to: column("qty", "bigint") }).contains("type"));
        assert!(refused(Change::CreateIndex { table: table(), index: IndexSpec { name: "u".into(), columns: vec!["a".into()], unique: true } }).contains("unique"));
        assert!(refused(Change::CreateIndex { table: table(), index: IndexSpec { name: "u".into(), columns: vec!["a".into(), "b".into()], unique: false } }).contains("one column"));
        assert!(refused(Change::RenameTable { table: table(), to: "o2".into() }).contains("name of a table"));
        assert!(refused(Change::SetPrimaryKey { table: table(), columns: vec!["id".into()], previous: None }).contains("primary key"));
        assert!(refused(Change::DropForeignKey { table: table(), name: "fk".into() }).contains("foreign key"));
        assert!(refused(Change::CreateNamespace { kind: NamespaceKind::Database, name: "k".into() }).contains("SQL tab"));
        assert!(refused(Change::DropTable { table: table(), cascade: true }).contains("CASCADE"));
    }

    #[test]
    fn names_are_quoted_and_a_change_set_is_not_one_transaction() {
        let hostile = TableId::new(Some("k"), "o\"; DROP TABLE x; --");
        assert_eq!(sql(Change::DropTable { table: hostile, cascade: false }), ["DROP TABLE \"k\".\"o\"\"; DROP TABLE x; --\""]);
        let d = dialect();
        assert!(!d.transactional() && d.schema_is_database());
        assert_eq!(d.max_identifier_length(), Some(48));
    }
}
