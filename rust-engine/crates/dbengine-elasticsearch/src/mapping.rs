//! An index's `_mapping` as the flat list of fields a user selects and edits.
//!
//! * An object field is not a column: its members are, as `a.b.c` (what both servers' SQL calls
//!   them).
//! * A `nested` field is one column of its own, read-only (its members are not selectable
//!   in SQL).
//! * A multi-field (`name.keyword` under a `text` field `name`) is a column too, marked generated:
//!   the server computes it from its parent, so it is queried (a `text` field cannot be sorted
//!   on) and never written.
//! * An alias or a data stream answers `_mapping` with one mapping per backing index; their fields
//!   are merged, the first type of a name wins.
//! * `_id` is not a field. It is the identity of a document: `describe_object` names it as the
//!   primary key, and a `_search` request returns it as the first column.

use crate::http::{Client, HttpError};
use engine_driver_kit::api::sql::TableColumn;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::Value;

const NAME: &AsciiSet = &NON_ALPHANUMERIC.remove(b'_').remove(b'-').remove(b'.').remove(b'~');

/// One field of a mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Field {
    /// The dotted path.
    pub name: String,
    /// The mapping's `type`.
    pub ty: String,
    /// A multi-field of another field.
    pub multi: bool,
}

impl Field {
    /// Whether a value can be written to this field from text: a scalar the server accepts as
    /// one JSON value, not a multi-field.
    pub(crate) fn is_editable(&self) -> bool {
        !self.multi && crate::types::kind_of(&self.ty) != crate::types::Kind::ServerText
    }

    pub(crate) fn column(&self) -> TableColumn {
        TableColumn {
            name: self.name.clone(),
            data_type: self.ty.clone(),
            nullable: true,
            primary_key: false,
            is_generated: self.multi.then_some(true),
            default_expression: None,
            auto_increment: None,
            comment: None,
            attributes: None,
        }
    }
}

fn collect(prefix: &str, properties: &Value, out: &mut Vec<Field>) {
    let Some(properties) = properties.as_object() else {
        return;
    };
    for (key, definition) in properties {
        let name = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let ty = definition.get("type").and_then(Value::as_str);
        match (ty, definition.get("properties")) {
            // An object: its members.
            (None | Some("object"), Some(members)) => collect(&name, members, out),
            (None, None) => {}
            (Some(ty), _) => {
                out.push(Field {
                    name: name.clone(),
                    ty: ty.to_owned(),
                    multi: false,
                });
                if let Some(Value::Object(subs)) = definition.get("fields") {
                    for (sub, sub_definition) in subs {
                        if let Some(sub_ty) = sub_definition.get("type").and_then(Value::as_str) {
                            out.push(Field {
                                name: format!("{name}.{sub}"),
                                ty: sub_ty.to_owned(),
                                multi: true,
                            });
                        }
                    }
                }
            }
        }
    }
}

/// The fields of a `GET <name>/_mapping` reply (one mapping per index, merged).
pub(crate) fn fields_of(reply: &Value) -> Vec<Field> {
    let mut fields: Vec<Field> = Vec::new();
    let Some(indices) = reply.as_object() else {
        return fields;
    };
    for index in indices.values() {
        let mut found = Vec::new();
        if let Some(properties) = index.get("mappings").and_then(|mappings| mappings.get("properties")) {
            collect("", properties, &mut found);
        }
        for field in found {
            if !fields.iter().any(|known| known.name == field.name) {
                fields.push(field);
            }
        }
    }
    fields
}

/// `name` as one path segment, or why it cannot be the name of an index, alias or data stream.
/// A name that could be an expression (`logs-*`, `a,b`, `_all`) would make a write reach more than
/// the object the user named.
pub(crate) fn segment(name: &str) -> Result<String, String> {
    let bad = name.is_empty()
        || name.starts_with(['_', '-', '+'])
        || name == "."
        || name == ".."
        || name.chars().any(|c| c.is_control() || " ,*?\"<>|/\\#".contains(c));
    if bad {
        return Err(format!(
            "`{name}` is not the name of one index, alias or data stream (no wildcards, commas, spaces or leading `_`, `-`, `+`)"
        ));
    }
    Ok(utf8_percent_encode(name, NAME).to_string())
}

/// The fields of the index, alias or data stream `name`; `None` when it does not exist.
pub(crate) fn load(client: &Client, name: &str) -> Result<Option<Vec<Field>>, HttpError> {
    let path = format!("/{}/_mapping", segment(name).map_err(HttpError::Protocol)?);
    match client.meta("GET", &path, None) {
        Ok(reply) => Ok(Some(fields_of(&reply))),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn objects_are_flattened_and_multi_fields_follow_their_parent() {
        let reply = json!({"probe":{"mappings":{"properties":{
            "addr":{"properties":{"city":{"type":"keyword"},"geo":{"properties":{"lat":{"type":"double"}}}}},
            "name":{"type":"text","fields":{"keyword":{"type":"keyword","ignore_above":256}}},
            "loc":{"type":"geo_point"},
            "items":{"type":"nested","properties":{"sku":{"type":"keyword"}}},
            "o":{"type":"object","properties":{"x":{"type":"long"}}},
            "empty":{"type":"object"},
            "al":{"type":"alias","path":"name"}
        }}}});
        let fields: Vec<(String, String, bool)> = fields_of(&reply)
            .into_iter()
            .map(|field| (field.name, field.ty, field.multi))
            .collect();
        let expected = [
            ("addr.city", "keyword", false),
            ("addr.geo.lat", "double", false),
            ("name", "text", false),
            ("name.keyword", "keyword", true),
            ("loc", "geo_point", false),
            ("items", "nested", false),
            ("o.x", "long", false),
            ("empty", "object", false),
            ("al", "alias", false),
        ];
        assert_eq!(
            fields,
            expected.map(|(a, b, c)| (a.to_owned(), b.to_owned(), c)).to_vec()
        );
    }

    #[test]
    fn the_mappings_of_several_indices_are_merged() {
        let reply = json!({
            "a":{"mappings":{"properties":{"x":{"type":"long"}}}},
            "b":{"mappings":{"properties":{"x":{"type":"keyword"},"y":{"type":"boolean"}}}},
            "c":{"mappings":{}}
        });
        let fields = fields_of(&reply);
        assert_eq!(fields.len(), 2);
        assert_eq!((fields[0].name.as_str(), fields[0].ty.as_str()), ("x", "long"));
        assert!(fields_of(&json!({})).is_empty() && fields_of(&json!(null)).is_empty());
    }

    #[test]
    fn only_scalar_fields_that_are_not_multi_fields_are_editable() {
        let field = |ty: &str, multi: bool| Field { name: "f".into(), ty: ty.into(), multi };
        assert!(field("keyword", false).is_editable() && field("date", false).is_editable());
        assert!(!field("keyword", true).is_editable());
        for ty in ["geo_point", "object", "nested", "flattened", "alias", "join", "dense_vector"] {
            assert!(!field(ty, false).is_editable(), "{ty}");
        }
        assert_eq!(field("keyword", true).column().is_generated, Some(true));
        assert_eq!(field("keyword", false).column().is_generated, None);
    }

    #[test]
    fn a_name_that_could_reach_more_than_one_object_is_refused() {
        assert_eq!(segment("orders-2024.01").unwrap(), "orders-2024.01");
        assert_eq!(segment("é").unwrap(), "%C3%A9");
        for bad in ["", "_all", "logs-*", "a,b", "a b", "_x", "-x", "+x", "..", "a/b", "a#b", "<d-{now}>", "a?b"] {
            assert!(segment(bad).is_err(), "{bad}");
        }
    }
}
