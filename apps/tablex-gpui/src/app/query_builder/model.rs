//! The state of a visual query: the tables on the canvas, the joins between them and the design grid (no GPUI, no driver).
//!
//! Boxes are indexed by position; removing one re-indexes the joins and rows that point past it. Every row has an id of its own that
//! survives that, so the view can keep its editors for it.

use std::sync::Arc;

use super::super::results::diagram::model::TableRef;
use crate::catalog::TableProperties;
use crate::connections::ConnectionKind;

/// The kind of a join, read as "`a` KIND JOIN `b`": `Left` keeps every row of `a`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::app) enum JoinKind {
    #[default]
    Inner,
    Left,
    Right,
    Full,
}

impl JoinKind {
    pub(in crate::app) const ALL: [Self; 4] = [Self::Inner, Self::Left, Self::Right, Self::Full];

    pub(in crate::app) fn keyword(self) -> &'static str {
        match self {
            Self::Inner => "INNER JOIN",
            Self::Left => "LEFT JOIN",
            Self::Right => "RIGHT JOIN",
            Self::Full => "FULL JOIN",
        }
    }

    /// The same join read from the other table.
    pub(in crate::app) fn flipped(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            other => other,
        }
    }
}

/// The SQL engines the builder writes for; what differs between them is the limit and the joins they have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Engine {
    Postgres,
    Mysql,
    Mariadb,
    Sqlite,
    Duckdb,
    Mssql,
    Clickhouse,
    Oracle,
    Db2,
    Firebird,
    Trino,
}

impl Engine {
    pub(in crate::app) fn of(kind: ConnectionKind) -> Option<Self> {
        Some(match kind {
            ConnectionKind::Postgres => Self::Postgres,
            ConnectionKind::Mysql => Self::Mysql,
            ConnectionKind::Mariadb => Self::Mariadb,
            ConnectionKind::Sqlite => Self::Sqlite,
            ConnectionKind::Duckdb => Self::Duckdb,
            ConnectionKind::Mssql => Self::Mssql,
            ConnectionKind::Clickhouse => Self::Clickhouse,
            ConnectionKind::Oracle => Self::Oracle,
            ConnectionKind::Db2 => Self::Db2,
            ConnectionKind::Firebird => Self::Firebird,
            ConnectionKind::Trino => Self::Trino,
            // N/A: CQL has no join, no `GROUP BY` over a table, no `OR` and no `OFFSET`: a `SELECT` of one table is the Generate SQL one.
            // Nor has Elasticsearch's SQL a join: a search is a request, not a built query.
            // Nor has PartiQL a join or a GROUP BY.
            ConnectionKind::Mongodb | ConnectionKind::Redis | ConnectionKind::Cassandra | ConnectionKind::Elasticsearch | ConnectionKind::Kafka | ConnectionKind::Nats | ConnectionKind::Dynamodb => return None,
        })
    }

    /// The joins the engine has: MySQL and MariaDB have no `FULL JOIN`.
    pub(in crate::app) fn join_kinds(self) -> &'static [JoinKind] {
        match self {
            Self::Mysql | Self::Mariadb => &[JoinKind::Inner, JoinKind::Left, JoinKind::Right],
            _ => &JoinKind::ALL,
        }
    }

    /// `SELECT TOP n` instead of a trailing `LIMIT n`.
    pub(in crate::app) fn top(self) -> bool {
        self == Self::Mssql
    }

    /// A trailing `FETCH FIRST n ROWS ONLY` (Oracle 12c and later, Db2, Firebird 3 and later) instead of `LIMIT n`.
    pub(in crate::app) fn fetch_first(self) -> bool {
        matches!(self, Self::Oracle | Self::Db2 | Self::Firebird)
    }

    /// A table alias is written `table alias`: Oracle refuses `table AS alias`.
    pub(in crate::app) fn alias_needs_as(self) -> bool {
        self != Self::Oracle
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::app) enum Aggregate {
    #[default]
    None,
    Count,
    CountDistinct,
    Sum,
    Avg,
    Min,
    Max,
}

impl Aggregate {
    pub(in crate::app) const ALL: [Self; 7] = [Self::None, Self::Count, Self::CountDistinct, Self::Sum, Self::Avg, Self::Min, Self::Max];

    /// The aggregate function around the expression; a plain column stays as it is.
    pub(in crate::app) fn wrap(self, expression: &str) -> String {
        match self {
            Self::None => expression.to_owned(),
            Self::Count => format!("COUNT({expression})"),
            Self::CountDistinct => format!("COUNT(DISTINCT {expression})"),
            Self::Sum => format!("SUM({expression})"),
            Self::Avg => format!("AVG({expression})"),
            Self::Min => format!("MIN({expression})"),
            Self::Max => format!("MAX({expression})"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::app) enum SortDir {
    #[default]
    None,
    Asc,
    Desc,
}

impl SortDir {
    pub(in crate::app) const ALL: [Self; 3] = [Self::None, Self::Asc, Self::Desc];
}

/// One table on the canvas.
#[derive(Debug, Clone)]
pub(in crate::app) struct BoxTable {
    pub(in crate::app) table: TableRef,
    /// The name the SQL calls the table by: the table's own name, or `orders_2` for the second box of one table.
    pub(in crate::app) alias: String,
    pub(in crate::app) properties: Arc<TableProperties>,
}

/// A join between two boxes: `a` KIND JOIN `b` on `pairs` (a column of `a`, a column of `b`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Join {
    pub(in crate::app) a: usize,
    pub(in crate::app) b: usize,
    pub(in crate::app) pairs: Vec<(String, String)>,
    pub(in crate::app) kind: JoinKind,
    /// Drawn by hand, not found from a foreign key.
    pub(in crate::app) manual: bool,
}

/// One row of the design grid: a column of a box and what the query does with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Row {
    pub(in crate::app) id: u64,
    pub(in crate::app) table: usize,
    pub(in crate::app) column: String,
    /// `AS` name of the output column; empty: none.
    pub(in crate::app) alias: String,
    pub(in crate::app) aggregate: Aggregate,
    pub(in crate::app) sort: SortDir,
    /// 1 sorts first; `None` sorts after the numbered ones, in grid order.
    pub(in crate::app) sort_order: Option<u32>,
    /// What follows the column in a condition (`> 5`, `IN (1, 2)`), as the user typed it. With an aggregate it is a HAVING.
    pub(in crate::app) filter: String,
    /// In the SELECT list. A row that is not output still filters and sorts.
    pub(in crate::app) output: bool,
}

#[derive(Debug, Clone, Default)]
pub(in crate::app) struct Builder {
    pub(in crate::app) boxes: Vec<BoxTable>,
    pub(in crate::app) joins: Vec<Join>,
    pub(in crate::app) rows: Vec<Row>,
    pub(in crate::app) distinct: bool,
    pub(in crate::app) limit: Option<u64>,
    next_row: u64,
}

/// `base`, or `base_2`, `base_3`... when a box already has the name.
fn unique_alias(boxes: &[BoxTable], base: &str) -> String {
    let taken = |name: &str| boxes.iter().any(|b| b.alias.eq_ignore_ascii_case(name));
    if !taken(base) {
        return base.to_owned();
    }
    (2..).map(|n| format!("{base}_{n}")).find(|name| !taken(name)).expect("an unused number")
}

/// The foreign keys between the `new` box (the last of `boxes`) and the earlier ones, as joins. A foreign key points from the table
/// that holds it to the one it references, and the join goes the same way. Each other table is considered once: through its first box.
/// Two boxes of one table are joined by the table's own foreign key to itself, the earlier one holding it (a self join). A box that
/// is referenced is not joined from a holder that already has this foreign key joined to a box of the same table.
fn foreign_key_joins(boxes: &[BoxTable], existing: &[Join], new: usize) -> Vec<Join> {
    let mut joins: Vec<Join> = Vec::new();
    let mut seen: Vec<&TableRef> = Vec::new();
    for (other, candidate) in boxes[..new].iter().enumerate() {
        if seen.contains(&&candidate.table) {
            continue;
        }
        seen.push(&candidate.table);
        let mut between = |holder: usize, target: usize| {
            let (owner, referenced) = (&boxes[holder], &boxes[target]);
            for fk in owner.properties.foreign_keys.iter().flatten() {
                if TableRef::resolve(&fk.referenced_table, &owner.table) != referenced.table || fk.columns.len() != fk.referenced_columns.len() {
                    continue;
                }
                let pairs: Vec<(String, String)> = fk.columns.iter().cloned().zip(fk.referenced_columns.iter().cloned()).collect();
                let repeated = target == new && existing.iter().any(|j| j.a == holder && boxes[j.b].table == referenced.table && j.pairs == pairs);
                if repeated || joins.iter().any(|j| (j.a, j.b, &j.pairs) == (holder, target, &pairs)) {
                    continue;
                }
                joins.push(Join { a: holder, b: target, pairs, kind: JoinKind::Inner, manual: false });
            }
        };
        if candidate.table == boxes[new].table {
            between(other, new);
        } else {
            between(new, other);
            between(other, new);
        }
    }
    joins
}

impl Builder {
    /// Puts a table on the canvas, joined to the boxes it has a foreign key with. Returns its index.
    pub(in crate::app) fn add_table(&mut self, table: TableRef, properties: Arc<TableProperties>) -> usize {
        let alias = unique_alias(&self.boxes, &table.table);
        self.boxes.push(BoxTable { table, alias, properties });
        let index = self.boxes.len() - 1;
        let joins = foreign_key_joins(&self.boxes, &self.joins, index);
        self.joins.extend(joins);
        index
    }

    /// Takes a box off the canvas with its joins and rows.
    pub(in crate::app) fn remove_table(&mut self, index: usize) {
        if index >= self.boxes.len() {
            return;
        }
        self.boxes.remove(index);
        self.joins.retain(|join| join.a != index && join.b != index);
        self.rows.retain(|row| row.table != index);
        let shift = |at: &mut usize| *at -= usize::from(*at > index);
        for join in &mut self.joins {
            shift(&mut join.a);
            shift(&mut join.b);
        }
        for row in &mut self.rows {
            shift(&mut row.table);
        }
    }

    /// The row of `column` of box `table`.
    pub(in crate::app) fn row_of(&self, table: usize, column: &str) -> Option<usize> {
        self.rows.iter().position(|row| row.table == table && row.column == column)
    }

    /// Ticks or unticks a column: a new output row, or no row. Returns the id of the new row.
    pub(in crate::app) fn toggle_column(&mut self, table: usize, column: &str) -> Option<u64> {
        if let Some(at) = self.row_of(table, column) {
            self.rows.remove(at);
            return None;
        }
        let known = self.boxes.get(table).is_some_and(|b| b.properties.columns.iter().any(|c| c.name == column));
        if !known {
            return None;
        }
        self.next_row += 1;
        let id = self.next_row;
        self.rows.push(Row {
            id,
            table,
            column: column.to_owned(),
            alias: String::new(),
            aggregate: Aggregate::None,
            sort: SortDir::None,
            sort_order: None,
            filter: String::new(),
            output: true,
        });
        Some(id)
    }

    /// Sets the sort of a row; a row that starts sorting goes after the ones that sort already.
    pub(in crate::app) fn set_sort(&mut self, row: usize, sort: SortDir) {
        let next = self.rows.iter().filter(|r| r.sort != SortDir::None).filter_map(|r| r.sort_order).max().unwrap_or(0) + 1;
        let Some(row) = self.rows.get_mut(row) else { return };
        row.sort = sort;
        match sort {
            SortDir::None => row.sort_order = None,
            _ if row.sort_order.is_none() => row.sort_order = Some(next),
            _ => {}
        }
    }

    /// A join by hand from `a_column` of box `a` to `b_column` of box `b`. Another join between the two boxes takes the pair as one more
    /// condition. `None` for a join of a box to itself or a column that is not there; otherwise the index of the join.
    pub(in crate::app) fn add_join(&mut self, a: usize, a_column: &str, b: usize, b_column: &str) -> Option<usize> {
        let has = |at: usize, column: &str| self.boxes.get(at).is_some_and(|b| b.properties.columns.iter().any(|c| c.name == column));
        if a == b || !has(a, a_column) || !has(b, b_column) {
            return None;
        }
        let existing = self.joins.iter().position(|join| (join.a, join.b) == (a, b) || (join.a, join.b) == (b, a));
        let Some(at) = existing else {
            self.joins.push(Join { a, b, pairs: vec![(a_column.to_owned(), b_column.to_owned())], kind: JoinKind::Inner, manual: true });
            return Some(self.joins.len() - 1);
        };
        let join = &mut self.joins[at];
        let pair = if join.a == a { (a_column.to_owned(), b_column.to_owned()) } else { (b_column.to_owned(), a_column.to_owned()) };
        if !join.pairs.contains(&pair) {
            join.pairs.push(pair);
        }
        Some(at)
    }

    pub(in crate::app) fn remove_join(&mut self, index: usize) {
        if index < self.joins.len() {
            self.joins.remove(index);
        }
    }

    pub(in crate::app) fn set_join_kind(&mut self, index: usize, kind: JoinKind) {
        if let Some(join) = self.joins.get_mut(index) {
            join.kind = kind;
        }
    }
}

/// Test helpers shared with the SQL tests.
#[cfg(test)]
pub(in crate::app) mod fixtures {
    use super::*;
    use crate::catalog::{CatalogColumn, CatalogForeignKey};

    pub(in crate::app) fn table(name: &str) -> TableRef {
        TableRef { database: "db".into(), schema: Some("public".into()), table: name.into() }
    }

    /// A table of integer columns with foreign keys `(columns, referenced table, referenced columns)`.
    pub(in crate::app) fn properties(columns: &[&str], fks: &[(&[&str], &str, &[&str])]) -> Arc<TableProperties> {
        Arc::new(TableProperties {
            columns: columns.iter().map(|name| CatalogColumn { name: (*name).into(), data_type: "integer".into(), ..Default::default() }).collect(),
            foreign_keys: Some(
                fks.iter()
                    .map(|(cols, target, target_cols)| CatalogForeignKey {
                        name: "fk".into(),
                        table: String::new(),
                        columns: cols.iter().map(|c| (*c).into()).collect(),
                        referenced_table: (*target).into(),
                        referenced_columns: target_cols.iter().map(|c| (*c).into()).collect(),
                        on_update: None,
                        on_delete: None,
                        definition: None,
                    })
                    .collect(),
            ),
            ..Default::default()
        })
    }

    /// orders -> customers, items -> orders.
    pub(in crate::app) fn shop() -> Builder {
        let mut builder = Builder::default();
        builder.add_table(table("orders"), properties(&["id", "customer_id", "total"], &[(&["customer_id"], "public.customers", &["id"])]));
        builder.add_table(table("customers"), properties(&["id", "name"], &[]));
        builder.add_table(table("items"), properties(&["id", "order_id", "qty"], &[(&["order_id"], "orders", &["id"])]));
        builder
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn a_table_with_a_foreign_key_to_a_box_is_joined_to_it_on_arrival() {
        let builder = shop();
        assert_eq!(builder.boxes.iter().map(|b| b.alias.as_str()).collect::<Vec<_>>(), ["orders", "customers", "items"]);
        let joins: Vec<_> = builder.joins.iter().map(|j| (j.a, j.b, j.pairs.clone(), j.kind, j.manual)).collect();
        assert_eq!(
            joins,
            [
                (0, 1, vec![("customer_id".to_owned(), "id".to_owned())], JoinKind::Inner, false),
                (2, 0, vec![("order_id".to_owned(), "id".to_owned())], JoinKind::Inner, false),
            ]
        );
    }

    #[test]
    fn the_same_table_twice_gets_an_alias_and_a_self_join_through_its_own_key() {
        let mut builder = Builder::default();
        let staff = properties(&["id", "boss_id"], &[(&["boss_id"], "staff", &["id"])]);
        builder.add_table(table("staff"), staff.clone());
        builder.add_table(table("staff"), staff.clone());
        builder.add_table(table("staff"), staff);
        assert_eq!(builder.boxes.iter().map(|b| b.alias.as_str()).collect::<Vec<_>>(), ["staff", "staff_2", "staff_3"]);
        // The first box holds the key and the second is the boss; a third copy is left for the user to join by hand.
        assert_eq!(builder.joins.iter().map(|j| (j.a, j.b)).collect::<Vec<_>>(), [(0, 1)]);
    }

    #[test]
    fn a_second_box_of_a_table_is_joined_to_what_it_references_and_not_to_what_references_the_first() {
        let mut builder = shop();
        builder.add_table(table("orders"), properties(&["id", "customer_id"], &[(&["customer_id"], "customers", &["id"])]));
        assert_eq!(builder.boxes[3].alias, "orders_2");
        assert_eq!(builder.joins.iter().map(|j| (j.a, j.b)).collect::<Vec<_>>(), [(0, 1), (2, 0), (3, 1)]);
    }

    #[test]
    fn removing_a_box_takes_its_joins_and_rows_and_shifts_the_others() {
        let mut builder = shop();
        builder.toggle_column(0, "total");
        builder.toggle_column(2, "qty");
        builder.toggle_column(1, "name");
        builder.remove_table(1);
        assert_eq!(builder.boxes.iter().map(|b| b.alias.as_str()).collect::<Vec<_>>(), ["orders", "items"]);
        assert_eq!(builder.joins.iter().map(|j| (j.a, j.b)).collect::<Vec<_>>(), [(1, 0)]);
        assert_eq!(builder.rows.iter().map(|r| (r.table, r.column.as_str())).collect::<Vec<_>>(), [(0, "total"), (1, "qty")]);
    }

    #[test]
    fn ticking_a_column_twice_removes_its_row_and_an_unknown_column_makes_none() {
        let mut builder = shop();
        assert!(builder.toggle_column(0, "total").is_some());
        assert!(builder.toggle_column(0, "nope").is_none() && builder.rows.len() == 1);
        assert!(builder.toggle_column(0, "total").is_none());
        assert!(builder.rows.is_empty());
    }

    #[test]
    fn a_join_by_hand_adds_a_pair_to_the_join_between_the_two_boxes() {
        let mut builder = shop();
        assert_eq!(builder.add_join(1, "id", 2, "qty"), Some(2), "customers and items had no join");
        assert!(builder.joins[2].manual);
        // The other way round, the pair is stored the way the join reads.
        assert_eq!(builder.add_join(2, "order_id", 1, "name"), Some(2));
        assert_eq!(builder.joins[2].pairs, [("id".to_owned(), "qty".to_owned()), ("name".to_owned(), "order_id".to_owned())]);
        assert_eq!(builder.add_join(0, "id", 0, "total"), None, "a box is not joined to itself");
        assert_eq!(builder.add_join(0, "id", 1, "missing"), None);
    }

    #[test]
    fn a_row_that_starts_sorting_goes_after_the_ones_that_sort() {
        let mut builder = shop();
        for column in ["total", "id", "customer_id"] {
            builder.toggle_column(0, column);
        }
        builder.set_sort(0, SortDir::Desc);
        builder.set_sort(2, SortDir::Asc);
        builder.set_sort(0, SortDir::Asc);
        assert_eq!(builder.rows.iter().map(|r| r.sort_order).collect::<Vec<_>>(), [Some(1), None, Some(2)]);
        builder.set_sort(0, SortDir::None);
        assert_eq!(builder.rows[0].sort_order, None);
    }

    #[test]
    fn mysql_has_no_full_join() {
        assert!(!Engine::Mysql.join_kinds().contains(&JoinKind::Full) && !Engine::Mariadb.join_kinds().contains(&JoinKind::Full));
        for engine in [Engine::Postgres, Engine::Sqlite, Engine::Duckdb, Engine::Mssql, Engine::Clickhouse] {
            assert_eq!(engine.join_kinds().len(), 4);
        }
    }
}
