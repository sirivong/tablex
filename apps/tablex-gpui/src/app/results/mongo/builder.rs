//! What the filter builder does besides its rules: the groups, the sort keys, the projection fields, the sample of the collection
//! that tells it which fields and types there are, and the hand-over of what it builds (Copy, Open in Script).

use super::super::super::*;
use crate::mongo_query::{MongoFieldCatalog, MongoSchemaState};
use crate::mongo_result::MongoFilterMode;

/// The path of `field` inside the array of documents `scope` (`items`, `sku` → `items.sku`).
pub(in crate::app) fn scoped_path(scope: &str, field: &str) -> String {
    let field = crate::mongo_result::mongo_field_path(field);
    if scope.is_empty() {
        field
    } else {
        format!("{scope}.{field}")
    }
}

impl AppRoot {
    /// The catalog of the fields the sample of the collection found, once it is read.
    pub(in crate::app) fn mongo_field_catalog(&self, tab_id: u64) -> Option<std::sync::Arc<MongoFieldCatalog>> {
        match &self.workspace.runtime(tab_id)?.mongo.schema {
            MongoSchemaState::Ready(catalog) => Some(catalog.clone()),
            _ => None,
        }
    }

    /// The types the sample found under `field` (inside `scope`, the array a rule of an array match is in); none when it is
    /// not known, which every operator then fits.
    pub(in crate::app) fn mongo_field_types(&self, tab_id: u64, scope: &str, field: &str) -> Vec<&'static str> {
        self.mongo_field_catalog(tab_id)
            .map(|catalog| catalog.types_of(&scoped_path(scope, field)).to_vec())
            .unwrap_or_default()
    }

    /// The operators the menu of a rule offers: the ones that fit the field's sampled type, and the rule's own.
    pub(in crate::app) fn mongo_modes_for(&self, tab_id: u64, scope: &str, field: &str, selected: MongoFilterMode) -> Vec<MongoFilterMode> {
        let types = self.mongo_field_types(tab_id, scope, field);
        MongoFilterMode::OPERATORS.into_iter().filter(|mode| *mode == selected || mode.fits(&types)).collect()
    }

    /// The fields a picker lists inside `scope`: the sample's paths with the types found (read once, with the sample), else what
    /// the results have shown so far.
    pub(in crate::app) fn mongo_field_choices(&self, tab_id: u64, scope: &str) -> Vec<(String, Option<String>)> {
        if let Some(catalog) = self.mongo_field_catalog(tab_id) {
            return catalog
                .below(scope)
                .map(|(relative, info)| (relative.to_owned(), Some(format!("{} · {}%", info.types.join(", "), info.percent))))
                .collect();
        }
        if !scope.is_empty() {
            return Vec::new();
        }
        self.mongo_filter_fields(tab_id).into_iter().map(|name| (name, None)).collect()
    }

    /// Reads a sample of the collection's documents in the background (once per tab) for the builder's field lists and operators.
    /// A server that cannot give one leaves the builder with the fields of the results.
    pub(in crate::app) fn sample_mongo_schema(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.tab(tab_id).filter(|tab| !tab.collection.is_empty()) else {
            return;
        };
        let (connection, database, collection) = (tab.connection_id.clone(), tab.database.clone(), tab.collection.clone());
        match self.workspace.runtime(tab_id) {
            Some(runtime) if matches!(runtime.mongo.schema, MongoSchemaState::Idle) => {}
            _ => return,
        }
        // No session to read from (a connection that is not open): the results' own fields are all there is.
        let mut source = match self.data_dictionary_mongo_source(&connection, &database, None) {
            Ok(source) => source,
            Err(_) => {
                if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
                    runtime.mongo.schema = MongoSchemaState::Failed;
                }
                return;
            }
        };
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.schema = MongoSchemaState::Loading;
        }
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || source.sample(&collection, crate::mongo_sample::DEFAULT_SIZE, &std::sync::atomic::AtomicBool::new(false))).await
        });
        let task = cx.spawn(async move |this, cx| {
            let sample = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(runtime) = this.workspace.runtime_mut(tab_id) {
                    runtime.mongo.schema = match sample {
                        Ok(sample) => MongoSchemaState::Ready(std::sync::Arc::new(MongoFieldCatalog::from_sample(&sample))),
                        Err(_) => MongoSchemaState::Failed,
                    };
                }
                this.notify_tab(tab_id, cx);
            });
        });
        self.mongo_ui.schema_tasks.insert(tab_id, task);
    }

    /// A rule at the end of `parent` (0 is the root), on the first field the results have.
    pub(in crate::app) fn add_mongo_filter_rule_in(&mut self, tab_id: u64, parent: u64, cx: &mut Context<Self>) {
        // Inside an array match the fields are the elements', not the collection's.
        let field = if parent == 0 { self.grid(tab_id).column_name(0).unwrap_or("").to_string() } else { String::new() };
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            if runtime.mongo.add_filter_rule_in(parent, field).is_some() {
                runtime.mongo.mark_filter_draft();
            }
        }
        self.notify_tab(tab_id, cx);
    }

    /// A group at the end of `parent`, as deep as the builder nests.
    pub(in crate::app) fn add_mongo_filter_group(&mut self, tab_id: u64, parent: u64, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            if let Some(group) = runtime.mongo.add_filter_group_in(parent, true) {
                // A group of nothing says nothing: it starts with a rule.
                runtime.mongo.add_filter_rule_in(group, String::new());
                runtime.mongo.mark_filter_draft();
            }
        }
        self.notify_tab(tab_id, cx);
    }

    /// Switches a group (0 is the root) between "all of" and "any of".
    pub(in crate::app) fn set_mongo_group_any(&mut self, tab_id: u64, group: u64, any: bool, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            if group == 0 {
                runtime.mongo.filter_any = any;
            } else if let Some(rule) = runtime.mongo.filter_rule_mut(group) {
                rule.mode = if any { MongoFilterMode::AnyOf } else { MongoFilterMode::AllOf };
            }
            runtime.mongo.mark_filter_draft();
        }
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn add_mongo_sort_key(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.add_sort_key(String::new());
            runtime.mongo.mark_filter_draft();
        }
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn set_mongo_sort_descending(&mut self, tab_id: u64, id: u64, descending: bool, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            if let Some(key) = runtime.mongo.sort_keys.iter_mut().find(|key| key.id == id) {
                key.descending = descending;
                runtime.mongo.mark_filter_draft();
            }
        }
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn remove_mongo_sort_key(&mut self, tab_id: u64, id: u64, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.sort_keys.retain(|key| key.id != id);
            runtime.mongo.mark_filter_draft();
        }
        self.forget_mongo_builder_row(tab_id, id);
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn add_mongo_projection_field(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.add_projection_field(String::new());
            runtime.mongo.mark_filter_draft();
        }
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn remove_mongo_projection_field(&mut self, tab_id: u64, id: u64, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.projection.fields.retain(|field| field.id != id);
            runtime.mongo.mark_filter_draft();
        }
        self.forget_mongo_builder_row(tab_id, id);
        self.notify_tab(tab_id, cx);
    }

    /// Shows only the listed fields (`hide` false) or hides them.
    pub(in crate::app) fn set_mongo_projection_hide(&mut self, tab_id: u64, hide: bool, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.projection.hide = hide;
            runtime.mongo.mark_filter_draft();
        }
        self.notify_tab(tab_id, cx);
    }

    pub(in crate::app) fn set_mongo_projection_id(&mut self, tab_id: u64, show: bool, cx: &mut Context<Self>) {
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.projection.show_id = show;
            runtime.mongo.mark_filter_draft();
        }
        self.notify_tab(tab_id, cx);
    }

    /// The `db.<collection>.find(…)` of the builder as it stands, or why it cannot be written.
    pub(in crate::app) fn mongo_builder_preview(&self, tab_id: u64) -> Result<String, String> {
        let collection = self.workspace.tab(tab_id).map(|tab| tab.collection.as_str()).unwrap_or_default();
        self.workspace.runtime(tab_id).map(|runtime| runtime.mongo.builder_preview(collection)).unwrap_or_else(|| Err(String::new()))
    }

    /// Puts the builder's find on the clipboard.
    pub(in crate::app) fn copy_mongo_builder_query(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Ok(text) = self.mongo_builder_preview(tab_id) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
    }

    /// Opens a Script tab of the collection with the builder's find in it.
    pub(in crate::app) fn open_mongo_builder_in_script(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Ok(text) = self.mongo_builder_preview(tab_id) {
            self.open_mongo_text_in_script(tab_id, text, cx);
        }
    }

    /// Opens a Script tab of the collection of `tab_id` with `text` in it.
    pub(in crate::app) fn open_mongo_text_in_script(&mut self, tab_id: u64, text: String, cx: &mut Context<Self>) {
        let Some((connection, database, collection)) =
            self.workspace.tab(tab_id).map(|tab| (tab.connection_id.clone(), tab.database.clone(), tab.collection.clone()))
        else {
            return;
        };
        let script = self.open_mongo_script_tab(&connection, &database, &collection);
        if let Some(tab) = self.workspace.tab_mut(script) {
            tab.sql = text;
        }
        if let Some(runtime) = self.workspace.runtime_mut(tab_id) {
            runtime.mongo.filter_open = false;
        }
        self.notify_chrome(cx);
    }
}
