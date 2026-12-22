//! Kafka commands for the agent tools: what a command of the Kafka language does to the cluster
//! (`engine_driver_kit::kafka`). The driver parses the same text and refuses what it does not
//! read, so this only has to be as strict.

use crate::classify::{Classified, StatementClass};
use engine_driver_kit::kafka::{self, Class, Command};

/// The class of the one command in `text`. A text that is no command is judged a write that
/// needs approval (the driver refuses it with the reason).
pub fn classify(text: &str) -> Classified {
    let mut classified = Classified {
        statements: usize::from(!text.trim().is_empty()),
        class: StatementClass::Write,
        danger: None,
        schema: true,
        driver_confirms: false,
        verb: text.split_whitespace().next().unwrap_or_default().to_ascii_uppercase(),
        session_state: false,
        session_statement: None,
        unsupported_clause: None,
        blocked_function: None,
    };
    let Ok(command) = kafka::parse(text) else { return classified };
    classified.verb = command.verb().to_owned();
    match command.class() {
        Class::Read => {
            classified.class = StatementClass::Read;
            classified.schema = false;
        }
        Class::Write => {
            // A message is data; topics and their configs are the structure of the cluster.
            classified.schema = !matches!(command, Command::Produce(_));
        }
        Class::Dangerous(reason) => {
            classified.danger = Some(reason.to_owned());
            // Moving the offsets of a group changes what consumers read, not the structure.
            classified.schema = !matches!(command, Command::ResetOffsets { .. });
        }
    }
    classified
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_writes_and_what_cannot_be_taken_back() {
        let read = classify("CONSUME orders FROM OLDEST FILTER 'x'");
        assert_eq!((read.class, read.danger.as_deref(), read.schema, read.statements), (StatementClass::Read, None, false, 1));
        assert_eq!(read.verb, "CONSUME");
        let produce = classify("PRODUCE orders VALUE 'v'");
        assert_eq!((produce.class, produce.danger.as_deref(), produce.schema), (StatementClass::Write, None, false));
        let create = classify("CREATE TOPIC t");
        assert_eq!((create.class, create.danger.as_deref(), create.schema), (StatementClass::Write, None, true));
        // More partitions and a changed config cannot be undone (and a retention change can delete data): they ask at the default level.
        for text in ["ALTER TOPIC t ADD PARTITIONS TO 4", "ALTER TOPIC t SET CONFIG 'retention.ms'='1'", "alter topic t reset config 'retention.ms'"] {
            let altered = classify(text);
            assert_eq!((altered.class, altered.schema), (StatementClass::Write, true), "{text}");
            assert!(altered.danger.is_some(), "{text}");
            assert_eq!(altered.verb, "ALTER TOPIC");
        }
        for text in ["DELETE TOPIC t", "delete group g", "RESET GROUP g TOPIC t TO EARLIEST"] {
            let danger = classify(text);
            assert_eq!(danger.class, StatementClass::Write, "{text}");
            assert!(danger.danger.is_some(), "{text}");
        }
        assert!(!classify("RESET GROUP g TOPIC t TO EARLIEST").schema);
        assert!(classify("DELETE TOPIC t").schema);
        for text in ["SHOW TOPICS", "show groups", "DESCRIBE GROUP g", "LAG g", "SHOW CONFIGS BROKER 1"] {
            assert_eq!(classify(text).class, StatementClass::Read, "{text}");
        }
    }

    #[test]
    fn text_that_is_no_command_is_a_write_and_two_commands_are_one_unreadable_text() {
        for text in ["DROP TOPIC t", "SHOW TOPICS; DELETE TOPIC t", "SELECT 1", "CONSUME"] {
            let classified = classify(text);
            assert_eq!(classified.class, StatementClass::Write, "{text}");
            assert!(classified.schema, "{text}");
        }
        assert_eq!(classify("   ").statements, 0);
    }
}
