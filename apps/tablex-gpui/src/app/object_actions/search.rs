//! The navigator's object actions of Elasticsearch and OpenSearch. The structure of a cluster is changed by requests, not by SQL DDL
//! the structure editor writes, so each action here opens a console request in a new editor tab and runs nothing: a new index, a new
//! alias, a new index template, and for an index its truncate (`_delete_by_query` of everything) and its removal. Running one is the
//! editor's Run, which asks to confirm a request that writes (the driver refuses it otherwise), as it does for any such request.
//! The `PUT` that creates an index like an existing one is its DDL in Properties.
//!
//! DynamoDB has one such action, on a table: its removal, `DROP TABLE` (PartiQL has no DDL; the driver takes it and asks to
//! confirm it).

use gpui::WeakEntity;
use gpui_component::menu::PopupMenu;

use super::super::mongo_admin_view::{entry_item, Entry};
use super::super::*;
use super::create_templates::Template;
use crate::connections::ConnectionKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum SearchAction {
    NewIndex,
    NewAlias,
    NewIndexTemplate,
    Truncate,
    Drop,
    DropAlias,
    /// DynamoDB's `DROP TABLE`.
    DropTable,
}

impl SearchAction {
    fn selector(self) -> &'static str {
        match self {
            Self::NewIndex => "search-new-index",
            Self::NewAlias => "search-new-alias",
            Self::NewIndexTemplate => "search-new-index-template",
            Self::Truncate => "search-truncate-index",
            Self::Drop => "search-drop-index",
            Self::DropAlias => "search-drop-alias",
            Self::DropTable => "dynamodb-drop-table",
        }
    }

    fn label(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::NewIndex => t!("menu.search_new_index"),
            Self::NewAlias => t!("menu.search_new_alias"),
            Self::NewIndexTemplate => t!("menu.search_new_index_template"),
            Self::Truncate => t!("menu.search_truncate_index"),
            Self::Drop => t!("menu.search_drop_index"),
            Self::DropAlias => t!("menu.search_drop_alias"),
            Self::DropTable => t!("menu.drop_table"),
        }
    }

    fn icon(self) -> Icon {
        let path = match self {
            Self::NewIndex | Self::NewIndexTemplate => "icons/circle-plus.svg",
            Self::NewAlias => "icons/eye.svg",
            Self::Truncate | Self::Drop | Self::DropAlias | Self::DropTable => "icons/delete.svg",
        };
        Icon::empty().path(path).size(px(12.0))
    }

    fn destructive(self) -> bool {
        matches!(self, Self::Truncate | Self::Drop | Self::DropAlias | Self::DropTable)
    }

    /// The request, and where its first placeholder is. `index` is the index or alias of the row (a placeholder for a namespace row).
    pub(in crate::app) fn template(self, index: Option<&str>) -> Template {
        let name = index.unwrap_or("index_name");
        let text = match self {
            Self::NewIndex => "# Name the index and its fields, then run the request.\nPUT index_name\n{\n  \"settings\": {\"number_of_shards\": 1, \"number_of_replicas\": 1},\n  \"mappings\": {\"properties\": {\"field_name\": {\"type\": \"keyword\"}}}\n}".to_owned(),
            Self::NewAlias => "# Name the alias and the index it points at, then run the request.\nPOST _aliases\n{\n  \"actions\": [{\"add\": {\"index\": \"index_name\", \"alias\": \"alias_name\"}}]\n}".to_owned(),
            Self::NewIndexTemplate => "# Name the template and the indices it applies to, then run the request.\nPUT _index_template/template_name\n{\n  \"index_patterns\": [\"pattern-*\"],\n  \"template\": {\n    \"settings\": {\"number_of_shards\": 1},\n    \"mappings\": {\"properties\": {\"field_name\": {\"type\": \"keyword\"}}}\n  }\n}".to_owned(),
            Self::Truncate => format!("# Deletes every document of the index (its mappings stay). Run the request to confirm it.\nPOST {name}/_delete_by_query?refresh=true\n{{\n  \"query\": {{\"match_all\": {{}}}}\n}}"),
            Self::Drop => format!("# Deletes the index and its documents for good. Run the request to confirm it.\nDELETE {name}"),
            Self::DropTable => format!("-- Deletes the table and every item in it for good. Run the statement to confirm it.\nDROP TABLE \"{}\"", name.replace('"', "\"\"")),
            Self::DropAlias => format!("# Removes the alias; the index it points at stays. Run the request to confirm it.\nPOST _aliases\n{{\n  \"actions\": [{{\"remove\": {{\"index\": \"*\", \"alias\": \"{name}\"}}}}]\n}}"),
        };
        let placeholder = match self {
            Self::NewIndex => "index_name",
            Self::NewAlias => "alias_name",
            Self::NewIndexTemplate => "template_name",
            Self::Truncate | Self::Drop | Self::DropAlias | Self::DropTable => name,
        };
        // After the comment line: the first place the placeholder stands in the request itself.
        let from = text.find('\n').unwrap_or(0);
        let start = text[from..].find(placeholder).map_or(0, |at| from + at);
        Template { select: start..start + placeholder.len(), text }
    }
}

impl AppRoot {
    fn connection_is(&self, connection: &str, kind: ConnectionKind) -> bool {
        self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == kind)
    }

    /// What a row of an Elasticsearch or OpenSearch connection offers: new objects on the cluster, the tables group and the
    /// views group, and the truncate and removal of an index or an alias.
    pub(in crate::app) fn search_menu_actions(&self, id: &NavigatorNodeId) -> Vec<SearchAction> {
        use crate::navigator::ObjectGroup;
        let connection = match id {
            NavigatorNodeId::Database { connection, .. }
            | NavigatorNodeId::Schema { connection, .. }
            | NavigatorNodeId::ObjectGroup { connection, .. }
            | NavigatorNodeId::Object { connection, .. } => connection,
            _ => return Vec::new(),
        };
        if self.connection_is(connection, ConnectionKind::Dynamodb) {
            let table = matches!(id, NavigatorNodeId::Object { .. }) && super::ObjectKind::of(self.navigator.object_kind(id)) == Some(super::ObjectKind::Table);
            return table.then_some(SearchAction::DropTable).into_iter().collect();
        }
        if !self.connection_is(connection, ConnectionKind::Elasticsearch) {
            return Vec::new();
        }
        match id {
            NavigatorNodeId::Database { .. } | NavigatorNodeId::Schema { .. } => vec![SearchAction::NewIndex, SearchAction::NewAlias, SearchAction::NewIndexTemplate],
            NavigatorNodeId::ObjectGroup { group: ObjectGroup::Tables, .. } => vec![SearchAction::NewIndex, SearchAction::NewIndexTemplate],
            NavigatorNodeId::ObjectGroup { group: ObjectGroup::Views, .. } => vec![SearchAction::NewAlias],
            NavigatorNodeId::Object { .. } => match super::ObjectKind::of(self.navigator.object_kind(id)) {
                Some(super::ObjectKind::Table) => vec![SearchAction::Truncate, SearchAction::Drop],
                Some(super::ObjectKind::View) => vec![SearchAction::DropAlias],
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Opens a new editor tab on the row `id` with the request of `action`, its first placeholder selected.
    pub(in crate::app) fn open_search_template(&mut self, action: SearchAction, id: &NavigatorNodeId, cx: &mut Context<Self>) {
        if !self.search_menu_actions(id).contains(&action) {
            return;
        }
        let Some(origin) = self.object_origin(id) else { return };
        let template = action.template(Some(origin.object.as_str()).filter(|object| !object.is_empty()));
        let metadata = TabMetadata { connection_id: origin.connection.clone(), database: origin.database.clone(), ..Default::default() };
        let tab = self.workspace.open_query_tab_with_metadata("Query", metadata);
        if let Some(tab) = self.workspace.tab_mut(tab) {
            tab.sql = template.text;
        }
        self.query_editors.pending_selection.insert(tab, template.select);
        self.notify_chrome(cx);
    }
}

/// The entries of `search_menu_actions` for the row `id`, after a separator when the menu has entries.
pub(in crate::app) fn append_search_items(
    menu: PopupMenu,
    root: WeakEntity<AppRoot>,
    id: &NavigatorNodeId,
    after_entries: bool,
    cx: &mut Context<PopupMenu>,
) -> (PopupMenu, bool) {
    let actions = root.update(cx, |this, _| this.search_menu_actions(id)).unwrap_or_default();
    if actions.is_empty() {
        return (menu, after_entries);
    }
    let menu = if after_entries { menu.separator() } else { menu };
    let menu = actions.into_iter().fold(menu, |menu, action| {
        let (root, id) = (root.clone(), id.clone());
        menu.item(entry_item(
            Entry { selector: action.selector(), label: action.label(), icon: action.icon(), disabled: None, destructive: action.destructive() },
            move |_, app| {
                let _ = root.update(app, |this, cx| this.open_search_template(action, &id, cx));
            },
        ))
    });
    (menu, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_request_is_a_comment_and_one_console_request_with_its_placeholder_selected() {
        for action in [SearchAction::NewIndex, SearchAction::NewAlias, SearchAction::NewIndexTemplate, SearchAction::Truncate, SearchAction::Drop, SearchAction::DropAlias] {
            for index in [None, Some("orders-2024")] {
                let template = action.template(index);
                let (comment, request) = template.text.split_once('\n').expect("a comment line, then the request");
                assert!(comment.starts_with("# "), "{action:?}");
                let first = request.split_whitespace().next().unwrap();
                assert!(["PUT", "POST", "DELETE"].contains(&first), "{action:?}: {request}");
                // The body is one JSON document.
                if let Some((_, body)) = request.split_once('\n') {
                    serde_json::from_str::<serde_json::Value>(body).unwrap_or_else(|error| panic!("{action:?}: {error}\n{body}"));
                }
                assert!(!template.select.is_empty() && template.select.end <= template.text.len(), "{action:?}");
                let selected = &template.text[template.select.clone()];
                assert!(selected == index.unwrap_or("index_name") || selected.ends_with("_name"), "{action:?}: {selected}");
            }
        }
        // DynamoDB's one: a PartiQL comment and the table command, the table quoted.
        let drop = SearchAction::DropTable.template(Some("orders"));
        assert!(drop.text.starts_with("-- ") && drop.text.ends_with("\nDROP TABLE \"orders\""), "{}", drop.text);
        assert_eq!(&drop.text[drop.select], "orders");
        // The truncate and the drop name the row's index, and the drop of an index is a DELETE.
        assert!(SearchAction::Truncate.template(Some("orders")).text.contains("POST orders/_delete_by_query"));
        assert!(SearchAction::Drop.template(Some("orders")).text.ends_with("DELETE orders"));
    }
}
