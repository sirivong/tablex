//! Why a step of the wizard cannot go on or a transfer cannot start, in the words the user reads.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum Problem {
    /// The connection was deleted while the wizard was open.
    ConnectionGone,
    NotSql,
    /// Cassandra and ScyllaDB: a SQL connection, but its dialect has none of what a transfer reads and writes with.
    NotCql,
    InMemorySqlite,
    NotOpen,
    CannotPage,
    NoTargetConnection,
    NoTargetNamespace,
    NoFolder,
    NoFileName,
    BatchNotNumber,
    BatchOutOfRange { max: usize },
    /// The `CREATE TABLE` of a table was found wrong.
    CreateRefused { table: String, reason: String },
    /// The words of the gate of a connection (read-only, asks for a confirmation) or of the session that could not be opened.
    Refused(String),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConnectionGone => f.write_str(&t!("data_transfer.this_connection_no_longer_exists")),
            Self::NotSql => f.write_str(&t!("data_transfer.data_can_be_transferred_out_of_the")),
            Self::NotCql => f.write_str(&t!("data_transfer.cql_cannot_be_transferred")),
            Self::InMemorySqlite => f.write_str(&t!("data_transfer.transferring_is_off_for_an_in_memory")),
            Self::NotOpen => f.write_str(&t!("data_transfer.the_connection_is_not_open")),
            Self::CannotPage => f.write_str(&t!("data_transfer.this_driver_cannot_page_the_result_of_a")),
            Self::NoTargetConnection => f.write_str(&t!("data_transfer.choose_a_sql_connection_to_write_to")),
            Self::NoTargetNamespace => f.write_str(&t!("data_transfer.choose_the_database_or_schema_the")),
            Self::NoFolder => f.write_str(&t!("data_transfer.choose_the_folder_the_files_are_written")),
            Self::NoFileName => f.write_str(&t!("data_transfer.name_the_file")),
            Self::BatchNotNumber => f.write_str(&t!("data_transfer.the_batch_size_must_be_a_number")),
            Self::BatchOutOfRange { max } => write!(f, "The batch size must be between 1 and {max}"),
            Self::CreateRefused { table, reason } => write!(f, "{table}: {reason}"),
            Self::Refused(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Problem {}
