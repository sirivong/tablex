//! The parts of the MongoDB query builder that are not the filter rules (those are `mongo_result`'s): the sort keys, the
//! projection, the skip and limit, the fields a sample of the collection offers, and what the tab keeps of all of it between runs.
//!
//! Every part is a typed model that turns into BSON documents: the text of the find bar, the request and the preview all come from
//! the same documents, never from text put together by hand.

use std::collections::HashMap;

use bson::{Bson, Document};
use engine_mongo_script::shell_value;
use serde::{Deserialize, Serialize};

use crate::mongo_result::{mongo_field_path, MongoFilterRule};
use crate::mongo_sample::Sample;

/// The items of a list value: separated by commas or line breaks, outside quotes and brackets (so `"a, b"`,
/// `ObjectId("…")` and `{ "a": 1, "b": 2 }` are one item each). A quote opens an item only where the item starts, so
/// `O'Brien` is a name and not an open string. Blank items are dropped.
pub fn split_list(text: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let (mut start, mut depth, mut quote, mut escaped, mut started) = (0, 0usize, None, false, false);
    for (at, ch) in text.char_indices() {
        if let Some(open) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == open {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' if !started => {
                quote = Some(ch);
                started = true;
            }
            '(' | '[' | '{' => {
                depth += 1;
                started = true;
            }
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                started = true;
            }
            ',' | '\n' | '\r' if depth == 0 => {
                items.push(&text[start..at]);
                start = at + ch.len_utf8();
                started = false;
            }
            ch if !ch.is_whitespace() => started = true,
            _ => {}
        }
    }
    items.push(&text[start..]);
    items.into_iter().map(str::trim).filter(|item| !item.is_empty()).collect()
}

/// One field of the sort, in the order of the keys.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MongoSortKey {
    pub id: u64,
    pub field: String,
    pub descending: bool,
}

/// One field of the projection.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MongoProjectionField {
    pub id: u64,
    pub field: String,
}

/// The fields to show (`hide` false) or to hide, and whether `_id` is part of the result either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MongoProjection {
    pub hide: bool,
    pub fields: Vec<MongoProjectionField>,
    pub show_id: bool,
}

impl Default for MongoProjection {
    fn default() -> Self {
        Self { hide: false, fields: Vec::new(), show_id: true }
    }
}

/// The documents to skip and the most to read after them (`None`: all), as a run applies them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MongoWindow {
    pub skip: u64,
    pub limit: Option<u64>,
}

impl MongoWindow {
    /// The window of the skip and limit texts: blank is none, `0` limit is none (as in the shell); anything else must be
    /// a whole number.
    pub fn parse(skip: &str, limit: &str) -> Result<Self, String> {
        let number = |text: &str, name: &str| {
            let text = text.trim();
            if text.is_empty() {
                return Ok(0);
            }
            text.parse::<u64>().map_err(|_| t!("mongo_view.window_invalid", name = name).into_owned())
        };
        let skip = number(skip, &t!("mongo_view.skip"))?;
        let limit = number(limit, &t!("mongo_view.limit"))?;
        Ok(Self { skip, limit: (limit > 0).then_some(limit) })
    }

    /// The total of the rows a run has, as its pager shows it, from what the server said of the page that has `rows` rows and
    /// starts `offset` rows after the skipped ones: the server's count less the skipped, and no more than the limit. A page that
    /// reaches the limit makes the total known.
    pub fn clamp_page(self, offset: u64, rows: u64, total: Option<u64>, exact: bool) -> (Option<u64>, bool) {
        let Some(limit) = self.limit else {
            return (total.map(|total| total.saturating_sub(self.skip)), exact);
        };
        if offset.saturating_add(rows) >= limit {
            return (Some(limit), true);
        }
        match total.map(|total| total.saturating_sub(self.skip)) {
            Some(rest) if rest >= limit => (Some(limit), true),
            Some(rest) => (Some(rest), exact),
            None => (None, false),
        }
    }
}

/// The sort as the document the find takes: the keys in order, a field twice counts once, a blank field is left out.
pub fn sort_document(keys: &[MongoSortKey]) -> Option<Document> {
    let mut sort = Document::new();
    for key in keys {
        let field = mongo_field_path(&key.field);
        if !field.is_empty() && !sort.contains_key(&field) {
            sort.insert(field, if key.descending { -1 } else { 1 });
        }
    }
    (!sort.is_empty()).then_some(sort)
}

/// The projection as the document the find takes; `None` for all fields and `_id`. `_id` is the toggle's, not a field of the list.
pub fn projection_document(projection: &MongoProjection) -> Option<Document> {
    let flag = i32::from(!projection.hide);
    let mut document = Document::new();
    for field in &projection.fields {
        let path = mongo_field_path(&field.field);
        if !path.is_empty() && path != "_id" {
            document.insert(path, flag);
        }
    }
    // Only `_id` can be the other way round: a list of fields to show keeps `_id` unless it is told not to.
    if !projection.show_id {
        document.insert("_id", 0);
    }
    (!document.is_empty()).then_some(document)
}

/// [`sort_document`] in the shell syntax the find bar reads.
pub fn sort_document_text(keys: &[MongoSortKey]) -> Option<String> {
    sort_document(keys).map(|sort| document_text(&sort))
}

/// [`projection_document`] in the shell syntax the find bar reads.
pub fn projection_document_text(projection: &MongoProjection) -> Option<String> {
    projection_document(projection).map(|projection| document_text(&projection))
}

/// A document in the shell syntax the find bar reads.
pub fn document_text(document: &Document) -> String {
    shell_value::to_shell(&Bson::Document(document.clone()), false)
}

/// What the tab keeps between sessions: the text of the three bars and the builder's state. Absent in the session of an
/// earlier release, and when nothing was changed from a new tab's.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedMongoQuery {
    pub filter: String,
    pub sort: String,
    pub project: String,
    pub projection_columns: Vec<String>,
    /// The FILTER text the rules were merged onto, and the text they made: see `MongoResultState::rules_applied`.
    pub rules_applied: Option<(String, String)>,
    pub any: bool,
    pub rules: Vec<MongoFilterRule>,
    pub sort_keys: Vec<MongoSortKey>,
    pub projection: MongoProjection,
    pub skip: String,
    pub limit: String,
    pub window: MongoWindow,
}

/// One field a sample of the collection offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MongoFieldInfo {
    /// The path as MongoDB reads it: `address.city`, `items.sku`.
    pub path: String,
    /// The types found (the field's own and, for an array, its elements'), the most common first.
    pub types: Vec<&'static str>,
    pub percent: u8,
}

/// The fields of a sample, worked out once per sample: `tags[]` and `items[].sku` are the paths `tags` and `items.sku` the server
/// reads, and a field holds the types of its elements as well as its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MongoFieldCatalog {
    pub documents: usize,
    pub fields: Vec<MongoFieldInfo>,
    index: HashMap<String, usize>,
}

impl MongoFieldCatalog {
    pub fn from_sample(sample: &Sample) -> Self {
        let mut catalog = Self { documents: sample.documents, ..Self::default() };
        for field in &sample.fields {
            let path = mongo_field_path(&field.path);
            let at = *catalog.index.entry(path.clone()).or_insert_with(|| {
                catalog.fields.push(MongoFieldInfo { path, types: Vec::new(), percent: 0 });
                catalog.fields.len() - 1
            });
            let info = &mut catalog.fields[at];
            for kind in &field.types {
                if !info.types.contains(kind) {
                    info.types.push(kind);
                }
            }
            info.percent = info.percent.max(field.percent);
        }
        catalog
    }

    /// The types found under `path`; none for a field the sample lacks.
    pub fn types_of(&self, path: &str) -> &[&'static str] {
        self.index.get(path).map_or(&[], |at| &self.fields[*at].types)
    }

    /// The fields below `scope` (the path of an array of documents; empty for the collection itself) with the path
    /// relative to it, in the order of the sample.
    pub fn below<'a>(&'a self, scope: &str) -> impl Iterator<Item = (&'a str, &'a MongoFieldInfo)> + 'a {
        let prefix = if scope.is_empty() { String::new() } else { format!("{scope}.") };
        self.fields
            .iter()
            .filter_map(move |info| info.path.strip_prefix(prefix.as_str()).map(|relative| (relative, info)))
            .filter(|(relative, _)| !relative.is_empty())
    }
}

/// What the builder knows of the collection's fields: nothing yet, a sample on its way, the sample's fields, or that the sample
/// could not be drawn (the result's own columns are offered then).
#[derive(Debug, Clone, Default)]
pub enum MongoSchemaState {
    #[default]
    Idle,
    Loading,
    Ready(std::sync::Arc<MongoFieldCatalog>),
    Failed,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mongo_sample::Sampler;
    use bson::doc;

    #[test]
    fn a_list_splits_at_commas_and_line_breaks_outside_quotes_and_brackets() {
        assert_eq!(split_list("a, b,c\nd"), ["a", "b", "c", "d"]);
        assert_eq!(split_list(r#""a, b", 'c, d', e"#), [r#""a, b""#, "'c, d'", "e"]);
        assert_eq!(
            split_list(r#"ObjectId("66d4f84d0000000000000003"), { "a": 1, "b": 2 }, [1, 2]"#),
            [r#"ObjectId("66d4f84d0000000000000003")"#, r#"{ "a": 1, "b": 2 }"#, "[1, 2]"]
        );
        assert_eq!(split_list(r#""a \", b", c"#), [r#""a \", b""#, "c"]);
        // A quote inside a word is a letter.
        assert_eq!(split_list("O'Brien, D'Arcy"), ["O'Brien", "D'Arcy"]);
        assert!(split_list(" , ,\n").is_empty());
        assert!(split_list("").is_empty());
    }

    #[test]
    fn the_sort_is_the_keys_in_order_and_a_field_counts_once() {
        let keys = [
            MongoSortKey { id: 1, field: "b".into(), descending: false },
            MongoSortKey { id: 2, field: "a.c".into(), descending: true },
            MongoSortKey { id: 3, field: " ".into(), descending: true },
            MongoSortKey { id: 4, field: "b".into(), descending: true },
            MongoSortKey { id: 5, field: "items[].sku".into(), descending: false },
        ];
        let sort = sort_document(&keys).expect("sort");
        assert_eq!(sort, doc! { "b": 1, "a.c": -1, "items.sku": 1 });
        assert_eq!(sort.keys().collect::<Vec<_>>(), ["b", "a.c", "items.sku"]);
        assert_eq!(sort_document(&keys[2..3]), None);
        assert_eq!(document_text(&sort), r#"{ "b": 1, "a.c": -1, "items.sku": 1 }"#);
    }

    #[test]
    fn the_projection_shows_or_hides_the_fields_and_the_id_is_its_own_toggle() {
        let field = |name: &str| MongoProjectionField { id: 1, field: name.into() };
        let shown = MongoProjection { hide: false, fields: vec![field("name"), field("_id"), field("a.b")], show_id: true };
        assert_eq!(projection_document(&shown), Some(doc! { "name": 1, "a.b": 1 }));
        let no_id = MongoProjection { show_id: false, ..shown.clone() };
        assert_eq!(projection_document(&no_id), Some(doc! { "name": 1, "a.b": 1, "_id": 0 }));
        let hidden = MongoProjection { hide: true, ..shown.clone() };
        assert_eq!(projection_document(&hidden), Some(doc! { "name": 0, "a.b": 0 }));
        assert_eq!(projection_document(&MongoProjection { hide: true, show_id: false, ..hidden }), Some(doc! { "name": 0, "a.b": 0, "_id": 0 }));
        assert_eq!(projection_document(&MongoProjection::default()), None, "all fields");
        assert_eq!(projection_document(&MongoProjection { show_id: false, ..Default::default() }), Some(doc! { "_id": 0 }));
    }

    #[test]
    fn the_window_is_read_from_its_texts_and_clamps_the_total() {
        assert_eq!(MongoWindow::parse("", "").unwrap(), MongoWindow::default());
        assert_eq!(MongoWindow::parse(" 5 ", "20").unwrap(), MongoWindow { skip: 5, limit: Some(20) });
        assert_eq!(MongoWindow::parse("0", "0").unwrap(), MongoWindow::default(), "a limit of 0 is none, as in the shell");
        assert!(MongoWindow::parse("-1", "").is_err());
        assert!(MongoWindow::parse("", "ten").is_err());
        let window = MongoWindow { skip: 5, limit: Some(20) };
        assert_eq!(window.clamp_page(0, 10, Some(100), false), (Some(20), true), "the limit is on the server: the total is known");
        assert_eq!(window.clamp_page(0, 10, Some(12), false), (Some(7), false));
        assert_eq!(window.clamp_page(0, 3, Some(3), true), (Some(0), true));
        assert_eq!(window.clamp_page(0, 10, None, false), (None, false));
        assert_eq!(window.clamp_page(10, 10, None, false), (Some(20), true), "the page that reaches the limit is the last");
        assert_eq!(MongoWindow::default().clamp_page(0, 5, Some(42), true), (Some(42), true));
        assert_eq!(MongoWindow { skip: 2, limit: None }.clamp_page(0, 5, Some(42), true), (Some(40), true));
    }

    #[test]
    fn the_catalog_reads_array_elements_as_the_paths_the_server_reads() {
        let mut sampler = Sampler::new();
        sampler.add(&doc! { "_id": 1, "tags": ["a"], "items": [ { "sku": "x", "qty": 1 } ], "name": "n" });
        sampler.add(&doc! { "_id": 2, "tags": [], "name": 5 });
        let catalog = MongoFieldCatalog::from_sample(&sampler.finish());
        let paths: Vec<&str> = catalog.fields.iter().map(|field| field.path.as_str()).collect();
        assert_eq!(paths, ["_id", "tags", "items", "items.sku", "items.qty", "name"]);
        assert_eq!(catalog.types_of("tags"), ["array", "string"], "the array's own type and its elements'");
        assert_eq!(catalog.types_of("items.sku"), ["string"]);
        assert_eq!(catalog.types_of("name"), ["int", "string"]);
        assert!(catalog.types_of("missing").is_empty());
        assert_eq!(catalog.documents, 2);
        let inside: Vec<&str> = catalog.below("items").map(|(relative, _)| relative).collect();
        assert_eq!(inside, ["sku", "qty"]);
        assert_eq!(catalog.below("").count(), 6);
    }
}
