//! A table tab's `SELECT` as a `Query` or a `Scan`, with every name and value in the expression maps:
//! nothing typed is spliced into an expression.
//!
//! * `=` on the partition key of the table makes a `Query`; so it does on the partition key of an
//!   index that projects every attribute (and, when the index has a sort key, with a condition on
//!   it too: an item without that attribute is not in the index, and a `Query` would miss it).
//! * One condition on the sort key (`=`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `begins_with`, or
//!   `>=` with `<=`) is part of the key condition. Whatever cannot be told as a key condition and a
//!   filter is a `Scan` with every condition as its filter.
//! * The order is the sort key's, ascending or descending, in a `Query` only.

use crate::schema::{Keys, Table};
use crate::statement::{Browse, Condition, Literal, Test};
use crate::value::{base64_of_hex, number, Item, Tag};
use serde_json::{json, Map, Value};

/// `ExpressionAttributeNames` and `ExpressionAttributeValues`.
#[derive(Debug, Default)]
pub(crate) struct Expression {
    names: Map<String, Value>,
    values: Item,
}

impl Expression {
    pub(crate) fn name(&mut self, attribute: &str) -> String {
        if let Some((placeholder, _)) = self.names.iter().find(|(_, name)| name.as_str() == Some(attribute)) {
            return placeholder.clone();
        }
        let placeholder = format!("#a{}", self.names.len());
        self.names.insert(placeholder.clone(), json!(attribute));
        placeholder
    }

    fn path(&mut self, path: &[String]) -> String {
        path.iter().map(|part| self.name(part)).collect::<Vec<_>>().join(".")
    }

    pub(crate) fn value(&mut self, value: Value) -> String {
        let placeholder = format!(":v{}", self.values.len());
        self.values.insert(placeholder.clone(), value);
        placeholder
    }

    /// Puts the maps into `request` (the API refuses empty ones).
    pub(crate) fn into_request(self, request: &mut Map<String, Value>) {
        if !self.names.is_empty() {
            request.insert("ExpressionAttributeNames".into(), Value::Object(self.names));
        }
        if !self.values.is_empty() {
            request.insert("ExpressionAttributeValues".into(), Value::Object(self.values));
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Plan {
    /// `Query` or `Scan`.
    pub operation: &'static str,
    pub index: Option<String>,
    pub request: Map<String, Value>,
    /// Items are dropped after they are read: a page of matches can cost any number of reads.
    pub filtered: bool,
    /// What a `LastEvaluatedKey` of this read is made of.
    pub key_names: Vec<String>,
    /// Every attribute of each item is returned.
    pub whole: bool,
}

/// The value of a typed literal; `tag` is what the attribute is known to be (a key attribute is one type only).
fn literal(literal: &Literal, tag: Option<Tag>) -> Result<Value, String> {
    let binary = |text: &str| {
        base64_of_hex(text)
            .map(|base64| json!({ "B": base64 }))
            .ok_or_else(|| "binary is 0x and an even number of hex digits".to_owned())
    };
    Ok(match literal {
        Literal::Text(text) => match tag {
            Some(Tag::N) if number(text).is_some() => json!({"N": number(text)}),
            Some(Tag::B) => binary(text)?,
            _ => json!({ "S": text }),
        },
        Literal::Number(digits) if tag == Some(Tag::S) => json!({ "S": digits }),
        Literal::Number(digits) => json!({ "N": digits }),
        Literal::Bool(flag) => json!({ "BOOL": flag }),
        Literal::Null => json!({"NULL": true}),
        Literal::Binary(text) => binary(text)?,
    })
}

fn condition(condition: &Condition, table: &Table, expression: &mut Expression) -> Result<String, String> {
    // A key attribute, of the table or of an index, has one type, wherever the condition ends up.
    let tag = match condition.path.as_slice() {
        [name] => table.declared(name),
        _ => None,
    };
    let path = expression.path(&condition.path);
    let value = |typed: &Literal, expression: &mut Expression| literal(typed, tag).map(|value| expression.value(value));
    Ok(match &condition.test {
        Test::Compare(operator, typed) => format!("{path} {operator} {}", value(typed, expression)?),
        Test::Between(low, high) => {
            let low = value(low, expression)?;
            format!("{path} BETWEEN {low} AND {}", value(high, expression)?)
        }
        Test::In(list) => {
            let list = list.iter().map(|typed| value(typed, expression)).collect::<Result<Vec<_>, _>>()?;
            format!("{path} IN ({})", list.join(", "))
        }
        Test::BeginsWith(typed) => {
            // A prefix is of a string or of bytes: a number is not made one.
            let prefix = literal(typed, tag.filter(|tag| matches!(tag, Tag::S | Tag::B)))?;
            format!("begins_with({path}, {})", expression.value(prefix))
        }
        Test::Contains(typed) => format!("contains({path}, {})", value(typed, expression)?),
        Test::Exists(true) => format!("attribute_exists({path})"),
        Test::Exists(false) => format!("attribute_not_exists({path})"),
        Test::Null(negated) => {
            let null = expression.value(json!({"S": "NULL"}));
            if *negated {
                format!("(attribute_exists({path}) AND NOT attribute_type({path}, {null}))")
            } else {
                format!("attribute_type({path}, {null})")
            }
        }
    })
}

/// The conditions of a key condition: the partition key's, and the sort key's one or two.
struct KeyConditions {
    partition: usize,
    sort: Vec<usize>,
}

fn key_conditions(keys: &Keys, conditions: &[Condition]) -> Option<KeyConditions> {
    let on = |name: &str| -> Vec<usize> {
        (0..conditions.len())
            .filter(|at| conditions[*at].path.len() == 1 && conditions[*at].path[0] == name)
            .collect()
    };
    let partition = match on(&keys.partition.name).as_slice() {
        [at] if matches!(conditions[*at].test, Test::Compare("=", _)) => *at,
        _ => return None,
    };
    let sort = keys.sort.as_ref().map(|sort| on(&sort.name)).unwrap_or_default();
    let prefixed = keys.sort.as_ref().is_some_and(|sort| matches!(sort.tag, Tag::S | Tag::B));
    let fits = match sort.as_slice() {
        [] => true,
        [at] => match conditions[*at].test {
            Test::Compare("=" | "<" | "<=" | ">" | ">=", _) | Test::Between(..) => true,
            // `begins_with` is no key condition of a number.
            Test::BeginsWith(_) => prefixed,
            _ => false,
        },
        // `>= a AND <= b` is one `BETWEEN`.
        [first, second] => matches!(
            (&conditions[*first].test, &conditions[*second].test),
            (Test::Compare(">=", _), Test::Compare("<=", _)) | (Test::Compare("<=", _), Test::Compare(">=", _))
        ),
        _ => false,
    };
    fits.then_some(KeyConditions { partition, sort })
}

pub(crate) fn plan(table: &Table, browse: &Browse) -> Result<Plan, String> {
    let conditions = &browse.conditions;
    let (index, chosen) = match &browse.index {
        Some(name) => {
            let index = table.index(name).ok_or_else(|| format!("`{}` has no index `{name}`", table.name))?;
            (Some(index), key_conditions(&index.keys, conditions))
        }
        None => match key_conditions(&table.keys, conditions) {
            Some(chosen) => (None, Some(chosen)),
            None => table
                .indexes
                .iter()
                .filter(|index| index.projection == "ALL" && index.active)
                .find_map(|index| {
                    let chosen = key_conditions(&index.keys, conditions)?;
                    (index.keys.sort.is_none() || !chosen.sort.is_empty()).then_some((Some(index), Some(chosen)))
                })
                .unwrap_or((None, None)),
        },
    };
    let keys = index.map_or(&table.keys, |index| &index.keys);
    let mut request = Map::new();
    request.insert("TableName".into(), json!(table.name));
    if let Some(index) = index {
        request.insert("IndexName".into(), json!(index.name));
    }
    let mut expression = Expression::default();
    let mut used = Vec::new();
    if let Some(chosen) = &chosen {
        let mut parts = vec![condition(&conditions[chosen.partition], table, &mut expression)?];
        used.push(chosen.partition);
        match chosen.sort.as_slice() {
            [] => {}
            [at] => parts.push(condition(&conditions[*at], table, &mut expression)?),
            both => {
                let bound = |wanted: &str| {
                    both.iter().find_map(|at| match &conditions[*at].test {
                        Test::Compare(operator, typed) if *operator == wanted => Some(typed.clone()),
                        _ => None,
                    })
                };
                if let (Some(low), Some(high)) = (bound(">="), bound("<=")) {
                    let between = Condition { path: conditions[both[0]].path.clone(), test: Test::Between(low, high) };
                    parts.push(condition(&between, table, &mut expression)?);
                }
            }
        }
        used.extend(&chosen.sort);
        request.insert("KeyConditionExpression".into(), json!(parts.join(" AND ")));
    }
    let filter = (0..conditions.len())
        .filter(|at| !used.contains(at))
        .map(|at| condition(&conditions[at], table, &mut expression))
        .collect::<Result<Vec<_>, _>>()?;
    let filtered = !filter.is_empty();
    if filtered {
        request.insert("FilterExpression".into(), json!(filter.join(" AND ")));
    }
    if let Some((name, descending)) = &browse.order {
        let sorted = keys.sort.as_ref().is_some_and(|sort| sort.name == *name);
        // Every item of a query has the one partition key: in its order they all are already.
        if chosen.is_none() || !(sorted || keys.partition.name == *name) {
            return Err(
                "DynamoDB orders only by the sort key of a query: filter the partition key with = and order by its sort key".into(),
            );
        }
        if sorted {
            request.insert("ScanIndexForward".into(), json!(!descending));
        }
    }
    // One item by its whole key is read consistently: it is what an edit is read back with.
    if index.is_none() && !filtered {
        if let Some(chosen) = &chosen {
            let whole_key = keys.sort.is_none()
                || matches!(chosen.sort.as_slice(), [at] if matches!(conditions[*at].test, Test::Compare("=", _)));
            if whole_key {
                request.insert("ConsistentRead".into(), json!(true));
            }
        }
    }
    expression.into_request(&mut request);
    let mut key_names = table.keys.names();
    for attr in keys.attrs() {
        if !key_names.contains(&attr.name) {
            key_names.push(attr.name.clone());
        }
    }
    Ok(Plan {
        operation: if chosen.is_some() { "Query" } else { "Scan" },
        index: index.map(|index| index.name.clone()),
        request,
        filtered,
        key_names,
        whole: index.is_none_or(|index| index.projection == "ALL"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::test_table;
    use crate::statement::{parse, Statement};

    fn planned(sql: &str) -> Result<Plan, String> {
        let Statement::Select(select) = parse(sql).unwrap().statement else { panic!("{sql}") };
        plan(&test_table(), &select.browse.unwrap_or_else(|| panic!("not a browse: {sql}")))
    }

    fn request(sql: &str) -> Value {
        Value::Object(planned(sql).unwrap().request)
    }

    #[test]
    fn a_partition_key_makes_a_query_with_the_sort_key_in_its_condition() {
        let plan = planned("SELECT * FROM orders WHERE pk = 'a' AND sk > 2 AND total > 10 ORDER BY sk DESC").unwrap();
        assert_eq!((plan.operation, plan.index.as_deref(), plan.filtered, plan.whole), ("Query", None, true, true));
        assert_eq!(
            Value::Object(plan.request),
            json!({
                "TableName": "orders",
                "KeyConditionExpression": "#a0 = :v0 AND #a1 > :v1",
                "FilterExpression": "#a2 > :v2",
                "ScanIndexForward": false,
                "ExpressionAttributeNames": {"#a0": "pk", "#a1": "sk", "#a2": "total"},
                "ExpressionAttributeValues": {":v0": {"S": "a"}, ":v1": {"N": "2"}, ":v2": {"N": "10"}}
            })
        );
        assert_eq!(plan.key_names, ["pk", "sk"]);
        assert_eq!(
            request("SELECT * FROM orders WHERE pk = 'a' AND sk >= 2 AND sk <= 9")["KeyConditionExpression"],
            "#a0 = :v0 AND #a1 BETWEEN :v1 AND :v2"
        );
        // A key's type is the only one it can be.
        let typed = request("SELECT * FROM orders WHERE pk = 5 AND sk = '7'");
        assert_eq!(typed["ExpressionAttributeValues"], json!({":v0": {"S": "5"}, ":v1": {"N": "7"}}));
        assert_eq!(typed["ConsistentRead"], true);
        assert!(request("SELECT * FROM orders WHERE pk = 'a'").get("ConsistentRead").is_none());
    }

    #[test]
    fn a_matching_index_is_queried_only_when_it_holds_every_match() {
        let plan = planned("SELECT * FROM orders WHERE city = 'Hue' AND at > 1").unwrap();
        assert_eq!((plan.operation, plan.index.as_deref()), ("Query", Some("by_city")));
        assert_eq!(plan.request["IndexName"], "by_city");
        assert_eq!(plan.key_names, ["pk", "sk", "city", "at"]);
        // Without its sort key in the filter, an item that has none would be missed: scan.
        assert_eq!(planned("SELECT * FROM orders WHERE city = 'Hue'").unwrap().operation, "Scan");
        // by_mail projects the keys only: the items would lose their attributes.
        assert_eq!(planned("SELECT * FROM orders WHERE mail = 'x'").unwrap().operation, "Scan");
        // Named, it is queried as asked, and its rows are not whole items.
        let named = planned("SELECT * FROM orders.by_mail WHERE mail = 'x'").unwrap();
        assert_eq!((named.operation, named.whole), ("Query", false));
        assert_eq!(planned("SELECT * FROM orders.by_city WHERE city = 'Hue'").unwrap().operation, "Query");
        assert!(planned("SELECT * FROM orders.nope").unwrap_err().contains("no index"));
    }

    #[test]
    fn anything_else_scans_with_names_and_values_of_their_own() {
        let plan = planned("SELECT * FROM orders WHERE sk = 1 AND name = 'x' AND address.name IS NOT NULL AND gone IS MISSING").unwrap();
        assert_eq!((plan.operation, plan.filtered), ("Scan", true));
        let request = Value::Object(plan.request);
        assert_eq!(
            request["FilterExpression"],
            "#a0 = :v0 AND #a1 = :v1 AND (attribute_exists(#a2.#a1) AND NOT attribute_type(#a2.#a1, :v2)) AND attribute_not_exists(#a3)"
        );
        assert_eq!(request["ExpressionAttributeNames"], json!({"#a0": "sk", "#a1": "name", "#a2": "address", "#a3": "gone"}));
        // Two conditions on the sort key that are no BETWEEN, or one that is no key condition: a scan.
        assert_eq!(planned("SELECT * FROM orders WHERE pk = 'a' AND sk > 1 AND sk < 5").unwrap().operation, "Scan");
        assert_eq!(planned("SELECT * FROM orders WHERE pk = 'a' AND sk <> 1").unwrap().operation, "Scan");
        assert_eq!(planned("SELECT * FROM orders WHERE pk IN ('a', 'b')").unwrap().operation, "Scan");
        assert_eq!(planned("SELECT * FROM orders WHERE pk = 'a' AND pk <> 'b'").unwrap().operation, "Scan");
        let all = planned("SELECT * FROM orders").unwrap();
        assert_eq!((all.operation, all.filtered), ("Scan", false));
        assert_eq!(Value::Object(all.request), json!({"TableName": "orders"}));
    }

    #[test]
    fn a_filter_left_to_a_scan_takes_the_declared_types_of_index_keys() {
        // `at` is the sort key of two indexes (a number), `mail` the key of one (a string).
        let scan = request("SELECT * FROM orders WHERE at = '5' AND mail = 7 AND total = '1'");
        assert_eq!(scan["ExpressionAttributeValues"], json!({":v0": {"N": "5"}, ":v1": {"S": "7"}, ":v2": {"S": "1"}}));
    }

    #[test]
    fn a_number_sort_key_takes_no_begins_with() {
        let plan = planned("SELECT * FROM orders WHERE pk = 'a' AND begins_with(sk, '1')").unwrap();
        assert_eq!(plan.operation, "Scan");
        assert_eq!(plan.request["ExpressionAttributeValues"][":v1"], json!({"S": "1"}));
        // A string sort key does.
        let mut table = test_table();
        table.keys.sort = Some(crate::schema::Attr { name: "sk".into(), tag: Tag::S });
        let Statement::Select(select) = parse("SELECT * FROM orders WHERE pk = 'a' AND begins_with(sk, '1')").unwrap().statement else { panic!() };
        let plan = super::plan(&table, &select.browse.unwrap()).unwrap();
        assert_eq!((plan.operation, plan.filtered), ("Query", false));
    }

    #[test]
    fn only_a_query_is_ordered() {
        assert!(planned("SELECT * FROM orders ORDER BY sk").unwrap_err().contains("sort key"));
        assert!(planned("SELECT * FROM orders WHERE pk = 'a' ORDER BY total").unwrap_err().contains("sort key"));
        assert!(request("SELECT * FROM orders WHERE pk = 'a' ORDER BY pk").get("ScanIndexForward").is_none());
        assert!(planned("SELECT * FROM orders WHERE total = 0x1").unwrap_err().contains("hex"));
    }
}
