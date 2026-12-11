// The MongoDB query builder against a real server, through the real driver: every operator returns the documents it should, nested data
// and arrays of documents included, and the projection, the sort and the skip and limit are the server's.
//
// Opt-in, like the other live Mongo tests (a throwaway server and the driver built as a library):
//
//   docker run -d --name tablex-mqb-mongo -p 127.0.0.1:27961:27017 mongo:8
//   cargo build -p dbengine-mongo --features abi-v2
//   TABLEX_TEST_MONGO_URI=mongodb://127.0.0.1:27961 TABLEX_TEST_MONGO_DYLIB=<target>/debug/libdbengine_mongo.so \
//     cargo nextest run -p tablex-gpui --run-ignored only live_builder
//   docker rm -f tablex-mqb-mongo

mod mongo_builder_live {
    use crate::mongo_query::{projection_document_text, sort_document_text, MongoProjection, MongoProjectionField, MongoSortKey, MongoWindow};
    use crate::mongo_result::{merge_mongo_filters, MongoFilterMode as Mode, MongoFilterRule, MongoFilterValueType as Kind};
    use engine_driver_api::{MutationRequest, OperationId, QueryRequest, RowFields};
    use serde_json::{json, Value};

    struct LiveBuilder {
        session: engine_driver_host::DriverSession,
        database: String,
        operation: u64,
    }

    impl LiveBuilder {
        /// A session on the live server with the orders of `seed()` in `orders`; `None` (and a note) when no server is set up.
        fn connect() -> Option<Self> {
            let uri = std::env::var("TABLEX_TEST_MONGO_URI").ok()?;
            let dylib = std::env::var("TABLEX_TEST_MONGO_DYLIB").ok()?;
            let staged = std::env::temp_dir().join(format!("tablex-live-builder-{}.dylib", std::process::id()));
            std::fs::copy(dylib, &staged).expect("copy the mongo driver");
            let handle = engine_driver_host::DriverLoader.load(&staged).expect("the mongo driver loads");
            let session = handle.connect(&json!({"uri": uri, "name": "live"}).to_string()).expect("connect to the live MongoDB");
            let mut live = Self { session, database: format!("tablex_builder_live_{}", std::process::id()), operation: 0 };
            for document in seed() {
                live.insert("orders", document);
            }
            Some(live)
        }

        fn operation(&mut self) -> OperationId {
            self.operation += 1;
            OperationId(self.operation)
        }

        fn insert(&mut self, collection: &str, document: Value) {
            let request = MutationRequest {
                operation_id: self.operation(),
                kind: "insert".into(),
                database: Some(self.database.clone()),
                object: Some(collection.into()),
                identity: Value::Null,
                payload: document,
            };
            self.session.mutate(&request).expect("seed a document");
        }

        /// One page of the find the app sends for these texts, the way it sends it (`mongo_request`, the skip and limit through `find_page`);
        /// the rows and what the pager would show as the total.
        fn page(&mut self, (filter, sort, project): (String, String, String), window: MongoWindow, offset: u64, page_size: u64) -> (Vec<RowFields>, (Option<u64>, bool)) {
            let (start, limit) = crate::app::results::mongo::query::find_page(window, offset, page_size);
            let request: QueryRequest =
                crate::app::results::mongo::query::mongo_request(self.operation(), &self.database, "orders", start, limit, &filter, &sort, &project, None);
            let runner = self.session.query_runner().expect("runner");
            let page = runner.open_query(&serde_json::to_string(&request).unwrap()).expect("the find");
            self.session.adopt_page(&runner, page.page_id).unwrap();
            let rows = (0..page.row_count).map(|row| self.session.inspect_row(page.page_id, row).expect("inspect")).collect();
            self.session.release_page(page.page_id).unwrap();
            let total = window.clamp_page(offset, page.row_count, page.total_count, page.total_is_exact);
            (rows, total)
        }

        /// The `_id`s the rules select, in `_id` order.
        fn ids(&mut self, rules: &[MongoFilterRule], any: bool) -> Vec<i64> {
            let filter = merge_mongo_filters("", rules, any).unwrap_or_else(|error| panic!("{rules:?}: {error}"));
            let texts = (serde_json::to_string(&filter).unwrap(), r#"{"_id":1}"#.to_string(), String::new());
            let (rows, _) = self.page(texts, MongoWindow::default(), 0, 200);
            rows.iter().map(id_of).collect()
        }
    }

    impl Drop for LiveBuilder {
        fn drop(&mut self) {
            let request = MutationRequest {
                operation_id: OperationId(9_999),
                kind: "drop_database".into(),
                database: Some(self.database.clone()),
                object: None,
                identity: Value::Null,
                payload: Value::Null,
            };
            let _ = self.session.mutate(&request);
        }
    }

    fn id_of(row: &RowFields) -> i64 {
        let field = row.fields.iter().find(|field| field.name == "_id").expect("an _id");
        field.value["$numberInt"].as_str().expect("an Int32 _id").parse().unwrap()
    }

    fn names_of(row: &RowFields) -> Vec<&str> {
        row.fields.iter().map(|field| field.name.as_str()).collect()
    }

    fn int(value: i64) -> Value {
        json!({"$numberInt": value.to_string()})
    }

    /// Eight orders with nested documents, arrays, arrays of documents, a null, a missing field and dates: canonical Extended JSON.
    fn seed() -> Vec<Value> {
        #[allow(clippy::too_many_arguments)] // one argument per field of the documents
        fn order(id: i64, status: &str, total: &str, qty: i64, name: &str, tags: Option<&[&str]>, country: &str, items: &[(&str, i64)], at: i64, note: Option<Value>) -> Value {
            let mut document = json!({
                "_id": int(id), "status": status, "total": {"$numberDouble": total}, "qty": int(qty), "name": name,
                "customer": {"name": format!("c{id}"), "country": country},
                "items": items.iter().map(|(sku, qty)| json!({"sku": sku, "qty": int(*qty)})).collect::<Vec<_>>(),
                "at": {"$date": {"$numberLong": at.to_string()}},
            });
            if let Some(tags) = tags {
                document["tags"] = json!(tags);
            }
            if let Some(note) = note {
                document["note"] = note;
            }
            document
        }
        vec![
            order(1, "paid", "120.5", 3, "Ada Lovelace", Some(&["new", "gift"]), "VN", &[("A-1", 2), ("B-7", 4)], 1_725_148_800_000, None),
            order(2, "paid", "80.0", 1, "grace hopper", Some(&["gift"]), "US", &[("A-2", 5)], 1_727_740_800_000, Some(Value::Null)),
            order(3, "shipped", "200.0", 10, "Alan Turing", Some(&[]), "UK", &[], 1_730_419_200_000, Some(json!("x"))),
            order(4, "open", "5.25", 2, "Ada Byron", Some(&["new", "sale", "gift"]), "VN", &[("C-9", 1), ("A-1", 9)], 1_735_689_600_000, None),
            order(5, "cancelled", "0.0", 0, "nobody", None, "VN", &[("A-1", 1)], 1_738_368_000_000, None),
            order(6, "paid", "99.0", 4, "Zed (beta)", Some(&["sale"]), "FR", &[], 1_740_787_200_000, None),
            order(7, "open", "10.0", 7, "ada.lovelace@x.io", Some(&["new"]), "VN", &[("B-7", 3), ("C-9", 3)], 1_743_465_600_000, None),
            order(8, "paid", "60.0", 1, "Grace Murray", Some(&["gift", "sale"]), "US", &[("A-2", 1)], 1_746_057_600_000, None),
        ]
    }

    fn rule(field: &str, mode: Mode, value: &str) -> MongoFilterRule {
        MongoFilterRule { mode, value: value.into(), ..MongoFilterRule::new(field) }
    }

    fn number(field: &str, mode: Mode, value: &str) -> MongoFilterRule {
        MongoFilterRule { value_type: Kind::Number, ..rule(field, mode, value) }
    }

    fn dated(field: &str, mode: Mode, value: &str) -> MongoFilterRule {
        MongoFilterRule { value_type: Kind::Date, ..rule(field, mode, value) }
    }

    fn case_sensitive(rule: MongoFilterRule) -> MongoFilterRule {
        MongoFilterRule { ignore_case: false, ..rule }
    }

    fn group(any: bool, children: Vec<MongoFilterRule>) -> MongoFilterRule {
        MongoFilterRule { children, ..MongoFilterRule::group(100, any) }
    }

    fn elem_match(field: &str, children: Vec<MongoFilterRule>) -> MongoFilterRule {
        MongoFilterRule { children, ..rule(field, Mode::ElemMatch, "") }
    }

    #[test]
    #[ignore = "needs a live MongoDB and the driver library: TABLEX_TEST_MONGO_URI, TABLEX_TEST_MONGO_DYLIB"]
    fn live_builder_every_operator_returns_the_documents_it_should() {
        let Some(mut live) = LiveBuilder::connect() else {
            eprintln!("live builder test skipped: TABLEX_TEST_MONGO_URI / TABLEX_TEST_MONGO_DYLIB not set");
            return;
        };
        #[rustfmt::skip]
        let cases: Vec<(&str, Vec<MongoFilterRule>, bool, Vec<i64>)> = vec![
            ("equals", vec![rule("status", Mode::Equals, "paid")], false, vec![1, 2, 6, 8]),
            ("not equals", vec![rule("status", Mode::NotEquals, "paid")], false, vec![3, 4, 5, 7]),
            ("contains ignores case", vec![rule("name", Mode::Contains, "ada")], false, vec![1, 4, 7]),
            ("contains, case-sensitive", vec![case_sensitive(rule("name", Mode::Contains, "ada"))], false, vec![7]),
            ("not contains", vec![rule("name", Mode::NotContains, "ada")], false, vec![2, 3, 5, 6, 8]),
            ("starts with", vec![rule("name", Mode::StartsWith, "ada")], false, vec![1, 4, 7]),
            ("starts with, case-sensitive", vec![case_sensitive(rule("name", Mode::StartsWith, "Ada"))], false, vec![1, 4]),
            ("starts with escapes the text", vec![rule("name", Mode::StartsWith, "Zed (")], false, vec![6]),
            ("ends with escapes the text", vec![rule("name", Mode::EndsWith, ".io")], false, vec![7]),
            ("regex", vec![rule("name", Mode::Regex, "^grace")], false, vec![2, 8]),
            ("regex, case-sensitive", vec![case_sensitive(rule("name", Mode::Regex, "^grace"))], false, vec![2]),
            ("greater than", vec![number("total", Mode::GreaterThan, "100")], false, vec![1, 3]),
            ("greater than or equal", vec![number("total", Mode::GreaterThanOrEqual, "99")], false, vec![1, 3, 6]),
            ("less than", vec![number("total", Mode::LessThan, "6")], false, vec![4, 5]),
            ("less than or equal", vec![number("total", Mode::LessThanOrEqual, "5.25")], false, vec![4, 5]),
            ("a date", vec![dated("at", Mode::GreaterThanOrEqual, "2025-01-01T00:00:00Z")], false, vec![4, 5, 6, 7, 8]),
            ("before a date", vec![dated("at", Mode::LessThan, "2024-10-01T00:00:00Z")], false, vec![1]),
            ("is one of", vec![rule("status", Mode::In, "open, shipped")], false, vec![3, 4, 7]),
            ("is none of", vec![rule("status", Mode::NotIn, "open, shipped")], false, vec![1, 2, 5, 6, 8]),
            ("is one of, numbers", vec![number("qty", Mode::In, "1, 10")], false, vec![2, 3, 8]),
            ("exists", vec![rule("note", Mode::Exists, "")], false, vec![2, 3]),
            ("does not exist", vec![rule("note", Mode::NotExists, "")], false, vec![1, 4, 5, 6, 7, 8]),
            ("is null (null or missing)", vec![rule("note", Mode::IsNull, "")], false, vec![1, 2, 4, 5, 6, 7, 8]),
            ("is not null", vec![rule("note", Mode::IsNotNull, "")], false, vec![3]),
            ("a nested field", vec![rule("customer.country", Mode::Equals, "VN")], false, vec![1, 4, 5, 7]),
            ("array size", vec![rule("tags", Mode::ArraySize, "2")], false, vec![1, 8]),
            ("an empty array", vec![rule("tags", Mode::ArraySize, "0")], false, vec![3]),
            ("array has all of", vec![rule("tags", Mode::ArrayAll, "new, gift")], false, vec![1, 4]),
            ("an array's elements", vec![rule("tags[]", Mode::Equals, "sale")], false, vec![4, 6, 8]),
            ("a field of an array of documents", vec![rule("items[].sku", Mode::Equals, "A-1")], false, vec![1, 4, 5]),
            ("elements of an array of documents match together", vec![elem_match("items", vec![rule("sku", Mode::Equals, "A-1"), number("qty", Mode::GreaterThanOrEqual, "3")])], false, vec![4]),
            ("the same two rules apart (any element each)", vec![rule("items[].sku", Mode::Equals, "A-1"), number("items[].qty", Mode::GreaterThanOrEqual, "3")], false, vec![1, 4]),
            ("all of with a group of any", vec![rule("status", Mode::Equals, "paid"), group(true, vec![rule("customer.country", Mode::Equals, "US"), number("total", Mode::GreaterThan, "100")])], false, vec![1, 2, 8]),
            ("any of at the root", vec![rule("status", Mode::Equals, "cancelled"), rule("status", Mode::Equals, "shipped")], true, vec![3, 5]),
            ("a range on one field", vec![number("total", Mode::GreaterThanOrEqual, "60"), number("total", Mode::LessThan, "100")], false, vec![2, 6, 8]),
            ("groups three deep", vec![group(true, vec![rule("status", Mode::Equals, "shipped"), group(false, vec![rule("status", Mode::Equals, "paid"), group(true, vec![rule("customer.country", Mode::Equals, "FR"), rule("customer.country", Mode::Equals, "US")])])])], false, vec![2, 3, 6, 8]),
        ];
        let mut failures = Vec::new();
        for (name, rules, any, expected) in cases {
            let got = live.ids(&rules, any);
            if got != expected {
                failures.push(format!("{name}: expected {expected:?}, got {got:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    #[ignore = "needs a live MongoDB and the driver library: TABLEX_TEST_MONGO_URI, TABLEX_TEST_MONGO_DYLIB"]
    fn live_builder_projection_sort_skip_and_limit_are_the_servers() {
        let Some(mut live) = LiveBuilder::connect() else {
            eprintln!("live builder test skipped: TABLEX_TEST_MONGO_URI / TABLEX_TEST_MONGO_DYLIB not set");
            return;
        };
        let key = |id, field: &str, descending| MongoSortKey { id, field: field.into(), descending };
        let field = |id, name: &str| MongoProjectionField { id, field: name.into() };
        let query = |sort: &[MongoSortKey], projection: &MongoProjection| {
            (
                "{}".to_string(),
                sort_document_text(sort).unwrap_or_else(|| r#"{"_id":1}"#.into()),
                projection_document_text(projection).unwrap_or_default(),
            )
        };
        let all = MongoProjection::default();
        let ids = |rows: &[RowFields]| rows.iter().map(id_of).collect::<Vec<_>>();

        // Sort: one key, then several, in their order.
        let (rows, _) = live.page(query(&[key(1, "total", true)], &all), MongoWindow::default(), 0, 100);
        assert_eq!(ids(&rows), [3, 1, 6, 2, 8, 7, 4, 5]);
        let (rows, _) = live.page(query(&[key(1, "status", false), key(2, "total", true)], &all), MongoWindow::default(), 0, 100);
        assert_eq!(ids(&rows), [5, 7, 4, 1, 6, 2, 8, 3]);
        let (rows, _) = live.page(query(&[key(1, "customer.country", false), key(2, "_id", true)], &all), MongoWindow::default(), 0, 100);
        assert_eq!(ids(&rows), [6, 3, 8, 2, 7, 5, 4, 1], "a nested key; ties in the second key's order");

        // Skip and limit, by pages of 2: the server skips, the last page holds what the limit leaves, the total is known.
        let sorted = query(&[key(1, "total", true)], &all);
        let window = MongoWindow { skip: 2, limit: Some(3) };
        let (rows, total) = live.page(sorted.clone(), window, 0, 2);
        assert_eq!((ids(&rows), total), (vec![6, 2], (Some(3), true)));
        let (rows, total) = live.page(sorted.clone(), window, 2, 2);
        assert_eq!((ids(&rows), total), (vec![8], (Some(3), true)), "the second page has one: the limit is 3");
        let (rows, total) = live.page(sorted.clone(), MongoWindow { skip: 6, limit: None }, 0, 100);
        assert_eq!((ids(&rows), total), (vec![4, 5], (Some(2), true)), "a skip alone: the rest, counted without the skipped");
        let (rows, _) = live.page(sorted, MongoWindow { skip: 0, limit: Some(100) }, 0, 100);
        assert_eq!(rows.len(), 8, "a limit above the count changes nothing");

        // Projection: only the fields (a nested one too), without `_id`; or all but some.
        let show = MongoProjection { hide: false, fields: vec![field(1, "status"), field(2, "customer.country")], show_id: false };
        let (rows, _) = live.page(query(&[], &show), MongoWindow::default(), 0, 100);
        assert_eq!(names_of(&rows[0]), ["status", "customer"]);
        assert_eq!(rows[0].fields[1].value, json!({"country": "VN"}), "only the nested field is kept");
        let with_id = MongoProjection { show_id: true, ..show };
        let (rows, _) = live.page(query(&[], &with_id), MongoWindow::default(), 0, 100);
        assert_eq!(names_of(&rows[0]), ["_id", "status", "customer"]);
        let hide = MongoProjection { hide: true, fields: vec![field(1, "tags"), field(2, "items"), field(3, "customer.name")], show_id: true };
        let (rows, _) = live.page(query(&[], &hide), MongoWindow::default(), 0, 100);
        let names = names_of(&rows[0]);
        assert!(names.contains(&"_id") && names.contains(&"total") && names.contains(&"customer"), "{names:?}");
        assert!(!names.contains(&"tags") && !names.contains(&"items"), "{names:?}");
        assert_eq!(rows[0].fields.iter().find(|field| field.name == "customer").unwrap().value, json!({"country": "VN"}));
    }

}
