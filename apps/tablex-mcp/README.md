# tablex-mcp

The tablex MCP server: an AI agent (Claude Code, Cursor, any MCP client) uses the database connections you saved in tablex, under tablex's rules. Access is **off by default**; you turn it on for all connections in tablex > Settings > AI > Default agent access, or per connection (connection > Overrides > Agent access). A statement that changes data needs access **Read and write** and is put to you, in your client (or in the tablex app when your client cannot ask), and runs only when you accept. Each change is asked about on its own; a client set to auto-approve can answer without you seeing it, so only use clients you trust. A production connection is never changed through MCP.

It speaks MCP over **stdio** (the client starts it) or, with `--http`, over **Streamable HTTP**.

## Install

- **Driver Manager** (recommended): tablex > Driver Manager > Tools > tablex-mcp. On macOS run `tablex-mcp --authorize-keychain` once so it can read saved passwords.
- **npm**: `npx -y @tablex/mcp-server` runs the same signed binary. See [npm](#npm).

`tablex-mcp --print-config` prints a ready-to-paste stdio client configuration for the copy you are running.

## stdio (default)

```json
{ "mcpServers": { "tablex": { "command": "/path/to/tablex-mcp", "args": [] } } }
```

## HTTP

```sh
tablex-mcp --http                    # http://127.0.0.1:7717/mcp
tablex-mcp --http 9000               # another port, still loopback
tablex-mcp --http 127.0.0.1:0        # any free port; the address is printed on stderr
tablex-mcp --http 0.0.0.0:7717 --allow-remote   # reachable from other machines: read the notes below
tablex-mcp --print-token             # show the bearer token
```

The server runs until it is stopped (Ctrl-C or SIGTERM); stdout stays empty and everything it says goes to stderr. It keeps stdio as the default: without `--http` nothing listens on a socket.

### The token

Every request must carry `Authorization: Bearer <token>`. The token is, in this order:

1. the environment variable `TABLEX_MCP_TOKEN` (at least 16 printable characters, no spaces), or
2. the file `mcp-http-token` in the tablex data directory (macOS `~/Library/Application Support/tablex/`, Linux `~/.local/share/tablex/`, Windows `%APPDATA%\tablex\`), created on first use with 64 random hex characters and mode `0600` (on Windows it takes the permissions of your profile folder). A file readable by other users is refused, not used (Unix).

The token is never written to a log: the start-up message says where it comes from. `tablex-mcp --print-token` prints it to stdout on request. To change it, delete the file (a new one is made on the next start) or set `TABLEX_MCP_TOKEN`.

### Client configuration

Replace the token with yours (`tablex-mcp --print-token`). Clients differ; check yours for the exact keys.

Claude Code:

```sh
claude mcp add --transport http tablex http://127.0.0.1:7717/mcp \
  --header "Authorization: Bearer $(tablex-mcp --print-token)"
```

Cursor (`~/.cursor/mcp.json`), with the token in your environment as `TABLEX_MCP_TOKEN`:

```json
{
  "mcpServers": {
    "tablex": {
      "url": "http://127.0.0.1:7717/mcp",
      "headers": { "Authorization": "Bearer ${env:TABLEX_MCP_TOKEN}" }
    }
  }
}
```

VS Code (`.vscode/mcp.json`):

```json
{
  "servers": {
    "tablex": {
      "type": "http",
      "url": "http://127.0.0.1:7717/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

A client that only speaks stdio can still use the HTTP server through a bridge that adds the header; or just use stdio.

### Security notes

- **Loopback only by default.** `--http` listens on `127.0.0.1`. An address other machines can reach (`0.0.0.0`, `::`, a LAN address) is refused unless you add `--allow-remote`, and then a warning is printed. The connection is plain HTTP: over a network the token and every query and result are readable by anyone on the path. Put TLS in front (a reverse proxy) or use an SSH tunnel (`ssh -L 7717:127.0.0.1:7717 host`) and keep the server on loopback.
- **The token is the access.** Anyone who has it can use every connection an agent may use, with the same approvals asked of whoever answers the questions. The token is compared in constant time; a missing, malformed or wrong one gets a bare `401` with no body, before the path, method or body is looked at. There is no per-client identity and no rate limit: do not expose the port to people you do not trust.
- **One tool layer, one client per session.** Two HTTP sessions use the same saved connections and the same shared database session, but each is a client of its own for transactions and pinned sessions: the `tx-` or `ses-` id one session got cannot be used, committed, rolled back or closed from another session (it answers as an id that does not exist). When a session ends (`DELETE`, or its idle timeout) its transactions are rolled back and its pinned sessions closed. At most 4 transactions and 4 pinned sessions per session, and 16 of both in all. A request that is not part of a session (a client of the newest protocol revision, served one request at a time) cannot `begin_transaction` or `open_session` with `pinned`: nothing could name what it opens later; it gets a clear refusal.
- **DNS rebinding.** After the token, `Host` must be `localhost`, `127.0.0.1` or `[::1]` (any port), or the address listened on, and a request that has an `Origin` (a browser) must come from a loopback page; anything else is `403`. On `0.0.0.0` or `::` this machine's own addresses and names are not accepted either (the server prints a note at start): with `--allow-remote` add every name or address clients use in `TABLEX_MCP_ALLOWED_HOSTS` (comma separated, `name` or `name:port`) and any page origin in `TABLEX_MCP_ALLOWED_ORIGINS` (`https://host:port`, `:*` for any port).
- **Limits.** A request body is at most 8 MiB (`413`), and must arrive within 30 s (`408`); at most 16 sessions (`503` to a new one) and 64 connections; a connection that does not send its headers in 10 s is dropped; a session nobody used for 30 minutes is closed (its client gets `404` and starts a new one). The tool limits (statement size, rows, 16 concurrent calls in all) are the same as over stdio.
- **Changing the settings for the user.** `get_agent_settings` reads the global level, where questions go, the wait limit, each connection type's and folder's level and each connection's effective level with the layer it comes from (`source`: connection, folder, type or global), its agent access and its production databases (no address, no secret). `update_agent_settings` changes them in one call (`global`: `level`, `ask_in`, `approval_wait_minutes`; `connection_types`, `folders` and `connections` by id or name: `level`, `agent_access`, `production_databases`), checked as the controls of the app are (no `never` for everything or on a Production type or connection). **The app owns the settings files: this server never writes them.** The change goes to the running app on its channel, and the app works out for itself what changes. What only makes tablex ask more or allow less is applied at once. What asks less, allows more, removes a production database, sets `ask_in` to the client only or lengthens the wait is shown in the tablex app as a before → after list and applied only when the user clicks Approve, **never through MCP elicitation, whatever "Ask for agent approvals in" says** (a client can answer its own questions); a mixed call counts as loosening, and one call is one question. An app that is not running, a decline, or no answer within the longest wait for an approval refuses the call and changes nothing. Every call is in the audit log with how it was decided. The prompt `setup_agent_access` (`prompts/list`, `prompts/get`; Claude Code lists it as a slash command) walks an agent through it with an optional `goal`; it is offered only while both tools are on the user's tool list.
- **Approvals.** Which changes on a connection with Read and write access are put to the user is their "Ask before agent changes" level for that connection, reported by `list_connections` as `approval`: `every` (all changes), `schema_and_dangerous` (`CREATE`, `ALTER`, an index or a collection, and dangerous ones), `dangerous` (the default: a `DROP`, `TRUNCATE`, a `DELETE` or `UPDATE` without a filter, a routine or trigger that holds one, an event) or `never` (nothing is asked; a dangerous change still needs `dangerous=true`, and `read_write` access is still needed). The level is the connection's own, else its sidebar folder's, its connection type's, then Settings → AI; it is read for each call, so a change applies at once, and a Production connection is never `never`. A commit of a transaction is asked about when a change in it was, and always at `every`. Every change that runs without a question is audited as `auto (<level>)`. The databases the user marked as production on a connection (`production_databases`) are refused like a Production connection, at every level: the target is the call's database, the one a `USE` switched to or the connection's own, any database a qualified name, `CREATE`/`DROP DATABASE` or a MongoDB `$out`/`$merge`/`$lookup` names, and a target that cannot be told counts as production while the list is not empty. Calling an existing routine, or creating a trigger on an existing function, is a plain change: what it does inside is not checked. A question is put to the user with MCP elicitation, to the client of the session that made the call and no other (two sessions asked at once get their own questions). A client that does not declare the elicitation capability, including a client of the newest protocol revision that works without a session, gets the question in the tablex app instead (a dialog, when the app is running), exactly as over stdio; if the app is not running either, the write is refused with a message that says what to do, and nothing is run unasked. Settings → AI → "Ask for agent approvals in" says where a question goes: the MCP client, else the tablex app (the default); only the tablex app, where the client is never asked (a client can answer for you without showing the question) and every question, `add_connection`, `duplicate_connection`, `remove_connection` and `update_connection` included, goes to the app and is refused when the app is not running; or only the MCP client, where the app never shows a card and a client that cannot ask gets the change refused, nothing run. A question of a change that nobody answers is withdrawn after Settings → AI → "Longest wait for an approval" (10 minutes by default; 5, 15, 30 or no limit): the dialog goes away, nothing runs (a commit leaves its transaction open, and the idle rollback applies as usual) and the agent is told to ask you and send it again. A withdrawn question, like one withdrawn because its session closed, does not count toward the three declines after which changes to a connection are off.
- **Audit.** Every audit line (`audit.jsonl`) records `transport` (`stdio` or `http`) and `client`, the name the client gave itself at the handshake (a hint the client says, not a verified identity).

### Building without HTTP

The HTTP transport is the Cargo feature `http`, on by default: it adds about 1.4 MB (12%) to the stripped Linux x86_64 binary. `cargo build --profile dist -p tablex-mcp --no-default-features` builds the stdio-only server; it answers `--http` and `--print-token` with an error.

## What an agent may do on a connection

| Where | Key | Meaning |
|---|---|---|
| connection, Overrides | `agent.access` | `off`, `schema`, `read` or `read_write` (the Agent access control) |
| `settings.json` | `ai.agent_access` | the default for connections that are not of a production type and set nothing themselves; up to `read_write`, which is Read and write (each change is still put to you) |
| connection, Overrides | `agent.changes` | the connection's own "Ask before agent changes" level: `every`, `schema_and_dangerous`, `dangerous` or `never`; absent is Default. `never` is not offered, and does not apply, on a Production connection |
| connection, Overrides | `agent.production_databases` | database names separated by commas: an agent's change aimed at one is refused as on a Production connection |
| connection type (`connection_types[].agent_changes`), sidebar folder (`groups[].agent_changes` in `sidebar-preferences.json`) | `agent_changes` | the same levels for the connections of a type or in a folder (a folder's `never` does not apply to a Production connection); precedence: connection, folder (nearest first), type, global |
| `settings.json` | `ai.agent_changes` | the global level: `every`, `schema_and_dangerous` or `dangerous` (the default; no `never` here). A file without it reads `ai.ask_every_change: true` as `every` and `false` as `dangerous`; a value nobody knows is `every`. The app keeps writing `ai.ask_every_change` (`true` for `every`) so that an older `tablex-mcp` still asks about everything the user wants asked about everywhere; it knows no other level and asks at least as often |
| `settings.json` | `ai.approvals_in` | where a question goes: `client_then_app` (the default), `app_only` or `client_only`; a value nobody knows is `app_only`. A file without it reads `ai.approve_in_app_only: true` as `app_only`; the app keeps writing that key (`true` for `app_only`). An older `tablex-mcp` knows no `client_only` and would still put a card in the app |
| `settings.json` | `ai.mcp_writes` | deprecated: tablex no longer has this switch and keeps writing `true` for older `tablex-mcp` versions. This version honours it only in a file written by an older tablex (`schema_version` below 7), where `false` still blocks changes |

## Limits that need no screen of their own

These are read from the files tablex already keeps. The app does not have controls for them yet:
edit `settings.json` (the app keeps these two keys as they are when it saves its own settings).

### Only some tools: `ai.mcp_tools` in `settings.json`

```json
{ "schema_version": 4, "ai": { "mcp_tools": ["list_connections", "open_session", "list_tables", "describe_table", "execute_query"] } }
```

* Absent, or `null`: every tool is offered.
* A list of tool names: only those are offered in `tools/list` and run. Any other call is refused
  with `agent.access_denied`, whatever the connection's access. Resources follow the tool they
  stand for (`tablex://connections` is `list_connections`, a schema is `get_schema_context`, a
  table list is `list_tables`, a database list is `list_namespaces`, one table is `describe_table`).
* An empty list allows no tool. A value that is not a list of strings allows no tool either: a typo
  narrows the agent, it never widens it.

### Only some databases of a connection

Either on the connection (its `overrides_json`, the same place as `agent.access`):

```json
{ "agent.access": "read", "agent.databases": "shop,reports" }
```

or in `settings.json`, by connection id or name (any case), for a person who edits one file:

```json
{ "ai": { "mcp_databases": { "Orders DB": ["shop", "reports"], "7b1d3f0e-3a55-4d8e-9a54-0c6f2f4e9a11": ["analytics"] } } }
```

The connection's own `agent.databases` wins when both are set. Absent: every database. A value
that is not a list of names (or not text, in the override) allows no database.

With a limit set, every tool that works inside a database must name one in `database`, and it must
be on the list; `list_namespaces` shows only those; `USE` in a pinned session may only name one.
This is a limit on what the *agent is allowed to name*. MySQL, MariaDB and ClickHouse can also
reach another database by qualifying a table (`other.table`) inside a statement: the database
user's own grants are what stop that, so give the connection a user that can only see them.

### Notes and folders in `list_connections`

`connection.notes` in the connection's overrides is a note the agent is shown with the connection
(at most 1000 characters). The folders come from the sidebar. The endpoint (`host:port/database`,
never a user, password or file path) is read from the saved address.

## Which tools work on which database

Every connection kind tablex has is served by the tools. A new kind added to the app fails a test
until it is mapped (or listed with the reason it is not).

|  | PostgreSQL | MySQL, MariaDB | SQLite | DuckDB | ClickHouse | SQL Server | Oracle | Db2 | Firebird | Trino | Cassandra, ScyllaDB | Elasticsearch, OpenSearch | MongoDB | Redis | DynamoDB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| list namespaces, tables, describe, routines | yes | yes | yes | yes | yes | yes | yes | yes | yes (no schemas) | yes (catalogs are the databases) | yes (keyspaces are the databases, no schemas) | yes (the cluster is the one database, indices and data streams are tables, aliases are views, no schemas) | collections | key scan | yes (the region is the one database, no schemas; no routines) |
| `execute_query` read (runs read-only) | yes | yes | yes | yes (file access off) | yes | yes (text with a writing word is refused) | yes (`SET TRANSACTION READ ONLY`) | yes (unit of work rolled back) | yes (runs in a read-only transaction) | judged by the classifier and the denylist only: the driver has no read-only run, and the result says `read_only_enforced: false` | yes (runs read-only: the driver refuses anything but `SELECT`, `DESCRIBE` and `USE`; `LIST ROLES`, `LIST USERS` and `LIST PERMISSIONS` are reads too, run as they are and reported with `read_only_enforced: false`) | yes (SQL runs read-only; a console request such as `GET idx/_search {...}` is a read only when it is one of the known read APIs, anything else is a change) | shell reads | `execute_redis_command` | yes (runs read-only: `SELECT`, `SHOW TABLES`, `DESCRIBE`) |
| `execute_query` change, approved by the user | yes | yes | yes | yes | yes | yes | yes | yes | yes | yes (the connector may refuse it) | yes (a `DELETE` is always a dangerous change: the agent cannot tell a row from a partition) | yes (a document change; deleting an index, alias, data stream or template, `_delete_by_query`, `_reindex`, `_cluster/settings`, `_security`, a snapshot restore, a `_bulk` with deletes and a write to a dot index are dangerous changes) | `mongo_*` | yes | yes (`DELETE` and `DROP TABLE` are dangerous) |
| `begin_transaction` | yes | yes | yes | yes | no (no transactions) | yes (`BEGIN TRANSACTION`) | yes (`SET TRANSACTION READ WRITE`; DDL is refused inside: it commits) | yes | yes (`SET TRANSACTION`) | no (a transaction depends on the connector) | no (CQL has none: a `BEGIN BATCH` is one change, not atomic across partitions) | no (a request is one call; a `_bulk` is validated, not atomic) | no | no | no (no interactive transaction) |
| `explain_query` | yes | yes | yes | yes | yes | no (plans need `SET SHOWPLAN`) | yes, needs `read_write` and approval (the plan goes to `PLAN_TABLE`) | no (explain tables) | no (the plan is a driver call no tool makes yet) | yes | no (CQL has no plan) | no (`_sql/translate` shows the Query DSL, not a plan) | no | no | no (DynamoDB has no plan: a result says how it was read) |
| `lock_timeout_secs` | yes | yes | no | no | no | no | no | no | no | no | no | no | no | no | no |

On Trino a read is only as safe as the classifier and the allowlist: a table function other than the read-only built-ins
(`exclude_columns`, `sequence`, `table_changes`) is refused at every access level (`TABLE(catalog.system.query(...))`, `raw_query`,
`procedure`, `unload`... hand a text or a job to the source behind a catalog), every `CALL`, `GRANT`, `REVOKE`, `CREATE ROLE` and
`CREATE CATALOG` is a dangerous change, and `USE`, `SET SESSION`, `PREPARE`, `EXECUTE` and `EXECUTE IMMEDIATE` are session
statements the tools refuse. Give the connection a Trino user whose access control allows only reads.

On Cassandra and ScyllaDB the driver advertises a read-only run, but only its own classifier enforces it, so the agent judges every text
first. A `SELECT` (also `SELECT JSON`), `DESCRIBE` and `LIST ROLES`, `LIST USERS` and `LIST PERMISSIONS` are reads; `INSERT`, `UPDATE` and a
`BEGIN BATCH ... APPLY BATCH` (one change, written one statement at a time and not atomic) are changes the user approves; `DROP`, `TRUNCATE`,
`ALTER ... DROP`, `GRANT`, `REVOKE`, `CREATE ROLE`, `CREATE FUNCTION` and `CREATE AGGREGATE` (server-side code) and every `DELETE` are
dangerous changes; `USE` is a session statement the tools refuse (name the keyspace in `database`). The tools find no process list, no
statistics and no dependencies there, and `list_processes` says why.

On Elasticsearch and OpenSearch (one driver, `elasticsearch://` or `opensearch://`) `execute_query` takes read-only SQL (one statement) or one console request, `GET idx/_search {...}`. A request is a read only when its path is one of the
known read APIs (`_search`, `_count`, `_msearch`, `_mget`, `_field_caps`, `_analyze`, `_validate/query`, `_explain`, `_termvectors`, `_cat/*`, the health, stats, state and settings of the cluster, `_nodes`, `_tasks`, `_mapping`, `_settings`,
aliases, `_resolve/index`, data streams, templates, and the `GET` or `HEAD` of an index, `_doc` and `_source`); a `_search` with `scroll` and everything else is a change the user approves. Dangerous changes: `DELETE` of an index, alias, data stream
or template, `_delete_by_query`, `_update_by_query` without a narrow query (none, `*` or `match_all`) or with a script, `_close`, `_shrink`, `_split`, `_clone`, `_reindex`, `_rollover`, `_cluster/settings`, `_security` and `_snapshot` restores, a `_bulk` with a delete or one that cannot be read (a blank line in it counts), and
any write to a dot index. A write is plain only when its path is one of a short list (a document, `_update`, `_bulk`, `_update_by_query`, a mapping or settings, an alias, a template, `PUT idx`) **and** every query parameter is one that cannot change its target or its effect (`refresh`, `routing`, `timeout`, `pretty` and the like; `q` and `conflicts` for `_update_by_query`). Any other parameter (`index`, `pipeline`, `source`, ...), a repeated one, a 7.x typed path such as `idx/type/_doc`, an id that starts with `_` and a `/` in an index or API segment (an encoded `/` in a document id is fine) make it dangerous, and its target unknown. So is any write to many indices at once (a pattern, `_all`, an empty element of a list such as `,`, in the path or in a `_bulk` action), any write to `_ingest/pipeline`, and any body that sets `pipeline`, `default_pipeline` or `final_pipeline` (but `_none`) in a request, in the settings of an index or template, or in the metadata of a `_bulk` action: a pipeline can send documents to any index, and the agent does not read processors. An alias body must hold only scalars outside `filter` (a nested `index` would replace the path's), and an `_aliases` `remove` is dangerous when it has a wildcard or when the same request does not add that alias again (a swap is plain). An `_update_by_query` is plain only with a query that narrows (a term, terms, ids, a range with a bound, or a match, none of them on `_index`; or a `bool` whose `must` or `filter` holds one; or a `q` without a wildcard, a negation or `NOT` as a word), and no script; a script in an `_update`, in a `_bulk` update or in `_update_by_query` is dangerous, as it can delete the document. A change counts as aimed at a production database by every place that can name an index: the path (an empty element of a list too), the metadata of `_bulk` actions, the alias and index of an alias body, the `aliases` of an index body and of the body of a `_rollover`, `_clone`, `_shrink` or `_split`, the patterns and aliases of a template, `_reindex`, alias actions, data streams, the new index of `_clone`, `_shrink`, `_split` and `_rollover`, and the `indices` of a restore. **A target that cannot be told counts as production while the list is not empty**: a pattern, date math, `_all`, an empty list element, a parameter, pipeline or script that can send a write to another index, a body that cannot be read, a restore without a list, with an empty one or with a rename, an SQL write, and any write whose path is not one of those (`_cluster/reroute`, `_data_stream/_modify`, `_snapshot/.../_mount`, `_transform`, `_plugins/_sql`, `_sql` and the like); only a short list of cluster-only APIs (`_cluster/settings`, `_nodes`, `_tasks`, `_license`, `_security`, `_shutdown`, `_scripts`, `_snapshot` other than a restore) names no index. **An alias is not followed**, and neither are the backing indices of a data stream (`.ds-*`): a write through an alias that points at a listed index, or into a listed data stream's backing index, is not recognised as aimed at it, so list the alias too, or leave the writes of that cluster to the user. A `_component_template` that holds no aliases counts as naming no index, though an index template that uses it may apply it to a listed index. `execute_batch` takes no Elasticsearch or OpenSearch connection (one request per call), and there is no transaction, process
list or statistics tool: `GET _tasks`, `GET _cluster/stats` and `GET _nodes/stats` are reads of `execute_query`.

On Kafka (`kafka://`) `execute_query` takes one command of the connection's own language, not SQL: `SHOW TOPICS`, `SHOW GROUPS`, `SHOW BROKERS`, `SHOW CLUSTER`,
`SHOW CONFIGS TOPIC <name>` or `BROKER <id>`, `DESCRIBE TOPIC <name>` (partitions, leaders, replicas, watermarks), `DESCRIBE GROUP <id>` (members and their assignment), `LAG <group>`,
and `CONSUME <topic> [PARTITION n] [FROM NEWEST | OLDEST | OFFSET n | TIMESTAMP t] [FILTER 'text']`, which browses messages straight from the brokers (newest first by default, JSON
values as text) and never joins a consumer group or commits an offset. Those are reads and run read-only. `PRODUCE <topic> [PARTITION n] [KEY 'k'] [VALUE 'v'] [HEADER 'n' = 'v']`,
`CREATE TOPIC` are changes the user approves; `ALTER TOPIC ... ADD PARTITIONS TO n | SET CONFIG | RESET CONFIG` (partitions are never removed again, and a retention or compaction config decides what the brokers delete), `DELETE TOPIC`, `DELETE GROUP` and `RESET GROUP <id> TOPIC <t> TO EARLIEST | LATEST |
OFFSET n | TIMESTAMP t` (it moves what a group's consumers read; only while the group has no member) are dangerous changes. A text that is not one command is judged a change that needs approval and
the driver refuses it. The brokers hold no database named in a command, so a production-database list never matches a Kafka change. The tools find no process list, no statistics and no
dependencies there, `explain_query` and `execute_batch` are refused, and there is no transaction.

On NATS (`nats://`, core NATS and JetStream) the SQL tools do not apply: `nats_read` reads and `nats_write` changes. `nats_read` needs access `read`
and has the kinds `info` (the server, its version, the usage and limits of JetStream), `streams`, `buckets`, `stores`, `stream_info`,
`consumers`, `messages` (the newest page, or from the first, a sequence or a time; a subject filter with wildcards; browsing reads through an
ephemeral consumer that is deleted again, and a work-queue or interest stream message by message with no consumer at all, so nothing is
consumed and nothing is left behind), `keys` (`after_seq`, the last row's revision, asks for the next page), `key`, `key_history` and
`objects`. `nats_write` needs `read_write`; a field a kind does not use is refused. Whether a change is asked about first depends on the
connection's approval level (by default only dangerous ones are), and the question shows the exact change: `publish`, `kv_put`,
`stream_create`, `consumer_create`, `kv_create_bucket` and `object_create_store` are plain changes; `kv_delete`, `kv_purge`,
`stream_purge`, `stream_delete_message`, `stream_update`, `stream_delete`, `consumer_delete`, `kv_delete_bucket`, `object_delete`,
`object_delete_store`, a `stream_create` with `mirror`, `sources` or `republish` and a `consumer_create` with `deliver_subject` need
`dangerous: true`, are dangerous changes, and are never run on a production connection. File uploads and downloads of an object store are not
offered (they would read or write files of the machine the agent runs on). `list_processes` and `server_stats` say why they do not apply
(the monitoring endpoint is HTTP, not the protocol); `get_ddl`, `object_dependencies` and `generate_code` are for SQL connections.

On DynamoDB (`dynamodb://`) `execute_query` takes one PartiQL `SELECT`, `INSERT`, `UPDATE` or `DELETE`, or `SHOW TABLES`,
`DESCRIBE <table>` or `DROP TABLE <table>`, read by the same parser as the driver: only `SELECT`, `SHOW TABLES` and `DESCRIBE`
are reads, `DELETE` and `DROP TABLE` are dangerous changes, and anything else (`EXISTS`, several statements, DDL) is refused before
anybody is asked. A result with more rows has `next_token`: send it back as `next_token` with the same statement. `read` says
whether the rows came from a query or a scan, how many items were read and whether the read stopped early, and `notes` says it
in words. An attribute an item does not have is `MISSING`, not `NULL`, and a `DELETE` has no `affected_rows` (DynamoDB does not say
whether there was an item; with `RETURNING` it is the number of items returned). A write that times out or is cancelled says
its outcome is unknown: read the item before sending it again.

DynamoDB declares the key attributes of a table and of its indexes only, and the others can be told only by reading items.
Below access `read` no tool reads one. With `read`: `execute_query` reads what it asks for; `describe_table` and
`generate_code` sample up to 100 items of the table (columns marked `sampled`); `get_schema_context` samples only tables
named in `tables`, the first 10; `search_schema` and `get_ddl` never do, so a search matches table names, keys and index
attributes. A connection's one database is its region (name it in `agent.production_databases` to close writes).
`execute_batch` runs statements one by one; there is no transaction, `explain_query`, routine, dependency, process list or
statistics tool, and each refusal says what to use instead. A page of items is also bounded in bytes (four times the result
limit), and `update_connection` takes a DynamoDB connection by `connection_id` only. `add_connection` takes `dynamodb://ACCESS_KEY_ID@region` with the
secret access key as `password`; an AWS profile, another endpoint and temporary keys are set up in the app.

On SQL Server, Oracle, Db2 and Firebird what reaches beyond the tables is refused at every access level
(`OPENROWSET`, `OPENQUERY`, `UTL_*`, `DBMS_*` except a few that only compute, `name@link`,
`BFILENAME`, `NEXT VALUE FOR` / `NEXTVAL`, `ADMIN_CMD`, Firebird's `GEN_ID` and `RDB$SET_CONTEXT`, Oracle's `q'..'` quoting) and what
administers the server, its files, its accounts or its security (`BACKUP`, `ALTER SYSTEM`,
`GRANT`, `xp_cmdshell`, `CALL SYSPROC.*`, Firebird's `CREATE USER`, `EXECUTE STATEMENT` and anything
`EXTERNAL`, ...) is a dangerous change: put to the user every time,
and never on a production connection. On Firebird `EXECUTE BLOCK`, `EXECUTE PROCEDURE` and `SET`
change or hide what runs, so the tools refuse them like other session statements; a read is a
`SELECT` (a selectable procedure included), run in a read-only transaction.

## Rotated credentials: `update_connection`

`update_connection` changes the saved user name and/or password of one connection (`connection_id`), or of every saved connection to a server
(`host`, narrowed by `port` and `kind`). Nothing else can be changed: not the address, type, access or options. It is offered with
`add_connection`, `duplicate_connection` and `remove_connection`, and like them it is put to you every time: the question lists each
connection that would change (with its old and new user name, and whether it is a production one) and never shows the password. The password
goes to the credential store only, and is not saved while "Don't save passwords" is on. A connection that does not save its password never gets
one saved (its user name can still be changed). `host` selects direct connections only: one that goes through an SSH tunnel or a proxy is
listed as `skipped` and is changed by `connection_id`, and the question shows the gateway and where it connects to. So is a direct PostgreSQL connection whose address the driver refuses. When a connection is added,
edited or removed while the question is open, nothing is changed. SQLite and DuckDB files and connections that sign in another way (a token,
an NKey, a certificate, an API key) are refused, or listed as `skipped` when selected by `host`; of a connection with agent access `off` the
agent is told only that it was not changed, and a `host` that only such connections go to answers as one nothing goes to (name them by
`connection_id`). One call changes at most 40 connections, and a question too long to be reviewed is refused.

## Statement timeout: `timeout_secs`

A statement is cancelled after the connection's query timeout (Settings, or the connection's own), or after 30 seconds when the user set
none. `execute_query`, `execute_batch` (per statement) and `explain_query` take `timeout_secs` (1 to 600). Without a timeout of the user's
own a call may raise it up to 600; with one, a call may only ask for less. `lock_timeout_secs` has to be smaller than the value in force.
A timeout the database server sets for itself still applies, and on Cassandra and ScyllaDB so does the driver's `request_timeout` (30
seconds unless the connection's address says otherwise). On Kafka `request_timeout` bounds each request to a broker, not the whole command.

## Finding tables: `search_schema`

`search_schema` finds tables and columns by keyword, for an agent that does not know the schema: a case-insensitive substring of table names,
table comments, column names and column comments (`%`, `_` and quotes are plain characters). It needs `schema_only`, keeps to the databases
agents may use, and searches every schema of the database unless `schema` names one; `tables` narrows it and `limit` is 30 (at most 100).
When not everything was searched or shown, `complete` is false and `notes` says why.

PostgreSQL, MySQL, MariaDB, SQLite, DuckDB, ClickHouse, SQL Server and Oracle are answered by one read of the catalog; the others
(and any of these whose catalog read fails) by listing and describing the tables, at most 250 of them. MongoDB matches collection names, and
with `read` the field names of a sample of documents; DynamoDB matches table names and the key attributes of tables and indexes
and reads no item (`describe_table` shows the sampled attributes of one table); Kafka and NATS match the names of topics, streams
and buckets. Redis keys have no schema: use `SCAN` with `MATCH` through `execute_redis_command`.

## Sessions of the server: `list_processes` and `kill_process`

| | PostgreSQL | MySQL, MariaDB | ClickHouse | SQL Server | Oracle | Db2 | Firebird | Trino | Cassandra, ScyllaDB, Elasticsearch, OpenSearch, DynamoDB, SQLite, DuckDB, MongoDB, Redis |
|---|---|---|---|---|---|---|---|---|---|
| `list_processes` (needs `read`) | `pg_stat_activity` | `PROCESSLIST` | `system.processes` | session and request views | `v$session` | `MON_GET_CONNECTION` with the longest activity (`MON_CURRENT_SQL`) and who holds the lock it waits for (`MON_LOCKWAITS`) | `MON$ATTACHMENTS` with the oldest active statement (`MON$STATEMENTS`) | `system.runtime.queries` (the queries that are not over: a Trino session lives in the client) | not available |
| `kill_process` `cancel` | yes | yes | yes | no | yes | no | yes (`DELETE FROM MON$STATEMENTS`) | yes (`CALL system.runtime.kill_query`) | not available |
| `kill_process` `terminate` | yes | yes | no | yes | yes | yes | yes (`DELETE FROM MON$ATTACHMENTS`) | no | not available |

`list_processes` is one sample (`sampled_at`) of what the server says. A statement that mentions a
credential (`password`, `identified by`, `secret`, `token`, ...) is not shown. What the list needs
(a role that may see other users' sessions, `VIEW SERVER STATE`, `SELECT_CATALOG_ROLE`, a monitor
authority on Db2) is in its `note`. `kill_process` needs `read_write`, is put to the user every time
(whatever "Ask before every agent change" says), is never available on a production connection, on
one limited to some databases, or on the session the tools themselves run on, waits for an
answer no longer than the approval limit, and is written to the audit log before it runs. MongoDB lists
its operations (`$currentOp`; `cancel` is `killOp`, the client's connection stays) and Redis its clients
(`CLIENT LIST`; `terminate` is `CLIENT KILL ID`, which needs the Redis driver 0.1.4 or later: an older
one is told to update). On a Redis cluster every node lists its own clients, so an `id` is
`number@host:port` and `kill_process` ends the client on that node (the `own` ones are this call's own
connections, one per node).

### `server_stats`

One snapshot of the numbers the Server Dashboard charts, as `name`, `value` and `unit` (`count`,
`bytes`, `seconds`, `percent`, `counter`), with `sampled_at`. A name ending in `_total` is a counter
since the server started: a rate is the difference of two calls over the difference of their
`sampled_at`. PostgreSQL, MySQL, MariaDB, ClickHouse, SQL Server, Oracle, Db2, Firebird, Trino, MongoDB and Redis (a
cluster: the masters' numbers added up, the uptime the shortest); SQLite, DuckDB, Cassandra, ScyllaDB, Elasticsearch and OpenSearch say why not (their counters are JMX and metrics-endpoint values of each node, or nested JSON, not rows a statement returns: send `GET _cluster/stats` with `execute_query` on a cluster; DynamoDB reports its load in CloudWatch). It needs
access `read`. On Db2 the numbers come from `MON_GET_DATABASE` and
`MON_GET_TRANSACTION_LOG` (counters since the database was activated; the monitoring functions need
`EXECUTE` and DATAACCESS, DBADM, SQLADM or WLMADM). On Firebird they come from the `MON$` tables (`MON$DATABASE`,
`MON$ATTACHMENTS`, `MON$IO_STATS`, `MON$RECORD_STATS`, `MON$MEMORY_USAGE`): counters since the database was opened by its
first attachment, and an account that is not SYSDBA or the owner sees its own attachments only. On Trino they are the queries of
`system.runtime.queries` by state (running, queued, failed, the coordinator's bounded history) and the workers of `system.runtime.nodes`.

Where the server replicates, the snapshot also has `replication_*` numbers (read-only, the ones of the dashboard's
Replication section): `replication_replicas_connected`, `replication_is_replica` (or `replication_is_standby`),
`replication_lag_seconds` (the worst), and what a broken replication looks like (`replication_threads_stopped` on MySQL
and MariaDB, `replication_link_up` on Redis, `replication_members_down` on MongoDB, `replication_slots_retained_bytes` on
PostgreSQL, `replication_readonly_tables` on ClickHouse, `replication_databases_unhealthy` on SQL Server). PostgreSQL 10 and later,
MySQL, MariaDB, MongoDB, Redis and Valkey (not a cluster: replication is per node), SQL Server (Always On), Oracle (Data Guard) and
ClickHouse. What cannot be read (no `pg_monitor`, `REPLICATION CLIENT` or `clusterMonitor`, a server that does not replicate) is a line of the `note`,
never a failed call.

## Structure: `get_ddl`

The statement that creates one object, as the driver prints it (the text of the app's DDL tab):
`kind` is `table` (the default), `view`, `materialized_view`, `function`, `procedure`, `trigger`, `event`,
`sequence`, `type`, `package` or `index` (an index and, on some engines, a trigger name their `table`).
It needs access `schema_only` and reads the catalog, never data; the text is scrubbed of secrets and cut
to a byte limit.

|  | PostgreSQL | MySQL, MariaDB | SQLite, DuckDB | ClickHouse | SQL Server | Oracle | Db2 | Firebird | Trino | Cassandra, ScyllaDB | Elasticsearch, OpenSearch | MongoDB | Redis | DynamoDB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| table, view | yes | yes | yes | yes | yes | yes | yes | yes | yes (`SHOW CREATE`), materialized views too | table, materialized view (`DESCRIBE`) | index, data stream, alias (the index as its `PUT` request: settings and mappings) | collection | not applicable | table (its `CreateTable` request as JSON) |
| function, procedure, sequence, type, ... | the kinds the driver lists | function, procedure, trigger, event | triggers | no | function, sequence, ... | function, sequence, package, ... | the kinds the driver lists | function, procedure, trigger, sequence, package | no | function, aggregate, user-defined type | no | no | not applicable | no |
| index | `CREATE INDEX` | the index clause of `CREATE TABLE` (`INDEX name (cols) USING BTREE`) | the stored SQL | in the table's DDL (data-skipping indexes) | `CREATE ... INDEX` | composed from its columns | the driver's text, else composed | the table's DDL (its `CREATE INDEX` statements follow the `CREATE TABLE`) | no (Trino has none) | in the table's DDL (its `CREATE INDEX` statements follow the `CREATE TABLE`) | no (the settings and mappings are in the `PUT` of the index) | in the collection's JSON | not applicable | the index's keys and projection |

Where the driver gives no text for an index (Oracle) a `CREATE INDEX` is composed from the index's columns,
and `note` says so. Checked against live servers: PostgreSQL 17, MySQL 8.4, MariaDB 11.4, SQL Server 2022,
Oracle 23, ClickHouse 25.8 (tables and views) and MongoDB 7; Db2 12 only for a catalog view (nothing is
created on that server).
MongoDB has no DDL: the result is the collection's options (capped, time series, view source and pipeline),
its validator and its indexes as JSON text (`format` is `json`). A DynamoDB table is its `CreateTable` request as JSON,
with what else is known of it (status, counts, billing, stream, TTL, indexes) in `note`, and an index is described in words
(`format` is `text`); no item is read. Redis keys have a type and a value, not a
definition, so `get_ddl` says so.

## Dependencies: `object_dependencies`

What a table, view, materialized view, collection or column uses (`uses`), what uses it (`used_by`) and
which columns elsewhere share its name (`related`, with `column`), as the app's Dependencies dialog grades
them:

* `certain`: the server's own record (a foreign key in or out, `pg_depend`, MySQL's `VIEW_TABLE_USAGE`,
  `sys.sql_expression_dependencies`, `ALL_DEPENDENCIES`, `SYSCAT.TABDEP`, Firebird's `RDB$DEPENDENCIES`, a trigger's table, a MongoDB
  view's `viewOn`, `$lookup`, `$graphLookup` and `$unionWith`);
* `likely`: a definition (a view, a routine, a trigger) that names the object with its schema, or a column
  of it (Trino records no dependency: the views of the catalog are searched as text, and what they say is `likely` or `possible`; Cassandra, ScyllaDB, Elasticsearch and OpenSearch record none and the answer is empty);
* `possible`: a definition that holds the bare name as a word, a column of the same name elsewhere.

It needs access `read` (it runs catalog queries on the server; it reads definitions, never data) and takes
`min_grade` to keep only the surer items. A catalog view a server lacks (MySQL before 8.0.13, MariaDB:
`VIEW_TABLE_USAGE`) is a `note` and the text search goes on. Redis has no dependencies and says so; SQLite and
DuckDB are searched in their own catalogs. The app also searches its query history; here that is `query_history`.

The statements and the grading are the app's, written again in `engine-agent` (`dependencies.rs`), because the
dialog's own code is built on the app's connection kinds and SQL dialect types: a test in the app compares the
two lists of statements per dialect, so one cannot change without the other.

## Code: `generate_code`

A table or view written as a type of a programming language, as the app's **Generate Code** does it from
the columns the driver describes: `rust` (serde struct), `go` (struct with `db` and `json` tags),
`typescript` (interface), `python_dataclass`, `python_pydantic`, `java` (record), `csharp` (record) and
`kotlin` (data class). The column types of every SQL engine are read by their own names (`int8`, `tinyint(1)`,
`UInt32`, `NUMBER(10)`, `nvarchar`, ...) into a few kinds, a nullable column becomes `Option<T>`, `*T`,
`T | null`, `Optional[T]` or `T?`, and `naming` picks the field style (`language`, `as_is`, `snake`, `camel`,
`pascal`). The answer is the code, the type's name and the file name it would have. It needs access
`schema_only`, reads columns and never data (on DynamoDB, with access `read`, the attributes that are no key are sampled
from items), and uses the templates tablex ships (not the user's edited ones).

| | SQL engines (PostgreSQL, MySQL, MariaDB, SQLite, DuckDB, ClickHouse, SQL Server, Oracle, Db2, Firebird, Trino, Cassandra, ScyllaDB, Elasticsearch, OpenSearch, DynamoDB) | MongoDB | Redis |
|---|---|---|---|
| `generate_code` | yes | not applicable: a collection declares no columns (`get_schema_context` shows the fields found in a sample) | not applicable: keys have no columns |

## The user's history, snippets and dashboards: `query_history`, `list_snippets`, `get_snippet`, `list_dashboards`, `get_dashboard`

Local reads of the files the app keeps in its data folder; none of them talks to a database server, and none
writes.

* `query_history` searches the app's Query History (`tablex.db`), newest first: the statement, the
  connection and database, when it ran (UTC), whether it failed and why, the time and the rows. Filters:
  `connection_id`, `text` (words that must all be in the statement, the table or the error), `database`,
  `kind`, `status`, `since` and `until` (UTC dates or times), and a `limit` (20 by default, 100 at most).
  Without a connection it searches **every connection whose access is `read` or more**; with one it needs
  `read` on it, and a connection limited to some databases shows the runs of those only. The app hides
  password literals before it writes a statement (`'***'`); the server scrubs what it returns once more
  (URI credentials, `password=`, the account statements of the app's masking) and cuts long statements.
* `list_snippets` lists the snippets of the SQL editor (`snippets.json`: name, prefix, the first line) and
  `get_snippet` reads one by `id` or `prefix` (placeholders such as `${1:table}` and `$0` are kept; secrets
  are hidden, a long body is cut). They need no connection, so they work whatever the connections' access;
  the user can switch them off with `ai.mcp_tools` like any tool. The snippets that come from a project
  folder are not listed. A `snippets.json` written by a newer tablex is refused and left alone.
* `list_dashboards` lists the user's dashboards (the TOML files of `Projects/General/Dashboards/` in the app's data
  folder, and of `dashboards/` in each project open in the app): name, project, how many widgets and filters,
  the refresh. `get_dashboard` reads one by `id` or name: the filters, and for each widget its connection,
  database, query text, view, columns, row limit, refresh and place on the grid. They read the **definition
  only**: no query of a widget is run (use `execute_query` on the widget's connection for that); secrets in a
  query are hidden and a long query is cut. A file that does not read is left out. Like the snippets they
  need no connection and can be switched off with `ai.mcp_tools`.

| | PostgreSQL, MySQL, MariaDB, SQLite, DuckDB, ClickHouse, SQL Server, Oracle, Db2, Firebird, Trino, Cassandra, ScyllaDB, Elasticsearch, OpenSearch, DynamoDB | MongoDB | Redis |
|---|---|---|---|
| `query_history` | yes | yes (a find's filter is the statement) | yes (the commands) |
| `list_snippets`, `get_snippet` | not about a connection | | |
| `list_dashboards`, `get_dashboard` | not about a connection | | |

## Connections that come from a project

A Git project folder open in tablex (its `projects.json`) lists its connections with the project's
name (`project` in `list_connections`). They follow the same access rules as any connection, with the
user's default access for their type, and a connection file may only make a connection stricter
(`production = true`).

* `${NAME}` and `${NAME:-default}` in a file are read from the environment of the program that
  starts `tablex-mcp`, not from the app's. A variable whose name looks like a credential
  (`*_KEY`, `*PASSWORD*`, `*SECRET*`, `*TOKEN*`, ...) is never expanded.
* A folder the user has not trusted in tablex, a variable that is not set, or a file that does not
  read: the connection is listed with `unavailable` (the reason, naming no path and no value) and every
  other tool refuses it. Trust the folder in tablex, or set the variable, and call again.
* Passwords stay in tablex's credential store, as for the app. Nothing secret is listed.

## Pinned sessions

`open_session` with `pinned: true` gives the agent a connection of its own that keeps `USE` and a
few `SET`s between calls (see the tool description). At most 4 are open, one nobody calls for ten
minutes is closed, and only the MCP client that opened it can use or close it.

## npm

`@tablex/mcp-server` is a small Node launcher with no dependencies. npm installs the native binary from one optional package for your machine (`@tablex/mcp-darwin-arm64`, `-darwin-x64`, `-linux-x64-gnu`, `-linux-arm64-gnu`, `-win32-x64`, `-win32-arm64`): the same bytes as the signed release, checked against a SHA-256 baked into the launcher package.

```json
{ "mcpServers": { "tablex": { "command": "npx", "args": ["-y", "@tablex/mcp-server"] } } }
```

HTTP through npx: `npx -y @tablex/mcp-server --http` (arguments go to the binary unchanged).

`TABLEX_MCP_BIN=/path/to/tablex-mcp` runs a binary of your own instead; installing with `--no-optional` leaves no binary and the launcher says so.
