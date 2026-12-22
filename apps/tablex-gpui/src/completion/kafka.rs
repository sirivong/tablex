//! The completion of a Kafka connection's editors: the words of its command language (`engine_driver_kit::kafka`) and the names of
//! its topics and consumer groups. Nothing of SQL.

use std::borrow::Cow;

use engine_driver_kit::kafka::quote_name;

use super::{Completions, Item, Kind};

/// The words a command starts with.
const VERBS: [&str; 9] = ["ALTER", "CONSUME", "CREATE", "DELETE", "DESCRIBE", "LAG", "PRODUCE", "RESET", "SHOW"];
/// Every other word of the language.
const WORDS: [&str; 28] = [
    "ADD", "BASE64", "BROKER", "BROKERS", "CLUSTER", "CONFIG", "CONFIGS", "EARLIEST", "FILTER", "FROM", "GROUP", "GROUPS", "HEADER", "KEY", "LATEST",
    "NEWEST", "OFFSET", "OLDEST", "PARTITION", "PARTITIONS", "REPLICATION", "RESET", "SET", "TIMESTAMP", "TO", "TOPIC", "TOPICS", "VALUE",
];
/// The words of where a topic is read from: the ORDER BY box of its table tab.
const POSITION: [&str; 6] = ["FROM", "NEWEST", "OFFSET", "OLDEST", "PARTITION", "TIMESTAMP"];

/// What the editor holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KafkaBox {
    /// Commands: the console.
    Console,
    /// The position a topic's table tab reads from.
    Position,
    /// The text its messages are filtered by: there is nothing to complete.
    Filter,
}

/// Completions at byte offset `cursor` of `text`. After a word that takes a name, the names; at the start of a command, its verbs;
/// elsewhere the words. An empty word lists only when asked for (`manual`) or when a name is due.
pub fn complete<'a>(holds: KafkaBox, text: &'a str, cursor: usize, manual: bool, topics: &[&'a str], groups: &[&'a str]) -> Completions<'a> {
    let cursor = cursor.min(text.len());
    let Some(before) = text.get(..cursor) else { return Completions::none(cursor) };
    let start = before.rfind(|c: char| c.is_whitespace() || c == ';' || c == ',').map_or(0, |at| at + before[at..].chars().next().map_or(1, char::len_utf8));
    let prefix = &before[start..];
    if holds == KafkaBox::Filter || prefix.starts_with(['"', '\'']) {
        return Completions::none(cursor);
    }
    let statement = before[..start].rsplit(';').next().unwrap_or_default();
    let mut words = statement.split_whitespace().rev();
    let previous = words.next().map(str::to_ascii_uppercase);
    let creating = words.next().is_some_and(|word| word.eq_ignore_ascii_case("CREATE"));
    // A topic being made has a name of its own.
    if creating && previous.as_deref() == Some("TOPIC") {
        return Completions::none(cursor);
    }
    let named: Option<(&[&'a str], &str)> = match previous.as_deref() {
        Some("CONSUME" | "PRODUCE" | "TOPIC") => Some((topics, "topic")),
        Some("LAG" | "GROUP") => Some((groups, "group")),
        _ => None,
    };
    let item = |label: &'a str, insert: Cow<'a, str>, detail: &'a str, kind: Kind| Item { label: Cow::Borrowed(label), insert, detail: Cow::Borrowed(detail), kind, matched: prefix.len(), replace: None, caret_back: 0 };
    let items = match named.filter(|_| holds == KafkaBox::Console) {
        Some((names, what)) => {
            let mut names: Vec<&'a str> = names.iter().copied().filter(|name| name.starts_with(prefix) && *name != prefix).collect();
            names.sort_unstable();
            names.dedup();
            names.into_iter().map(|name| item(name, Cow::Owned(quote_name(name)), what, Kind::Table)).collect()
        }
        None if prefix.is_empty() && !manual => Vec::new(),
        None => {
            let listed: &[&str] = match holds {
                KafkaBox::Position => &POSITION,
                _ if previous.is_none() => &VERBS,
                _ => &WORDS,
            };
            let upper = prefix.to_ascii_uppercase();
            listed.iter().filter(|word| word.starts_with(&upper) && **word != upper).map(|word| item(word, Cow::Borrowed(word), "", Kind::Keyword)).collect()
        }
    };
    Completions { replace: start..cursor, items }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(holds: KafkaBox, text: &str, manual: bool) -> Vec<String> {
        complete(holds, text, text.len(), manual, &["orders", "my topic"], &["workers"]).items.into_iter().map(|item| item.insert.into_owned()).collect()
    }

    #[test]
    fn the_words_and_the_names_follow_what_stands_before() {
        assert_eq!(labels(KafkaBox::Console, "s", false), ["SHOW"]);
        assert_eq!(labels(KafkaBox::Console, "CONSUME ", false), ["\"my topic\"", "orders"]);
        assert_eq!(labels(KafkaBox::Console, "CONSUME o", false), ["orders"]);
        assert_eq!(labels(KafkaBox::Console, "SHOW TOPICS; DELETE TOPIC o", false), ["orders"]);
        assert_eq!(labels(KafkaBox::Console, "LAG w", false), ["workers"]);
        assert_eq!(labels(KafkaBox::Console, "RESET GROUP ", false), ["workers"]);
        assert!(labels(KafkaBox::Console, "CREATE TOPIC o", false).is_empty());
        assert_eq!(labels(KafkaBox::Console, "CONSUME orders FR", false), ["FROM"]);
        assert_eq!(labels(KafkaBox::Position, "FROM OL", false), ["OLDEST"]);
        assert!(labels(KafkaBox::Filter, "sel", true).is_empty());
        for sql in ["SEL", "WHERE", "coalesce"] {
            assert!(labels(KafkaBox::Console, sql, true).is_empty(), "{sql}");
        }
    }
}
