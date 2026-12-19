//! An agent's changes on Elasticsearch and OpenSearch, through the tool layer and the real driver. Ignored by default and gated on the
//! environment: a cluster of your own that may create indices (never a real one). Each test runs against every cluster whose variable
//! is set, and fails if neither is; its index is named `tx_live_agt_<n>` and is deleted again, pass or fail.
//!
//! ```text
//! TABLEX_TEST_ELASTICSEARCH_URI='elasticsearch://elastic:<password>@127.0.0.1:19200?secure=true&ca_cert=/path/http_ca.crt'
//! TABLEX_TEST_OPENSEARCH_URI='opensearch://admin:<password>@127.0.0.1:19201?secure=true&ca_cert=/path/root-ca.pem'
//! cargo nextest run -p engine-agent --test live_elasticsearch --run-ignored only --test-threads 1
//! ```

mod common;

use common::{load_driver, DriverProvider};
use engine_agent::ports::RunRequest;
use engine_agent::testing::{connection, FakeCatalog, ScriptedApprover};
use engine_agent::{
    AgentAccess, ApprovalDecision, CancelToken, ConnectionKind, Language, Limits, Session, SessionProvider, ToolLayer, ToolOutcome,
};
use serde_json::{json, Value};
use std::sync::Arc;

const ID: &str = "live";

fn clusters() -> Vec<(&'static str, String)> {
    let found: Vec<_> = [("elasticsearch", "TABLEX_TEST_ELASTICSEARCH_URI"), ("opensearch", "TABLEX_TEST_OPENSEARCH_URI")]
        .into_iter()
        .filter_map(|(label, variable)| Some((label, std::env::var(variable).ok()?)))
        .collect();
    assert!(!found.is_empty(), "set TABLEX_TEST_ELASTICSEARCH_URI and/or TABLEX_TEST_OPENSEARCH_URI (see the top of this file)");
    found
}

/// Deletes the index on drop, outside the policy.
struct Cleanup {
    raw: Arc<dyn Session>,
    index: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let limits = Limits::default();
        let text = format!("DELETE {}?ignore_unavailable=true", self.index);
        let _ = self.raw.run(
            &RunRequest { language: Language::Sql, text: &text, database: None, limits: &limits, row_limit: 10, confirmed: true, read_only: false },
            &CancelToken::new(),
        );
    }
}

fn code(outcome: &ToolOutcome) -> &str {
    outcome.code().unwrap_or("ok")
}

fn success(outcome: ToolOutcome, what: &str) -> Value {
    match outcome {
        ToolOutcome::Success(value) => value,
        ToolOutcome::Failure(error) => panic!("{what}: {} {}", error.code, error.message),
    }
}

/// `body` of a console request on `index`, run by the agent with `extra` arguments.
fn run(layer: &ToolLayer, statement: &str, extra: Value) -> ToolOutcome {
    let mut args = json!({"connection_id": ID, "statement": statement});
    if let (Some(args), Some(extra)) = (args.as_object_mut(), extra.as_object()) {
        args.extend(extra.clone());
    }
    layer.call("execute_query", args)
}

#[test]
#[ignore = "needs an Elasticsearch or OpenSearch cluster of your own (see the top of the file)"]
fn an_approved_agent_write_reaches_the_real_driver_confirmed_and_what_it_cannot_read_is_refused() {
    for (label, uri) in clusters() {
        let provider = DriverProvider::new(load_driver("dbengine-elasticsearch", ""), &[(ID, &uri)]);
        let index = format!(
            "tx_live_agt_{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let raw = provider.open(&connection(ID, ConnectionKind::Elasticsearch, None)).expect("a session for the clean-up");
        let _cleanup = Cleanup { raw, index: index.clone() };
        let catalog = FakeCatalog::new(vec![connection(ID, ConnectionKind::Elasticsearch, Some(AgentAccess::ReadWrite))]);
        let approver = ScriptedApprover::new(ApprovalDecision::Approve, true);
        let layer = ToolLayer::new(catalog, provider, "live-test").with_approver(approver.clone());
        assert!(!layer.call("open_session", json!({"connection_id": ID})).is_error(), "{label}");
        let count = |layer: &ToolLayer| -> u64 {
            let found = success(run(layer, &format!("GET {index}/_count"), json!({})), "count");
            found["rows"][0][0].as_str().and_then(|text| text.parse().ok()).unwrap_or_else(|| panic!("{label}: no count in {found}"))
        };

        // Ordinary writes: asked once each, confirmed to the driver, and they run.
        for statement in [
            format!("PUT {index}\n{{\"mappings\":{{\"properties\":{{\"a\":{{\"type\":\"integer\"}}}}}}}}"),
            format!("POST {index}/_doc/1?refresh=true\n{{\"a\":1}}"),
            format!("PUT {index}/_doc/2?refresh=true\n{{\"a\":2}}"),
            format!("POST {index}/_update/2?refresh=true\n{{\"doc\":{{\"a\":3}}}}"),
            format!("POST {index}/_bulk?refresh=true\n{{\"index\":{{\"_id\":\"3\"}}}}\n{{\"a\":4}}"),
            format!("POST {index}/_update_by_query?refresh=true&conflicts=proceed\n{{\"query\":{{\"term\":{{\"a\":1}}}}}}"),
        ] {
            let outcome = run(&layer, &statement, json!({}));
            assert_eq!(code(&outcome), "ok", "{label}: {statement}: {outcome:?}");
        }
        assert_eq!(approver.asked.lock().unwrap().len(), 6, "{label}");
        assert_eq!(count(&layer), 3, "{label}");
        let read = success(run(&layer, &format!("GET {index}/_search"), json!({})), "search");
        assert_eq!((read["read_only_enforced"].clone(), read["row_count"].clone()), (json!(true), json!(3)), "{label}");

        // What the agent cannot read for certain is dangerous: refused unless the call says `dangerous`, and nothing changes.
        for statement in [
            format!("POST {index}/_update_by_query {{\"query\":{{\"match_all\":{{}}}}}}"),
            format!("POST {index}/_update_by_query {{\"query\":{{\"term\":{{\"a\":1}}}},\"script\":\"ctx.op='delete'\"}}"),
            format!("POST {index}/orders/_delete_by_query {{\"query\":{{\"match_all\":{{}}}}}}"),
            format!("POST _bulk\n{{\"index\":{{}}}}\n\n{{\"delete\":{{\"_index\":\"{index}\",\"_id\":\"1\"}}}}\n{{\"index\":{{}}}}\n{{\"a\":1}}"),
            format!("POST _aliases {{\"actions\":[{{\"\\u0072emove_index\":{{\"index\":\"{index}\"}}}}]}}"),
            format!("DELETE {index}"),
        ] {
            let outcome = run(&layer, &statement, json!({}));
            assert_eq!(code(&outcome), "agent.dangerous_refused", "{label}: {statement}: {outcome:?}");
            assert_eq!(count(&layer), 3, "{label}: {statement} changed something");
        }

        // The same removal, flagged: it runs, and the index is gone.
        let removed = run(&layer, &format!("DELETE {index}"), json!({"dangerous": true}));
        assert_eq!(code(&removed), "ok", "{label}: {removed:?}");
        assert!(run(&layer, &format!("GET {index}/_count"), json!({})).is_error(), "{label}: the index is still there");
    }
}
