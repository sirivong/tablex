//! Opening a saved tablex connection without a window: the logic the GPUI app and the standalone
//! `tablex-mcp` binary share, so a second front end cannot fork security-critical code.
//!
//! | module | what |
//! |---|---|
//! | [`app_channel`] | the local socket from `tablex-mcp` to the running app: open a table, show a query, reload connections |
//! | [`platform`] | where tablex keeps its files; the OS credential store's name |
//! | [`records`] | the saved connection model, kinds, URI helpers, export / duplicate redaction |
//! | [`preset`] | connection presets: a database that speaks a driver's protocol (TiDB, CockroachDB, ...), its defaults and quirks |
//! | [`dashboard`] | user dashboards: one TOML file each, in a project folder or the app's data folder |
//! | [`project`] | a team project: a folder of connection files without secrets and saved queries, kept in Git |
//! | `project_agent` | the connections of the open projects as the agent tools see them (listed, trust gate, no secret) |
//! | [`new_connection`] | the record of a connection made from plain values (`tablex-mcp`'s `add_connection`) |
//! | [`credentials`] | the secret store trait, the OS store (legacy items) and [`credentials::default_store`] |
//! | [`key_home`] | where the master key lives: the OS store, or on Linux a private file, or nowhere |
//! | [`vault`] | the master password vault file: the secrets table's key, locked by a password (Argon2id, AES-GCM) |
//! | [`secret_store`] | the encrypted secrets table of the app database and its one master key in the OS store |
//! | [`session_passwords`] | the passwords typed for connections that save none, in memory for this run |
//! | [`tool_endpoint`] | the parts of a connection's URI a native client tool (`pg_dump`, `mysqldump`) connects with |
//! | [`tunnel`] | the SSH tunnel plan (URI rewrite), settings, secrets and the `engine-net` seam |
//! | [`drivers`] | driver store, manifest trust keys and policy, verified loading |
//! | [`profile`] | connection types, per-connection overrides, effective values, agent access |
//! | [`connect`] | [`connect::Connector`]: a saved connection id to a live driver session |
//!
//! No GPUI, no dialogs: every question to the user is a callback ([`connect::TunnelPrompts`]).

// `ConnectFailure` carries the details of a host-key problem (algorithms, fingerprints, locations);
// it is the cold path of a connect, moved here unchanged from the app, where boxing it would only
// add noise to every `match`.
#![allow(clippy::result_large_err)]

pub mod agent_settings;
pub mod app_channel;
pub mod connect;
pub mod credentials;
pub mod dashboard;
pub mod drivers;
pub mod key_home;
pub mod new_connection;
pub mod platform;
pub mod preset;
pub mod profile;
pub mod project;
pub(crate) mod project_agent;
pub mod records;
pub mod secret_store;
pub mod session_passwords;
pub mod sidebar_groups;
pub mod tool_endpoint;
pub mod tunnel;
pub mod vault;
