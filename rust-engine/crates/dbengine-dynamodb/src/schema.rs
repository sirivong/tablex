//! What `DescribeTable` and a sample say about a table.

use crate::http::{Client, DdbError, Retry};
use crate::value::{column_label, Item, Tag};
use serde_json::{json, Value};
use std::collections::BTreeSet;

/// Items read to learn the attributes of a table (they have no schema).
const SAMPLE_ITEMS: u64 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Attr {
    pub name: String,
    pub tag: Tag,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Keys {
    pub partition: Attr,
    pub sort: Option<Attr>,
}

impl Keys {
    pub(crate) fn attrs(&self) -> impl Iterator<Item = &Attr> {
        std::iter::once(&self.partition).chain(&self.sort)
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.attrs().map(|attr| attr.name.clone()).collect()
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.attrs().any(|attr| attr.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Index {
    pub name: String,
    pub keys: Keys,
    pub global: bool,
    /// `ALL`, `KEYS_ONLY` or `INCLUDE`.
    pub projection: String,
    /// A global index that is still being filled answers with less than the table holds.
    pub active: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Table {
    pub name: String,
    pub keys: Keys,
    pub indexes: Vec<Index>,
    /// The `Table` object of the reply, for the description.
    pub description: Value,
}

impl Table {
    pub(crate) fn parse(description: Value) -> Result<Self, DdbError> {
        let odd = || DdbError::Protocol("the DescribeTable reply is not a table".into());
        let types = description["AttributeDefinitions"].as_array().ok_or_else(odd)?;
        let keys = |schema: &Value| -> Option<Keys> {
            let attr = |role: &str| -> Option<Attr> {
                let name = schema.as_array()?.iter().find(|key| key["KeyType"] == role)?["AttributeName"].as_str()?;
                let tag = types.iter().find(|attr| attr["AttributeName"] == name)?["AttributeType"].as_str()?;
                Some(Attr { name: name.to_owned(), tag: Tag::of(tag)? })
            };
            Some(Keys { partition: attr("HASH")?, sort: attr("RANGE") })
        };
        let mut indexes = Vec::new();
        for (member, global) in [("GlobalSecondaryIndexes", true), ("LocalSecondaryIndexes", false)] {
            for index in description[member].as_array().into_iter().flatten() {
                indexes.push(Index {
                    name: index["IndexName"].as_str().ok_or_else(odd)?.to_owned(),
                    keys: keys(&index["KeySchema"]).ok_or_else(odd)?,
                    global,
                    projection: index["Projection"]["ProjectionType"].as_str().unwrap_or("ALL").to_owned(),
                    active: index["IndexStatus"].as_str().is_none_or(|status| status == "ACTIVE"),
                });
            }
        }
        Ok(Self {
            name: description["TableName"].as_str().ok_or_else(odd)?.to_owned(),
            keys: keys(&description["KeySchema"]).ok_or_else(odd)?,
            indexes,
            description,
        })
    }

    pub(crate) fn index(&self, name: &str) -> Option<&Index> {
        self.indexes.iter().find(|index| index.name == name)
    }

    /// The type of a key attribute of the table or of one of its indexes: the only types there are.
    pub(crate) fn declared(&self, name: &str) -> Option<Tag> {
        self.keys
            .attrs()
            .chain(self.indexes.iter().flat_map(|index| index.keys.attrs()))
            .find(|attr| attr.name == name)
            .map(|attr| attr.tag)
    }
}

pub(crate) fn load(client: &Client, name: &str, cancelled: &dyn Fn() -> bool) -> Result<Table, DdbError> {
    let mut reply = client.call("DescribeTable", &json!({ "TableName": name }), Retry::Read, cancelled)?;
    Table::parse(reply.value["Table"].take())
}

/// The first items of a scan.
pub(crate) fn sample(client: &Client, name: &str, cancelled: &dyn Fn() -> bool) -> Result<Vec<Item>, DdbError> {
    let request = json!({"TableName": name, "Limit": SAMPLE_ITEMS});
    let mut reply = client.call("Scan", &request, Retry::Read, cancelled)?;
    Ok(items_of(&mut reply.value))
}

/// The `Items` of a reply, taken out of it.
pub(crate) fn items_of(reply: &mut Value) -> Vec<Item> {
    items_of_value(reply["Items"].take())
}

/// A list of items as a reply has it.
pub(crate) fn items_of_value(list: Value) -> Vec<Item> {
    match list {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| match item {
                Value::Object(item) => Some(item),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The attribute names of `items`: `keys` first, the rest in name order (an item's own order means nothing).
pub(crate) fn attribute_names(keys: &[String], items: &[Item]) -> Vec<String> {
    let others: BTreeSet<&str> = items
        .iter()
        .flat_map(|item| item.keys().map(String::as_str))
        .filter(|name| !keys.iter().any(|key| key == name))
        .collect();
    keys.iter().cloned().chain(others.into_iter().map(str::to_owned)).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Column {
    pub name: String,
    pub label: &'static str,
    /// Part of the table's primary key: on every item.
    pub key: bool,
    /// What the attribute is a key of.
    pub role: Option<String>,
}

/// The columns of a table: its keys, then the attributes of the sample and of the index keys.
pub(crate) fn columns(table: &Table, sample: &[Item]) -> Vec<Column> {
    let keys = table.keys.names();
    let mut names = attribute_names(&keys, sample);
    let typed: Vec<&Attr> = table.keys.attrs().chain(table.indexes.iter().flat_map(|index| index.keys.attrs())).collect();
    for attr in &typed {
        if !names.contains(&attr.name) {
            names.push(attr.name.clone());
        }
    }
    names
        .into_iter()
        .map(|name| {
            let declared = typed.iter().find(|attr| attr.name == name).map(|attr| attr.tag.label());
            let label = declared
                .or_else(|| column_label(sample.iter().filter_map(|item| item.get(&name))))
                .unwrap_or("null");
            let role = if table.keys.partition.name == name {
                Some("partition key".to_owned())
            } else if table.keys.sort.as_ref().is_some_and(|sort| sort.name == name) {
                Some("sort key".to_owned())
            } else {
                table.indexes.iter().find(|index| index.keys.contains(&name)).map(|index| format!("key of index {}", index.name))
            };
            Column { key: table.keys.contains(&name), name, label, role }
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn test_table() -> Table {
    Table::parse(json!({
        "TableName": "orders",
        "AttributeDefinitions": [
            {"AttributeName": "pk", "AttributeType": "S"},
            {"AttributeName": "sk", "AttributeType": "N"},
            {"AttributeName": "city", "AttributeType": "S"},
            {"AttributeName": "at", "AttributeType": "N"},
            {"AttributeName": "mail", "AttributeType": "S"}
        ],
        "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}, {"AttributeName": "sk", "KeyType": "RANGE"}],
        "GlobalSecondaryIndexes": [
            {"IndexName": "by_city", "KeySchema": [{"AttributeName": "city", "KeyType": "HASH"}, {"AttributeName": "at", "KeyType": "RANGE"}],
             "Projection": {"ProjectionType": "ALL"}, "IndexStatus": "ACTIVE"},
            {"IndexName": "by_mail", "KeySchema": [{"AttributeName": "mail", "KeyType": "HASH"}],
             "Projection": {"ProjectionType": "KEYS_ONLY"}, "IndexStatus": "ACTIVE"}
        ],
        "LocalSecondaryIndexes": [
            {"IndexName": "by_at", "KeySchema": [{"AttributeName": "pk", "KeyType": "HASH"}, {"AttributeName": "at", "KeyType": "RANGE"}],
             "Projection": {"ProjectionType": "ALL"}}
        ]
    }))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_indexes_come_from_the_description() {
        let table = test_table();
        assert_eq!(table.keys.names(), ["pk", "sk"]);
        assert_eq!(table.keys.sort.as_ref().unwrap().tag, Tag::N);
        let names: Vec<_> = table.indexes.iter().map(|index| (index.name.as_str(), index.global, index.projection.as_str())).collect();
        assert_eq!(names, [("by_city", true, "ALL"), ("by_mail", true, "KEYS_ONLY"), ("by_at", false, "ALL")]);
        assert!(Table::parse(json!({"TableName": "t"})).is_err());
    }

    #[test]
    fn columns_are_the_keys_then_the_sample_then_the_other_index_keys() {
        let sample: Vec<Item> = serde_json::from_value(json!([
            {"sk": {"N": "1"}, "pk": {"S": "a"}, "total": {"N": "5"}, "city": {"S": "Hue"}},
            {"pk": {"S": "b"}, "sk": {"N": "2"}, "note": {"NULL": true}}
        ]))
        .unwrap();
        let columns = columns(&test_table(), &sample);
        let names: Vec<_> = columns.iter().map(|column| (column.name.as_str(), column.label, column.key)).collect();
        assert_eq!(
            names,
            [("pk", "string", true), ("sk", "decimal", true), ("city", "string", false), ("note", "null", false),
             ("total", "decimal", false), ("at", "decimal", false), ("mail", "string", false)]
        );
        assert_eq!(columns[0].role.as_deref(), Some("partition key"));
        assert_eq!(columns[1].role.as_deref(), Some("sort key"));
        assert_eq!(columns[2].role.as_deref(), Some("key of index by_city"));
    }
}
