//! The SELECT a visual query stands for, in the dialect of its connection (no GPUI, no driver).
//!
//! * The first box is the `FROM`; every other box joins on the conditions of the joins between it and the boxes before it (a box no
//!   join reaches is `CROSS JOIN`ed). A join added to a box that comes after the one it keeps rows of reads from the other side, so
//!   its kind is flipped (`LEFT` <-> `RIGHT`) and the rows kept stay the same.
//! * A filter is what follows the column in a condition: `> 5`, `IN (1, 2)`. It goes after the column (aggregated, when the row has an
//!   aggregate) in `WHERE`, or in `HAVING` for an aggregate. The text is put there as the user typed it, and the user runs the
//!   statement: nothing is interpolated by tablex.
//! * `GROUP BY` is written when an aggregate is used beside plain columns: every plain column that is output or sorted.
//! * The limit is `TOP n` on SQL Server, a trailing `FETCH FIRST n ROWS ONLY` on Oracle, Db2 and Firebird and a trailing `LIMIT n` elsewhere.
//! * Oracle writes a table alias without `AS`.
//!
//! Identifiers are quoted by the connection kind's `DdlDialect` (backticks, brackets, double quotes), schemas included.

use super::super::*;
use super::model::{Aggregate, Builder, Engine, Join, JoinKind, Row, SortDir};
use crate::sql_ddl::{dialect_for, ident, table_sql, DdlDialect, TableId};

/// Why no statement can be written yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum Problem {
    /// No column is ticked as output.
    NoColumns,
    /// A name that cannot be quoted for the dialect.
    Name(String),
    /// The connection has no SQL dialect.
    NoDialect,
}

impl Problem {
    pub(in crate::app) fn text(&self) -> String {
        match self {
            Self::NoColumns => t!("query_builder.no_columns").into_owned(),
            Self::Name(error) => t!("query_builder.bad_name", error = error).into_owned(),
            Self::NoDialect => t!("query_builder.no_dialect").into_owned(),
        }
    }
}

struct Writer<'a> {
    engine: Engine,
    d: &'a dyn DdlDialect,
    builder: &'a Builder,
}

impl Writer<'_> {
    fn quote(&self, what: &str, name: &str) -> Result<String, Problem> {
        ident(self.d, what, name).map_err(|error| Problem::Name(error.to_string()))
    }

    /// `FROM` text of box `index`: the table, with its alias when that differs from the table's name.
    fn source(&self, index: usize) -> Result<String, Problem> {
        let b = &self.builder.boxes[index];
        let table = table_sql(self.d, &TableId { schema: b.table.schema.clone(), name: b.table.table.clone() }).map_err(|error| Problem::Name(error.to_string()))?;
        Ok(if b.alias == b.table.table {
            table
        } else {
            format!("{table} {}{}", if self.engine.alias_needs_as() { "AS " } else { "" }, self.quote("alias", &b.alias)?)
        })
    }

    /// `alias.column` of a column of box `index`.
    fn column(&self, index: usize, column: &str) -> Result<String, Problem> {
        Ok(format!("{}.{}", self.quote("alias", &self.builder.boxes[index].alias)?, self.quote("column", column)?))
    }

    /// The row's expression: the column, inside its aggregate.
    fn expression(&self, row: &Row) -> Result<String, Problem> {
        Ok(row.aggregate.wrap(&self.column(row.table, &row.column)?))
    }

    /// The `JOIN` clauses, in the order the boxes can be reached from the first.
    fn joins(&self) -> Result<Vec<String>, Problem> {
        let boxes = self.builder.boxes.len();
        let mut placed = vec![false; boxes];
        placed[0] = true;
        let mut clauses = Vec::new();
        while placed.iter().any(|placed| !placed) {
            // The first box a join leads to from the placed ones; else the first one left, with no condition.
            let reached = (0..boxes).filter(|&k| !placed[k]).find(|&k| self.joins_to(k, &placed).next().is_some());
            let Some(k) = reached else {
                let k = (0..boxes).find(|&k| !placed[k]).expect("a box is left");
                clauses.push(format!("CROSS JOIN {}", self.source(k)?));
                placed[k] = true;
                continue;
            };
            let mut kind = JoinKind::Inner;
            let mut conditions = Vec::new();
            for (n, join) in self.joins_to(k, &placed).enumerate() {
                // Read from the placed side to the new one.
                let new_is_b = join.b == k;
                if n == 0 {
                    kind = if new_is_b { join.kind } else { join.kind.flipped() };
                }
                for (a_column, b_column) in &join.pairs {
                    let ((placed_box, placed_column), (new_box, new_column)) = if new_is_b { ((join.a, a_column), (k, b_column)) } else { ((join.b, b_column), (k, a_column)) };
                    conditions.push(format!("{} = {}", self.column(placed_box, placed_column)?, self.column(new_box, new_column)?));
                }
            }
            clauses.push(format!("{} {} ON {}", kind.keyword(), self.source(k)?, conditions.join(" AND ")));
            placed[k] = true;
        }
        Ok(clauses)
    }

    /// The joins between box `k` and the boxes already `placed`.
    fn joins_to<'s>(&'s self, k: usize, placed: &'s [bool]) -> impl Iterator<Item = &'s Join> + 's {
        self.builder.joins.iter().filter(move |join| (join.a == k && placed[join.b]) || (join.b == k && placed[join.a]))
    }
}

/// The statement for `builder` on a connection of `kind`.
pub(in crate::app) fn generate(builder: &Builder, kind: ConnectionKind) -> Result<String, Problem> {
    let d = dialect_for(kind).ok_or(Problem::NoDialect)?;
    let engine = Engine::of(kind).ok_or(Problem::NoDialect)?;
    let w = Writer { engine, d, builder };
    let outputs: Vec<&Row> = builder.rows.iter().filter(|row| row.output).collect();
    if outputs.is_empty() || builder.boxes.is_empty() {
        return Err(Problem::NoColumns);
    }
    let filtered = |row: &Row| !row.filter.trim().is_empty();
    let aggregated = builder.rows.iter().any(|row| row.aggregate != Aggregate::None && (row.output || filtered(row) || row.sort != SortDir::None));

    let mut select = String::from("SELECT");
    if builder.distinct {
        select.push_str(" DISTINCT");
    }
    let limit = builder.limit.filter(|limit| *limit > 0);
    if let (true, Some(limit)) = (engine.top(), limit) {
        select.push_str(&format!(" TOP {limit}"));
    }
    let mut items = Vec::with_capacity(outputs.len());
    for row in &outputs {
        let expression = w.expression(row)?;
        items.push(if row.alias.trim().is_empty() { format!("  {expression}") } else { format!("  {expression} AS {}", w.quote("alias", row.alias.trim())?) });
    }
    let mut sql = format!("{select}\n{}\nFROM {}", items.join(",\n"), w.source(0)?);
    for clause in w.joins()? {
        sql.push_str("\n  ");
        sql.push_str(&clause);
    }

    let condition = |row: &Row| -> Result<String, Problem> { Ok(format!("{} {}", w.expression(row)?, row.filter.trim())) };
    let mut wheres = Vec::new();
    let mut havings = Vec::new();
    for row in builder.rows.iter().filter(|row| filtered(row)) {
        if row.aggregate == Aggregate::None {
            wheres.push(condition(row)?);
        } else {
            havings.push(condition(row)?);
        }
    }
    let clause = |keyword: &str, mut conditions: Vec<String>| -> Option<String> {
        if conditions.is_empty() {
            return None;
        }
        // Several conditions are joined with AND: what a user typed with an OR must not spill over.
        if conditions.len() > 1 {
            conditions.iter_mut().for_each(|condition| *condition = format!("({condition})"));
        }
        Some(format!("{keyword} {}", conditions.join("\n  AND ")))
    };
    if let Some(text) = clause("WHERE", wheres) {
        sql.push('\n');
        sql.push_str(&text);
    }
    if aggregated {
        let mut groups: Vec<String> = Vec::new();
        for row in builder.rows.iter().filter(|row| row.aggregate == Aggregate::None && (row.output || row.sort != SortDir::None)) {
            let expression = w.expression(row)?;
            if !groups.contains(&expression) {
                groups.push(expression);
            }
        }
        // Only an aggregate beside plain columns needs one.
        if !groups.is_empty() {
            sql.push_str("\nGROUP BY ");
            sql.push_str(&groups.join(", "));
        }
    }
    if let Some(text) = clause("HAVING", havings) {
        sql.push('\n');
        sql.push_str(&text);
    }

    let mut sorted: Vec<(usize, &Row)> = builder.rows.iter().enumerate().filter(|(_, row)| row.sort != SortDir::None).collect();
    sorted.sort_by_key(|(at, row)| (row.sort_order.unwrap_or(u32::MAX), *at));
    if !sorted.is_empty() {
        let mut terms = Vec::with_capacity(sorted.len());
        for (_, row) in sorted {
            terms.push(format!("{} {}", w.expression(row)?, if row.sort == SortDir::Desc { "DESC" } else { "ASC" }));
        }
        sql.push_str("\nORDER BY ");
        sql.push_str(&terms.join(", "));
    }
    match (engine.top(), engine.fetch_first(), limit) {
        (false, true, Some(limit)) => sql.push_str(&format!("\nFETCH FIRST {limit} ROWS ONLY")),
        (false, false, Some(limit)) => sql.push_str(&format!("\nLIMIT {limit}")),
        _ => {}
    }
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::super::model::fixtures::*;
    use super::*;

    /// orders, customers, items with the grid: customers.name, orders.total, items.qty ticked.
    fn three_tables() -> Builder {
        let mut builder = shop();
        builder.toggle_column(1, "name");
        builder.toggle_column(0, "total");
        builder.toggle_column(2, "qty");
        builder
    }

    #[test]
    fn a_join_of_three_tables_in_postgres_sqlite_and_duckdb() {
        let builder = three_tables();
        let expected = "SELECT\n  \"customers\".\"name\",\n  \"orders\".\"total\",\n  \"items\".\"qty\"\n\
                        FROM \"public\".\"orders\"\n  \
                        INNER JOIN \"public\".\"customers\" ON \"orders\".\"customer_id\" = \"customers\".\"id\"\n  \
                        INNER JOIN \"public\".\"items\" ON \"orders\".\"id\" = \"items\".\"order_id\"";
        for kind in [ConnectionKind::Postgres, ConnectionKind::Sqlite, ConnectionKind::Duckdb] {
            assert_eq!(generate(&builder, kind).unwrap(), expected, "{kind:?}");
        }
    }

    #[test]
    fn each_dialect_quotes_its_own_way() {
        let builder = three_tables();
        let mysql = generate(&builder, ConnectionKind::Mysql).unwrap();
        assert!(mysql.starts_with("SELECT\n  `customers`.`name`,") && mysql.contains("\nFROM `public`.`orders`\n  INNER JOIN `public`.`customers` ON `orders`.`customer_id` = `customers`.`id`"), "{mysql}");
        assert_eq!(mysql, generate(&builder, ConnectionKind::Mariadb).unwrap());
        let mssql = generate(&builder, ConnectionKind::Mssql).unwrap();
        assert!(mssql.contains("[customers].[name]") && mssql.contains("FROM [public].[orders]\n  INNER JOIN [public].[customers] ON [orders].[customer_id] = [customers].[id]"), "{mssql}");
        let clickhouse = generate(&builder, ConnectionKind::Clickhouse).unwrap();
        assert!(clickhouse.contains("`orders`.`total`") && clickhouse.contains("FROM `public`.`orders`"), "{clickhouse}");
    }

    #[test]
    fn the_second_box_of_a_table_is_an_alias_and_a_self_join_reads_from_it() {
        let mut builder = Builder::default();
        let staff = properties(&["id", "name", "boss_id"], &[(&["boss_id"], "staff", &["id"])]);
        builder.add_table(table("staff"), staff.clone());
        builder.add_table(table("staff"), staff);
        builder.toggle_column(0, "name");
        builder.toggle_column(1, "name");
        builder.rows[1].alias = "boss".into();
        assert_eq!(
            generate(&builder, ConnectionKind::Postgres).unwrap(),
            "SELECT\n  \"staff\".\"name\",\n  \"staff_2\".\"name\" AS \"boss\"\nFROM \"public\".\"staff\"\n  INNER JOIN \"public\".\"staff\" AS \"staff_2\" ON \"staff\".\"boss_id\" = \"staff_2\".\"id\""
        );
    }

    #[test]
    fn a_left_join_added_from_the_later_box_is_read_as_a_right_join() {
        // customers LEFT JOIN orders keeps every customer; orders is the first box, so it is written as RIGHT.
        let mut builder = shop();
        builder.toggle_column(1, "name");
        builder.joins[0] = Join { a: 1, b: 0, pairs: vec![("id".into(), "customer_id".into())], kind: JoinKind::Left, manual: false };
        builder.joins.pop();
        let sql = generate(&builder, ConnectionKind::Postgres).unwrap();
        assert!(sql.contains("\n  RIGHT JOIN \"public\".\"customers\" ON \"orders\".\"customer_id\" = \"customers\".\"id\""), "{sql}");
        builder.joins[0].kind = JoinKind::Full;
        assert!(generate(&builder, ConnectionKind::Postgres).unwrap().contains("\n  FULL JOIN"));
    }

    #[test]
    fn a_table_no_join_reaches_is_cross_joined() {
        let mut builder = shop();
        builder.joins.clear();
        builder.toggle_column(0, "id");
        let sql = generate(&builder, ConnectionKind::Sqlite).unwrap();
        assert!(sql.contains("\n  CROSS JOIN \"public\".\"customers\"\n  CROSS JOIN \"public\".\"items\""), "{sql}");
    }

    #[test]
    fn aggregates_beside_plain_columns_group_by_and_a_filter_on_one_is_a_having() {
        let mut builder = three_tables();
        // customers.name, orders.total, items.qty -> name, SUM(total) > 100, COUNT(DISTINCT qty).
        builder.rows[1].aggregate = Aggregate::Sum;
        builder.rows[1].alias = "spent".into();
        builder.rows[1].filter = "> 100".into();
        builder.rows[2].aggregate = Aggregate::CountDistinct;
        builder.rows[0].filter = "LIKE 'A%'".into();
        let sql = generate(&builder, ConnectionKind::Postgres).unwrap();
        assert!(sql.starts_with("SELECT\n  \"customers\".\"name\",\n  SUM(\"orders\".\"total\") AS \"spent\",\n  COUNT(DISTINCT \"items\".\"qty\")\nFROM"), "{sql}");
        assert!(
            sql.ends_with("\nWHERE \"customers\".\"name\" LIKE 'A%'\nGROUP BY \"customers\".\"name\"\nHAVING SUM(\"orders\".\"total\") > 100"),
            "{sql}"
        );
    }

    #[test]
    fn an_aggregate_alone_needs_no_group_by_and_two_conditions_are_anded_in_parentheses() {
        let mut builder = three_tables();
        builder.rows.retain(|row| row.column == "total");
        builder.rows[0].aggregate = Aggregate::Avg;
        builder.toggle_column(2, "qty");
        builder.rows[1].output = false;
        builder.rows[1].filter = "> 1 OR < -1".into();
        builder.rows[0].filter = "<> 0".into();
        let sql = generate(&builder, ConnectionKind::Postgres).unwrap();
        assert!(sql.starts_with("SELECT\n  AVG(\"orders\".\"total\")\nFROM"), "{sql}");
        assert!(sql.ends_with("\nWHERE \"items\".\"qty\" > 1 OR < -1\nHAVING AVG(\"orders\".\"total\") <> 0"), "{sql}");
        assert!(!sql.contains("GROUP BY"), "{sql}");
        builder.rows[0].aggregate = Aggregate::None;
        builder.rows[0].filter = "IS NOT NULL".into();
        let sql = generate(&builder, ConnectionKind::Postgres).unwrap();
        assert!(sql.ends_with("\nWHERE (\"orders\".\"total\" IS NOT NULL)\n  AND (\"items\".\"qty\" > 1 OR < -1)"), "{sql}");
    }

    #[test]
    fn sort_follows_the_sort_order_then_the_grid_and_a_sorted_plain_column_is_grouped() {
        let mut builder = three_tables();
        builder.rows[2].aggregate = Aggregate::Max;
        builder.set_sort(0, SortDir::Asc);
        builder.set_sort(1, SortDir::Desc);
        builder.set_sort(2, SortDir::Desc);
        builder.rows[1].sort_order = Some(1);
        builder.rows[0].sort_order = Some(2);
        builder.rows[2].sort_order = Some(2);
        builder.rows[1].output = false;
        let sql = generate(&builder, ConnectionKind::Postgres).unwrap();
        assert!(
            sql.ends_with("\nGROUP BY \"customers\".\"name\", \"orders\".\"total\"\nORDER BY \"orders\".\"total\" DESC, \"customers\".\"name\" ASC, MAX(\"items\".\"qty\") DESC"),
            "{sql}"
        );
    }

    #[test]
    fn distinct_and_the_limit_are_top_on_sql_server_and_limit_elsewhere() {
        let mut builder = three_tables();
        builder.distinct = true;
        builder.limit = Some(25);
        let pg = generate(&builder, ConnectionKind::Postgres).unwrap();
        assert!(pg.starts_with("SELECT DISTINCT\n") && pg.ends_with("\nLIMIT 25") && !pg.contains("TOP"), "{pg}");
        let mssql = generate(&builder, ConnectionKind::Mssql).unwrap();
        assert!(mssql.starts_with("SELECT DISTINCT TOP 25\n") && !mssql.contains("LIMIT"), "{mssql}");
        builder.limit = Some(0);
        assert!(!generate(&builder, ConnectionKind::Postgres).unwrap().contains("LIMIT"));
    }

    #[test]
    fn oracle_fetches_first_rows_and_writes_table_aliases_without_as() {
        let mut builder = Builder::default();
        let staff = properties(&["id", "name", "boss_id"], &[(&["boss_id"], "staff", &["id"])]);
        builder.add_table(table("staff"), staff.clone());
        builder.add_table(table("staff"), staff);
        builder.toggle_column(0, "name");
        builder.toggle_column(1, "name");
        builder.rows[1].alias = "boss".into();
        builder.limit = Some(25);
        assert_eq!(
            generate(&builder, ConnectionKind::Oracle).unwrap(),
            "SELECT\n  \"staff\".\"name\",\n  \"staff_2\".\"name\" AS \"boss\"\nFROM \"public\".\"staff\"\n  INNER JOIN \"public\".\"staff\" \"staff_2\" ON \"staff\".\"boss_id\" = \"staff_2\".\"id\"\nFETCH FIRST 25 ROWS ONLY"
        );
        assert_eq!(Engine::of(ConnectionKind::Oracle).unwrap().join_kinds(), &JoinKind::ALL, "Oracle has FULL JOIN");
        builder.limit = None;
        assert!(!generate(&builder, ConnectionKind::Oracle).unwrap().contains("FETCH"));
    }

    #[test]
    fn db2_fetches_first_rows_and_keeps_as_before_a_table_alias() {
        let mut builder = Builder::default();
        let staff = properties(&["id", "name", "boss_id"], &[(&["boss_id"], "staff", &["id"])]);
        builder.add_table(table("staff"), staff.clone());
        builder.add_table(table("staff"), staff);
        builder.toggle_column(0, "name");
        builder.limit = Some(25);
        let sql = generate(&builder, ConnectionKind::Db2).unwrap();
        assert!(sql.ends_with("\nFETCH FIRST 25 ROWS ONLY") && !sql.contains("LIMIT") && !sql.contains("TOP"), "{sql}");
        assert!(sql.contains("INNER JOIN \"public\".\"staff\" AS \"staff_2\""), "{sql}");
        assert_eq!(Engine::of(ConnectionKind::Db2).unwrap().join_kinds(), &JoinKind::ALL);
    }

    #[test]
    fn firebird_fetches_first_rows_and_keeps_as_before_a_table_alias() {
        let mut builder = Builder::default();
        let staff = properties(&["id", "name", "boss_id"], &[(&["boss_id"], "staff", &["id"])]);
        builder.add_table(table("staff"), staff.clone());
        builder.add_table(table("staff"), staff);
        builder.toggle_column(0, "name");
        builder.limit = Some(25);
        let sql = generate(&builder, ConnectionKind::Firebird).unwrap();
        assert!(sql.ends_with("\nFETCH FIRST 25 ROWS ONLY") && !sql.contains("LIMIT") && !sql.contains("TOP"), "{sql}");
        assert!(sql.contains("INNER JOIN \"public\".\"staff\" AS \"staff_2\""), "{sql}");
        assert_eq!(Engine::of(ConnectionKind::Firebird).unwrap().join_kinds(), &JoinKind::ALL);
    }

    #[test]
    fn trino_limits_with_limit_and_has_every_join() {
        let builder = three_tables();
        let mut limited = builder.clone();
        limited.limit = Some(10);
        let sql = generate(&limited, ConnectionKind::Trino).unwrap();
        assert!(sql.ends_with("\nLIMIT 10") && sql.contains("INNER JOIN \"public\".\"customers\" ON \"orders\".\"customer_id\" = \"customers\".\"id\""), "{sql}");
        assert_eq!(generate(&builder, ConnectionKind::Trino).unwrap(), generate(&builder, ConnectionKind::Postgres).unwrap());
        assert_eq!(Engine::of(ConnectionKind::Trino).unwrap().join_kinds(), &JoinKind::ALL);
    }

    #[test]
    fn names_that_need_quoting_are_quoted_and_a_quote_in_a_name_is_doubled() {
        let mut builder = Builder::default();
        let weird = properties(&["order id", "na\"me", "back`tick"], &[]);
        builder.add_table(crate::app::results::diagram::model::TableRef { database: "d".into(), schema: Some("my schema".into()), table: "select".into() }, weird);
        for column in ["order id", "na\"me", "back`tick"] {
            builder.toggle_column(0, column);
        }
        let pg = generate(&builder, ConnectionKind::Postgres).unwrap();
        assert_eq!(pg, "SELECT\n  \"select\".\"order id\",\n  \"select\".\"na\"\"me\",\n  \"select\".\"back`tick\"\nFROM \"my schema\".\"select\"");
        let mysql = generate(&builder, ConnectionKind::Mysql).unwrap();
        assert!(mysql.contains("`select`.`back``tick`") && mysql.contains("FROM `my schema`.`select`"), "{mysql}");
        let mssql = generate(&builder, ConnectionKind::Mssql).unwrap();
        assert!(mssql.contains("[select].[order id]") && mssql.contains("FROM [my schema].[select]"), "{mssql}");
    }

    #[test]
    fn nothing_is_written_without_an_output_column_and_not_for_mongodb() {
        let mut builder = shop();
        assert_eq!(generate(&builder, ConnectionKind::Postgres), Err(Problem::NoColumns));
        builder.toggle_column(0, "id");
        builder.rows[0].output = false;
        assert_eq!(generate(&builder, ConnectionKind::Postgres), Err(Problem::NoColumns), "a column only filtered on is not output");
        builder.rows[0].output = true;
        assert_eq!(generate(&builder, ConnectionKind::Mongodb), Err(Problem::NoDialect));
    }

    #[test]
    fn the_filter_text_is_inserted_as_typed() {
        let mut builder = shop();
        builder.toggle_column(0, "total");
        builder.rows[0].filter = "  BETWEEN 1 AND 5 -- note ".into();
        let sql = generate(&builder, ConnectionKind::Sqlite).unwrap();
        assert!(sql.ends_with("WHERE \"orders\".\"total\" BETWEEN 1 AND 5 -- note"), "{sql}");
    }
}
