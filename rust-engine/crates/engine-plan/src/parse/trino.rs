//! Trino `EXPLAIN (FORMAT JSON)`: one object whose keys are the **fragment ids** of the distributed
//! plan, each a tree of `{"id", "name", "descriptor", "outputs", "details", "estimates", "children"}`.
//!
//! Fragment `0` is the root; a `RemoteSource` node names the fragments that feed it (`descriptor`
//! `sourceFragmentIds`, `"[1]"` or `"[1, 2]"`), and the plan puts their trees below it, so the exchange
//! between stages reads as part of the tree. A fragment is shown once, wherever it is first named.
//!
//! Trino's cost estimates are per node and not comparable with the other dialects' (`cpuCost`,
//! `memoryCost`, `networkCost`, `NaN` when unknown), and the `Output` node carries no cost at all, so no
//! total or self cost is derived: the numbers are kept in `props`. `est_rows` is the node's own output row
//! count (the last of its `estimates`: a fused scan, filter and project has one per stage).

use std::collections::HashSet;

use serde_json::{Map, Value};

use super::json;
use crate::plan::{Parsed, PlanNode, Tree};
use crate::value::{field_number, field_text, prop_string};
use crate::ExplainError;

/// A node to read, the node it hangs below, and the fragment it is the root of.
type Pending<'a> = (&'a Map<String, Value>, Option<usize>, Option<&'a str>);

pub(crate) fn parse(raw: &str) -> Result<Parsed, ExplainError> {
    let doc = json(raw)?;
    let Value::Object(top) = &doc else {
        return Err(ExplainError::UnexpectedShape("no fragments in the Trino output"));
    };
    // A single tree (no fragments) is accepted too.
    let single = top.contains_key("name").then_some(top);
    let root = single
        .or_else(|| top.get("0").and_then(Value::as_object))
        .or_else(|| top.values().find_map(Value::as_object))
        .ok_or(ExplainError::UnexpectedShape("no fragments in the Trino output"))?;

    let mut tree = Tree::default();
    let mut used: HashSet<&str> = HashSet::new();
    if single.is_none() {
        let root_key = if top.contains_key("0") { "0" } else { top.keys().next().map_or("", String::as_str) };
        used.insert(root_key);
    }
    let mut stack: Vec<Pending> = vec![(root, None, None)];
    while let Some((object, parent, fragment)) = stack.pop() {
        let mut plan_node = node(object);
        if let Some(fragment) = fragment {
            plan_node.props.push(("fragment".to_owned(), fragment.to_owned()));
        }
        let index = tree.push(parent, plan_node)?;
        let mut next: Vec<Pending> = Vec::new();
        if let Some(Value::Array(children)) = object.get("children") {
            next.extend(children.iter().filter_map(Value::as_object).map(|child| (child, Some(index), None)));
        }
        if field_text(object, "name") == Some("RemoteSource") {
            let sources = object.get("descriptor").and_then(|descriptor| descriptor.get("sourceFragmentIds")).and_then(Value::as_str);
            for id in sources.into_iter().flat_map(fragment_ids) {
                if let Some((key, fragment_root)) = top.get_key_value(id).and_then(|(key, value)| Some((key.as_str(), value.as_object()?))) {
                    if used.insert(key) {
                        next.push((fragment_root, Some(index), Some(key)));
                    }
                }
            }
        }
        stack.extend(next.into_iter().rev());
    }
    Ok(Parsed { nodes: tree.nodes, ..Parsed::default() })
}

/// `[1, 2]` -> `1`, `2`.
fn fragment_ids(text: &str) -> impl Iterator<Item = &str> {
    text.trim().trim_start_matches('[').trim_end_matches(']').split(',').map(str::trim).filter(|id| !id.is_empty())
}

fn node(o: &Map<String, Value>) -> PlanNode {
    let operation = field_text(o, "name").unwrap_or("Unknown").to_owned();
    let descriptor = o.get("descriptor").and_then(Value::as_object);
    let object = descriptor.and_then(|descriptor| field_text(descriptor, "table")).map(str::to_owned);
    // What the operator does, as the server says it: `criteria: (a = b); distribution: REPLICATED`.
    let detail = descriptor.map(|descriptor| {
        descriptor
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "table" | "sourceFragmentIds"))
            .filter_map(|(key, value)| Some(format!("{key}: {}", prop_string(value).filter(|text| !text.is_empty())?)))
            .collect::<Vec<_>>()
            .join("; ")
    });

    let mut props: Vec<(String, String)> = Vec::new();
    if let Some(id) = o.get("id").and_then(prop_string) {
        props.push(("id".to_owned(), id));
    }
    if let Some(details) = o.get("details").and_then(prop_string) {
        props.push(("details".to_owned(), details));
    }
    if let Some(Value::Array(outputs)) = o.get("outputs") {
        let columns: Vec<String> = outputs
            .iter()
            .filter_map(Value::as_object)
            .filter_map(|column| Some(format!("{} {}", field_text(column, "name")?, field_text(column, "type").unwrap_or(""))).map(|text| text.trim_end().to_owned()))
            .collect();
        if !columns.is_empty() {
            props.push(("outputs".to_owned(), columns.join(", ")));
        }
    }
    let estimate = o.get("estimates").and_then(Value::as_array).and_then(|estimates| estimates.last()).and_then(Value::as_object);
    let est_rows = estimate.and_then(|estimate| field_number(estimate, "outputRowCount"));
    for (key, name) in [("outputSizeInBytes", "output_size_bytes"), ("cpuCost", "cpu_cost"), ("memoryCost", "memory_cost"), ("networkCost", "network_cost")] {
        if let Some(value) = estimate.and_then(|estimate| field_number(estimate, key)) {
            props.push((name.to_owned(), value.to_string()));
        }
    }
    PlanNode { operation, object, detail: detail.filter(|detail| !detail.is_empty()), est_rows, props, ..PlanNode::default() }
}
