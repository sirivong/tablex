//! Catalog queries over the metadata attachment, shared by the navigator, `describe_object` and the
//! mutation code. They read the `RDB$` system tables, so a user sees what the user may see. Names are
//! spliced as escaped literals ([`lit`]) or quoted identifiers.
//!
//! Firebird before 6 has no schemas: a database holds its objects directly (the navigator's
//! `database` level is that database and the objects hang under it). Firebird 6 adds schemas, which
//! this driver does not read: its catalog tables carry `RDB$SCHEMA_NAME` columns and a name is no longer
//! unique by itself. Firebird folds an unquoted name to upper case, so the names in the catalog are
//! upper case unless the object was created with a quoted name. A request names an object the way the
//! navigator printed it; [`resolve`] also finds the object by the unquoted spelling a user types
//! (`items` for `ITEMS`) when no object has exactly that name.

use crate::conn::{int, lit, opt_text, raw_text, rows, text, Area, CatalogRow};
use engine_driver_kit::api::sql::TableColumn;
use engine_driver_kit::BackendError;
use rsfbclient::SimpleConnection;
use std::collections::HashMap;

/// What kind of relation an object is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelationKind {
    /// A table, an external table or a global temporary table.
    Table,
    View,
    /// A virtual table of the monitoring tables (`MON$`): read only.
    Virtual,
}

/// A table-like catalog object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Object {
    pub name: String,
    pub kind: RelationKind,
    /// `RDB$` and `MON$` tables, and what the engine made.
    pub system: bool,
    /// `RDB$RELATION_TYPE` 4 or 5.
    pub temporary: bool,
    pub external: bool,
}

/// The table, view or system table `object`; `None` when there is none.
pub(crate) fn resolve(connection: &mut SimpleConnection, area: Area, object: &str) -> Result<Option<Object>, BackendError> {
    let found = rows(
        connection,
        area,
        &format!(
            "SELECT RDB$RELATION_NAME, RDB$RELATION_TYPE, RDB$SYSTEM_FLAG FROM RDB$RELATIONS \
             WHERE RDB$RELATION_NAME IN ({}, {}) \
             ORDER BY CASE WHEN RDB$RELATION_NAME = {} THEN 0 ELSE 1 END ROWS 1",
            lit(object),
            lit(&object.to_uppercase()),
            lit(object)
        ),
    )?;
    Ok(found.first().map(|row| {
        let relation_type = int(row, 1);
        Object {
            name: text(row, 0),
            kind: match relation_type {
                1 => RelationKind::View,
                3 => RelationKind::Virtual,
                _ => RelationKind::Table,
            },
            system: int(row, 2) != 0 || relation_type == 3,
            temporary: matches!(relation_type, 4 | 5),
            external: relation_type == 2,
        }
    }))
}

/// What the catalog says about one column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnInfo {
    pub name: String,
    /// The type as `CREATE TABLE` writes it: the domain's name for a column of a domain,
    /// `VARCHAR(30)`, `NUMERIC(18,2)`, `INTEGER[1:3]`.
    pub data_type: String,
    /// The type's own name (`INTEGER`, `NUMERIC`, `VARCHAR`, `BLOB TEXT`, ...), whatever the domain.
    pub base_type: String,
    /// The type of the column with its charset for `CREATE TABLE` (`VARCHAR(30) CHARACTER SET UTF8`);
    /// a domain's name is kept as it is.
    pub ddl_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    /// `GENERATED ... AS IDENTITY`.
    pub identity: bool,
    /// `GENERATED ALWAYS` identity (`false`: by default).
    pub identity_always: bool,
    /// `COMPUTED BY`.
    pub generated: bool,
    /// The expression of a computed column (`(PRICE * QTY)`).
    pub computed: Option<String>,
    pub default: Option<String>,
    pub comment: Option<String>,
    /// An array: not writable through text.
    pub array: bool,
    /// The collation of a text column when it is not its character set's own (`UNICODE_CI`); for a column of a domain, the one the
    /// column itself names.
    pub collation: Option<String>,
    /// The first value (`START WITH`) and the step (`INCREMENT BY`) of an identity column's generator.
    pub identity_start: Option<String>,
    pub identity_step: Option<String>,
    /// The column is of a domain; its default and its `NOT NULL` may be the domain's, which the column's DDL does not repeat.
    pub domain: bool,
    /// The column's own default, and whether the column itself says `NOT NULL` (what is not the domain's).
    pub own_default: Option<String>,
    pub own_not_null: bool,
}

impl ColumnInfo {
    pub(crate) fn detail(&self) -> TableColumn {
        TableColumn {
            name: self.name.clone(),
            data_type: self.data_type.clone(),
            nullable: self.nullable,
            primary_key: self.primary_key,
            is_generated: Some(self.generated),
            default_expression: self.default.clone().or_else(|| self.computed.clone()),
            auto_increment: Some(self.identity),
            comment: self.comment.clone(),
            attributes: None,
        }
    }
}

/// The charset's id of `OCTETS`.
const OCTETS: i64 = 1;

/// The type of a field as the catalog stores it, as `CREATE TABLE` writes it. Returns
/// `(type, base type, type with its charset)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn display_type(
    field_type: i64,
    sub_type: i64,
    scale: i64,
    length: i64,
    char_length: i64,
    precision: i64,
    charset_id: i64,
    charset: Option<&str>,
) -> (String, String, String) {
    let fixed = |name: &str, digits: i64| -> (String, String) {
        if sub_type == 1 || sub_type == 2 || scale != 0 {
            let kind = if sub_type == 2 { "DECIMAL" } else { "NUMERIC" };
            let precision = if precision > 0 { precision } else { digits };
            (format!("{kind}({precision},{})", -scale), kind.to_owned())
        } else {
            (name.to_owned(), name.to_owned())
        }
    };
    let (plain, base) = match field_type {
        7 => fixed("SMALLINT", 4),
        8 => fixed("INTEGER", 9),
        16 => fixed("BIGINT", 18),
        26 => fixed("INT128", 38),
        10 => ("FLOAT".to_owned(), "FLOAT".to_owned()),
        27 => ("DOUBLE PRECISION".to_owned(), "DOUBLE PRECISION".to_owned()),
        12 => ("DATE".to_owned(), "DATE".to_owned()),
        13 => ("TIME".to_owned(), "TIME".to_owned()),
        35 => ("TIMESTAMP".to_owned(), "TIMESTAMP".to_owned()),
        28 => ("TIME WITH TIME ZONE".to_owned(), "TIME WITH TIME ZONE".to_owned()),
        29 => ("TIMESTAMP WITH TIME ZONE".to_owned(), "TIMESTAMP WITH TIME ZONE".to_owned()),
        23 => ("BOOLEAN".to_owned(), "BOOLEAN".to_owned()),
        24 => ("DECFLOAT(16)".to_owned(), "DECFLOAT".to_owned()),
        25 => ("DECFLOAT(34)".to_owned(), "DECFLOAT".to_owned()),
        14 | 37 => {
            let name = if field_type == 14 { "CHAR" } else { "VARCHAR" };
            let size = if char_length > 0 { char_length } else { length };
            if charset_id == OCTETS {
                let name = if field_type == 14 { "BINARY" } else { "VARBINARY" };
                (format!("{name}({length})"), name.to_owned())
            } else {
                (format!("{name}({size})"), name.to_owned())
            }
        }
        261 => match sub_type {
            1 => ("BLOB SUB_TYPE TEXT".to_owned(), "BLOB TEXT".to_owned()),
            0 => ("BLOB SUB_TYPE BINARY".to_owned(), "BLOB BINARY".to_owned()),
            other => (format!("BLOB SUB_TYPE {other}"), "BLOB".to_owned()),
        },
        other => (format!("TYPE {other}"), "UNKNOWN".to_owned()),
    };
    let with_charset = match (field_type, charset) {
        (14 | 37, Some(name)) if charset_id != OCTETS => format!("{plain} CHARACTER SET {name}"),
        (261, Some(name)) if sub_type == 1 => format!("{plain} CHARACTER SET {name}"),
        _ => plain.clone(),
    };
    (plain, base, with_charset)
}

/// Which columns a [`columns_sql`] statement selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnScope<'a> {
    /// One object.
    Object { name: &'a str },
    /// Every table and view of the database, by table name then column position, at most `limit`
    /// columns, after `(table, position)` when given. The two extra cells are the table name and the
    /// position.
    Schema {
        after: Option<(&'a str, i64)>,
        limit: usize,
    },
}

/// The statement behind [`columns`] and [`schema_columns`]: the same select list (cells 0 to 21) for
/// both, so a column is the same whichever way it was asked for.
pub(crate) fn columns_sql(scope: ColumnScope<'_>) -> String {
    let (filter, order, limit, extra) = match scope {
        ColumnScope::Object { name } => (
            format!("rf.RDB$RELATION_NAME = {}", lit(name)),
            "ORDER BY rf.RDB$FIELD_POSITION".to_owned(),
            String::new(),
            "",
        ),
        ColumnScope::Schema { after, limit } => (
            format!(
                "COALESCE(r.RDB$SYSTEM_FLAG, 0) = 0 AND r.RDB$RELATION_TYPE IN (0, 1, 4, 5){}",
                match after {
                    Some((table, position)) => format!(
                        " AND (rf.RDB$RELATION_NAME > {0} OR (rf.RDB$RELATION_NAME = {0} AND rf.RDB$FIELD_POSITION > {position}))",
                        lit(table)
                    ),
                    None => String::new(),
                }
            ),
            "ORDER BY rf.RDB$RELATION_NAME, rf.RDB$FIELD_POSITION".to_owned(),
            format!(" FETCH FIRST {limit} ROWS ONLY"),
            ", rf.RDB$RELATION_NAME, rf.RDB$FIELD_POSITION",
        ),
    };
    format!(
        "SELECT rf.RDB$FIELD_NAME, f.RDB$FIELD_TYPE, f.RDB$FIELD_SUB_TYPE, f.RDB$FIELD_SCALE, f.RDB$FIELD_LENGTH, \
           f.RDB$CHARACTER_LENGTH, f.RDB$FIELD_PRECISION, f.RDB$CHARACTER_SET_ID, rf.RDB$NULL_FLAG, f.RDB$NULL_FLAG, \
           rf.RDB$DEFAULT_SOURCE, f.RDB$DEFAULT_SOURCE, rf.RDB$DESCRIPTION, f.RDB$COMPUTED_SOURCE, rf.RDB$IDENTITY_TYPE, \
           f.RDB$FIELD_NAME, f.RDB$DIMENSIONS, cs.RDB$CHARACTER_SET_NAME, \
           CASE WHEN EXISTS (SELECT 1 FROM RDB$RELATION_CONSTRAINTS rc JOIN RDB$INDEX_SEGMENTS s ON s.RDB$INDEX_NAME = rc.RDB$INDEX_NAME \
             WHERE rc.RDB$CONSTRAINT_TYPE = 'PRIMARY KEY' AND rc.RDB$RELATION_NAME = rf.RDB$RELATION_NAME AND s.RDB$FIELD_NAME = rf.RDB$FIELD_NAME) \
             THEN 1 ELSE 0 END, \
           (SELECT c.RDB$COLLATION_NAME FROM RDB$COLLATIONS c WHERE c.RDB$CHARACTER_SET_ID = f.RDB$CHARACTER_SET_ID AND c.RDB$COLLATION_ID = \
             CASE WHEN f.RDB$FIELD_NAME STARTING WITH 'RDB$' THEN COALESCE(rf.RDB$COLLATION_ID, f.RDB$COLLATION_ID) ELSE rf.RDB$COLLATION_ID END), \
           (SELECT g.RDB$INITIAL_VALUE FROM RDB$GENERATORS g WHERE g.RDB$GENERATOR_NAME = rf.RDB$GENERATOR_NAME), \
           (SELECT g.RDB$GENERATOR_INCREMENT FROM RDB$GENERATORS g WHERE g.RDB$GENERATOR_NAME = rf.RDB$GENERATOR_NAME){extra} \
         FROM RDB$RELATION_FIELDS rf \
         JOIN RDB$FIELDS f ON f.RDB$FIELD_NAME = rf.RDB$FIELD_SOURCE \
         JOIN RDB$RELATIONS r ON r.RDB$RELATION_NAME = rf.RDB$RELATION_NAME \
         LEFT JOIN RDB$CHARACTER_SETS cs ON cs.RDB$CHARACTER_SET_ID = f.RDB$CHARACTER_SET_ID \
         WHERE {filter} {order}{limit}"
    )
}

/// A column from a row of [`columns_sql`]. `dimensions` is the `[lo:hi, ...]` of an array's field.
pub(crate) fn column_info(row: &CatalogRow, dimensions: &HashMap<String, String>) -> ColumnInfo {
    let field = text(row, 15);
    let domain = !["RDB$", "MON$", "SEC$"].iter().any(|prefix| field.starts_with(prefix));
    let (plain, base, with_charset) = display_type(
        int(row, 1),
        int(row, 2),
        int(row, 3),
        int(row, 4),
        int(row, 5),
        int(row, 6),
        int(row, 7),
        opt_text(row, 17).as_deref(),
    );
    let array = int(row, 16) > 0;
    let bounds = dimensions.get(&field).cloned().unwrap_or_default();
    let (data_type, ddl_type) = if domain {
        (quote_domain(&field), quote_domain(&field))
    } else {
        // The bounds follow the size, the character set follows the bounds: `VARCHAR(15)[1:5] CHARACTER SET UTF8`.
        (format!("{plain}{bounds}"), format!("{plain}{bounds}{}", &with_charset[plain.len()..]))
    };
    let computed = raw_text(row, 13).map(|source| source.trim().to_owned()).filter(|source| !source.is_empty());
    let default_of = |index: usize| {
        raw_text(row, index)
            .map(|source| {
                let source = source.trim();
                // The source keeps its `DEFAULT` keyword.
                source
                    .get(..8)
                    .filter(|head| head.eq_ignore_ascii_case("default "))
                    .map_or(source, |_| source[8..].trim())
                    .to_owned()
            })
            .filter(|source| !source.is_empty())
    };
    let identity_type = opt_text(row, 14).and_then(|value| value.trim().parse::<i64>().ok());
    ColumnInfo {
        name: text(row, 0),
        data_type,
        base_type: if array { "ARRAY".to_owned() } else { base },
        ddl_type,
        nullable: int(row, 8) != 1 && int(row, 9) != 1,
        primary_key: int(row, 18) == 1,
        identity: identity_type.is_some(),
        identity_always: identity_type == Some(0),
        generated: computed.is_some(),
        computed,
        default: default_of(10).or_else(|| default_of(11)),
        own_default: default_of(10),
        own_not_null: int(row, 8) == 1,
        domain,
        comment: raw_text(row, 12).map(|comment| comment.trim().to_owned()).filter(|comment| !comment.is_empty()),
        array,
        // The character set's own collation has the character set's name: nothing to say.
        collation: opt_text(row, 19).filter(|collation| opt_text(row, 17).as_deref() != Some(collation.as_str())),
        identity_start: identity_type.and(opt_text(row, 20)),
        identity_step: identity_type.and(opt_text(row, 21)),
    }
}

fn quote_domain(name: &str) -> String {
    // An all-upper-case name with no odd characters is written as it is.
    if !name.is_empty()
        && name.chars().next().is_some_and(|ch| ch.is_ascii_uppercase())
        && name.chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_' || ch == '$')
    {
        name.to_owned()
    } else {
        crate::sql::quoted(name)
    }
}

/// The `[lo:hi, ...]` of each array field named in the rows.
fn array_bounds(connection: &mut SimpleConnection, area: Area, fields: &[String]) -> Result<HashMap<String, String>, BackendError> {
    if fields.is_empty() {
        return Ok(HashMap::new());
    }
    let list = fields.iter().map(|field| lit(field)).collect::<Vec<_>>().join(", ");
    let found = rows(
        connection,
        area,
        &format!(
            "SELECT RDB$FIELD_NAME, RDB$LOWER_BOUND, RDB$UPPER_BOUND FROM RDB$FIELD_DIMENSIONS \
             WHERE RDB$FIELD_NAME IN ({list}) ORDER BY RDB$FIELD_NAME, RDB$DIMENSION"
        ),
    )?;
    let mut bounds: HashMap<String, Vec<String>> = HashMap::new();
    for row in &found {
        bounds
            .entry(text(row, 0))
            .or_default()
            .push(format!("{}:{}", int(row, 1), int(row, 2)));
    }
    Ok(bounds.into_iter().map(|(field, list)| (field, format!("[{}]", list.join(", ")))).collect())
}

fn infos(connection: &mut SimpleConnection, area: Area, found: &[CatalogRow]) -> Result<Vec<ColumnInfo>, BackendError> {
    let arrays: Vec<String> = found
        .iter()
        .filter(|row| int(row, 16) > 0)
        .map(|row| text(row, 15))
        .collect();
    let bounds = array_bounds(connection, area, &arrays)?;
    Ok(found.iter().map(|row| column_info(row, &bounds)).collect())
}

/// Columns of a table or view in ordinal order; empty when it does not exist.
pub(crate) fn columns(connection: &mut SimpleConnection, area: Area, object: &str) -> Result<Vec<ColumnInfo>, BackendError> {
    let found = rows(connection, area, &columns_sql(ColumnScope::Object { name: object }))?;
    infos(connection, area, &found)
}

/// One page of the columns of every table and view: `(table, position, column)`, at most `limit` of
/// them, by table name then position, after `after` when given.
pub(crate) fn schema_columns(
    connection: &mut SimpleConnection,
    area: Area,
    after: Option<(&str, i64)>,
    limit: usize,
) -> Result<Vec<(String, i64, ColumnInfo)>, BackendError> {
    let found = rows(connection, area, &columns_sql(ColumnScope::Schema { after, limit }))?;
    let infos = infos(connection, area, &found)?;
    Ok(found
        .iter()
        .zip(infos)
        .map(|(row, info)| (text(row, 22), int(row, 23), info))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[Option<&str>]) -> CatalogRow {
        cells.iter().map(|cell| cell.map(str::to_owned)).collect()
    }

    #[test]
    fn types_print_the_way_create_table_writes_them() {
        let t = |field_type, sub_type, scale, length, chars, precision, charset: i64, name: Option<&str>| {
            display_type(field_type, sub_type, scale, length, chars, precision, charset, name)
        };
        assert_eq!(t(8, 0, 0, 4, 0, 0, 0, None).0, "INTEGER");
        assert_eq!(t(7, 0, 0, 2, 0, 0, 0, None).0, "SMALLINT");
        assert_eq!(t(16, 1, -2, 8, 0, 18, 0, None).0, "NUMERIC(18,2)");
        assert_eq!(t(8, 2, -2, 4, 0, 9, 0, None).0, "DECIMAL(9,2)");
        assert_eq!(t(26, 1, -10, 16, 0, 38, 0, None).0, "NUMERIC(38,10)");
        assert_eq!(t(26, 0, 0, 16, 0, 0, 0, None).0, "INT128");
        let (plain, base, ddl) = t(37, 0, 0, 120, 30, 0, 4, Some("UTF8"));
        assert_eq!((plain.as_str(), base.as_str(), ddl.as_str()), ("VARCHAR(30)", "VARCHAR", "VARCHAR(30) CHARACTER SET UTF8"));
        assert_eq!(t(14, 0, 0, 4, 0, 0, 1, Some("OCTETS")).0, "BINARY(4)");
        assert_eq!(t(37, 0, 0, 8, 0, 0, 1, Some("OCTETS")).0, "VARBINARY(8)");
        assert_eq!(t(261, 1, 0, 8, 0, 0, 4, Some("UTF8")).2, "BLOB SUB_TYPE TEXT CHARACTER SET UTF8");
        assert_eq!(t(261, 0, 0, 8, 0, 0, 0, None).1, "BLOB BINARY");
        assert_eq!(t(25, 0, 0, 16, 0, 0, 0, None).0, "DECFLOAT(34)");
        assert_eq!(t(29, 0, 0, 12, 0, 0, 0, None).0, "TIMESTAMP WITH TIME ZONE");
        assert_eq!(t(23, 0, 0, 1, 0, 0, 0, None).1, "BOOLEAN");
    }

    #[test]
    fn both_column_statements_share_the_select_list() {
        let one = columns_sql(ColumnScope::Object { name: "T" });
        let all = columns_sql(ColumnScope::Schema { after: None, limit: 50 });
        let list = |sql: &str| sql[sql.find("rf.RDB$FIELD_NAME").unwrap()..sql.find(" FROM RDB$RELATION_FIELDS").unwrap()].to_owned();
        assert_eq!(list(&all).trim_end_matches(", rf.RDB$RELATION_NAME, rf.RDB$FIELD_POSITION"), list(&one));
        assert!(one.contains("rf.RDB$RELATION_NAME = 'T'") && one.ends_with("ORDER BY rf.RDB$FIELD_POSITION"), "{one}");
        assert!(all.ends_with("ORDER BY rf.RDB$RELATION_NAME, rf.RDB$FIELD_POSITION FETCH FIRST 50 ROWS ONLY"), "{all}");
        let next = columns_sql(ColumnScope::Schema { after: Some(("O'B", 3)), limit: 5 });
        assert!(next.contains("rf.RDB$RELATION_NAME > 'O''B'") && next.contains("rf.RDB$FIELD_POSITION > 3"), "{next}");
    }

    #[test]
    fn a_column_reads_its_domain_default_identity_and_key() {
        // name, type 8 INTEGER, no sub type, scale 0, length 4, chars, precision, charset, null flags, defaults,
        // description, computed, identity type, field source, dimensions, charset name, pk.
        let id = column_info(
            &row(&[
                Some("ID"), Some("8"), Some("0"), Some("0"), Some("4"), None, Some("0"), None, Some("1"), None, None, None, None, None,
                Some("1"), Some("RDB$1"), Some("0"), None, Some("1"),
            ]),
            &HashMap::new(),
        );
        assert!(!id.nullable && id.primary_key && id.identity && !id.identity_always);
        assert_eq!(id.data_type, "INTEGER");
        let price = column_info(
            &row(&[
                Some("PRICE"), Some("16"), Some("1"), Some("-2"), Some("8"), None, Some("12"), None, None, None, Some("DEFAULT 0 "), None,
                Some("the price"), None, None, Some("MONEY"), Some("0"), None, Some("0"),
            ]),
            &HashMap::new(),
        );
        assert_eq!(price.data_type, "MONEY");
        assert_eq!(price.base_type, "NUMERIC");
        assert_eq!(price.default.as_deref(), Some("0"));
        assert_eq!(price.comment.as_deref(), Some("the price"));
        let total = column_info(
            &row(&[
                Some("TOTAL"), Some("27"), Some("0"), Some("0"), Some("8"), None, None, None, None, None, None, None, None,
                Some("COMPUTED BY (PRICE * 2)"), None, Some("RDB$2"), Some("0"), None, Some("0"),
            ]),
            &HashMap::new(),
        );
        assert!(total.generated && !total.identity);
        assert_eq!(total.computed.as_deref(), Some("COMPUTED BY (PRICE * 2)"));
        let mut bounds = HashMap::new();
        bounds.insert("RDB$3".to_owned(), "[1:3]".to_owned());
        let array = column_info(
            &row(&[
                Some("A"), Some("8"), Some("0"), Some("0"), Some("4"), None, None, None, None, None, None, None, None, None, None,
                Some("RDB$3"), Some("1"), None, Some("0"),
            ]),
            &bounds,
        );
        assert!(array.array);
        assert_eq!((array.data_type.as_str(), array.base_type.as_str()), ("INTEGER[1:3]", "ARRAY"));
    }

    #[test]
    fn a_text_column_has_its_collation_unless_it_is_the_character_sets_own() {
        let text = |collation: Option<&str>| {
            column_info(
                &row(&[
                    Some("NAME"), Some("37"), Some("0"), Some("0"), Some("40"), Some("10"), None, Some("4"), None, None, None, None, None, None, None,
                    Some("RDB$5"), Some("0"), Some("UTF8"), Some("0"), collation,
                ]),
                &HashMap::new(),
            )
        };
        assert_eq!(text(Some("UNICODE_CI")).collation.as_deref(), Some("UNICODE_CI"));
        assert_eq!(text(Some("UTF8")).collation, None, "the character set's own collation has its name");
        assert_eq!(text(None).collation, None);
    }

    #[test]
    fn an_array_of_text_has_its_bounds_before_its_character_set() {
        let mut bounds = HashMap::new();
        bounds.insert("RDB$4".to_owned(), "[1:5]".to_owned());
        // VARCHAR(15) of UTF8 (4 bytes a character), an array of five.
        let names = column_info(
            &row(&[
                Some("NAMES"), Some("37"), Some("0"), Some("0"), Some("60"), Some("15"), None, Some("4"), None, None, None, None, None, None, None,
                Some("RDB$4"), Some("1"), Some("UTF8"), Some("0"),
            ]),
            &bounds,
        );
        assert_eq!(names.data_type, "VARCHAR(15)[1:5]");
        assert_eq!(names.ddl_type, "VARCHAR(15)[1:5] CHARACTER SET UTF8");
    }
}
