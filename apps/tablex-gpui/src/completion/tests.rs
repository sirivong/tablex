//! Behaviour of the completion core. Cursors are written as `|` in the text.

use std::time::Instant;

use super::*;
use crate::settings::KeywordCase;

struct Out {
    replace: Range<usize>,
    text: String,
    items: Vec<(String, String, Kind, String)>,
    /// Per item: how far back from the end of its insert the caret goes.
    caret_back: Vec<usize>,
}

impl Out {
    fn labels(&self) -> Vec<&str> {
        self.items.iter().map(|item| item.0.as_str()).collect()
    }

    fn has(&self, label: &str) -> bool {
        self.items.iter().any(|item| item.0 == label)
    }

    fn position(&self, label: &str) -> usize {
        self.labels()
            .iter()
            .position(|l| *l == label)
            .unwrap_or_else(|| panic!("{label} missing in {:?}", self.labels()))
    }

    fn insert_of(&self, label: &str) -> &str {
        &self.items[self.position(label)].1
    }

    fn caret_back_of(&self, label: &str) -> usize {
        self.caret_back[self.position(label)]
    }

    fn kind_of(&self, label: &str) -> Kind {
        self.items[self.position(label)].2
    }

    fn detail_of(&self, label: &str) -> &str {
        &self.items[self.position(label)].3
    }

    /// Text after accepting the first item.
    fn accept_first(&self) -> String {
        let mut text = self.text.clone();
        text.replace_range(self.replace.clone(), &self.items[0].1);
        text
    }
}

fn run(editor: &Editor<'_>, marked: &str, catalog: &dyn Catalog) -> Out {
    let cursor = marked.find('|').expect("cursor marker");
    let text = marked.replacen('|', "", 1);
    let completions = complete(editor, &text, cursor, catalog);
    Out {
        replace: completions.replace.clone(),
        items: completions
            .items
            .iter()
            .map(|item| {
                (
                    item.label.to_string(),
                    item.insert.to_string(),
                    item.kind,
                    item.detail.to_string(),
                )
            })
            .collect(),
        caret_back: completions.items.iter().map(|item| item.caret_back).collect(),
        text: text.clone(),
    }
}

fn sql_editor(flavor: SqlFlavor) -> Editor<'static> {
    let identifier_quote = if matches!(
        flavor,
        SqlFlavor::Mysql | SqlFlavor::Mariadb | SqlFlavor::Clickhouse
    ) {
        '`'
    } else {
        '"'
    };
    Editor::Sql(SqlEditor {
        flavor,
        identifier_quote,
        keyword_case: KeywordCase::Keep,
        manual: false,
        fragment_of: None,
        snippets: &[],
    })
}

/// `marked` completed by an editor with the given keyword-case setting.
fn cased(flavor: SqlFlavor, keyword_case: KeywordCase, marked: &str) -> Out {
    let Editor::Sql(editor) = sql_editor(flavor) else { unreachable!() };
    run(&Editor::Sql(SqlEditor { keyword_case, ..editor }), marked, &EmptyCatalog)
}

/// `marked` completed on request (Ctrl+Space) instead of while typing.
fn pg_manual(marked: &str, catalog: &dyn Catalog) -> Out {
    let Editor::Sql(editor) = sql_editor(SqlFlavor::Postgres) else { unreachable!() };
    run(&Editor::Sql(SqlEditor { manual: true, ..editor }), marked, catalog)
}

fn pg(marked: &str, catalog: &dyn Catalog) -> Out {
    run(&sql_editor(SqlFlavor::Postgres), marked, catalog)
}

fn shop() -> StaticCatalog {
    StaticCatalog::default()
        .typed_table(
            "users",
            &[("id", "integer"), ("name", "text"), ("email", "text")],
        )
        .table("orders", &["id", "user_id", "total", "status"])
        .table("Order Items", &["order_id", "sku"])
        .view("active_users")
}

fn mongo(role: MongoRole<'static>, json: bool) -> Editor<'static> {
    Editor::Mongo(MongoEditor {
        role,
        collection: Some("orders"),
        json,
        manual: false,
    })
}

fn script_manual(marked: &str, catalog: &dyn Catalog) -> Out {
    let editor = Editor::Mongo(MongoEditor {
        role: MongoRole::Script,
        collection: Some("orders"),
        json: false,
        manual: true,
    });
    run(&editor, marked, catalog)
}

fn script(marked: &str, catalog: &dyn Catalog) -> Out {
    run(&mongo(MongoRole::Script, false), marked, catalog)
}

fn mongo_catalog() -> StaticCatalog {
    StaticCatalog::default()
        .collections(&["orders", "users", "my-coll"])
        .fields(&["status", "total", "customer.name"])
}

// ---------------------------------------------------------------- SQL

#[test]
fn statement_start_offers_snippet_first_then_keywords_and_functions() {
    let out = pg("s|", &EmptyCatalog);
    assert_eq!(out.labels()[0], "select *");
    assert_eq!(out.kind_of("select *"), Kind::Snippet);
    assert_eq!(
        out.insert_of("select *"),
        "SELECT *\nFROM table\nLIMIT 100;"
    );
    assert_eq!(out.detail_of("select *"), "SELECT * FROM table LIMIT 100;");
    for function in [
        "SUM",
        "SIGN",
        "SQRT",
        "STDDEV",
        "STRPOS",
        "SUBSTR",
        "SUBSTRING",
        "SPLIT_PART",
        "STRING_AGG",
    ] {
        assert_eq!(out.kind_of(function), Kind::Function, "{function}");
        assert!(
            !out.detail_of(function).is_empty(),
            "{function} has a description"
        );
    }
    assert!(out.position("select *") < out.position("SELECT"));
    assert!(out.position("SELECT") < out.position("SUM"));
    assert!(out.position("SUM") < out.position("SIGN"));
}

#[test]
fn snippets_match_their_shorthand() {
    assert_eq!(pg("ct|", &EmptyCatalog).labels()[0], "create table");
    assert_eq!(pg("ins|", &EmptyCatalog).labels()[0], "insert into");
}

#[test]
fn no_popup_for_an_empty_statement_or_inside_strings_and_comments() {
    assert!(pg("|", &EmptyCatalog).items.is_empty());
    assert!(pg("select 'ab|c'", &EmptyCatalog).items.is_empty());
    assert!(pg("select 'ab|", &EmptyCatalog).items.is_empty());
    assert!(pg("-- sel|", &EmptyCatalog).items.is_empty());
    assert!(pg("/* sel| */ select 1", &EmptyCatalog).items.is_empty());
    assert!(pg("select 12|", &EmptyCatalog).items.is_empty());
}

#[test]
fn after_from_and_join_only_tables_views_are_offered() {
    let out = pg("select * from |", &shop());
    assert_eq!(
        out.labels(),
        ["users", "orders", "Order Items", "active_users"]
    );
    assert_eq!(out.kind_of("users"), Kind::Table);
    assert_eq!(out.kind_of("active_users"), Kind::View);
    let joined = pg("select * from users u join o|", &shop());
    assert_eq!(joined.labels()[0], "orders");
    assert!(!joined.has("SELECT"));
}

#[test]
fn table_names_are_quoted_when_the_dialect_requires_it() {
    let out = pg("select * from ord|", &shop());
    assert_eq!(out.insert_of("orders"), "orders");
    assert_eq!(out.insert_of("Order Items"), "\"Order Items\"");
    let mysql = run(&sql_editor(SqlFlavor::Mysql), "select * from ord|", &shop());
    assert_eq!(mysql.insert_of("Order Items"), "`Order Items`");
    // Reserved words are quoted too.
    let reserved = StaticCatalog::default()
        .table("user", &[])
        .table("order", &[]);
    assert_eq!(
        pg("select * from us|", &reserved).insert_of("user"),
        "\"user\""
    );
    // Already inside the quote: no second quote.
    let quoted = pg("select * from \"Ord|", &shop());
    assert_eq!(quoted.insert_of("Order Items"), "Order Items");
    assert_eq!(quoted.replace, 15..18);
}

#[test]
fn qualifier_resolves_alias_to_columns() {
    let out = pg("select u.| from users u", &shop());
    assert_eq!(out.labels(), ["id", "name", "email"]);
    assert!(out.items.iter().all(|item| item.2 == Kind::Column));
    assert_eq!(out.detail_of("name"), "text");
    let filtered = pg("select u.em| from users u", &shop());
    assert_eq!(filtered.labels(), ["email"]);
    let by_table = pg("select users.n| from users", &shop());
    assert_eq!(by_table.labels(), ["name"]);
}

#[test]
fn qualifier_picks_the_aliased_table_among_joins() {
    let out = pg("select * from users u join orders o on u.id = o.|", &shop());
    assert_eq!(out.labels(), ["id", "user_id", "total", "status"]);
}

#[test]
fn select_list_offers_columns_before_functions_and_keywords() {
    let out = pg("select na| from users", &shop());
    assert_eq!(out.labels()[0], "name");
    assert_eq!(out.kind_of("name"), Kind::Column);
    let wide = pg("select s| from orders", &shop());
    assert!(wide.position("status") < wide.position("SUM"));
    assert!(wide.has("SIGN"));
}

#[test]
fn columns_of_every_table_in_scope_with_ambiguous_names_qualified() {
    let out = pg("select i| from users u join orders o on 1 = 1", &shop());
    assert!(out.has("u.id") && out.has("o.id"), "{:?}", out.labels());
    assert_eq!(out.insert_of("u.id"), "u.id");
    assert!(!out.has("id"));
    assert!(out.has("user_id") || out.has("o.user_id"));
}

#[test]
fn where_clause_lists_columns_without_a_prefix() {
    let out = pg("select * from users where |", &shop());
    assert_eq!(out.labels()[..3], ["id", "name", "email"]);
    assert!(pg("select * from users |", &shop()).items.is_empty());
}

#[test]
fn update_and_insert_targets() {
    let out = pg("update users set na| = 1", &shop());
    assert_eq!(out.labels()[0], "name");
    assert_eq!(pg("update |", &shop()).labels()[0], "users");
    let insert = pg("insert into users (id, |)", &shop());
    assert_eq!(insert.labels(), ["id", "name", "email"]);
    assert_eq!(pg("insert into |", &shop()).labels()[0], "users");
}

#[test]
fn subqueries_see_their_own_and_the_outer_tables() {
    let sql = "select * from users where id in (select user_id from orders where |)";
    let out = pg(sql, &shop());
    assert!(out.has("total") && out.has("name"), "{:?}", out.labels());
    // After the closing paren only the outer block is in scope.
    let outer = pg(
        "select * from users where id in (select user_id from orders) and na|",
        &shop(),
    );
    assert_eq!(outer.labels()[0], "name");
    assert!(!outer.has("total"));
}

#[test]
fn only_the_statement_under_the_cursor_counts() {
    let out = pg("select * from users; select na| from orders;", &shop());
    assert!(
        !out.has("name"),
        "users is another statement: {:?}",
        out.labels()
    );
    let second = pg("select 1; sel|", &EmptyCatalog);
    assert_eq!(second.labels()[0], "select *");
}

#[test]
fn schema_qualifier_lists_the_tables_of_that_schema() {
    let catalog = shop()
        .in_schema("sales", "invoices", &["id", "amount"])
        .in_schema("sales", "refunds", &["id"]);
    let out = pg("select * from sales.|", &catalog);
    assert_eq!(out.labels(), ["invoices", "refunds"]);
    let columns = pg(
        "select * from sales.invoices i where sales.invoices.|",
        &catalog,
    );
    assert_eq!(columns.labels(), ["id", "amount"]);
    // Other schemas appear qualified next to the default one.
    let from = pg("select * from inv|", &catalog);
    assert_eq!(from.labels()[0], "sales.invoices");
    assert_eq!(from.insert_of("sales.invoices"), "sales.invoices");
    assert!(pg("select * from |", &catalog).has("sales"));
}

#[test]
fn ctes_are_offered_as_tables() {
    let out = pg(
        "with recent as (select * from orders) select * from rec|",
        &shop(),
    );
    assert_eq!(out.labels()[0], "recent");
    assert_eq!(out.detail_of("recent"), "cte");
}

#[test]
fn derived_table_aliases_are_in_scope_without_columns() {
    let out = pg("select d.| from (select 1 as x) d", &shop());
    assert!(out.items.is_empty());
}

#[test]
fn functions_follow_the_dialect() {
    let postgres = run(
        &sql_editor(SqlFlavor::Postgres),
        "select str|",
        &EmptyCatalog,
    );
    assert!(postgres.has("STRING_AGG") && postgres.has("STRPOS"));
    let mysql = run(&sql_editor(SqlFlavor::Mysql), "select gro|", &EmptyCatalog);
    assert!(mysql.has("GROUP_CONCAT") && mysql.has("GROUP BY"));
    assert!(!run(
        &sql_editor(SqlFlavor::Mysql),
        "select string_a|",
        &EmptyCatalog
    )
    .has("STRING_AGG"));
    assert!(run(
        &sql_editor(SqlFlavor::Mariadb),
        "select date_f|",
        &EmptyCatalog
    )
    .has("DATE_FORMAT"));
    assert!(!run(
        &sql_editor(SqlFlavor::Postgres),
        "select date_f|",
        &EmptyCatalog
    )
    .has("DATE_FORMAT"));
    assert!(run(
        &sql_editor(SqlFlavor::Postgres),
        "select date_t|",
        &EmptyCatalog
    )
    .has("DATE_TRUNC"));
    assert!(run(
        &sql_editor(SqlFlavor::Sqlite),
        "select strf|",
        &EmptyCatalog
    )
    .has("STRFTIME"));
    assert!(
        !run(&sql_editor(SqlFlavor::Sqlite), "select ifn|", &EmptyCatalog)
            .items
            .is_empty()
    );
    assert!(run(
        &sql_editor(SqlFlavor::Postgres),
        "select ifn|",
        &EmptyCatalog
    )
    .items
    .is_empty());
}

#[test]
fn short_queries_skip_fuzzy_subsequence_noise() {
    let su = run(
        &sql_editor(SqlFlavor::Postgres),
        "select su|",
        &EmptyCatalog,
    );
    for noise in [
        "LAST_VALUE",
        "FIRST_VALUE",
        "JSON_BUILD_OBJECT",
        "JSONB_BUILD_OBJECT",
    ] {
        assert!(!su.has(noise), "{noise} in {:?}", su.labels());
    }
    assert!(su.has("SUM") && su.has("SUBSTR") && su.has("SUBSTRING"));
    // Three characters enable subsequence matching.
    assert!(run(
        &sql_editor(SqlFlavor::Postgres),
        "select sbs|",
        &EmptyCatalog
    )
    .has("SUBSTRING"));
    // Word-start matches still work with two characters.
    assert!(run(
        &sql_editor(SqlFlavor::Postgres),
        "select ag|",
        &EmptyCatalog
    )
    .has("STRING_AGG"));
    // Mongo follows the same rule.
    let catalog = mongo_catalog();
    assert!(!script("db.orders.aggregate([{ $mt|", &catalog).has("$match"));
    assert!(script("db.orders.aggregate([{ $mtc|", &catalog).has("$match"));
    assert!(script("db.orders.aggregate([{ $m|", &catalog).has("$match"));
}

#[test]
fn keywords_follow_the_dialect() {
    assert!(run(
        &sql_editor(SqlFlavor::Postgres),
        "select * from a where x il|",
        &EmptyCatalog
    )
    .has("ILIKE"));
    assert!(!run(
        &sql_editor(SqlFlavor::Mysql),
        "select * from a where x il|",
        &EmptyCatalog
    )
    .has("ILIKE"));
    assert!(run(&sql_editor(SqlFlavor::Sqlite), "prag|", &EmptyCatalog).has("PRAGMA"));
    // DuckDB: its own statements, clauses and library on top of the PostgreSQL-style vocabulary it shares.
    let duckdb = sql_editor(SqlFlavor::Duckdb);
    assert!(run(&duckdb, "prag|", &EmptyCatalog).has("PRAGMA"));
    assert!(run(&duckdb, "select * from t qual|", &EmptyCatalog).has("QUALIFY"));
    assert!(run(&duckdb, "select read_c|", &EmptyCatalog).has("READ_CSV"));
    assert!(run(&duckdb, "select list_tr|", &EmptyCatalog).has("LIST_TRANSFORM"));
    assert!(run(&duckdb, "select date_tr|", &EmptyCatalog).has("DATE_TRUNC"), "PostgreSQL's functions that DuckDB has");
    assert!(run(&duckdb, "select count|", &EmptyCatalog).has("COUNT"), "the shared core");
    assert!(run(&duckdb, "create table t (a huge|", &EmptyCatalog).has("HUGEINT"));
    // Firebird: the shared core, and its own clauses, statements, types and functions; not PostgreSQL's or MySQL's.
    let firebird = sql_editor(SqlFlavor::Firebird);
    assert!(run(&firebird, "select * from t whe|", &EmptyCatalog).has("WHERE"), "the shared core");
    assert!(run(&firebird, "select * from t ord|", &EmptyCatalog).has("ORDER BY"));
    assert!(run(&firebird, "select * from t order by a rows|", &EmptyCatalog).has("ROWS"));
    assert!(run(&firebird, "select * from t order by a offset 5 rows fetch fir|", &EmptyCatalog).has("FETCH FIRST"));
    assert!(run(&firebird, "execute b|", &EmptyCatalog).has("EXECUTE BLOCK"));
    assert!(run(&firebird, "select gen_|", &EmptyCatalog).has("GEN_ID"));
    assert!(run(&firebird, "select date|", &EmptyCatalog).has("DATEADD"));
    assert!(run(&firebird, "create table t (a bool|", &EmptyCatalog).has("BOOLEAN"));
    assert!(!run(&firebird, "select * from a where x il|", &EmptyCatalog).has("ILIKE"));
    assert!(!run(&firebird, "create table t (a jsonb|", &EmptyCatalog).has("JSONB"));
    // Cassandra: CQL's own statements, clauses, types and functions; none of the shared core that CQL lacks (a join, OFFSET, OR).
    let cql = sql_editor(SqlFlavor::Cassandra);
    assert!(run(&cql, "select * from t whe|", &EmptyCatalog).has("WHERE"));
    assert!(run(&cql, "select * from t where a = 1 all|", &EmptyCatalog).has("ALLOW FILTERING"));
    assert!(run(&cql, "select * from t where a = 1 per|", &EmptyCatalog).has("PER PARTITION LIMIT"));
    assert!(run(&cql, "insert into t (a) values (1) if not|", &EmptyCatalog).has("IF NOT EXISTS"));
    assert!(run(&cql, "insert into t (a) values (1) using t|", &EmptyCatalog).has("USING TTL"));
    assert!(run(&cql, "begin b|", &EmptyCatalog).has("BEGIN BATCH"));
    assert!(run(&cql, "select tok|", &EmptyCatalog).has("token"));
    assert!(run(&cql, "select count|", &EmptyCatalog).has("COUNT"));
    assert!(run(&cql, "create table t (a timeu|", &EmptyCatalog).has("timeuuid"));
    assert!(!run(&cql, "select * from t j|", &EmptyCatalog).has("JOIN"));
    assert!(!run(&cql, "select * from t where a = 1 o|", &EmptyCatalog).has("OR"));
    assert!(!run(&cql, "select * from t off|", &EmptyCatalog).has("OFFSET"));
    // `//` starts a comment and `$$ .. $$` a string: nothing is completed inside either.
    assert!(run(&cql, "select a // sel|", &EmptyCatalog).items.is_empty());
    assert!(run(&cql, "select $$ sel| $$", &EmptyCatalog).items.is_empty());
    assert!(!run(&sql_editor(SqlFlavor::Postgres), "begin b|", &EmptyCatalog).has("BEGIN BATCH"));
    // Elasticsearch and OpenSearch: a read-only SELECT, SHOW and DESCRIBE, their own functions, and the console requests as snippets.
    let es = sql_editor(SqlFlavor::Elasticsearch);
    assert!(run(&es, "select * from t whe|", &EmptyCatalog).has("WHERE"));
    assert!(run(&es, "select * from t group|", &EmptyCatalog).has("GROUP BY"));
    assert!(run(&es, "show t|", &EmptyCatalog).has("SHOW TABLES"));
    assert!(run(&es, "select mat|", &EmptyCatalog).has("MATCH"));
    assert!(run(&es, "select date_tr|", &EmptyCatalog).has("DATE_TRUNC"));
    assert!(!run(&es, "select * from t j|", &EmptyCatalog).has("JOIN"));
    assert!(!run(&es, "ins|", &EmptyCatalog).has("INSERT INTO"));
    let console = run(&es, "get|", &EmptyCatalog);
    assert_eq!(console.kind_of("GET index/_search"), Kind::Snippet);
    assert_eq!(console.insert_of("GET index/_search"), "GET index/_search\n{\n  \"query\": {\"match_all\": {}}\n}", "the method keeps its case");
    assert!(run(&es, "dele|", &EmptyCatalog).has("DELETE index/_doc/id"));
    assert!(!run(&sql_editor(SqlFlavor::Postgres), "get|", &EmptyCatalog).has("GET index/_search"));
    // DynamoDB: PartiQL's statements and functions and the table commands; no join, aggregate or `LIMIT`.
    let ddb = sql_editor(SqlFlavor::Dynamodb);
    assert!(run(&ddb, "sel|", &EmptyCatalog).has("SELECT"));
    assert!(run(&ddb, "show t|", &EmptyCatalog).has("SHOW TABLES"));
    assert!(run(&ddb, "desc|", &EmptyCatalog).has("DESCRIBE"));
    assert!(run(&ddb, "drop t|", &EmptyCatalog).has("DROP TABLE"));
    assert!(run(&ddb, "select * from t where begins|", &EmptyCatalog).has("begins_with"));
    assert!(run(&ddb, "select * from t where a is mis|", &EmptyCatalog).has("IS MISSING"));
    assert!(!run(&ddb, "select * from t j|", &EmptyCatalog).has("JOIN"));
    assert!(!run(&ddb, "select * from t li|", &EmptyCatalog).has("LIMIT"));
    assert!(!run(&ddb, "select cou|", &EmptyCatalog).has("COUNT"));
    // What DuckDB does not have is not offered from PostgreSQL's list, and none of it leaks the other way.
    assert!(!run(&duckdb, "create table t (a jsonb|", &EmptyCatalog).has("JSONB"));
    assert!(!run(&duckdb, "create table t (a bigser|", &EmptyCatalog).has("BIGSERIAL"));
    assert!(!run(&sql_editor(SqlFlavor::Postgres), "select read_c|", &EmptyCatalog).has("READ_CSV"));
    assert!(!run(&sql_editor(SqlFlavor::Sqlite), "select * from t qual|", &EmptyCatalog).has("QUALIFY"));
    // `$$ ... $$` is a string in DuckDB as in PostgreSQL: the cursor inside it completes nothing.
    assert!(run(&duckdb, "select $$ sel| $$", &EmptyCatalog).items.is_empty());
    assert!(!run(&sql_editor(SqlFlavor::Postgres), "prag|", &EmptyCatalog).has("PRAGMA"));
    assert!(run(&sql_editor(SqlFlavor::Mysql), "us|", &EmptyCatalog).has("USE"));
}

#[test]
fn clause_keywords_continue_a_query_after_a_table() {
    let out = pg("select * from users wh|", &shop());
    assert_eq!(out.labels()[0], "WHERE");
    assert!(pg("select * from users u le|", &shop()).has("LEFT JOIN"));
}

#[test]
fn inserted_words_follow_the_typed_case() {
    assert_eq!(
        pg("select * from a wh|", &EmptyCatalog).insert_of("WHERE"),
        "where"
    );
    assert_eq!(
        pg("select * from a WH|", &EmptyCatalog).insert_of("WHERE"),
        "WHERE"
    );
    assert_eq!(pg("select su|", &EmptyCatalog).insert_of("SUM"), "sum()");
    assert_eq!(pg("select NO|", &EmptyCatalog).insert_of("NOW"), "NOW()");
}

#[test]
fn upper_case_setting_inserts_upper_case_words_whatever_was_typed() {
    let upper = |marked| cased(SqlFlavor::Postgres, KeywordCase::Upper, marked);
    assert_eq!(upper("select * from a wh|").insert_of("WHERE"), "WHERE");
    assert_eq!(upper("sel|").insert_of("SELECT"), "SELECT");
    assert_eq!(upper("select su|").insert_of("SUM"), "SUM()");
    assert_eq!(upper("select NO|").insert_of("NOW"), "NOW()");
}

#[test]
fn lower_case_setting_inserts_lower_case_words_whatever_was_typed() {
    let lower = |marked| cased(SqlFlavor::Postgres, KeywordCase::Lower, marked);
    assert_eq!(lower("select * from a WH|").insert_of("WHERE"), "where");
    assert_eq!(lower("SEL|").insert_of("SELECT"), "select");
    assert_eq!(lower("select SU|").insert_of("SUM"), "sum()");
}

#[test]
fn as_typed_setting_follows_the_typed_case() {
    let keep = |marked| cased(SqlFlavor::Postgres, KeywordCase::Keep, marked);
    assert_eq!(keep("select * from a wh|").insert_of("WHERE"), "where");
    assert_eq!(keep("select * from a WH|").insert_of("WHERE"), "WHERE");
    assert_eq!(keep("select * from a Wh|").insert_of("WHERE"), "WHERE");
}

#[test]
fn mixed_case_function_names_keep_their_spelling_in_every_case_setting() {
    for case in [KeywordCase::Upper, KeywordCase::Lower, KeywordCase::Keep] {
        let out = cased(SqlFlavor::Clickhouse, case, "select toStartOfInt|");
        assert_eq!(out.insert_of("toStartOfInterval"), "toStartOfInterval()", "{case:?}");
    }
}

#[test]
fn replace_range_and_highlight_cover_the_typed_prefix() {
    let out = pg("select * from us|ers", &shop());
    assert_eq!(out.replace, 14..16);
    let catalog = shop();
    let completions = complete(
        &sql_editor(SqlFlavor::Postgres),
        "select * from us",
        16,
        &catalog,
    );
    assert_eq!(completions.items[0].matched, 2);
    let word = complete(
        &sql_editor(SqlFlavor::Postgres),
        "select * from rs",
        16,
        &catalog,
    );
    // `rs` would only match "users" by subsequence, which needs 3 characters.
    assert!(word.items.is_empty());
    let fuzzy = complete(
        &sql_editor(SqlFlavor::Postgres),
        "select * from urs",
        17,
        &catalog,
    );
    assert!(fuzzy.items.iter().all(|item| item.matched == 0));
}

#[test]
fn table_fragment_editor_completes_columns_of_its_table() {
    let editor = Editor::Sql(SqlEditor {
        flavor: SqlFlavor::Postgres,
        identifier_quote: '"',
        keyword_case: KeywordCase::Keep,
        manual: false,
        fragment_of: Some(Fragment {
            table: Relation {
                namespace: None,
                name: "users",
                view: false,
            },
            order_by: false,
        }),
        snippets: &[],
    });
    let catalog = shop();
    let out = run(&editor, "na|", &catalog);
    assert_eq!(out.labels()[0], "name");
    assert_eq!(
        run(&editor, "name = 'x' and |", &catalog).labels()[..3],
        ["id", "name", "email"]
    );
    assert!(run(&editor, "name = 'a|", &catalog).items.is_empty());
}

fn fragment(flavor: SqlFlavor, order_by: bool) -> Editor<'static> {
    let Editor::Sql(editor) = sql_editor(flavor) else { unreachable!() };
    Editor::Sql(SqlEditor {
        fragment_of: Some(Fragment {
            table: Relation {
                namespace: None,
                name: "t",
                view: false,
            },
            order_by,
        }),
        ..editor
    })
}

const ALL_FLAVORS: [SqlFlavor; 7] = [
    SqlFlavor::Postgres,
    SqlFlavor::Sqlite,
    SqlFlavor::Mysql,
    SqlFlavor::Mariadb,
    SqlFlavor::Clickhouse,
    SqlFlavor::Duckdb,
    SqlFlavor::Mssql,
];

fn bar_table() -> StaticCatalog {
    StaticCatalog::default().table("t", &["id", "status", "Order Total", "created at"])
}

#[test]
fn a_where_fragment_offers_conditions_for_every_dialect_and_no_clauses_or_sort_words() {
    for flavor in ALL_FLAVORS {
        let editor = fragment(flavor, false);
        let catalog = bar_table();
        assert_eq!(run(&editor, "sta|", &catalog).labels()[0], "status", "{flavor:?}");
        let words = run(&editor, "id a|", &catalog);
        assert!(words.has("AND") && !words.has("ASC") && !words.has("ALL"), "{flavor:?} {:?}", words.labels());
        let words = run(&editor, "id i|", &catalog);
        assert!(words.has("IN") && words.has("IS NULL"), "{flavor:?} {:?}", words.labels());
        assert!(!words.has("INNER JOIN"), "{flavor:?} {:?}", words.labels());
        assert_eq!(words.has("ILIKE"), matches!(flavor, SqlFlavor::Postgres | SqlFlavor::Duckdb | SqlFlavor::Clickhouse), "{flavor:?}");
        let words = run(&editor, "id o|", &catalog);
        assert!(words.has("OR") && !words.has("ORDER BY") && !words.has("OVER"), "{flavor:?} {:?}", words.labels());
        assert!(run(&editor, "id b|", &catalog).has("BETWEEN"), "{flavor:?}");
        assert!(run(&editor, "id n|", &catalog).has("NOT"), "{flavor:?}");
        assert!(!run(&editor, "id n|", &catalog).has("NULLS FIRST"), "{flavor:?}");
    }
}

#[test]
fn an_order_by_fragment_offers_columns_and_sort_modifiers_where_the_dialect_has_them() {
    for flavor in ALL_FLAVORS {
        let editor = fragment(flavor, true);
        let catalog = bar_table();
        assert_eq!(run(&editor, "sta|", &catalog).labels()[0], "status", "{flavor:?}");
        let words = run(&editor, "id a|", &catalog);
        assert!(words.has("ASC") && !words.has("AND"), "{flavor:?} {:?}", words.labels());
        assert!(run(&editor, "id d|", &catalog).has("DESC"), "{flavor:?}");
        let nulls = run(&editor, "id desc n|", &catalog);
        let supported = matches!(
            flavor,
            SqlFlavor::Postgres | SqlFlavor::Sqlite | SqlFlavor::Duckdb | SqlFlavor::Clickhouse
        );
        assert_eq!(nulls.has("NULLS FIRST") && nulls.has("NULLS LAST"), supported, "{flavor:?} {:?}", nulls.labels());
        assert!(!nulls.has("NOT") && !nulls.has("IN"), "{flavor:?} {:?}", nulls.labels());
        // A second term starts like the first.
        assert_eq!(run(&editor, "id desc, sta|", &catalog).labels()[0], "status", "{flavor:?}");
        assert!(run(&editor, "id desc, |", &catalog).has("status"), "{flavor:?}");
    }
}

#[test]
fn a_fragment_quotes_a_column_name_the_dialects_way_only_when_it_needs_it() {
    let catalog = bar_table();
    for (flavor, quoted) in [
        (SqlFlavor::Postgres, "\"Order Total\""),
        (SqlFlavor::Mysql, "`Order Total`"),
        (SqlFlavor::Sqlite, "\"Order Total\""),
        (SqlFlavor::Clickhouse, "`Order Total`"),
    ] {
        let editor = fragment(flavor, false);
        let out = run(&editor, "ord|", &catalog);
        assert_eq!(out.labels()[0], "Order Total", "{flavor:?}");
        assert_eq!(out.insert_of("Order Total"), quoted, "{flavor:?}");
        assert_eq!(run(&editor, "sta|", &catalog).insert_of("status"), "status", "{flavor:?}");
    }
    // PostgreSQL folds an unquoted name to lower case, so a camel-case one is quoted there only.
    let camel = StaticCatalog::default().table("t", &["createdAt"]);
    assert_eq!(run(&fragment(SqlFlavor::Postgres, true), "cre|", &camel).insert_of("createdAt"), "\"createdAt\"");
    assert_eq!(run(&fragment(SqlFlavor::Mysql, true), "cre|", &camel).insert_of("createdAt"), "createdAt");
}

#[test]
fn results_are_capped_and_ranked_prefix_before_word_before_subsequence() {
    let catalog = StaticCatalog::default()
        .table("customer_ids", &[])
        .table("id", &[])
        .table("idx", &[])
        .table("c_i_d", &[]);
    let out = pg("select * from id|", &catalog);
    assert_eq!(out.labels(), ["id", "idx", "customer_ids"]);
    // Three characters allow fuzzy matches, shorter names first.
    let catalog = catalog.table("cust_i_d", &[]);
    assert_eq!(
        pg("select * from cid|", &catalog).labels(),
        ["c_i_d", "cust_i_d", "customer_ids"]
    );
    let many: Vec<String> = (0..500).map(|i| format!("table_{i}")).collect();
    let mut big = StaticCatalog::default();
    for name in &many {
        big = big.table(name, &[]);
    }
    assert_eq!(pg("select * from t|", &big).items.len(), MAX_ITEMS);
}

#[test]
fn accepting_the_first_item_produces_valid_text() {
    assert_eq!(
        pg("select * from us|", &shop()).accept_first(),
        "select * from users"
    );
    assert_eq!(
        pg("select u.na| from users u", &shop()).accept_first(),
        "select u.name from users u"
    );
}

// -------------------------------------------------------------- Mongo

#[test]
fn script_root_offers_templates_then_shell_methods() {
    let out = script("d|", &mongo_catalog());
    for snippet in [
        "db.collection.find",
        "db.collection.aggregate",
        "db.getCollection",
        "db.version",
        "db.stats",
        "db.serverStatus",
    ] {
        assert_eq!(out.kind_of(snippet), Kind::Snippet, "{snippet}");
    }
    for method in ["distinct", "deleteOne", "deleteMany", "dataSize"] {
        assert_eq!(out.kind_of(method), Kind::Method, "{method}");
        assert!(!out.detail_of(method).is_empty());
    }
    assert_eq!(out.detail_of("db.collection.find"), "Find documents");
    assert!(out.position("db.collection.find") < out.position("distinct"));
    // The tab's collection is substituted into the template.
    assert_eq!(out.insert_of("db.collection.find"), "db.orders.find({})");
    assert!(script("|", &mongo_catalog()).items.is_empty());
}

#[test]
fn db_dot_lists_collections_and_database_methods() {
    let out = script("db.|", &mongo_catalog());
    assert_eq!(out.labels()[..3], ["orders", "users", "my-coll"]);
    assert_eq!(out.kind_of("orders"), Kind::Collection);
    for method in ["getCollection", "version", "stats", "serverStatus"] {
        assert_eq!(out.kind_of(method), Kind::Method, "{method}");
    }
    assert_eq!(out.insert_of("my-coll"), "getCollection(\"my-coll\")");
    let filtered = script("db.us|", &mongo_catalog());
    assert_eq!(filtered.labels()[0], "users");
    assert_eq!(filtered.replace, 3..5);
}

#[test]
fn collection_dot_lists_collection_methods() {
    let out = script("db.orders.|", &mongo_catalog());
    assert_eq!(out.labels()[..3], ["find", "findOne", "aggregate"]);
    assert_eq!(out.insert_of("find"), "find({})");
    let filtered = script("db.orders.fin|", &mongo_catalog());
    assert!(filtered.has("find") && filtered.has("findOneAndUpdate") && !filtered.has("distinct"));
    assert_eq!(filtered.accept_first(), "db.orders.find({})");
}

#[test]
fn chained_calls_offer_cursor_and_collection_methods() {
    let cursor = script("db.orders.find({}).|", &mongo_catalog());
    assert!(cursor.has("sort") && cursor.has("limit") && cursor.has("skip") && cursor.has("count"));
    let sorted = script("db.orders.find({}).sort({ a: 1 }).|", &mongo_catalog());
    assert!(sorted.has("limit") && !sorted.has("count"));
    let by_name = script("db.getCollection(\"x\").fi|", &mongo_catalog());
    assert!(by_name.has("find"));
}

#[test]
fn the_shell_surface_is_completed_db_collection_cursor_helpers_use_and_show() {
    let catalog = mongo_catalog();
    // db.<helper>
    let db = script("db.|", &catalog);
    for helper in ["getSiblingDB", "createCollection", "adminCommand", "currentOp", "killOp", "dropDatabase", "hello"] {
        assert_eq!(db.kind_of(helper), Kind::Method, "{helper}");
    }
    // db.<collection>.<method>
    let collection = script("db.orders.|", &catalog);
    for method in ["bulkWrite", "estimatedDocumentCount", "replaceOne", "createIndexes", "renameCollection", "explain"] {
        assert_eq!(collection.kind_of(method), Kind::Method, "{method}");
    }
    // cursor methods after find / aggregate / a modifier, and the call shape of the new ones
    for source in ["db.orders.find({}).|", "db.orders.aggregate([]).|", "db.orders.find({}).project({ a: 1 }).|", "db.orders.find({}).batchSize(10).|"] {
        let cursor = script(source, &catalog);
        for method in ["forEach", "map", "hasNext", "next", "itcount", "batchSize", "hint", "maxTimeMS", "close"] {
            assert!(cursor.has(method), "{source}: {method}");
        }
    }
    assert!(script("db.getSiblingDB(\"x\").|", &catalog).has("dropDatabase"));
    assert!(script("db.orders.find({}).project({ |", &catalog).has("status"), "project takes fields");
    assert!(script("db.orders.remove({ |", &catalog).has("status"), "legacy remove takes a filter");
    // statement start: show / use / it and the printing helpers
    let root = script("s|", &catalog);
    for text in ["show dbs", "show collections"] {
        assert_eq!(root.kind_of(text), Kind::Snippet, "{text}");
    }
    assert_eq!(script("p|", &catalog).kind_of("printjson"), Kind::Snippet);
    assert_eq!(script("us|", &catalog).kind_of("use"), Kind::Snippet);
    assert_eq!(script("i|", &catalog).kind_of("it"), Kind::Snippet);
    // BSON constructors in value position
    let value = script("db.orders.insertOne({ n: Num|", &catalog);
    assert!(value.has("NumberInt") && value.has("NumberDecimal") && value.has("NumberLong"));
}

#[test]
fn get_collection_argument_completes_collection_names() {
    let out = script("db.getCollection(\"or|", &mongo_catalog());
    assert_eq!(out.labels()[0], "orders");
    assert_eq!(out.replace, 18..20);
}

#[test]
fn filter_argument_offers_fields_and_logical_operators_then_comparisons() {
    let keys = script("db.orders.find({ |", &mongo_catalog());
    assert_eq!(keys.labels()[..2], ["status", "total"]);
    assert_eq!(keys.kind_of("status"), Kind::Field);
    assert_eq!(keys.insert_of("status"), "status: ");
    assert!(keys.has("$and"));
    assert!(!keys.has("$gt"));
    let logical = script("db.orders.find({ $|", &mongo_catalog());
    assert!(logical.has("$or") && logical.has("$expr") && !logical.has("$gt"));
    let comparison = script("db.orders.find({ total: { $|", &mongo_catalog());
    assert_eq!(comparison.kind_of("$gt"), Kind::Operator);
    assert_eq!(
        comparison.detail_of("$gt"),
        "Matches values greater than a value"
    );
    assert!(comparison.has("$in") && !comparison.has("$and"));
    let after_comma = script("db.orders.find({ status: 'A', |", &mongo_catalog());
    assert!(after_comma.has("total"));
    let nested = script("db.orders.find({ $or: [{ |", &mongo_catalog());
    assert!(nested.has("status"));
}

#[test]
fn update_documents_offer_update_operators_then_fields() {
    let out = script("db.orders.updateOne({}, { $|", &mongo_catalog());
    assert!(out.has("$set") && out.has("$inc") && !out.has("$gt"));
    let fields = script("db.orders.updateOne({}, { $set: { |", &mongo_catalog());
    assert!(fields.has("status") && !fields.has("$set"));
    let push = script(
        "db.orders.updateOne({}, { $push: { tags: { $|",
        &mongo_catalog(),
    );
    assert!(push.has("$each") && !push.has("$set"));
}

#[test]
fn pipeline_stages_accumulators_and_nested_filters() {
    let stages = script("db.orders.aggregate([{ $|", &mongo_catalog());
    assert_eq!(stages.labels()[0], "$match");
    assert!(stages.has("$lookup") && !stages.has("$gt"));
    let group = script(
        "db.orders.aggregate([{ $group: { _id: \"$status\", n: { $|",
        &mongo_catalog(),
    );
    assert!(group.has("$sum") && group.has("$avg") && !group.has("$match"));
    let matching = script("db.orders.aggregate([{ $match: { |", &mongo_catalog());
    assert!(matching.has("status"));
    let after_group_id = script("db.orders.aggregate([{ $group: { _id: |", &mongo_catalog());
    assert!(after_group_id.items.is_empty());
    let lookup = script("db.orders.aggregate([{ $lookup: { |", &mongo_catalog());
    assert_eq!(
        lookup.labels()[..4],
        ["from", "localField", "foreignField", "as"]
    );
    let from = script(
        "db.orders.aggregate([{ $lookup: { from: \"u|",
        &mongo_catalog(),
    );
    assert_eq!(from.labels()[0], "users");
    let reference = script(
        "db.orders.aggregate([{ $group: { _id: \"$st|",
        &mongo_catalog(),
    );
    assert_eq!(reference.insert_of("status"), "$status");
}

#[test]
fn json_filter_editor_quotes_keys_and_completes_inside_quotes() {
    let editor = mongo(MongoRole::Filter, true);
    let catalog = mongo_catalog();
    let bare = run(&editor, "{ st|", &catalog);
    assert_eq!(bare.insert_of("status"), "\"status\": ");
    assert_eq!(bare.accept_first(), "{ \"status\": ");
    let quoted = run(&editor, "{ \"to|", &catalog);
    assert_eq!(quoted.labels()[0], "total");
    assert_eq!(quoted.insert_of("total"), "total");
    assert_eq!(quoted.replace, 3..5);
    let operator = run(&editor, "{ \"total\": { \"$|", &catalog);
    assert!(operator.has("$gte"));
    assert_eq!(operator.insert_of("$gte"), "$gte");
    let value = run(&editor, "{ \"total\": nu|", &catalog);
    assert_eq!(value.labels(), ["null"]);
}

#[test]
fn sort_projection_pipeline_and_stage_editors_know_their_root() {
    let catalog = mongo_catalog();
    assert!(run(&mongo(MongoRole::Sort, true), "{ |", &catalog).has("status"));
    assert!(!run(&mongo(MongoRole::Sort, true), "{ |", &catalog).has("$and"));
    // Second argument of `find` is a projection document.
    assert!(script("db.orders.find({}, { |", &catalog).has("total"));
    let pipeline = run(&mongo(MongoRole::Pipeline, false), "[ { $m|", &catalog);
    assert!(pipeline.has("$match") && pipeline.has("$merge"));
    let stage = run(
        &mongo(MongoRole::Stage("$lookup"), false),
        "{ fr|",
        &catalog,
    );
    assert_eq!(stage.labels()[0], "from");
    let matching = run(&mongo(MongoRole::Stage("$match"), false), "{ |", &catalog);
    assert!(matching.has("status") && matching.has("$and"));
}

#[test]
fn nothing_is_offered_inside_comments_or_unknown_positions() {
    assert!(script("// db.|", &mongo_catalog()).items.is_empty());
    assert!(script("/* d| */", &mongo_catalog()).items.is_empty());
    assert!(script("db.orders.find({ status: |", &mongo_catalog())
        .items
        .is_empty());
    assert!(script("print(|", &mongo_catalog()).items.is_empty());
}

// -------------------------------------------------------- performance

fn big_catalog(tables: usize) -> StaticCatalog {
    let mut catalog = StaticCatalog::default();
    for index in 0..tables {
        catalog
            .relations
            .push((None, format!("table_{index:05}"), index % 20 == 0));
    }
    catalog.columns.push((
        None,
        "table_00042".to_owned(),
        (0..40)
            .map(|i| (format!("col_{i}"), Some("integer".to_owned())))
            .collect(),
    ));
    catalog
}

/// 10k-table cache: every keystroke context stays far below a frame.
#[test]
fn ten_thousand_tables_complete_within_a_millisecond() {
    let catalog = big_catalog(10_000);
    let editor = sql_editor(SqlFlavor::Postgres);
    let cases = [
        ("select * from |", "empty prefix after FROM"),
        ("select * from t|", "one-letter prefix"),
        ("select * from table_00042|", "full name"),
        ("select * from ta_042|", "subsequence"),
        (
            "select * from table_00042 t where t.c|",
            "columns of one table",
        ),
        ("s|", "statement start"),
    ];
    for (marked, what) in cases {
        let cursor = marked.find('|').unwrap();
        let text = marked.replacen('|', "", 1);
        for _ in 0..20 {
            std::hint::black_box(complete(&editor, &text, cursor, &catalog));
        }
        let runs = 200;
        let start = Instant::now();
        for _ in 0..runs {
            std::hint::black_box(complete(&editor, &text, cursor, &catalog));
        }
        let micros = start.elapsed().as_secs_f64() * 1e6 / f64::from(runs);
        println!("completion latency, 10k tables, {what:<28}: {micros:>8.1} us");
        // The 1 ms budget is for optimized builds; unoptimized runs under a
        // loaded test machine only guard against pathological slowdowns.
        let budget = if cfg!(debug_assertions) {
            250_000.0
        } else {
            1_000.0
        };
        assert!(micros < budget, "{what}: {micros} us");
    }
}


// ------------------------------------------------------------ ClickHouse

fn ch(marked: &str, catalog: &dyn Catalog) -> Out {
    run(&sql_editor(SqlFlavor::Clickhouse), marked, catalog)
}

#[test]
fn clickhouse_from_lists_tables_with_backtick_quoting() {
    let out = ch("select * from |", &shop());
    for table in ["users", "orders", "active_users"] {
        assert!(out.has(table), "{table} in {:?}", out.labels());
    }
    assert_eq!(out.insert_of("Order Items"), "`Order Items`");
    assert_eq!(out.kind_of("active_users"), Kind::View);
}

#[test]
fn clickhouse_function_names_keep_their_case_and_match_by_prefix() {
    let out = ch("select toSt|", &EmptyCatalog);
    for name in ["toStartOfInterval", "toStartOfDay", "toStartOfMonth"] {
        assert_eq!(out.kind_of(name), Kind::Function, "{name}");
    }
    assert_eq!(out.insert_of("toStartOfInterval"), "toStartOfInterval()");
    assert!(!out.detail_of("toStartOfInterval").is_empty());
    // A lower-case query lower-cases SQL words but never a case-sensitive name.
    let lower = ch("select tostart|", &EmptyCatalog);
    assert_eq!(lower.insert_of("toStartOfInterval"), "toStartOfInterval()");
    let words = ch("select * from users wh|", &shop());
    assert_eq!(words.insert_of("WHERE"), "where");
    for (marked, name) in [
        ("select uniq|", "uniqExact"),
        ("select quant|", "quantile"),
        ("select groupA|", "groupArray"),
        ("select arrayJ|", "arrayJoin"),
        ("select countI|", "countIf"),
        ("select sumI|", "sumIf"),
        ("select argM|", "argMax"),
        ("select formatReadableS|", "formatReadableSize"),
        ("select JSONExt|", "JSONExtract"),
        ("select toDateT|", "toDateTime"),
    ] {
        assert_eq!(ch(marked, &EmptyCatalog).kind_of(name), Kind::Function, "{name}");
    }
    assert_eq!(ch("select any|", &EmptyCatalog).kind_of("any"), Kind::Function);
    assert_eq!(ch("select no|", &EmptyCatalog).insert_of("NOW"), "now()");
    assert_eq!(ch("select tod|", &EmptyCatalog).insert_of("today"), "today()");
}

#[test]
fn clickhouse_engine_names_follow_engine_with_or_without_equals() {
    for marked in [
        "create table t (id UInt64) engine = |",
        "CREATE TABLE t (id UInt64) ENGINE=|",
        "create table t (id UInt64) engine |",
    ] {
        let out = ch(marked, &EmptyCatalog);
        for engine in [
            "MergeTree",
            "ReplacingMergeTree",
            "SummingMergeTree",
            "AggregatingMergeTree",
            "CollapsingMergeTree",
            "ReplicatedMergeTree",
            "Memory",
            "Log",
            "Distributed",
        ] {
            assert!(out.has(engine), "{engine} in {marked}");
        }
        assert!(!out.has("SELECT") && !out.has("users"), "{marked}");
    }
    let typed = ch("create table t (id UInt64) engine = Repl|", &EmptyCatalog);
    assert_eq!(typed.labels()[0], "ReplacingMergeTree");
    assert!(typed.has("ReplicatedMergeTree") && !typed.has("MergeTree"));
    // Case of the typed word does not rewrite the engine's spelling.
    let lower = ch("create table t (id UInt64) engine = merget|", &EmptyCatalog);
    assert_eq!(lower.insert_of("MergeTree"), "MergeTree");
    // Other dialects have no ClickHouse engines here.
    assert!(!run(
        &sql_editor(SqlFlavor::Postgres),
        "create table t (id int) engine = |",
        &EmptyCatalog
    )
    .has("ReplacingMergeTree"));
}

#[test]
fn clickhouse_table_modifiers_follow_a_table_and_are_not_aliases() {
    for (marked, keyword) in [
        ("select * from users fin|", "FINAL"),
        ("select * from users prew|", "PREWHERE"),
        ("select * from users sam|", "SAMPLE"),
        ("select * from users sett|", "SETTINGS"),
        ("select * from users for|", "FORMAT"),
        ("select * from users array|", "ARRAY JOIN"),
    ] {
        let out = ch(marked, &shop());
        assert_eq!(out.kind_of(keyword), Kind::Keyword, "{keyword}");
    }
    // `FINAL` / `SAMPLE` are modifiers, not the alias of `users`.
    for marked in [
        "select users.| from users final",
        "select users.| from users sample 0.1",
    ] {
        let out = ch(marked, &shop());
        assert!(out.has("email"), "{marked}: {:?}", out.labels());
    }
    // PREWHERE filters like WHERE: columns are offered after it.
    assert!(ch("select * from users prewhere |", &shop()).has("email"));
    assert!(ch("select * from users prewhere na|", &shop()).has("name"));
    // ARRAY JOIN takes columns, not tables.
    let array_join = ch("select * from users array join |", &shop());
    assert!(!array_join.has("orders"));
    // None of it leaks into the other dialects.
    assert!(!pg("select * from users fin|", &shop()).has("FINAL"));
    assert!(!pg("select toSt|", &EmptyCatalog).has("toStartOfInterval"));
}

#[test]
fn clickhouse_statements_honour_backslash_escapes_and_hash_comments() {
    // `\'` keeps the `;` inside the string, so this is one statement.
    let out = ch(r"select 'a\'; select', toSt|", &EmptyCatalog);
    assert!(out.has("toStartOfInterval"), "{:?}", out.labels());
    // `#` comments out the rest of the line.
    assert!(ch("select 1 # toSt|", &EmptyCatalog).items.is_empty());
    // Standard SQL dialects read the first example as two statements.
    assert!(run(
        &sql_editor(SqlFlavor::Postgres),
        r"select 'a\'; select', toSt|",
        &EmptyCatalog
    )
    .items
    .is_empty());
}

// ------------------------------------------------- completion on request

#[test]
fn an_empty_word_lists_nothing_while_typing_but_what_may_come_next_on_request() {
    // Typing: no menu on an empty statement or after a finished table reference.
    assert!(pg("|", &EmptyCatalog).items.is_empty());
    assert!(pg("select * from users |", &shop()).items.is_empty());
    // On request: the statement starters ...
    let start = pg_manual("|", &EmptyCatalog);
    assert_eq!(start.labels()[0], "select *");
    assert!(start.has("insert into") && start.has("common table expression"), "{:?}", start.labels());
    // ... and what may follow a table.
    let after_table = pg_manual("select * from users |", &shop());
    assert!(after_table.has("WHERE") && after_table.has("JOIN"), "{:?}", after_table.labels());
}

#[test]
fn a_select_list_on_request_lists_columns_first_then_functions_and_keywords() {
    let out = pg_manual("select | from users", &shop());
    let labels = out.labels();
    assert_eq!(&labels[..3], ["id", "name", "email"], "{labels:?}");
    assert!(out.has("users") && out.has("DISTINCT") && out.has("CASE"), "{labels:?}");
    assert!(out.position("email") < out.position("users"));
    assert!(out.position("users") < out.position("DISTINCT"));
    // The typed word is still what narrows the list.
    let typed = pg_manual("select na| from users", &shop());
    assert_eq!(typed.labels()[0], "name");
    // Comments and strings stay silent on request too.
    assert!(pg_manual("select 'ab|c'", &EmptyCatalog).items.is_empty());
    assert!(pg_manual("-- |", &EmptyCatalog).items.is_empty());
}

#[test]
fn a_mongo_script_on_request_lists_statements_and_values_after_an_empty_word() {
    assert!(script("|", &mongo_catalog()).items.is_empty());
    let start = script_manual("|", &mongo_catalog());
    assert_eq!(start.labels()[0], "db.collection.find");
    let values = run(
        &Editor::Mongo(MongoEditor {
            role: MongoRole::Filter,
            collection: Some("orders"),
            json: true,
            manual: true,
        }),
        r#"{"status": |}"#,
        &mongo_catalog(),
    );
    assert!(!values.items.is_empty());
    assert!(run(&mongo(MongoRole::Filter, true), r#"{"status": |}"#, &mongo_catalog()).items.is_empty());
}

#[test]
fn a_function_with_arguments_leaves_the_caret_between_its_parentheses() {
    let out = pg("select su|", &EmptyCatalog);
    assert_eq!(out.insert_of("SUM"), "sum()");
    assert_eq!(out.caret_back_of("SUM"), 1);
    // Without arguments there is nothing to type: the caret stays after `)`.
    let now = pg("select NO|", &EmptyCatalog);
    assert_eq!(now.insert_of("NOW"), "NOW()");
    assert_eq!(now.caret_back_of("NOW"), 0);
    // Keywords and names are plain.
    assert_eq!(pg("select * from a wh|", &EmptyCatalog).caret_back_of("WHERE"), 0);
    // The keyword-case setting still decides the case.
    let upper = cased(SqlFlavor::Postgres, KeywordCase::Upper, "select su|");
    assert_eq!((upper.insert_of("SUM"), upper.caret_back_of("SUM")), ("SUM()", 1));
}

// ------------------------------------------------------- foreign keys

fn linked() -> StaticCatalog {
    shop()
        .foreign_key("orders_user_fk", "orders", &["user_id"], "users", &["id"])
        .foreign_key("items_order_fk", "Order Items", &["order_id"], "orders", &["id"])
}

#[test]
fn tables_with_a_foreign_key_to_or_from_a_table_in_scope_come_first_after_join() {
    // Without foreign key metadata the catalog order stands.
    let plain = pg("select * from \"Order Items\" i join |", &shop());
    assert_eq!(plain.labels()[0], "users");
    // With it, the partner of the table in scope is first, and says why.
    let out = pg("select * from \"Order Items\" i join |", &linked());
    assert_eq!(out.labels()[0], "orders");
    assert_eq!(out.detail_of("orders"), "table, foreign key");
    assert_eq!(out.detail_of("users"), "table");
    // Both directions: orders declares a key to users and Order Items points at orders.
    let both = pg("select * from orders o join |", &linked());
    assert_eq!(&both.labels()[..2], ["users", "Order Items"]);
    // A typed word still narrows; the key partner wins among equal matches.
    let typed = pg("select * from orders o join u|", &linked());
    assert_eq!(typed.labels()[0], "users");
    // Plain FROM lists are not reordered.
    assert_eq!(pg("select * from |", &linked()).labels()[0], "users");
}

#[test]
fn a_join_condition_after_on_uses_the_aliases_in_scope() {
    let out = pg("select * from orders o join users u on |", &linked());
    assert_eq!(out.labels()[0], "o.user_id = u.id");
    assert_eq!(out.insert_of("o.user_id = u.id"), "o.user_id = u.id");
    assert_eq!(out.detail_of("o.user_id = u.id"), "foreign key orders_user_fk");
    // The child side comes first whichever table is joined.
    let reversed = pg("select * from users u join orders o on |", &linked());
    assert_eq!(reversed.labels()[0], "o.user_id = u.id");
    // Without an alias the table name stands; quoting follows the dialect.
    let bare = pg("select * from orders join users on |", &linked());
    assert_eq!(bare.labels()[0], "orders.user_id = users.id");
    let quoted = pg("select * from orders join \"Order Items\" on |", &linked());
    assert_eq!(quoted.labels()[0], "\"Order Items\".order_id = orders.id");
    let mysql = run(
        &sql_editor(SqlFlavor::Mysql),
        "select * from orders o join `Order Items` on |",
        &linked(),
    );
    assert_eq!(mysql.labels()[0], "`Order Items`.order_id = o.id");
    // The columns of the tables follow the conditions.
    assert!(out.position("o.user_id = u.id") < out.position("user_id"));
    // A typed word narrows the conditions like everything else.
    assert_eq!(pg("select * from orders o join users u on o|", &linked()).labels()[0], "o.user_id = u.id");
    assert!(!pg("select * from orders o join users u on q|", &linked()).has("o.user_id = u.id"));
    // Only the table joined last gets conditions: a later clause or an earlier ON do not.
    assert!(!pg("select * from orders o join users u on o.user_id = u.id where |", &linked()).has("o.user_id = u.id"));
}

#[test]
fn a_join_condition_links_the_joined_table_to_any_table_in_scope() {
    let out = pg(
        "select * from users u join orders o on o.user_id = u.id join \"Order Items\" i on |",
        &linked(),
    );
    assert_eq!(out.labels()[0], "i.order_id = o.id");
    assert!(!out.has("o.user_id = u.id"), "{:?}", out.labels());
}

#[test]
fn composite_keys_join_with_and_and_follow_the_keyword_case() {
    let catalog = shop().foreign_key(
        "lines_fk",
        "Order Items",
        &["order_id", "sku"],
        "orders",
        &["id", "status"],
    );
    let out = pg("select * from \"Order Items\" i join orders o on |", &catalog);
    assert_eq!(out.labels()[0], "i.order_id = o.id AND i.sku = o.status");
    let Editor::Sql(editor) = sql_editor(SqlFlavor::Postgres) else { unreachable!() };
    let lowered = run(
        &Editor::Sql(SqlEditor { keyword_case: KeywordCase::Lower, ..editor }),
        "select * from \"Order Items\" i join orders o on |",
        &catalog,
    );
    assert_eq!(lowered.labels()[0], "i.order_id = o.id and i.sku = o.status");
}

#[test]
fn the_on_item_after_the_joined_table_is_offered_on_request_or_when_on_is_typed_after_an_alias() {
    // Typing a space after the table: nothing new pops up.
    assert!(pg("select * from orders o join users u |", &linked()).items.is_empty());
    // On request: ON with the condition, before the plain keywords.
    let manual = pg_manual("select * from orders o join users u |", &linked());
    assert_eq!(manual.labels()[0], "ON");
    assert_eq!(manual.insert_of("ON"), "ON o.user_id = u.id");
    assert_eq!(manual.detail_of("ON"), "o.user_id = u.id");
    assert!(manual.has("WHERE"));
    // Typing `O` after an alias.
    let typed = pg("select * from orders o join users u O|", &linked());
    assert_eq!(typed.labels()[0], "ON");
    assert_eq!(typed.insert_of("ON"), "ON o.user_id = u.id");
    assert_eq!(typed.replace, 36..37);
    // The typed word may be the alias itself: no condition then.
    assert!(!pg("select * from orders o join users O|", &linked()).has("ON o.user_id = u.id"));
    assert!(!pg("select * from orders o join users u W|", &linked()).has("ON"));
}

#[test]
fn nothing_is_offered_from_foreign_keys_that_are_not_cached() {
    // `shop()` has no foreign key metadata: a catalog that answers "not loaded".
    assert_eq!(pg("select * from orders o join users u on |", &shop()).labels()[0], "o.id");
    assert!(!pg_manual("select * from orders o join users u |", &shop()).has("ON o.user_id = u.id"));
}

// ------------------------------------------------------------ expand *

/// `(label, insert, replace)` of the items of `marked` completed on request.
fn expand(marked: &str, catalog: &dyn Catalog) -> Vec<(String, String, Range<usize>)> {
    let Editor::Sql(editor) = sql_editor(SqlFlavor::Postgres) else { unreachable!() };
    let editor = Editor::Sql(SqlEditor { manual: true, ..editor });
    let cursor = marked.find('|').unwrap();
    let text = marked.replacen('|', "", 1);
    let completions = complete(&editor, &text, cursor, catalog);
    completions
        .items
        .iter()
        .map(|item| {
            (
                item.label.to_string(),
                item.insert.to_string(),
                item.replace.clone().unwrap_or(completions.replace.clone()),
            )
        })
        .collect()
}

#[test]
fn a_star_expands_to_the_columns_of_its_table() {
    let found = expand("select *| from users", &shop());
    assert_eq!(
        found,
        [("Expand to columns".to_owned(), "id, name, email".to_owned(), 7..8)]
    );
    // Accepting replaces the star and nothing else.
    let mut text = "select * from users".to_owned();
    text.replace_range(found[0].2.clone(), &found[0].1);
    assert_eq!(text, "select id, name, email from users");
    // After a comma and DISTINCT, inside a longer statement.
    assert_eq!(expand("select id, *| from users where id = 1", &shop())[0].1, "id, name, email");
    assert_eq!(expand("select distinct *| from users", &shop())[0].1, "id, name, email");
    // Not while typing.
    let typed = pg("select *| from users", &shop());
    assert!(!typed.has("Expand to columns"), "{:?}", typed.labels());
}

#[test]
fn a_star_over_several_tables_qualifies_the_columns_by_alias() {
    let found = expand("select *| from users u join orders o on o.user_id = u.id", &shop());
    assert_eq!(
        found[0].1,
        "u.id, u.name, u.email, o.id, o.user_id, o.total, o.status"
    );
    // Without aliases the table names qualify.
    let bare = expand("select *| from users join orders on true", &shop());
    assert!(bare[0].1.starts_with("users.id, users.name, users.email, orders.id"), "{}", bare[0].1);
    // `alias.*` expands that table only and replaces the qualifier too.
    let one = expand("select o.*| from users u join orders o on o.user_id = u.id", &shop());
    assert_eq!(one[0].1, "o.id, o.user_id, o.total, o.status");
    assert_eq!(one[0].2, 7..10);
    // Quoted per dialect.
    let spaced = StaticCatalog::default().table("t", &["id", "Mixed Case", "select"]);
    assert_eq!(expand("select *| from t", &spaced)[0].1, "id, \"Mixed Case\", \"select\"");
}

#[test]
fn a_star_is_not_expanded_where_it_is_not_a_select_list_star_or_the_columns_are_unknown() {
    let none = |marked: &str, catalog: &dyn Catalog| {
        let found = expand(marked, catalog);
        assert!(found.iter().all(|item| item.0 != "Expand to columns"), "{marked}: {found:?}");
    };
    none("select count(*|) from users", &shop());
    none("select 2 *| from users", &shop());
    none("select * from users where id *| 2", &shop());
    none("select u.*| from orders o", &shop());
    // Columns not cached, or unknowable (a subquery): nothing to expand to, and no noise.
    assert!(expand("select *| from nowhere", &shop()).is_empty());
    assert!(expand("select *| from (select 1 as a) d", &shop()).is_empty());
    assert!(expand("select *| from users u join nowhere n on true", &shop()).is_empty());
}

// ---------------------------------------------------------------- user snippets

fn with_snippets(snippets: &'static [crate::snippets::Snippet]) -> Editor<'static> {
    let Editor::Sql(editor) = sql_editor(SqlFlavor::Postgres) else { unreachable!() };
    Editor::Sql(SqlEditor { snippets, ..editor })
}

fn user_snippets() -> &'static [crate::snippets::Snippet] {
    use crate::snippets::{Origin, Snippet};
    static SNIPPETS: std::sync::LazyLock<Vec<Snippet>> = std::sync::LazyLock::new(|| {
        vec![
            Snippet::new("Count rows", "cnt", "SELECT COUNT(*) FROM $0;"),
            Snippet { origin: Origin::Source("shop".into()), ..Snippet::new("Top ten", "top10", "SELECT * FROM ${1:table} LIMIT 10") },
        ]
    });
    &SNIPPETS
}

#[test]
fn user_snippets_are_offered_by_their_prefix_anywhere_a_word_is_typed() {
    let editor = with_snippets(user_snippets());
    let at_start = run(&editor, "cn|", &EmptyCatalog);
    assert_eq!(at_start.labels()[0], "Count rows");
    assert_eq!(at_start.kind_of("Count rows"), Kind::Snippet);
    assert_eq!(at_start.detail_of("Count rows"), "snippet");
    // A snippet the typed text does not match is neither offered nor expanded.
    assert!(!at_start.has("Top ten"), "{:?}", at_start.labels());
    // In the middle of a statement too.
    let inside = run(&editor, "select 1 from users where id in (cn|", &shop());
    assert!(inside.has("Count rows"), "{:?}", inside.labels());
    // The project's snippet says where it comes from, and its first stop is where the caret goes.
    let project = run(&editor, "top1|", &EmptyCatalog);
    assert_eq!(project.labels()[0], "Top ten");
    assert_eq!(project.detail_of("Top ten"), "shop");
    assert_eq!(project.insert_of("Top ten"), "SELECT * FROM table LIMIT 10");
    assert_eq!(project.caret_back_of("Top ten"), "table LIMIT 10".len());
    // Not where a table is expected, not after a dot, and nothing without a prefix.
    assert!(!run(&editor, "select 1 from cn|", &shop()).has("Count rows"));
    assert!(!run(&editor, "select u.cn|", &shop()).has("Count rows"));
    assert!(!run(&editor, "select 1 from users u where |", &shop()).has("Count rows"));
}

#[test]
fn a_snippet_inserts_its_body_with_the_caret_at_the_zero_stop() {
    let editor = with_snippets(user_snippets());
    let out = run(&editor, "cnt|", &EmptyCatalog);
    assert_eq!(out.insert_of("Count rows"), "SELECT COUNT(*) FROM ;");
    assert_eq!(out.caret_back_of("Count rows"), 1);
    assert_eq!(out.accept_first(), "SELECT COUNT(*) FROM ;");
}

// ---------------------------------------------------------------- Expand * and the identifier tool

fn split_marker(marked: &str) -> (String, usize) {
    let at = marked.find('|').unwrap();
    (marked.replacen('|', "", 1), at)
}

fn star(marked: &str, catalog: &dyn Catalog) -> Option<Star> {
    let (text, end) = split_marker(marked);
    let Editor::Sql(editor) = sql_editor(SqlFlavor::Postgres) else { unreachable!() };
    expand_star_at(&editor, &text, end, catalog)
}

#[test]
fn expand_star_at_gives_the_columns_to_put_in_place_of_the_star() {
    let found = star("select *| from users", &shop());
    assert_eq!(found, Some(Star::Expanded { replace: 7..8, text: "id, name, email".into() }));
    // Several tables: qualified by alias; and the star of a second statement is its own.
    let several = star("select 1; select *| from users u join orders o on o.user_id = u.id", &shop());
    let Some(Star::Expanded { text, .. }) = several else { panic!("{several:?}") };
    assert_eq!(text, "u.id, u.name, u.email, o.id, o.user_id, o.total, o.status");
    // Inside a subquery: the subquery's table.
    let inner = star("select * from (select *| from orders) t", &shop());
    let Some(Star::Expanded { text, .. }) = inner else { panic!("{inner:?}") };
    assert_eq!(text, "id, user_id, total, status");
}

#[test]
fn expand_star_at_says_unknown_when_the_columns_are_not_cached_and_none_for_other_stars() {
    assert_eq!(star("select *| from nowhere", &shop()), Some(Star::Unknown { end: 8 }));
    assert_eq!(star("select count(*|) from users", &shop()), None);
    assert_eq!(star("select 2 *| 3", &shop()), None);
}

fn named(marked: &str) -> Option<(Option<String>, String)> {
    let (text, at) = split_marker(marked);
    let Editor::Sql(editor) = sql_editor(SqlFlavor::Postgres) else { unreachable!() };
    identifier_at(&editor, &text, at).map(|found| (found.namespace, found.name))
}

#[test]
fn the_identifier_under_the_caret_is_the_table_it_names_or_the_alias_stands_for() {
    let some = |ns: Option<&str>, name: &str| Some((ns.map(str::to_owned), name.to_owned()));
    assert_eq!(named("select * from ord|ers"), some(None, "orders"));
    assert_eq!(named("select * from orders|"), some(None, "orders"));
    assert_eq!(named("select * from pub|lic.orders"), some(Some("public"), "orders"));
    assert_eq!(named("select * from public.ord|ers o"), some(Some("public"), "orders"));
    assert_eq!(named("select * from \"my |tab\""), some(None, "my tab"));
    // An alias, and a column of an alias, are the aliased table.
    assert_eq!(named("select o|.id from orders o"), some(None, "orders"));
    assert_eq!(named("select o.i|d from public.orders o"), some(Some("public"), "orders"));
    assert_eq!(named("select * from orders o join users u on u|.id = o.user_id"), some(None, "users"));
    // Nothing on a space, a number, a string, a derived table's alias.
    assert_eq!(named("select * from orders |"), None);
    assert_eq!(named("select 1|2"), None);
    assert_eq!(named("select 'ab|c'"), None);
    assert_eq!(named("select d|.a from (select 1 as a) d"), None);
}

// ---------------------------------------------------------------- live diagnostics: speed

/// A script of `lines` lines, one statement of about a line each, over the tables of a catalog of `tables` tables.
fn big_script(lines: usize, tables: usize) -> (String, StaticCatalog) {
    let mut catalog = StaticCatalog::default();
    for table in 0..tables {
        catalog = catalog.table(&format!("table_{table:04}"), &["id", "name", "status", "created_at", "total"]);
    }
    catalog.default_namespace = Some("public".into());
    catalog.loaded.push("public".into());
    let script: String = (0..lines)
        .map(|line| {
            format!(
                "select t.id, t.name from table_{:04} t join table_{:04} u on u.id = t.id where t.status = 'x' and t.total > {line};\n",
                line % tables,
                (line + 1) % tables
            )
        })
        .collect();
    (script, catalog)
}

/// Typing in a 2,000-line script: what runs on the UI thread after a pause is the check of one statement (the lexing of
/// the whole script is the background executor's: `Script::of` and `statement_bounds`). It stays far under a frame.
#[test]
fn checking_a_statement_of_a_two_thousand_line_script_is_instant() {
    use super::diagnose::{diagnose, Script};
    let (script, catalog) = big_script(2_000, 600);
    let Editor::Sql(editor) = sql_editor(SqlFlavor::Postgres) else { unreachable!() };
    let cursor = script.len() / 2;
    // Background part.
    let started = Instant::now();
    let statement = sql_lex::statement_bounds(&script, cursor, SqlFlavor::Postgres);
    let context = Script::of(&script, SqlFlavor::Postgres);
    let background = started.elapsed();
    // UI-thread part.
    let mut worst = std::time::Duration::ZERO;
    for _ in 0..50 {
        let started = Instant::now();
        let found = diagnose(&editor, &script, statement.clone(), &catalog, &context);
        worst = worst.max(started.elapsed());
        assert!(found.is_empty(), "{found:?}");
    }
    eprintln!("diagnostics on {} lines: background {background:?}, one statement on the UI thread at worst {worst:?}", 2_000);
    assert!(worst < std::time::Duration::from_millis(20), "the UI-thread check took {worst:?}");
    assert!(background < std::time::Duration::from_millis(500), "the background lexing took {background:?}");
}
