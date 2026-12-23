//! Vocabulary for [`super::SqlFlavor::Dynamodb`]: DynamoDB's PartiQL (`SELECT`, `INSERT`, `UPDATE`, `DELETE` of one table or index, no
//! join, no aggregate, no `LIMIT`) and the table commands the driver's console takes (`SHOW TABLES`, `DESCRIBE`, `DROP TABLE`). The
//! shared tables are not merged in: what they tag `ANY` would offer statements DynamoDB refuses.

use super::sql_data::{func, kw, Function, Keyword, Place, DDB};

use Place::{Clause, Expr, Statement};

pub(super) static KEYWORDS: &[Keyword] = &[
    kw("SELECT", "Read items of a table or an index", DDB, Statement),
    kw("INSERT INTO", "Write a new item: INSERT INTO \"t\" VALUE {'id': '1'}", DDB, Statement),
    kw("UPDATE", "Change one item, named by its whole key", DDB, Statement),
    kw("DELETE FROM", "Delete one item, named by its whole key", DDB, Statement),
    kw("SHOW TABLES", "List the tables of the region", DDB, Statement),
    kw("DESCRIBE", "A table's keys, indexes, stream and TTL", DDB, Statement),
    kw("DROP TABLE", "Delete a table and every item in it", DDB, Statement),
    kw("FROM", "The table, or \"table\".\"index\", to read", DDB, Clause),
    kw("WHERE", "Choose items (= on the partition key makes it a query, not a scan)", DDB, Clause),
    kw("ORDER BY", "Sort by the sort key, when the partition key is fixed", DDB, Clause),
    kw("ASC", "Ascending order", DDB, Clause),
    kw("DESC", "Descending order", DDB, Clause),
    kw("SET", "The attributes to change", DDB, Clause),
    kw("REMOVE", "The attributes to take off the item", DDB, Clause),
    kw("VALUE", "The item to insert, as {'name': value}", DDB, Clause),
    kw("RETURNING ALL OLD *", "Return the item as it was", DDB, Clause),
    kw("AND", "Both conditions hold", DDB, Expr),
    kw("OR", "One of the conditions holds", DDB, Expr),
    kw("NOT", "The condition does not hold", DDB, Expr),
    kw("IN", "Match one of a list of values", DDB, Expr),
    kw("BETWEEN", "From a value to another, both included", DDB, Expr),
    kw("IS NULL", "The attribute is of the NULL type", DDB, Expr),
    kw("IS NOT NULL", "The attribute is there and is not NULL", DDB, Expr),
    kw("IS MISSING", "The item has no such attribute", DDB, Expr),
    kw("IS NOT MISSING", "The item has the attribute", DDB, Expr),
    kw("NULL", "The NULL value", DDB, Expr),
    kw("TRUE", "The boolean true", DDB, Expr),
    kw("FALSE", "The boolean false", DDB, Expr),
];

pub(super) static FUNCTIONS: &[Function] = &[
    func("begins_with", "A string or bytes start with a prefix: begins_with(path, 'ab')", DDB),
    func("contains", "A string holds a text, a set or list an element: contains(path, 'x')", DDB),
    func("size", "The size of a string, bytes, map, list or set", DDB),
    func("attribute_type", "The attribute is of a type: attribute_type(path, 'N')", DDB),
];
