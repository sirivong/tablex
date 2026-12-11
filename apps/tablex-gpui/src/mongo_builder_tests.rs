//! The model of the MongoDB query builder: every operator and value type as the filter document it makes (golden Extended JSON), the
//! groups, the sort, the projection, the window, the preview text and what the tab keeps between sessions.

use serde_json::json;

use crate::mongo_query::{MongoProjectionField, MongoSortKey, MongoWindow, SavedMongoQuery};
use crate::mongo_result::*;

fn rule(field: &str, mode: MongoFilterMode, value: &str) -> MongoFilterRule {
    MongoFilterRule { mode, value: value.into(), ..MongoFilterRule::new(field) }
}

fn typed(field: &str, mode: MongoFilterMode, value_type: MongoFilterValueType, value: &str) -> MongoFilterRule {
    MongoFilterRule { value_type, ..rule(field, mode, value) }
}

fn condition(rule: &MongoFilterRule) -> serde_json::Value {
    build_mongo_filter_condition(rule).unwrap_or_else(|error| panic!("{rule:?}: {error}"))
}

fn group(id: u64, any: bool, children: Vec<MongoFilterRule>) -> MongoFilterRule {
    MongoFilterRule { children, ..MongoFilterRule::group(id, any) }
}

#[test]
fn every_operator_makes_its_filter_document() {
    use MongoFilterMode::*;
    use MongoFilterValueType as Kind;
    let cases = [
        (rule("name", Equals, "Ada"), json!({"name": "Ada"})),
        (typed("age", Equals, Kind::Number, "5"), json!({"age": {"$numberInt": "5"}})),
        (typed("score", Equals, Kind::Number, "1.5"), json!({"score": {"$numberDouble": "1.5"}})),
        (typed("on", NotEquals, Kind::Boolean, "true"), json!({"on": {"$ne": true}})),
        (rule("name", NotEquals, "Ada"), json!({"name": {"$ne": "Ada"}})),
        (
            typed("at", GreaterThanOrEqual, Kind::Date, "2024-09-01T00:00:00Z"),
            json!({"at": {"$gte": {"$date": {"$numberLong": "1725148800000"}}}}),
        ),
        (typed("n", GreaterThan, Kind::Int64, "7"), json!({"n": {"$gt": {"$numberLong": "7"}}})),
        (typed("n", LessThan, Kind::Int32, "7"), json!({"n": {"$lt": {"$numberInt": "7"}}})),
        (typed("n", LessThanOrEqual, Kind::Decimal128, "1.25"), json!({"n": {"$lte": {"$numberDecimal": "1.25"}}})),
        (
            typed("_id", Equals, Kind::ObjectId, "66D4F84D0000000000000003"),
            json!({"_id": {"$oid": "66d4f84d0000000000000003"}}),
        ),
        (
            typed("cfg", Equals, Kind::Json, r#"{"a": 1}"#),
            json!({"cfg": {"a": {"$numberInt": "1"}}}),
        ),
        (rule("note", IsNull, ""), json!({"note": null})),
        (rule("note", IsNotNull, ""), json!({"note": {"$ne": null}})),
        (rule("note", Exists, ""), json!({"note": {"$exists": true}})),
        (rule("note", NotExists, ""), json!({"note": {"$exists": false}})),
        (
            rule("status", In, r#"open, 2, "a, b", true"#),
            json!({"status": {"$in": ["open", {"$numberInt": "2"}, "a, b", true]}}),
        ),
        (
            typed("_id", NotIn, Kind::ObjectId, "66d4f84d0000000000000003,\nObjectId(\"66d4f84d0000000000000004\")"),
            json!({"_id": {"$nin": [{"$oid": "66d4f84d0000000000000003"}, {"$oid": "66d4f84d0000000000000004"}]}}),
        ),
        (typed("n", In, Kind::String, "1, 2"), json!({"n": {"$in": ["1", "2"]}})),
        (rule("name", Regex, "^a.*b$"), json!({"name": {"$regex": "^a.*b$", "$options": "i"}})),
        (
            MongoFilterRule { ignore_case: false, ..rule("name", Regex, "^a.*b$") },
            json!({"name": {"$regex": "^a.*b$"}}),
        ),
        (rule("name", StartsWith, "a.b"), json!({"name": {"$regex": "^a\\.b", "$options": "i"}})),
        (
            MongoFilterRule { ignore_case: false, ..rule("name", EndsWith, "a+(b)") },
            json!({"name": {"$regex": "a\\+\\(b\\)$"}}),
        ),
        (rule("name", Contains, "x|y"), json!({"name": {"$regex": "x\\|y", "$options": "i"}})),
        (
            rule("name", NotContains, "x"),
            json!({"name": {"$not": {"$regex": "x", "$options": "i"}}}),
        ),
        (rule("tags", ArraySize, " 3 "), json!({"tags": {"$size": {"$numberInt": "3"}}})),
        (rule("tags", ArrayAll, "a, b"), json!({"tags": {"$all": ["a", "b"]}})),
        // The sample's names for array elements are the server's paths.
        (rule("items[].sku", Equals, "x"), json!({"items.sku": "x"})),
    ];
    for (rule, expected) in cases {
        assert_eq!(condition(&rule), expected, "{rule:?}");
    }
}

#[test]
fn a_rule_with_a_value_it_cannot_read_says_which_field() {
    use MongoFilterMode::*;
    for bad in [
        rule("f", In, ""),
        rule("f", In, " , ,"),
        rule("f", ArrayAll, ""),
        rule("f", ArraySize, "x"),
        rule("f", ArraySize, "-1"),
        rule("f", ArraySize, "1.5"),
        typed("f", In, MongoFilterValueType::Number, "1, two"),
        typed("f", Equals, MongoFilterValueType::ObjectId, "abc"),
        rule("f", ElemMatch, ""),
        rule("f", Equals, ""),
    ] {
        let error = build_mongo_filter_condition(&bad).expect_err(&format!("{bad:?}"));
        assert!(error.contains('f'), "{error}");
    }
}

#[test]
fn an_array_match_holds_rules_of_its_own() {
    let items = MongoFilterRule {
        children: vec![
            rule("sku", MongoFilterMode::Equals, "x"),
            typed("qty", MongoFilterMode::GreaterThan, MongoFilterValueType::Number, "2"),
        ],
        ..rule("items", MongoFilterMode::ElemMatch, "")
    };
    assert_eq!(
        condition(&items),
        json!({"items": {"$elemMatch": {"sku": "x", "qty": {"$gt": {"$numberInt": "2"}}}}})
    );
    // A group inside it, and a rule left blank is skipped.
    let nested = MongoFilterRule {
        children: vec![
            group(
                9,
                true,
                vec![rule("color", MongoFilterMode::Equals, "red"), rule("color", MongoFilterMode::Equals, "blue")],
            ),
            rule("", MongoFilterMode::Equals, "ignored"),
        ],
        ..rule("items", MongoFilterMode::ElemMatch, "")
    };
    assert_eq!(
        condition(&nested),
        json!({"items": {"$elemMatch": {"$or": [{"color": "red"}, {"color": "blue"}]}}})
    );
    let empty = rule("items", MongoFilterMode::ElemMatch, "");
    assert!(build_mongo_filter_condition(&empty).unwrap_err().contains("items"));
}

#[test]
fn groups_make_and_or_only_where_they_are_needed() {
    let eq = |field: &str, value: &str| typed(field, MongoFilterMode::Equals, MongoFilterValueType::String, value);
    let build = |rules: &[MongoFilterRule], any: bool| merge_mongo_filters("", rules, any).expect("filter");

    assert_eq!(build(&[], false), json!({}));
    assert_eq!(build(&[eq("a", "1")], false), json!({"a": "1"}));
    assert_eq!(build(&[eq("a", "1")], true), json!({"a": "1"}), "one rule needs no $or");
    // A flat AND stays a plain object.
    assert_eq!(build(&[eq("a", "x"), eq("b", "y")], false), json!({"a": "x", "b": "y"}));
    assert_eq!(build(&[eq("a", "x"), eq("b", "y")], true), json!({"$or": [{"a": "x"}, {"b": "y"}]}));
    // One field twice needs $and; a range on a field does not.
    assert_eq!(
        build(&[eq("a", "x"), eq("a", "y")], false),
        json!({"$and": [{"a": "x"}, {"a": "y"}]})
    );
    let number = |mode, value: &str| typed("age", mode, MongoFilterValueType::Number, value);
    assert_eq!(
        build(&[number(MongoFilterMode::GreaterThanOrEqual, "18"), number(MongoFilterMode::LessThan, "30")], false),
        json!({"age": {"$gte": {"$numberInt": "18"}, "$lt": {"$numberInt": "30"}}})
    );
    // Two $or in one AND must not overwrite each other.
    let either = |id, a: &str, b: &str| group(id, true, vec![eq("x", a), eq("y", b)]);
    assert_eq!(
        build(&[either(1, "1", "2"), either(2, "3", "4")], false),
        json!({"$and": [
            {"$or": [{"x": "1"}, {"y": "2"}]},
            {"$or": [{"x": "3"}, {"y": "4"}]},
        ]})
    );
    // Groups nest: all of (a, any of (b, all of (c, d))).
    let deep = group(
        1,
        true,
        vec![eq("b", "1"), group(2, false, vec![eq("c", "2"), eq("d", "3")])],
    );
    assert_eq!(
        build(&[eq("a", "0"), deep], false),
        json!({"a": "0", "$or": [{"b": "1"}, {"c": "2", "d": "3"}]})
    );
    // An empty group, or one of blank rules, is left out; a group of one is that one.
    assert_eq!(build(&[eq("a", "1"), group(3, true, vec![])], true), json!({"a": "1"}));
    assert_eq!(build(&[eq("a", "1"), group(3, true, vec![eq("", "z")])], false), json!({"a": "1"}));
    assert_eq!(build(&[group(3, true, vec![eq("b", "2")])], false), json!({"b": "2"}));
    // The FILTER text is one more AND member.
    assert_eq!(
        merge_mongo_filters(r#"{"$or": [{"p": 1}, {"q": 2}]}"#, &[eq("a", "1")], false).expect("filter"),
        json!({"$or": [{"p": {"$numberInt": "1"}}, {"q": {"$numberInt": "2"}}], "a": "1"})
    );
}

#[test]
fn the_generated_text_reads_back_to_the_same_filter() {
    let rules = [
        typed("_id", MongoFilterMode::In, MongoFilterValueType::ObjectId, "66d4f84d0000000000000003, 66d4f84d0000000000000004"),
        group(
            5,
            true,
            vec![
                typed("at", MongoFilterMode::LessThan, MongoFilterValueType::Date, "2024-09-01T00:00:00Z"),
                rule("name", MongoFilterMode::StartsWith, "a.b"),
                typed("n", MongoFilterMode::Equals, MongoFilterValueType::Int64, "7"),
            ],
        ),
    ];
    let filter = merge_mongo_filters("", &rules, false).expect("filter");
    let text = mongo_filter_text(&filter);
    assert!(text.contains("ObjectId(") && text.contains("ISODate(") && text.contains("Long("), "{text}");
    assert_eq!(merge_mongo_filters(&text, &[], false).expect("read back"), filter, "{text}");
}

#[test]
fn only_the_operators_that_fit_the_sampled_type_are_offered() {
    use MongoFilterMode::*;
    let offered = |types: &[&str]| MongoFilterMode::OPERATORS.into_iter().filter(|mode| mode.fits(types)).collect::<Vec<_>>();
    assert_eq!(offered(&[]), MongoFilterMode::OPERATORS.to_vec(), "unknown: all of them");
    let string = offered(&["string"]);
    assert!(string.contains(&Contains) && string.contains(&Regex) && string.contains(&StartsWith) && string.contains(&GreaterThan));
    assert!(!string.contains(&ArraySize) && !string.contains(&ElemMatch));
    let number = offered(&["int", "double"]);
    assert!(number.contains(&GreaterThan) && number.contains(&In) && number.contains(&Exists));
    assert!(!number.contains(&Contains) && !number.contains(&Regex) && !number.contains(&ArrayAll));
    let array = offered(&["array", "object"]);
    assert!(array.contains(&ArraySize) && array.contains(&ArrayAll) && array.contains(&ElemMatch));
    assert!(!array.contains(&Regex) && !array.contains(&GreaterThan));
    // An array of strings offers both.
    let tags = offered(&["array", "string"]);
    assert!(tags.contains(&ArraySize) && tags.contains(&Contains));
    // What every field can do.
    for types in [&["bool"][..], &["null"], &["object"], &["date"]] {
        for mode in [Equals, NotEquals, In, NotIn, Exists, NotExists, IsNull, IsNotNull] {
            assert!(mode.fits(types), "{mode:?} on {types:?}");
        }
    }
    assert!(!Contains.fits(&["bool"]) && !GreaterThan.fits(&["bool"]));
}

#[test]
fn groups_nest_three_levels_and_ids_stay_unique() {
    let mut state = MongoResultState::new();
    let first = state.add_filter_rule("a");
    let any = state.add_filter_group_in(0, true).expect("group in the root");
    let inner = state.add_filter_group_in(any, false).expect("group in a group");
    assert_eq!(state.add_filter_group_in(inner, true), None, "the third level holds rules, not groups");
    let rule = state.add_filter_rule_in(inner, "b").expect("rule in the inner group");
    let key = state.add_sort_key("c");
    let field = state.add_projection_field("d");
    let ids = [first, any, inner, rule, key, field];
    let mut unique = ids.to_vec();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), ids.len(), "{ids:?}");
    assert!(ids.iter().all(|id| *id > 0), "0 is the root");
    assert_eq!(state.add_filter_rule_in(999, "x"), None);

    assert!(state.set_node_field(rule, "b.c") && state.set_node_field(key, "k") && state.set_node_field(field, "f"));
    assert!(!state.set_node_field(999, "x"));
    assert_eq!(state.filter_rule_mut(rule).map(|rule| rule.field.clone()).as_deref(), Some("b.c"));

    // Removing a group takes what it holds, and says which ids went.
    let mut removed = state.remove_filter_node(any);
    removed.sort_unstable();
    assert_eq!(removed, [any, inner, rule]);
    assert_eq!(state.filter_rules.len(), 1);
    assert!(state.remove_filter_node(any).is_empty());
}

#[test]
fn the_preview_is_made_from_the_builder_model() {
    let mut state = MongoResultState::new();
    state.add_filter_rule("_id");
    state.filter_rules[0].value_type = MongoFilterValueType::ObjectId;
    state.filter_rules[0].value = "66d4f84d0000000000000003".into();
    let any = state.add_filter_group_in(0, true).expect("group");
    for (field, value) in [("age", "30"), ("name", "Ada")] {
        let id = state.add_filter_rule_in(any, field).expect("rule");
        let rule = state.filter_rule_mut(id).expect("added rule");
        rule.value = value.into();
        if field == "age" {
            rule.mode = MongoFilterMode::GreaterThanOrEqual;
            rule.value_type = MongoFilterValueType::Number;
        }
    }
    state.add_sort_key("age");
    let sort = state.add_sort_key("name");
    state.sort_keys.iter_mut().find(|key| key.id == sort).expect("sort key").descending = true;
    let id = state.add_projection_field("name");
    state.set_node_field(id, "name");
    state.projection.show_id = false;
    state.skip_text = "20".into();
    state.limit_text = "10".into();

    let preview = state.builder_preview("orders").expect("preview");
    assert_eq!(
        preview,
        r#"db.orders.find({ "_id": ObjectId('66d4f84d0000000000000003'), "$or": [ { "age": { "$gte": 30 } }, { "name": "Ada" } ] }, { "name": 1, "_id": 0 }).sort({ "age": 1, "name": -1 }).skip(20).limit(10)"#
    );
    // The built query is the same documents.
    let built = state.build_query().expect("built");
    assert_eq!(built.window, MongoWindow { skip: 20, limit: Some(10) });
    assert_eq!(built.sort.as_deref(), Some(r#"{ "age": 1, "name": -1 }"#));
    assert_eq!(built.project.as_deref(), Some(r#"{ "name": 1, "_id": 0 }"#));

    // The Script tab reads the preview back as the same find: filter, projection, sort, skip and limit.
    let crate::mongo_script::ScriptKind::Read(plan) = crate::mongo_script::classify(&preview) else {
        panic!("a find: {preview}")
    };
    assert_eq!((plan.collection.as_str(), plan.skip, plan.limit), ("orders", 20, Some(10)));
    // (The script reads whole numbers as 64-bit: the same values, the keys in the same order.)
    let keys = |document: &Option<bson::Document>| document.as_ref().map(|document| document.keys().cloned().collect::<Vec<_>>());
    assert_eq!(keys(&plan.sort), Some(vec!["age".to_string(), "name".to_string()]));
    assert_eq!(keys(&plan.projection), Some(vec!["name".to_string(), "_id".to_string()]));
    assert_eq!(plan.filter.keys().collect::<Vec<_>>(), ["_id", "$or"]);

    // The bars' own SORT and projection stay when the builder has none.
    state.sort_keys.clear();
    state.projection = Default::default();
    state.skip_text.clear();
    state.limit_text.clear();
    state.sort = r#"{"x":-1}"#.into();
    assert!(state.builder_preview("orders").expect("preview").ends_with(r#").sort({"x":-1})"#));
    // A skip that is not a number is said, not guessed.
    state.skip_text = "ten".into();
    assert!(state.builder_preview("orders").is_err());
    assert!(MongoResultState::new().builder_preview("").is_err(), "no collection");
}

#[test]
fn applying_a_projection_keeps_the_columns_menu_in_step() {
    let mut state = MongoResultState::new();
    state.known_columns = ["_id", "name", "address", "age"].map(String::from).to_vec();
    state.add_projection_field("address.city");
    state.add_projection_field("name");
    let built = state.build_query().expect("built");
    state.adopt_built_query(&built);
    assert_eq!(state.project, r#"{ "address.city": 1, "name": 1 }"#);
    let mut columns: Vec<_> = state.projection_columns.iter().cloned().collect();
    columns.sort();
    assert_eq!(columns, ["_id", "address", "name"], "the top-level fields; _id shown");

    state.projection.hide = true;
    state.projection.show_id = false;
    let built = state.build_query().expect("built");
    state.adopt_built_query(&built);
    let mut columns: Vec<_> = state.projection_columns.iter().cloned().collect();
    columns.sort();
    assert_eq!(columns, ["age"]);
    assert_eq!(state.projection_draft_columns, state.projection_columns);
}

#[test]
fn the_tab_keeps_its_query_and_a_new_tab_keeps_nothing() {
    assert_eq!(MongoResultState::new().saved_query(), None);
    let mut state = MongoResultState::new();
    state.add_filter_rule("a");
    state.filter_rules[0].value = "1".into();
    let any = state.add_filter_group_in(0, true).expect("group");
    state.add_filter_rule_in(any, "b");
    state.filter_any = true;
    state.add_sort_key("a");
    state.add_projection_field("a");
    state.projection.hide = true;
    state.skip_text = "5".into();
    state.limit_text = "7".into();
    state.window = MongoWindow { skip: 5, limit: Some(7) };
    state.filter = r#"{ "a": "1" }"#.into();
    state.rules_applied = Some(("{}".into(), state.filter.clone()));
    state.project = r#"{ "a": 0 }"#.into();
    state.projection_columns = ["a".to_string()].into_iter().collect();

    let saved = state.saved_query().expect("changed");
    let json = serde_json::to_string(&saved).expect("saves");
    let back: SavedMongoQuery = serde_json::from_str(&json).expect("reads");
    assert_eq!(back, saved);
    let mut restored = MongoResultState::new();
    restored.restore_query(&back);
    assert_eq!(restored.filter_rules, state.filter_rules);
    assert!(restored.filter_any);
    assert_eq!(restored.sort_keys, state.sort_keys);
    assert_eq!(restored.projection, state.projection);
    assert_eq!((restored.skip_text.as_str(), restored.limit_text.as_str()), ("5", "7"));
    assert_eq!(restored.window, MongoWindow { skip: 5, limit: Some(7) });
    assert_eq!(restored.filter, state.filter);
    assert_eq!(restored.filter_base(), "{}", "applying again does not add the rules twice");
    assert_eq!(restored.projection_columns, state.projection_columns);
    assert_eq!(restored.saved_query(), Some(saved));
}

#[test]
fn a_saved_query_of_an_older_or_newer_build_still_loads() {
    // Nothing but the bars' texts (a session that only had those), a field this build does not know, a rule with
    // fewer fields than today's and an operator this build lacks as a plain name: all read, none fails.
    let saved: SavedMongoQuery = serde_json::from_value(json!({
        "filter": "{ \"a\": 1 }",
        "sort": "{\"_id\":1}",
        "future_field": {"x": 1},
        "rules": [
            {"id": 3, "field": "a", "mode": "not_equals", "value": "1"},
            {"id": 4, "field": "b", "mode": "in", "value_type": "number", "value": "1, 2", "ignore_case": false,
             "children": [{"id": 5, "field": "c"}], "later": true}
        ],
        "sort_keys": [{"id": 6, "field": "a", "descending": true}],
        "projection": {"fields": [{"id": 7, "field": "a"}]},
    }))
    .expect("an old shape loads");
    assert_eq!(saved.rules[0].mode, MongoFilterMode::NotEquals);
    assert!(saved.rules[0].ignore_case, "a rule saved before the option has it on, as new rules do");
    assert_eq!(saved.rules[1].children[0].field, "c");
    assert!(saved.projection.show_id, "_id is shown unless the file says otherwise");
    assert_eq!(saved.window, MongoWindow::default());
    let mut state = MongoResultState::new();
    state.restore_query(&saved);
    assert_eq!(state.filter, r#"{ "a": 1 }"#);
    assert_eq!(state.next_node_id(), 8, "ids go on after the saved ones");
    assert_eq!(state.sort_keys, [MongoSortKey { id: 6, field: "a".into(), descending: true }]);
    assert_eq!(state.projection.fields, [MongoProjectionField { id: 7, field: "a".into() }]);
    // An empty saved query changes nothing but the texts a new tab has.
    let mut fresh = MongoResultState::new();
    fresh.restore_query(&SavedMongoQuery::default());
    assert_eq!(fresh.filter, "{}");
}

#[test]
fn the_filter_badge_counts_the_rules_that_will_run() {
    let rules = vec![
        rule("a", MongoFilterMode::Equals, "1"),
        rule("b", MongoFilterMode::Equals, ""),
        rule("c", MongoFilterMode::Exists, ""),
        group(2, true, vec![rule("d", MongoFilterMode::In, "x"), rule("", MongoFilterMode::Equals, "z")]),
        MongoFilterRule { children: vec![rule("e", MongoFilterMode::Equals, "1")], ..rule("items", MongoFilterMode::ElemMatch, "") },
    ];
    assert_eq!(MongoFilterRule::count_active(&rules), 4);
}
