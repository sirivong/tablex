//! Which statements of the SQL editor change what the navigator lists (create, drop, alter, rename an
//! object, an index, a schema or a database), and which folder of the navigator that touches. Read with the driver kit's lexer for
//! the connection's dialect, so comments, quotes and `$$` bodies are not mistaken for words.
//! Anything else (a `SELECT`, an `INSERT`, `TRUNCATE`, `COMMENT ON`, an object kind the navigator
//! has no group for) is not a change of shape and returns nothing.

use crate::navigator::ObjectGroup;
use engine_driver_kit::sql::{token_iter, SqlLexOptions, SqlToken, SqlTokenKind};
use std::collections::HashSet;
use std::iter::Peekable;

/// The folder a statement changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DdlScope {
    /// A group of a schema (Tables, Views, ...).
    Group(ObjectGroup),
    /// The Indexes folders of the tables of a schema.
    Indexes,
    /// The schemas of a database.
    Schema,
    /// The databases of a connection.
    Database,
}

/// What a statement did to the navigator: `scope` listed again. `qualifier` is the
/// schema (or MySQL database) the statement names the object in; without it the tab's own namespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DdlTarget {
    pub scope: DdlScope,
    pub qualifier: Option<String>,
}

/// Statements that change the shape of a schema (`RENAME TABLE` is MySQL's).
const LEADING: &[&str] = &["CREATE", "DROP", "ALTER", "RENAME"];

/// The word that names the kind of object, and the group that lists it. `MATERIALIZED` comes
/// before the `VIEW` after it.
const KINDS: &[(&str, DdlScope)] = &[
    ("TABLE", DdlScope::Group(ObjectGroup::Tables)),
    ("MATERIALIZED", DdlScope::Group(ObjectGroup::MaterializedViews)),
    ("VIEW", DdlScope::Group(ObjectGroup::Views)),
    ("FUNCTION", DdlScope::Group(ObjectGroup::Functions)),
    ("PROCEDURE", DdlScope::Group(ObjectGroup::Procedures)),
    ("SEQUENCE", DdlScope::Group(ObjectGroup::Sequences)),
    // Firebird's older word for a sequence, its packages and its exceptions.
    ("GENERATOR", DdlScope::Group(ObjectGroup::Sequences)),
    ("PACKAGE", DdlScope::Group(ObjectGroup::Packages)),
    ("EXCEPTION", DdlScope::Group(ObjectGroup::Exceptions)),
    ("TRIGGER", DdlScope::Group(ObjectGroup::Triggers)),
    ("TYPE", DdlScope::Group(ObjectGroup::Types)),
    ("DOMAIN", DdlScope::Group(ObjectGroup::Types)),
    ("EVENT", DdlScope::Group(ObjectGroup::Events)),
    ("EXTENSION", DdlScope::Group(ObjectGroup::Extensions)),
    ("INDEX", DdlScope::Indexes),
    ("SCHEMA", DdlScope::Schema),
    ("DATABASE", DdlScope::Database),
];

/// Words between the kind and the object's name.
const BEFORE_NAME: &[&str] = &["IF", "NOT", "EXISTS", "ONLY", "CONCURRENTLY"];

/// How far into a statement its kind is looked for (`CREATE OR REPLACE TEMPORARY ... VIEW`).
const KIND_WITHIN: usize = 10;

/// Reads the object name at the head of `tokens` (past the words before it) and returns what is
/// before its last dot.
fn read_qualifier(tokens: &mut Peekable<impl Iterator<Item = SqlToken>>, sql: &str) -> Option<String> {
    let spelled = |token: &SqlToken| &sql[token.range.clone()];
    while tokens.next_if(|token| token.kind == SqlTokenKind::Word && BEFORE_NAME.iter().any(|word| spelled(token).eq_ignore_ascii_case(word))).is_some() {}
    let mut parts: Vec<&str> = Vec::new();
    while let Some(token) = tokens.next_if(|token| matches!(token.kind, SqlTokenKind::Word | SqlTokenKind::Quoted)) {
        parts.push(spelled(&token).trim_matches(['"', '`', '[', ']']));
        if tokens.next_if(|dot| dot.kind == SqlTokenKind::Other && spelled(dot) == ".").is_none() {
            break;
        }
    }
    parts.len().checked_sub(2).map(|qualifier| parts[qualifier].to_owned())
}

/// The folders a console request of Elasticsearch or OpenSearch changes: one that may make or remove an index, an alias or a data
/// stream (`PUT idx`, `DELETE idx`, an alias, a document written to an index that may not exist yet) lists the indices and the
/// aliases again. A read, a change of content, mappings or settings, a refresh, and SQL (read-only on both servers) change nothing the
/// navigator lists.
pub fn search_ddl_targets(text: &str) -> Vec<DdlTarget> {
    if !engine_agent::elasticsearch::may_change_listing(text) {
        return Vec::new();
    }
    [ObjectGroup::Tables, ObjectGroup::Views].map(|group| DdlTarget { scope: DdlScope::Group(group), qualifier: None }).to_vec()
}

/// The folders the commands of a Kafka script change: a topic made or deleted lists the topics again, a group deleted (or one that
/// moving its offsets may have made) the groups. Messages, partitions and configs change no list.
pub fn kafka_ddl_targets(text: &str, lex: &SqlLexOptions) -> Vec<DdlTarget> {
    use engine_driver_kit::kafka::{parse, Command};
    let mut found = Vec::new();
    for range in crate::sql_script::statement_ranges(text, lex) {
        let schema = match parse(&text[range]) {
            Ok(Command::CreateTopic { .. } | Command::DeleteTopic(_)) => "topics",
            Ok(Command::DeleteGroup(_) | Command::ResetOffsets { .. }) => crate::sql_table::KAFKA_GROUPS,
            _ => continue,
        };
        let target = DdlTarget { scope: DdlScope::Group(ObjectGroup::Tables), qualifier: Some(schema.to_owned()) };
        if !found.contains(&target) {
            found.push(target);
        }
    }
    found
}

/// The folders the statements of `sql` change, each once, in the order they first appear. Read as a
/// stream: a statement that does not begin with a [`LEADING`] word is skipped to its `;` without
/// keeping a token, so a multi-megabyte `INSERT` costs the lexer's pass and no allocation.
pub fn ddl_targets(sql: &str, lex: &SqlLexOptions) -> Vec<DdlTarget> {
    let spelled = |token: &SqlToken| &sql[token.range.clone()];
    let is_word_of = |token: &SqlToken, words: &[&str]| token.kind == SqlTokenKind::Word && words.iter().any(|word| spelled(token).eq_ignore_ascii_case(word));
    let mut tokens = token_iter(sql, lex).peekable();
    let mut found: Vec<DdlTarget> = Vec::new();
    let mut seen: HashSet<DdlTarget> = HashSet::new();
    while let Some(first) = tokens.next() {
        if first.kind == SqlTokenKind::Semicolon {
            continue;
        }
        let mut ended = false;
        if is_word_of(&first, LEADING) {
            // The kind: the first word of KINDS within the next KIND_WITHIN tokens, before any `(`.
            let mut scope = None;
            let mut domain = false;
            for _ in 0..KIND_WITHIN {
                let Some(token) = tokens.next_if(|token| !matches!(token.kind, SqlTokenKind::Semicolon | SqlTokenKind::Open)) else { break };
                if token.kind == SqlTokenKind::Word {
                    scope = KINDS.iter().find(|(kind, _)| spelled(&token).eq_ignore_ascii_case(kind)).map(|(_, scope)| *scope);
                    domain = spelled(&token).eq_ignore_ascii_case("DOMAIN");
                    if scope.is_some() {
                        break;
                    }
                }
            }
            if let Some(scope) = scope {
                // The name: `[[database.]schema.]object`; what is before the last dot is the qualifier. An index
                // lives where its table does (`CREATE INDEX i ON schema.t`), when the statement says so.
                let mut qualifier = read_qualifier(&mut tokens, sql);
                if scope == DdlScope::Indexes && tokens.next_if(|token| is_word_of(token, &["ON"])).is_some() {
                    qualifier = read_qualifier(&mut tokens, sql).or(qualifier);
                }
                // An extension has no schema in its name: `CREATE EXTENSION x [WITH] SCHEMA y` installs it into schema `y`
                // (`ALTER EXTENSION x SET SCHEMA y` moves it there, so the schema it left lists it again too).
                let mut names_schema = false;
                if scope == DdlScope::Group(ObjectGroup::Extensions) {
                    let mut after_schema = false;
                    for token in tokens.by_ref() {
                        if token.kind == SqlTokenKind::Semicolon {
                            ended = true;
                            break;
                        }
                        if after_schema && matches!(token.kind, SqlTokenKind::Word | SqlTokenKind::Quoted) {
                            names_schema = true;
                            qualifier = Some(spelled(&token).trim_matches(['"', '`', '[', ']']).to_owned());
                            break;
                        }
                        after_schema = is_word_of(&token, &["SCHEMA"]);
                    }
                }
                // A domain is listed by Types (PostgreSQL) or by a group of its own (Firebird).
                let mut targets = vec![DdlTarget { scope, qualifier: qualifier.clone() }];
                if domain {
                    targets.push(DdlTarget { scope: DdlScope::Group(ObjectGroup::Domains), qualifier });
                }
                if names_schema && is_word_of(&first, &["ALTER"]) {
                    targets.push(DdlTarget { scope, qualifier: None });
                }
                for target in targets {
                    if seen.insert(target.clone()) {
                        found.push(target);
                    }
                }
            }
        }
        // The rest of the statement, through its `;`.
        if !ended {
            for token in tokens.by_ref() {
                if token.kind == SqlTokenKind::Semicolon {
                    break;
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets(sql: &str) -> Vec<(DdlScope, Option<String>)> {
        let lex = if sql.contains('`') { SqlLexOptions::mysql() } else { SqlLexOptions::postgres() };
        ddl_targets(sql, &lex).into_iter().map(|target| (target.scope, target.qualifier)).collect()
    }

    #[test]
    fn a_kafka_command_that_makes_or_removes_a_topic_or_a_group_lists_them_again() {
        let targets = |text: &str| kafka_ddl_targets(text, &SqlLexOptions::postgres()).into_iter().map(|target| target.qualifier.unwrap()).collect::<Vec<_>>();
        assert_eq!(targets("create topic orders partitions 3;"), ["topics"]);
        assert_eq!(targets("DELETE TOPIC orders"), ["topics"]);
        assert_eq!(targets("DELETE GROUP workers"), ["groups"]);
        assert_eq!(targets("RESET GROUP g TOPIC t TO EARLIEST"), ["groups"]);
        assert_eq!(targets("SHOW TOPICS; CREATE TOPIC a; CREATE TOPIC b; DELETE GROUP g"), ["topics", "groups"]);
        for text in ["CONSUME orders", "PRODUCE orders VALUE 'DELETE TOPIC x'", "ALTER TOPIC t ADD PARTITIONS TO 6", "-- DELETE TOPIC t\nSHOW TOPICS", "nonsense", ""] {
            assert!(targets(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn a_search_request_that_changes_an_index_or_an_alias_lists_the_indices_and_the_aliases_again() {
        use DdlScope::*;
        use ObjectGroup::*;
        let both = vec![DdlTarget { scope: Group(Tables), qualifier: None }, DdlTarget { scope: Group(Views), qualifier: None }];
        for text in ["PUT idx {}", "DELETE idx", "DELETE idx,other", "POST _aliases {\"actions\":[{\"add\":{\"index\":\"a\",\"alias\":\"b\"}}]}", "PUT idx/_alias/a", "PUT _data_stream/logs", "POST new/_doc {}", "PUT new/_doc/1 {}", "POST idx/_bulk\n{\"index\":{}}\n{}"] {
            assert_eq!(search_ddl_targets(text), both, "{text}");
        }
        for text in ["GET idx/_search", "DELETE idx/_doc/1", "POST idx/_update/1 {}", "POST idx/_refresh", "PUT _cluster/settings {}", "PUT idx/_mapping {}", "SELECT * FROM idx", ""] {
            assert!(search_ddl_targets(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn object_shape_changes_name_the_group_they_touch() {
        use DdlScope::*;
        use ObjectGroup::*;
        for (sql, expected) in [
            ("CREATE TABLE t (id int)", (Group(Tables), None)),
            ("CREATE EXTENSION IF NOT EXISTS pgcrypto", (Group(Extensions), None)),
            ("DROP EXTENSION pgcrypto", (Group(Extensions), None)),
            ("create table if not exists public.t (id int)", (Group(Tables), Some("public"))),
            ("DROP TABLE IF EXISTS \"app\".\"t\"", (Group(Tables), Some("app"))),
            ("ALTER TABLE ONLY db.app.t ADD COLUMN x int", (Group(Tables), Some("app"))),
            ("RENAME TABLE `shop`.`a` TO `shop`.`b`", (Group(Tables), Some("shop"))),
            ("CREATE OR REPLACE VIEW v AS SELECT 1", (Group(Views), None)),
            ("CREATE MATERIALIZED VIEW m AS SELECT 1", (Group(MaterializedViews), None)),
            ("CREATE OR REPLACE FUNCTION f() RETURNS int AS $$ BEGIN DROP TABLE x; END $$ LANGUAGE plpgsql", (Group(Functions), None)),
            ("DROP PROCEDURE p", (Group(Procedures), None)),
            ("CREATE SEQUENCE s", (Group(Sequences), None)),
            ("CREATE GENERATOR g", (Group(Sequences), None)),
            ("CREATE PACKAGE pkg AS BEGIN END", (Group(Packages), None)),
            ("CREATE EXCEPTION e 'text'", (Group(Exceptions), None)),
            ("CREATE OR ALTER PROCEDURE p AS BEGIN END", (Group(Procedures), None)),
            ("CREATE TEMPORARY TABLE tmp (id int)", (Group(Tables), None)),
        ] {
            assert_eq!(targets(sql), vec![(expected.0, expected.1.map(str::to_owned))], "{sql}");
        }
    }

    #[test]
    fn a_domain_is_listed_by_types_and_by_the_domains_of_firebird() {
        use DdlScope::Group;
        use ObjectGroup::{Domains, Types};
        assert_eq!(targets("CREATE DOMAIN d AS INTEGER"), [(Group(Types), None), (Group(Domains), None)]);
        assert_eq!(targets("DROP DOMAIN app.d"), [(Group(Types), Some("app".to_owned())), (Group(Domains), Some("app".to_owned()))]);
        assert_eq!(targets("CREATE TYPE t AS ENUM ('a')"), [(Group(Types), None)]);
    }

    #[test]
    fn other_statements_change_no_shape() {
        for sql in [
            "SELECT * FROM t",
            "INSERT INTO t VALUES (1)",
            "TRUNCATE TABLE t",
            "COMMENT ON TABLE t IS 'x'",
            "SELECT 'CREATE TABLE t (id int)'",
            "-- CREATE TABLE t\nSELECT 1",
            "",
        ] {
            assert!(targets(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn indexes_schemas_and_databases_name_their_folder() {
        use DdlScope::*;
        for (sql, expected) in [
            ("CREATE INDEX i ON t (id)", (Indexes, None)),
            ("CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS i ON app.t (id)", (Indexes, Some("app"))),
            ("DROP INDEX IF EXISTS app.i", (Indexes, Some("app"))),
            ("DROP INDEX i ON `shop`.`t`", (Indexes, Some("shop"))),
            ("CREATE SCHEMA IF NOT EXISTS reporting", (Schema, None)),
            ("DROP SCHEMA reporting CASCADE", (Schema, None)),
            ("ALTER SCHEMA a RENAME TO b", (Schema, None)),
            ("CREATE DATABASE shop", (Database, None)),
            ("DROP DATABASE IF EXISTS shop", (Database, None)),
        ] {
            assert_eq!(targets(sql), vec![(expected.0, expected.1.map(str::to_owned))], "{sql}");
        }
    }

    #[test]
    fn an_extension_is_listed_in_the_schema_it_is_installed_into() {
        use DdlScope::Group;
        let ext = Group(ObjectGroup::Extensions);
        for (sql, expected) in [
            ("CREATE EXTENSION pgcrypto SCHEMA tools", vec![(ext, Some("tools"))]),
            ("CREATE EXTENSION IF NOT EXISTS pgcrypto WITH SCHEMA \"tools\" VERSION '1.3'", vec![(ext, Some("tools"))]),
            ("CREATE EXTENSION pgcrypto SCHEMA tools; CREATE TABLE t (id int)", vec![(ext, Some("tools")), (Group(ObjectGroup::Tables), None)]),
            ("CREATE EXTENSION pgcrypto; CREATE TABLE t (id int)", vec![(ext, None), (Group(ObjectGroup::Tables), None)]),
            // A move lists both schemas: the one it left (the tab's own) and the one it went to.
            ("ALTER EXTENSION pgcrypto SET SCHEMA tools", vec![(ext, Some("tools")), (ext, None)]),
            ("ALTER EXTENSION pgcrypto UPDATE", vec![(ext, None)]),
        ] {
            assert_eq!(targets(sql), expected.into_iter().map(|(scope, qualifier)| (scope, qualifier.map(str::to_owned))).collect::<Vec<_>>(), "{sql}");
        }
    }

    /// A multi-megabyte statement that is not DDL names nothing (and is read without a token list).
    #[test]
    fn a_large_insert_changes_no_shape() {
        let mut insert = String::from("INSERT INTO t VALUES ");
        while insert.len() < 1 << 20 {
            insert.push_str("(1, 'CREATE TABLE x (id int)', 'a;b'),");
        }
        insert.push_str("(2, 'z');");
        assert!(targets(&insert).is_empty());
        insert.push_str(" CREATE TABLE after (id int)");
        assert_eq!(targets(&insert), vec![(DdlScope::Group(ObjectGroup::Tables), None)]);
    }

    #[test]
    fn a_script_names_each_group_once() {
        let mut script = String::new();
        for n in 0..50 {
            script.push_str(&format!("CREATE TABLE t{n} (id int);\n"));
        }
        script.push_str("CREATE VIEW v AS SELECT 1;");
        assert_eq!(targets(&script), vec![(DdlScope::Group(ObjectGroup::Tables), None), (DdlScope::Group(ObjectGroup::Views), None)]);
    }
}
