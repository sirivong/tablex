//! The navigator's object actions of Kafka. A cluster is changed by commands (`engine_driver_kit::kafka`), not by the SQL DDL the
//! structure editor writes, so each action here opens a command in a new editor tab: the ones that only read (a topic's partitions and
//! configuration, a group's members, the cluster) run at once; the ones that change something (a new topic, a message to produce,
//! more partitions, a changed configuration, offsets to reset, a topic or a group to delete) are left for the editor's Run, which asks
//! to confirm what cannot be taken back (the driver refuses it otherwise).

use gpui::WeakEntity;
use gpui_component::menu::PopupMenu;

use super::super::mongo_admin_view::{entry_item, Entry};
use super::super::*;
use super::create_templates::Template;
use crate::connections::ConnectionKind;
use crate::sql_table::{KAFKA_BROKERS, KAFKA_GROUPS};
use engine_driver_kit::kafka::quote_name;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum KafkaAction {
    ClusterInfo,
    NewTopic,
    TopicPartitions,
    TopicConfigs,
    Produce,
    AddPartitions,
    AlterConfigs,
    DeleteTopic,
    GroupMembers,
    ResetOffsets,
    DeleteGroup,
}

impl KafkaAction {
    fn selector(self) -> &'static str {
        match self {
            Self::ClusterInfo => "kafka-cluster-info",
            Self::NewTopic => "kafka-new-topic",
            Self::TopicPartitions => "kafka-topic-partitions",
            Self::TopicConfigs => "kafka-topic-configs",
            Self::Produce => "kafka-produce",
            Self::AddPartitions => "kafka-add-partitions",
            Self::AlterConfigs => "kafka-alter-configs",
            Self::DeleteTopic => "kafka-delete-topic",
            Self::GroupMembers => "kafka-group-members",
            Self::ResetOffsets => "kafka-reset-offsets",
            Self::DeleteGroup => "kafka-delete-group",
        }
    }

    fn label(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::ClusterInfo => t!("menu.kafka_cluster_info"),
            Self::NewTopic => t!("menu.kafka_new_topic"),
            Self::TopicPartitions => t!("menu.kafka_topic_partitions"),
            Self::TopicConfigs => t!("menu.kafka_topic_configs"),
            Self::Produce => t!("menu.kafka_produce"),
            Self::AddPartitions => t!("menu.kafka_add_partitions"),
            Self::AlterConfigs => t!("menu.kafka_alter_configs"),
            Self::DeleteTopic => t!("menu.kafka_delete_topic"),
            Self::GroupMembers => t!("menu.kafka_group_members"),
            Self::ResetOffsets => t!("menu.kafka_reset_offsets"),
            Self::DeleteGroup => t!("menu.kafka_delete_group"),
        }
    }

    fn icon(self) -> Icon {
        let path = match self {
            Self::NewTopic | Self::Produce | Self::AddPartitions => "icons/circle-plus.svg",
            Self::ClusterInfo | Self::TopicPartitions | Self::TopicConfigs | Self::GroupMembers => "icons/info.svg",
            Self::AlterConfigs | Self::ResetOffsets => "icons/pencil.svg",
            Self::DeleteTopic | Self::DeleteGroup => "icons/delete.svg",
        };
        Icon::empty().path(path).size(px(12.0))
    }

    fn destructive(self) -> bool {
        matches!(self, Self::DeleteTopic | Self::DeleteGroup | Self::ResetOffsets | Self::AddPartitions | Self::AlterConfigs)
    }

    /// Whether the command is run as soon as its tab opens (what only reads).
    fn runs_at_once(self) -> bool {
        matches!(self, Self::ClusterInfo | Self::TopicPartitions | Self::TopicConfigs | Self::GroupMembers)
    }

    /// The command for the topic or group `name` (a placeholder when the row names none), and where its first placeholder is.
    pub(in crate::app) fn template(self, name: Option<&str>) -> Template {
        let quoted = name.map(quote_name);
        let topic = quoted.clone().unwrap_or_else(|| "topic_name".to_owned());
        let group = quoted.unwrap_or_else(|| "group_id".to_owned());
        let (text, placeholder) = match self {
            Self::ClusterInfo => ("SHOW CLUSTER".to_owned(), "SHOW CLUSTER"),
            Self::NewTopic => ("-- Name the topic, its partitions and its replication factor, then run the command.\nCREATE TOPIC topic_name PARTITIONS 3 REPLICATION 1\n  CONFIG 'retention.ms' = '604800000';".to_owned(), "topic_name"),
            Self::TopicPartitions => (format!("DESCRIBE TOPIC {topic}"), ""),
            Self::TopicConfigs => (format!("SHOW CONFIGS TOPIC {topic}"), ""),
            Self::Produce => (format!("-- Give the key, the value and the headers of the message, then run the command.\nPRODUCE {topic}\n  KEY 'key'\n  VALUE '{{\"id\": 1}}'\n  HEADER 'name' = 'value';"), "key"),
            Self::AddPartitions => (format!("-- Partitions are only added: give the new total, then run the command.\nALTER TOPIC {topic} ADD PARTITIONS TO 6;"), "6"),
            Self::AlterConfigs => (format!("-- Set configs (or RESET CONFIG 'name' to go back to the default), then run the command.\nALTER TOPIC {topic} SET CONFIG 'retention.ms' = '604800000';"), "retention.ms"),
            Self::DeleteTopic => (format!("-- Deletes the topic and every message in it for good. Run the command to confirm it.\nDELETE TOPIC {topic};"), ""),
            Self::GroupMembers => (format!("DESCRIBE GROUP {group}"), ""),
            Self::ResetOffsets => (format!("-- Only while the group has no member. TO EARLIEST | LATEST | OFFSET <n> | TIMESTAMP '2026-12-01 10:00'.\nRESET GROUP {group} TOPIC topic_name TO EARLIEST;"), "topic_name"),
            Self::DeleteGroup => (format!("-- Deletes the group and its committed offsets. Run the command to confirm it.\nDELETE GROUP {group};"), ""),
        };
        let from = text.find('\n').unwrap_or(0);
        let start = if placeholder.is_empty() { text.len() } else { text[from..].find(placeholder).map_or(0, |at| from + at) };
        let end = if placeholder.is_empty() { start } else { start + placeholder.len() };
        Template { select: start..end, text }
    }
}

impl AppRoot {
    fn is_kafka_connection(&self, connection: &str) -> bool {
        self.saved_connections.iter().any(|saved| saved.matches_id(connection) && saved.kind == ConnectionKind::Kafka)
    }

    /// What a row of a Kafka connection offers: the cluster's info and a new topic on the cluster and the topics schema, what a
    /// topic can be asked and told, and what a consumer group can.
    pub(in crate::app) fn kafka_menu_actions(&self, id: &NavigatorNodeId) -> Vec<KafkaAction> {
        let (connection, schema, object) = match id {
            NavigatorNodeId::Database { connection, .. } => (connection, "", false),
            NavigatorNodeId::Schema { connection, schema, .. } | NavigatorNodeId::ObjectGroup { connection, schema, .. } => (connection, schema.as_str(), false),
            NavigatorNodeId::Object { connection, schema, .. } => (connection, schema.as_str(), true),
            _ => return Vec::new(),
        };
        if !self.is_kafka_connection(connection) {
            return Vec::new();
        }
        match (object, schema) {
            (false, "") => vec![KafkaAction::ClusterInfo, KafkaAction::NewTopic],
            (false, KAFKA_GROUPS | KAFKA_BROKERS) => vec![KafkaAction::ClusterInfo],
            (false, _) => vec![KafkaAction::NewTopic],
            (true, KAFKA_GROUPS) => vec![KafkaAction::GroupMembers, KafkaAction::ResetOffsets, KafkaAction::DeleteGroup],
            (true, KAFKA_BROKERS) => Vec::new(),
            (true, _) => vec![
                KafkaAction::TopicPartitions,
                KafkaAction::TopicConfigs,
                KafkaAction::Produce,
                KafkaAction::AddPartitions,
                KafkaAction::AlterConfigs,
                KafkaAction::DeleteTopic,
            ],
        }
    }

    /// Opens a new editor tab on the row `id` with the command of `action`: run at once when it only reads, else with its first
    /// placeholder selected.
    pub(in crate::app) fn open_kafka_template(&mut self, action: KafkaAction, id: &NavigatorNodeId, cx: &mut Context<Self>) {
        if !self.kafka_menu_actions(id).contains(&action) {
            return;
        }
        let Some(origin) = self.object_origin(id) else { return };
        let template = action.template(Some(origin.object.as_str()).filter(|object| !object.is_empty()));
        let metadata = TabMetadata { connection_id: origin.connection.clone(), database: origin.database.clone(), ..Default::default() };
        let tab = self.workspace.open_query_tab_with_metadata("Query", metadata);
        if let Some(open) = self.workspace.tab_mut(tab) {
            open.sql = template.text;
        }
        self.query_editors.pending_selection.insert(tab, template.select);
        self.notify_chrome(cx);
        if action.runs_at_once() {
            self.run_tab_query(tab, cx);
        }
    }
}

/// The entries of `kafka_menu_actions` for the row `id`, after a separator when the menu has entries.
pub(in crate::app) fn append_kafka_items(
    menu: PopupMenu,
    root: WeakEntity<AppRoot>,
    id: &NavigatorNodeId,
    after_entries: bool,
    cx: &mut Context<PopupMenu>,
) -> (PopupMenu, bool) {
    let actions = root.update(cx, |this, _| this.kafka_menu_actions(id)).unwrap_or_default();
    if actions.is_empty() {
        return (menu, after_entries);
    }
    let menu = if after_entries { menu.separator() } else { menu };
    let menu = actions.into_iter().fold(menu, |menu, action| {
        let (root, id) = (root.clone(), id.clone());
        menu.item(entry_item(
            Entry { selector: action.selector(), label: action.label(), icon: action.icon(), disabled: None, destructive: action.destructive() },
            move |_, app| {
                let _ = root.update(app, |this, cx| this.open_kafka_template(action, &id, cx));
            },
        ))
    });
    (menu, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::kafka::{self, Class};

    const ALL: [KafkaAction; 11] = [
        KafkaAction::ClusterInfo,
        KafkaAction::NewTopic,
        KafkaAction::TopicPartitions,
        KafkaAction::TopicConfigs,
        KafkaAction::Produce,
        KafkaAction::AddPartitions,
        KafkaAction::AlterConfigs,
        KafkaAction::DeleteTopic,
        KafkaAction::GroupMembers,
        KafkaAction::ResetOffsets,
        KafkaAction::DeleteGroup,
    ];

    /// Every command the menu writes is one the driver parses, and what runs at once only reads.
    #[test]
    fn every_template_parses_as_a_command_and_what_runs_at_once_only_reads() {
        for action in ALL {
            for name in [None, Some("orders"), Some("my topic")] {
                let template = action.template(name);
                let parsed = kafka::parse(&template.text).unwrap_or_else(|error| panic!("{action:?}: {error}\n{}", template.text));
                if action.runs_at_once() {
                    assert_eq!(parsed.class(), Class::Read, "{action:?}");
                }
                assert!(template.select.end <= template.text.len() && template.select.start <= template.select.end, "{action:?}");
                if action.destructive() {
                    assert!(matches!(parsed.class(), Class::Dangerous(_)), "{action:?}");
                }
            }
        }
        assert_eq!(KafkaAction::DeleteTopic.template(Some("my topic")).text.lines().last(), Some("DELETE TOPIC \"my topic\";"));
        let new = KafkaAction::NewTopic.template(None);
        assert_eq!(&new.text[new.select.clone()], "topic_name");
    }
}
