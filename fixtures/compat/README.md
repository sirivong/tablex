# Upgrade compatibility fixtures

One folder per released version holds the **data dir that release wrote**, filled with made-up data
(example.com hosts, fake names, a throwaway secrets key). The tests load each folder with the current
code, assert every value survived, then save and load again and assert nothing was dropped. A change
that would make a user's saved data unreadable, or silently drop part of it, fails there.

Never copy anything from a real data dir (`~/Library/Application Support/tablex`, the Keychain, ...)
into a fixture: this repository is public.

```
v0.1.10/
  tablex/                      <data dir>/tablex
    tablex.db                  app database: connections, projects, history, aggregates, view state,
                               pinned rows, session, update check, diagram layouts, assistant
                               conversations, sealed secrets (fake master key, see the test)
    settings.json              every setting away from its default, AI section, custom connection
                               type, shortcut overrides (an unknown id included)
    snippets.json              (v0.1.18 on) the user's snippets, with tab stops in the bodies
    code-templates.json        (v0.1.18 on) the custom Generate Code template of one language
    sidebar-preferences.json   groups, colors, hidden, sort, widths, visible filters, ...
    Drivers/v2/                driver store: records, manifest watermark, update-check marker
                               (+ `last-update-check-app`, v0.1.19 on: the app version that made the check)
    Projects/General/          saved SQL and scripts (+ .tablex/resource-metadata.json)
    logs/errors.log            error log
    skills/                    (v0.1.26 on) the user's assistant skills, one `<folder>/SKILL.md` each
    key-home, master.key       (v0.1.11 on) the Linux choice to keep the key in a file, and that file
                               (the same fake master key)
    master.vault               (v0.1.16 on) the master password on: the 130-byte vault holding that same key,
                               and no `master.key` (the key moved into the vault)
  config/TableX/               <config dir>/TableX (a folder of its own here: the data dir is
                               `tablex`, and macOS compares names without case)
    grid-copy-default.json, snowflake/worker.json
```

`projects/format-1/` is not a release's data dir: it is what the team projects of 0.1.18 keep. `project/` is a project folder
(`tablex-project.toml`, `connections/*.toml` with an environment reference, a seed list, a file database, a tunnel with a
jump host and a proxy, unknown keys, `queries/`), `local/` the user's overrides that go to `.tablex-local/` (they live under
another name here because the folder's own `.gitignore` would keep them out of this repository), and `projects.json` the
remembered open, recent and trusted folders with a key of a later build. `a_project_folder_of_format_1_reads_...` and
`the_projects_state_file_of_format_1_reads_...` (`app/upgrade_compat.rs`) read them with the current code: a project
written today must stay readable by every later build, and an older tablex never reads a project at all (the connection
database holds none).

From v0.1.12 on the sets also hold what that release added: query history rows with status, error,
duration and kind (`tablex.db`), DuckDB and SQL Server connections, driver records with `source` /
`previousSource`, and settings for Read and write agent access, the one-time notice flag, the query
history and the affected-rows preview.

From v0.1.13 on they also hold: connections with the TLS option of a remote host in the URI and a MongoDB
database name with an at sign, history runs of Redis commands filed as a read or a data change and a
statement with its password masked, `ai.approve_in_app_only`, `appearance.history_detail_place` and
`appearance.error_log_float` in `settings.json`, an imported driver (`source: developer`) in the driver
store, `tools/tablex-mcp/` (the installed tool: `installed.json` and a stub executable), and the audit log
`audit.jsonl` of `tablex-mcp`.

From v0.1.15 on: history runs with the name of their connection (`query_history.conn_name`, one of a connection
that is gone), `ai.ask_every_change`, `results.map_osm_tiles`, `link_with_editor` in the sidebar preferences, and the
SQL Server driver in the driver store.

From v0.1.16 on the sets also hold what that release added (the details of each item follow, and the sets of older releases
are checked against each of them too): in `tablex.db` an SSH profile (`ssh_profiles`, migration 9), a task with two runs
(`tasks`, `task_runs`, migration 10) and three virtual keys (`virtual_keys`, migration 11), the documents of the kinds
`named-diagram` and `column-time`, connections with a preset, with time zone overrides and one that links to the SSH profile,
the secrets of that profile; in `settings.json` the time zone settings (`results.datetime_zone`, `results.datetime_offset`), the two
MongoDB tool paths (`query.mongodump_path`, `query.mongorestore_path`), `navigation.partitions_under_table` and
`security.auto_lock_minutes`; the Oracle driver in the driver store and `tablex-mcp` 0.1.13; and the master password on
(`master.vault`). Sidebar preferences and the session did not change.

From v0.1.17 on: in `tablex.db` five connections with a preset that release added (`redshift`, `starrocks`, `questdb`, `azuresql`,
`elasticache`), an Oracle connection with a wallet and its wallet password (a sealed secret of its own kind,
`SecretKind::WalletPassword`; the saved URI holds none); in the driver store the PostgreSQL 0.1.8, MySQL 0.1.6 and MariaDB 0.1.6
drivers; `tablex-mcp` stays 0.1.13; the master password is on, as in v0.1.16. The schema (still 11), `settings.json`, the sidebar
preferences and the session did not change: the three files are the ones of v0.1.16.

From v0.1.18 on: in `tablex.db` an IBM Db2 connection (`db2://` with `tls`, `server_name`, `security` and `currentSchema` in the URI, no
password in it, the password a sealed secret of its own under the connection's account), a connection with a name the app generated for
an empty one (`shop-12.5-3f9a`, an ordinary name), and two pins written with the parent-scoped provider ids of 0.1.18 (a MongoDB
collection, `["node","6:orders/carts"]`, and a node below it, `["node","14:6:orders/carts/indexes"]`, as `NavigatorNodeId::pin_key` writes
them for the ids `navigator::provider_child_id` builds), next to the older pins; the session tree of the MongoDB connection holds the same
scoped ids; in `settings.json` the four settings of that release (`editor.live_diagnostics`, `editor.recase_keywords_on_space`,
`results.export_xlsx_sql_sheet`, `results.export_xlsx_comment_headers`, each away from its default); `snippets.json` (three user snippets,
with `$0`, `$1` and `${1:placeholder}`) and `code-templates.json` (a Rust template) in the data dir, both written by the app's own savers;
in the driver store PostgreSQL 0.1.9 (0.1.8 the way back), DuckDB 0.1.3 (a catalog update of the developer-installed 0.1.0, which stays
the way back, with `previousSource: developer`), MongoDB 0.2.8 (0.2.0 the way back) and the new IBM Db2 driver 0.1.0; `tablex-mcp` stays
0.1.13. The schema did not change (still 11, `min_reader_version` 5), nor did the sidebar preferences: the file is the v0.1.17 one.
Team projects are new in 0.1.18 but live in a project folder, not in the data dir, so the set holds no `Projects` state file of its own:
`projects/format-1/` (above) is what pins them.

From v0.1.19 on: in `tablex.db` three connections, a Redis one behind Sentinels (`mode=sentinel`, `master=`, `nodes=` with two more
Sentinels, `sentinel_user=` in the URI, no password in it), a Redis cluster (`mode=cluster`, `nodes=` with two more nodes) and a
PostgreSQL one whose `overrides_json` holds `agent.access`, `agent.changes` (`schema_and_dangerous`) and `agent.production_databases`
(`shop,reporting`); two sealed secrets of the Sentinel connection, its password (`SecretKind::SentinelPassword`, service
`tablex.connection.sentinel.password`, a kind of its own) and the data nodes' password (`SecretKind::Database`); in `settings.json`
`ai.agent_changes` (`schema_and_dangerous`), `ai.approvals_in` (`client_only`), `ai.approval_wait_minutes` (30), the two older
switches `ai.ask_every_change` and `ai.approve_in_app_only` (both off: the app keeps writing them for an older `tablex-mcp`, in step
with the level and the route), `connection_types[].agent_changes` (`never` on the custom type), `appearance.language` `zh`; in
`sidebar-preferences.json` `groups[].agent_changes` (`every` on the folder `work`); in the driver store the Redis driver 0.1.5
(0.1.3 the way back) and `Drivers/v2/last-update-check-app` (`0.1.19`); `tablex-mcp` stays 0.1.13. The schema did not change (still 11,
`min_reader_version` 5): the set is the v0.1.18 one with more rows.

From v0.1.20 on: nothing new. 0.1.20 is a Windows fix release (a file database of a Git project, tests, CI), and the `v0.1.19..v0.1.20`
diff touches no setting, no sidebar field, no migration and no stored row, so the set is the v0.1.19 data written by the 0.1.20 build
(the schema is still 11, `min_reader_version` 5), with `Drivers/v2/last-update-check-app` saying `0.1.20`.

Dashboards (0.1.22): `projects/format-1/project/dashboards/` holds what the format-1 dashboard files look like (the files of a project's
`dashboards/` folder; the app's own are the same files in `Projects/General/Dashboards/` of the data dir): `sales-overview.toml` (filters of a
choice and a date range, a line and a number widget, a refresh, and keys this version does not know at the top, in a filter and in a widget),
`from-the-future.toml` (`format = 2`: opens read-only, never written) and `broken.toml` (does not parse: listed as broken, never overwritten).
`the_dashboards_of_a_project_read_keep_unknown_keys_and_are_never_written_over_when_newer_or_broken` (`app/upgrade_compat.rs`) reads them. The
v0.1.22 release set should add one dashboard to its `tablex/Projects/General/Dashboards/` (made by the 0.1.22 build) and every later set keeps it.

From v0.1.21 on: a Firebird connection and its password, one connection of each of the presets OceanBase, Databend and PGlite (see
"0.1.21 adds three more presets" below), `results.plan_diagram` in `settings.json` (the plan viewer's Diagram choice, written only while on),
and `Drivers/v2/last-update-check-app` saying `0.1.21`. The schema did not change (still 11, `min_reader_version` 5): the set is the v0.1.20
one with more rows.

From v0.1.22 on: a MongoDB find tab of the session with its filter, sort, fields and query builder rules (`tabs[].mongo_query`),
a dashboard of the data folder (`Projects/General/Dashboards/sales-overview.toml`, the full one of the project fixtures saved by the app's
own store, unknown keys included), and `Drivers/v2/last-update-check-app` saying `0.1.22`. The schema did not change.

From v0.1.23 on: in `tablex.db` a Trino connection (`db_type` `trino`, the catalog and the schema the path of the URI, `secure=true` and
`ca_cert` in it, its password one more sealed secret and not in the URI), a Cassandra connection (`db_type` `cassandra`, a list of contact
points with their ports `cass1.example.com:9042,cass2.example.com:9043`, the keyspace the path, `datacenter` and `consistency` in the URI, its
password sealed and not in it) and a ScyllaDB one (the Cassandra kind, the preset `scylladb` as the one key `preset` of `network_settings_json`);
in the driver store the Trino 0.1.0 and Cassandra 0.1.0 drivers, and `Drivers/v2/last-update-check-app` saying `0.1.23`. Nothing else is new:
the `v0.1.22..v0.1.23` diff touches no setting, no sidebar field, no session field, no migration and no table (the schema is still 11,
`min_reader_version` 5), so `settings.json`, the sidebar preferences and the session are what the v0.1.22 build writes.

From v0.1.24 on: in `tablex.db` four connections of the Elasticsearch kind (`db_type` `elasticsearch`, for OpenSearch too): one with a
password over HTTPS (`secure=true`, `ca_cert`, `system_indices=true`, the path the prefix the cluster is served under, not a database), one
with an API key (`api_key=` without a value in the saved URI, which says that the sealed secret is a key; `tls_verify=false`), an
`opensearch://` one with the preset `opensearch` as the one key `preset` of `network_settings_json`, and an `opensearch://` URL with no
preset, no TLS and no password, as an agent adds it from a URI; three sealed secrets, two passwords and the API key, all of the kind
`SecretKind::Database`; in the driver store the Elasticsearch driver 0.1.0 (URI schemes `elasticsearch` and `opensearch`), `tablex-mcp`
0.1.19 as the installed tool and `Drivers/v2/last-update-check-app` saying `0.1.24`. Nothing else is new: the `v0.1.23..v0.1.24` diff
touches no setting, no sidebar field, no session field, no migration and no table (the schema is still 11, `min_reader_version` 5).

From v0.1.25 on: in `tablex.db` eleven connections of the two kinds that release added, one for each way to sign in. Kafka (`db_type`
`kafka`): no sign-in, `sasl=plain` over a list of bootstrap servers, `scram-sha-256` over TLS with a CA file, `scram-sha-512` over
servers on different ports with `tls_verify=ca` and `show_internal=true`, and a client certificate with no user. NATS (`db_type`
`nats`): no sign-in, a user and password (`auth=password`, the other servers in `servers=`), a token (`auth=token`), an NKey seed
(`auth=nkey`), a credentials file (`auth=creds`, `creds=`, `tls_verify=false`) and a token that is not saved. Six sealed secrets
(four passwords, the token and the seed), all of the kind `SecretKind::Database`; in the driver store the Kafka 0.1.0 and NATS 0.1.0
drivers and SQL Server 0.1.3 (0.1.2 the way back), `tablex-mcp` 0.1.20 as the installed tool and `Drivers/v2/last-update-check-app`
saying `0.1.25`. Nothing else is new: the `v0.1.24..v0.1.25` diff touches no setting, no sidebar field, no session field, no migration
and no table (the schema is still 11, `min_reader_version` 5; a NATS tab is never saved).

From v0.1.26 on: in `tablex.db` four DynamoDB connections (`db_type` `dynamodb`, the host of the URI a region): an access key, temporary
keys (`session_token=` without a value in the saved URI, the token a sealed secret of the new kind `SecretKind::SessionToken`), a
profile of the AWS files with no key, and an access key with another `endpoint=`; their four sealed secrets; a second assistant
conversation with a mention (a table's definition, one not included), a text file, an image (its name only), a skill asked for by name and
one left out, a `load_skill` call with its result, the section about skills in the context block and `form.images_left_out_before`; a
DynamoDB table tab of the session with the filter modes `is-missing` and `is-not-missing`; in `settings.json` `ai.skills_off` (one name),
`results.show_null_share` (off) and `navigation.show_hover_details` (off); `skills/revenue-rules/SKILL.md` in the data dir; in the driver store the DynamoDB 0.1.0 driver,
`tablex-mcp` 0.1.21 as the installed tool and the marker saying `0.1.26`. The schema did not change (still 11, `min_reader_version` 5),
nor did the sidebar preferences. An older tablex does not read every new value: it lists a DynamoDB connection as disabled, cannot
open the second conversation, and sets a session with one of the two filter modes aside.

The session of a MongoDB find tab (0.1.22): `mongo-find-query/` is not a release's data dir but the two forms of the part of the session that
changed. `session-v0.1.21.json` is what 0.1.21 wrote (a find tab with no query of its own), `session-v0.1.22.json` what 0.1.22 writes for a
find tab with a filter, sort, projection and the query builder's rules (`tabs[].mongo_query`, left out of the file while the tab is what a new
one is). `a_find_tab_keeps_its_query_and_the_session_of_an_earlier_release_loads` (`gpui_session.rs`) reads both and checks that every value
of the 0.1.22 file is still in what the current code writes back. The v0.1.22 data dir (made at release time, as above) gets the same tab from
`populated_session` in `app/upgrade_compat.rs`.

Named (free-form) diagrams, one document each of the kind `named-diagram` in the `documents` table
of `tablex.db` (name: the diagram's id; no schema change, so `min_reader_version` is what it was). Its JSON is a
diagram document (`key.named` holds the id, `database` and `schema` of the key are empty) with `name`, `members`
(the tables, each `database` / `schema` / `table`) and `home` (where its new tables go) on top of the layout fields. An
earlier release never reads the kind and never writes one, so the sets of older releases hold none; the test
`named_diagrams_are_added_to_the_database_of_every_release_without_touching_its_layouts` checks that on each set
and pins the stored form. A named diagram's layout and notes live in the same document and follow the rules of the
diagram layouts (unknown fields are kept, a newer `version` is left alone).

Time zones (0.1.16): `results.datetime_zone` (text: empty, `UTC`, `local` or an IANA name) and `results.datetime_offset`
(written only when on; the pattern "with offset" keeps `results.datetime_format` at `source`, which an earlier release
reads) in `settings.json`; the overrides `results.datetime_zone` and `connection.session_time_zone` in a connection's
`overrides_json` (unknown overrides are skipped, never an error); and one document per connection of the kind
`column-time` in the `documents` table of `tablex.db` (name: the connection's id; no schema change): `version`,
`columns` (`database`, `schema`, `table`, `column`, `format` with `unit`: `auto`, `seconds`, `millis`, `micros` or `nanos`, `read_as`, `target`, `pattern`), unknown
fields kept and written back, a newer `version` or an unreadable document left alone. An earlier release never reads the
kind and never writes one, so the sets of older releases hold none (the unit tests of `app::column_time` and
`app::tests::time_zone` pin the stored forms).

## What checks them

| test | covers |
|---|---|
| `rust-engine/crates/engine-storage/tests/upgrade_compat.rs` | `tablex.db` as a file: every row of every table survives `app_db::open`, the schema of the old release is created the same by this build (a shipped migration was not edited), `min_reader_version` stays low enough for the old release to read the file again (downgrade), a newer or damaged file is refused untouched |
| `rust-engine/crates/engine-connect/tests/upgrade_compat.rs` | what the stores make of the rows (connections, folders/projects, colors, types, overrides, history, aggregates, pins) and the sealed secrets; the round trip through the stores |
| `rust-engine/crates/engine-driver-host/tests/upgrade_compat.rs` | driver store records, rollback, the manifest watermark, the legacy-location move, the installed tools |
| `apps/tablex-gpui/src/app/upgrade_compat.rs` | settings (also as `tablex-mcp` reads them), sidebar preferences, session and tab restore, update check, diagram layouts, assistant conversations, pinned-row keys, saved scripts, error log, audit log, small files; the persisted forms of the newest features are pinned there |

Generic checks do most of the work: *every JSON value of the old file must be at the same place in
what the current code writes back* (a renamed or dropped field, a changed enum name or a new
default-less field fails), and *a setting the old file does not have reads as its default* (this
covers every setting a release adds later, the Vim ones included: a new field needs `#[serde(default)]`
or a registry default, or the old fixture stops loading).

Each test runs over `VERSIONS`, so older fixture sets keep being checked by every later release.

## Adding the fixtures of a release (at release time)

Do this on the release commit, before tagging, so the folder is what *that* build writes.
Mac rules apply: one cargo process at a time, `-j 4`, `--test-threads=4`.

```sh
OUT=$PWD/fixtures/compat/vX.Y.Z
# 1. the app database (connections, history, ..., sealed secrets)
TABLEX_COMPAT_OUT=$OUT cargo test -j 4 -p engine-connect --test upgrade_compat \
  generate_fixture_set -- --ignored --test-threads=4
# 2. the files the app owns, and the documents inside the database
TABLEX_COMPAT_OUT=$OUT cargo test -j 4 -p tablex-gpui app::upgrade_compat::generate_fixture_set \
  -- --ignored --test-threads=4
# 3. the driver store: copy tablex/Drivers/v2 of the previous set, change what the release changed
# 4. remove the write-ahead files; the database must be one file
rm -f $OUT/tablex/tablex.db-wal $OUT/tablex/tablex.db-shm
```

Then:

1. Append `"vX.Y.Z"` to `VERSIONS` in the four test files above.
2. Run the four test targets (`cargo test -j 4 -p engine-storage --test upgrade_compat`, the same for
   `engine-connect` and `engine-driver-host`, and `cargo test -j 4 -p tablex-gpui app::upgrade_compat`).
3. If the release changed a format on purpose, make the older sets pass again with the old reading
   kept (an alias, a default) rather than by editing their fixtures. A value a *migration* rewrites on
   purpose goes into `MIGRATED` in `apps/tablex-gpui/src/app/upgrade_compat.rs`, with the version.
4. Add assertions for what the release added (new tables, new files) in the module of the release,
   and extend the data in the generators; the data only grows (keep every existing value, add new
   rows), because older sets are checked against the same expectations.
5. If the app database got a migration, `the_release_that_wrote_the_database_can_still_read_it...`
   states the downgrade rule: raising `min_reader_version` above the previous release's schema
   version makes that release refuse the file. Do it only on purpose and say so in the release notes.

### v0.1.12 was generated from the v0.1.12 tag

The two generators (with the data added for 0.1.12: the history runs, the DuckDB and SQL Server
connections, `agent_access: read_write` and the notice flag) were run in a checkout of the `v0.1.12`
tag, so every file is what that build writes. Only `Drivers/v2/installed-drivers.json` is the v0.1.11
one with the `source` / `previousSource` keys of `InstalledDriverRecord` added by hand.

### v0.1.13 was generated from the v0.1.13 tag

The two generators (with the data added for 0.1.13: the connections with a TLS option, the Redis and
masked runs, the three settings, the audit log) were run in a checkout of the `v0.1.13` tag, so
`tablex.db`, the settings, the sidebar preferences, the session and the audit log are what that build
writes. By hand: `Drivers/v2/installed-drivers.json` is the v0.1.12 one with an imported driver added
(`source: developer`, the form 0.1.13 writes for an import; the store keeps the records sorted by id) and the two markers moved on, and
`tools/tablex-mcp/` is an `installed.json` of `InstalledToolRecord` with the hash and size of a 55-byte
stub executable.

### v0.1.14 was generated from the v0.1.14 tag

0.1.14 changed no stored format (the `v0.1.13..v0.1.14` diff touches no setting, no sidebar field, no
migration), so its generators hold the data of 0.1.13 and the set is the same data as the v0.1.13 one,
written by the 0.1.14 build: the two generators were run in a checkout of the `v0.1.14` tag. Only the
order of the keys in `sidebar-preferences.json` and `resource-metadata.json` differs (hash maps). By hand:
`Drivers/v2/` and `tools/tablex-mcp/` are the v0.1.13 ones, unchanged. The tag has no fixtures of its own;
this set is what makes 0.1.15 check the files of 0.1.14 (`ai.ask_every_change`, `link_with_editor` and
`query_history.conn_name` are new in 0.1.15 and read as empty or default in it; a 0.1.14 reader still
opens the migrated database, `min_reader_version` stays at 5; the config dir `TableX/` is adopted under the
lowercase name, see `platform.rs`).

### v0.1.15 was generated from the v0.1.15 tag

The two generators (with the data added for 0.1.15: three history runs that keep the name of their connection,
one of a connection that is not saved any more (`query_history.conn_name`, migration 8), `ai.ask_every_change`;
`results.map_osm_tiles` and `link_with_editor` come from the generic loops) were run in a checkout of the `v0.1.15`
tag on the Linux box, so `tablex.db` (schema 8), the settings, the sidebar preferences, the session and the audit log
are what that build writes. By hand: `Drivers/v2/` is the v0.1.14 one with the SQL Server driver 0.1.2 added (a
catalog install, ids sorted) and the two markers moved on, and `tools/tablex-mcp/installed.json` is the v0.1.14 one
at version 0.1.12 (same 55-byte stub). The OpenStreetMap tile cache is not persisted data and is not in the set.

### v0.1.16 was generated from the 0.1.16 tree, before its tag

The two generators (with the data added for 0.1.16, below) were run on the Linux box on the tree that became 0.1.16, so
`tablex.db` (schema 11), the settings, the sidebar preferences, the session, the audit log, `master.vault` and the documents
are what that build writes. The vault has a random salt and nonce: do not generate the set a second time, edit the files that
need it. By hand: `Drivers/v2/` is the v0.1.15 one with the Oracle driver 0.1.0 added (a catalog install, ids sorted) and the two
markers moved on, and `tools/tablex-mcp/installed.json` is the v0.1.15 one at version 0.1.13 (same 55-byte stub).

### v0.1.17 was generated from the 0.1.17 tree, before its tag

The two generators (with the data added for 0.1.17, below) were run on the Linux box on the tree that became 0.1.17, so
`tablex.db` (schema 11, `min_reader_version` 5), the settings, the sidebar preferences, the session, the audit log, `master.vault` and
the documents are what that build writes. The vault has a random salt and nonce: do not generate the set a second time, edit the files
that need it. As in v0.1.16 the master password is on (`master.key` is gone, `key-home` says `file`), with the same made-up password.
By hand: `Drivers/v2/` is the v0.1.16 one with the PostgreSQL driver 0.1.8, the MySQL driver 0.1.6 and the MariaDB driver 0.1.6 added
(catalog installs, ids sorted) and the two markers moved on; the records already there (a developer-installed DuckDB, a rolled-back
MongoDB, a disabled SQLite, the SQL Server and Oracle drivers) are kept as they were, because the checks of every set rely on them. The
drivers of 0.1.17 changed no field of a record: only their versions. `tools/tablex-mcp/installed.json` is the v0.1.16 one (tablex-mcp
stays 0.1.13, same 55-byte stub).

What 0.1.17 changed in what is stored, all of it checked on every set:

* **Twelve presets** (above): no table, column or migration. Covered by `assert_presets_change_nothing_for_old_connections` (every preset
  of the build, on every set) and `assert_connections` (the five of the v0.1.17 set).
* **The wallet password of an Oracle connection** (below).
* **Settings, sidebar preferences, session: unchanged.** The Value panel's new Tab place is a tab that is never saved
  (`TabKind::CellDetail` is left out of the session), and dragging a side panel to a place writes the Error Log's and the Query
  History's existing place values. `the_files_of_v0_1_17_add_no_setting_no_sidebar_field_and_no_session_field` (`tablex-gpui`) pins that the
  three files are the v0.1.16 ones and that the places read back.
* **Driver store: versions only** (`the_postgres_mysql_and_mariadb_drivers_and_the_mcp_tool_of_v0_1_17_are_read_as_installed`).
* **Database schema: unchanged** (`the_v0_1_17_set_is_at_the_schema_of_v0_1_16_and_only_holds_more_rows`, `engine-storage`).

### v0.1.18 was generated from the 0.1.18 tree, before its tag

The two generators (with the data added for 0.1.18, above) were run on the Linux box on the tree that became 0.1.18, so `tablex.db` (schema
11, `min_reader_version` 5), the settings, the sidebar preferences, the session, the audit log, `master.vault` and the documents are what
that build writes; `snippets.json` and `code-templates.json` come from `snippets::save` and `codegen::store::Templates::set`. The vault has
a random salt and nonce: do not generate the set a second time, edit the files that need it. As in v0.1.17 the master password is on. By
hand: `Drivers/v2/` is the v0.1.17 one with the PostgreSQL, DuckDB and MongoDB records moved to their new versions (the replaced
version in the `previous*` fields, as a catalog update writes it), the Db2 record added (ids sorted) and the two markers moved on; the
other records are as they were. `tools/tablex-mcp/` is the v0.1.17 one. What the set checks: `the_v0_1_18_set_is_at_the_schema_of_v0_1_17_and_only_holds_more_rows`
(`engine-storage`), `assert_connections` and the pin check in `assert_other_stores` (`engine-connect`),
`the_drivers_and_the_mcp_tool_of_v0_1_18_are_read_as_installed` (`engine-driver-host`), and in `tablex-gpui` the settings, the snippets and
the code template, and the scoped provider ids (`the_settings_of_v0_1_18_...`, `the_snippets_and_the_code_template_of_v0_1_18_...`,
`the_scoped_provider_ids_of_v0_1_18_...`); the sets before are checked to hold none of them and to read the four settings as defaults.

### v0.1.19 was generated from the 0.1.19 tree, before its tag

The two generators (with the data added for 0.1.19, above; the settings and sidebar generators of `tablex-gpui` already held the levels,
the route, the wait and the folder and type levels, and the language comes from the loop over the registry) were run on the Linux box on
the tree that became 0.1.19, so `tablex.db` (schema 11, `min_reader_version` 5), the settings, the sidebar preferences, the session, the
audit log, `master.vault` and the documents are what that build writes. The vault has a random salt and nonce: do not generate the set a
second time, edit the files that need it. As in v0.1.18 the master password is on. By hand: `Drivers/v2/` is the v0.1.18 one with the Redis
record added (ids sorted: version 0.1.5 over 0.1.3, both catalog installs, the schemes `redis` and `rediss`), the two markers moved on and
`last-update-check-app` added (the version the check was made by, as `write_last_update_check` writes it); the other records are as they
were. `tools/tablex-mcp/` is the v0.1.18 one. What the set checks: `the_v0_1_19_set_is_at_the_schema_of_v0_1_18_and_only_holds_more_rows`
(`engine-storage`), `assert_connections` and `assert_sentinel_password_of_0_1_19` (`engine-connect`),
`the_redis_driver_and_the_update_check_marker_of_v0_1_19_are_read_as_installed` (`engine-driver-host`), and in `tablex-gpui` the settings,
the folder level and the update-check marker (`the_settings_of_v0_1_19_...`, `every_level_and_route_survive_...`,
`the_folder_level_of_v0_1_19_...`, `the_update_check_of_a_release_is_due_again_...`, and the approval wait and level tests, which treat
the v0.1.19 set as the first one that holds a level); the sets before are checked to hold none of them, to read each as its default and to
keep every value of their own through a save.

### v0.1.20 was generated from the 0.1.20 tree, before its tag

0.1.20 changed no stored format, so its generators hold the data of 0.1.19 and the set is the same data as the v0.1.19 one, written by the
0.1.20 build: the two generators were run on the Linux box on the tree that became 0.1.20, so `tablex.db`, the settings, the sidebar
preferences, the session, the audit log, `master.vault` and the documents are what that build writes (as in v0.1.14, only the order of the keys
of the files made from hash maps and the random parts of the vault and the sealed secrets differ). The vault has a random salt and nonce: do
not generate the set a second time, edit the files that need it. By hand: `Drivers/v2/` and `tools/tablex-mcp/` are the v0.1.19 ones (no driver
changed: `tablex-mcp` stays 0.1.13), the two markers moved on and `last-update-check-app` says `0.1.20`. What the set checks:
`the_v0_1_20_set_is_at_the_schema_of_v0_1_19_and_holds_the_same_rows` (`engine-storage`),
`the_drivers_and_the_mcp_tool_of_v0_1_20_are_the_v0_1_19_ones_and_the_marker_names_0_1_20` (`engine-driver-host`), and in `tablex-gpui` the
marker test, which reads the `0.1.20` marker as the time of the check while the app is 0.1.20 (`the_update_check_of_a_release_is_due_again_...`);
everything else runs over the new set through `VERSIONS` and treats it like the v0.1.19 one.

### v0.1.23 was generated from the 0.1.23 tree, before its tag

The two generators ran on the Linux box on the tree that became 0.1.23 (the engine-connect one holds the Trino, Cassandra and ScyllaDB
connections and the two sealed passwords). By hand: `Drivers/v2/` is the v0.1.22 one with the Trino and Cassandra 0.1.0 records added (catalog
installs, made-up digests), `tools/tablex-mcp/` is the v0.1.22 one (`tablex-mcp` stays 0.1.13) and `last-update-check-app` says `0.1.23`.
What the set checks: `assert_connections` and `assert_passwords_of_0_1_23` (`engine-connect`), `the_trino_and_cassandra_drivers_of_v0_1_23_...`
(`engine-driver-host`); everything else runs over it through `VERSIONS`.

### v0.1.24 was generated from the v0.1.24 tag

The two generators (the engine-connect one with the connections and secrets of 0.1.24, above; the app one unchanged) were run on the Linux
box in an export of the `v0.1.24` tag, so `tablex.db`, the settings, the sidebar preferences, the session, the audit log, `master.vault`
and the documents are what that build writes; the same build reads the set back (`engine-connect` and `app::upgrade_compat`, its edit form
saving the search connections unchanged). The vault has a random salt and nonce: do not generate the set a second time, edit the files
that need it. By hand: `Drivers/v2/` is the v0.1.23 one with the Elasticsearch 0.1.0 record added (a catalog install, made-up digest, ids
sorted), the two markers moved on and `last-update-check-app` saying `0.1.24`; `tools/tablex-mcp/installed.json` is the v0.1.23 one at
version 0.1.19 (same 55-byte stub). What the set checks: `the_v0_1_24_set_is_at_the_schema_of_v0_1_23_and_only_holds_more_rows`
(`engine-storage`), `assert_connections` and `assert_search_secrets_of_0_1_24` (`engine-connect`),
`the_elasticsearch_driver_and_the_mcp_tool_of_v0_1_24_are_read_as_installed_...` (`engine-driver-host`), and in `tablex-gpui`
`the_search_connections_of_v0_1_24_open_in_the_edit_form_and_save_as_they_were`; everything else runs over it through `VERSIONS`.

### v0.1.25 was generated from the v0.1.25 tag

The release went out without a set, so it was made afterwards: the two generators were run on the Linux box in a checkout of the
`v0.1.25` tag, the engine-connect one with the connections and secrets of 0.1.25 (above) added and `v0.1.25` appended to its
`VERSIONS`, the app one as it is in the tag. So `tablex.db`, the settings, the sidebar preferences, the session, the audit log,
`master.vault` and the documents are what that build writes. The vault has a random salt and nonce: do not generate the set a second
time, edit the files that need it. By hand: `Drivers/v2/` is the v0.1.24 one with the Kafka and NATS 0.1.0 records added (catalog
installs, made-up digests, ids sorted), the SQL Server record moved to 0.1.3 as a catalog update writes it, the two markers moved on
and `last-update-check-app` saying `0.1.25`; `tools/tablex-mcp/installed.json` is the v0.1.24 one at version 0.1.20 (same 55-byte
stub). What the set checks: `the_v0_1_25_set_is_at_the_schema_of_v0_1_24_and_only_holds_more_rows` (`engine-storage`),
`assert_connections` and `assert_stream_secrets_of_0_1_25` (`engine-connect`), `the_kafka_and_nats_drivers_of_v0_1_25_...`
(`engine-driver-host`), and in `tablex-gpui` `the_kafka_and_nats_connections_of_v0_1_25_open_in_the_edit_form_and_save_as_they_were`;
everything else runs over it through `VERSIONS`.

### v0.1.26 was generated from the 0.1.26 tree, before its tag

The two generators (with the data added for 0.1.26, above) were run on the Linux box on the tree that became 0.1.26, so `tablex.db`,
the settings, the sidebar preferences, the session, the audit log, `master.vault` and the documents are what that build writes. The
conversation is the engine's own `Conversation` written by the app's store from a literal message list, and `SKILL.md` is a file a user
would write. The vault has a random salt and nonce: do not generate the set a second time, edit the files that need it. By hand:
`Drivers/v2/` is the v0.1.25 one with the DynamoDB 0.1.0 record added, the two markers moved on and `last-update-check-app` saying
`0.1.26`; `tools/tablex-mcp/installed.json` is the v0.1.25 one at version 0.1.21. What the set checks:
`the_v0_1_26_set_is_at_the_schema_of_v0_1_25_and_only_holds_more_rows` (`engine-storage`), `assert_connections` and
`assert_dynamodb_secrets_of_0_1_26` (`engine-connect`), `the_dynamodb_driver_and_the_mcp_tool_of_v0_1_26_...` (`engine-driver-host`),
and in `tablex-gpui` the settings, the skill, the conversation, the DynamoDB tab and the edit form (the `..._v0_1_26_...` tests).

### v0.1.22 was generated from the 0.1.22 tree, before its tag

The two generators ran on the Linux box on the tree that became 0.1.22. By hand: `Drivers/v2/` and `tools/tablex-mcp/` are the v0.1.21
ones and `last-update-check-app` says `0.1.22`. The dashboard file was written by the app generator's `Store::general` save. What the set
checks: `the_general_dashboards_of_every_release_read_and_keep_unknown_keys` (`tablex-gpui`); everything else runs over it through `VERSIONS`.

### v0.1.21 was generated from the 0.1.21 tree, before its tag

0.1.21 added no migration (the schema is still 11, `min_reader_version` 5) and no table: the new data is rows, the two generators held more
of it (the data only grows, every value of the earlier sets is still in them) and were run on the Linux box on the tree that became 0.1.21,
so `tablex.db`, the settings, the sidebar preferences, the session, the audit log, `master.vault` and the documents are what that build
writes. The vault has a random salt and nonce: do not generate the set a second time, edit the files that need it. What is new in the data:
a Firebird connection (`db_type` `firebird`, the database a path after the first `/` of the URI, `wire_crypt=required`, its password one more
sealed secret and not in the URI), one connection of each preset 0.1.21 added (OceanBase and Databend on the MySQL driver, PGlite on the
PostgreSQL one, each as the one key `preset` of `network_settings_json`), and in `settings.json` the plan viewer's Tree or Diagram choice
(`results.plan_diagram`, written only while it is on, with no row on the Settings page; the sets before read it as the Tree). By hand:
`Drivers/v2/` and `tools/tablex-mcp/` are the v0.1.20 ones (the driver store format and the tool record did not change: `tablex-mcp` stays
0.1.13), the two markers moved on and `last-update-check-app` says `0.1.21`. What the set checks:
`the_v0_1_21_set_is_at_the_schema_of_v0_1_20_and_only_holds_more_rows` (`engine-storage`), `assert_connections` and
`assert_firebird_password_of_0_1_21` (`engine-connect`),
`the_drivers_and_the_mcp_tool_of_v0_1_21_are_the_v0_1_20_ones_and_the_marker_names_0_1_21` (`engine-driver-host`), and in `tablex-gpui` the
plan choice (`the_settings_of_every_release_open_plans_as_a_tree_and_a_saved_diagram_choice_reads_back`) and the marker test, which reads the
`0.1.21` marker as the time of the check while the app is 0.1.21; everything else runs over the new set through `VERSIONS`.

### 0.1.17 adds the wallet password of an Oracle connection

`SecretKind::WalletPassword` (service `tablex.connection.wallet.password`, account: the connection's id) is a secret of its own in the
`secrets` table (one more sealed item, no schema change): the password that unlocks the key of the wallet an Oracle connection names
(`wallet=` in its URI). The saved URI never holds it any more (`walletpassword=` / `wallet_password=` is taken out when the form saves);
a connection that 0.1.16 saved with the password in its URI keeps connecting with it until it is saved once (unit tests of `records.rs`).
An older build never reads the item, and one that opens a URI without the option connects without a wallet password, as before the
connection had one. Every set before holds none (and its Oracle connection names no wallet): `assert_wallet_password_of_0_1_17`
(`engine-connect`, every set) checks that a connection without a wallet never asks the store for one. The v0.1.17 set holds the
connection "Ledger Oracle (wallet)" (`wallet=/wallets/ledger`, no password in the URI) and its wallet password
`example-wallet-password`; the check reads it back through the store, puts it into the connect URI once and takes it away with the
connection's other secrets.

### 0.1.16 adds the `ssh_profiles` table (migration 9)

The reusable SSH tunnel profiles. Every set before is checked by `the_ssh_profiles_table_of_0_1_16_comes_in_empty_and_touches_no_connection`
(`engine-storage`: the table arrives empty, no connection row is rewritten, `min_reader_version` stays so the release that wrote
the file opens it again) and `assert_inline_ssh_is_what_it_was` (`engine-connect`: a connection with its tunnel inline links to
no profile, resolves to itself and finds its saved secrets under its own account; making a profile from it and deleting the
profile again gives back the same route). The v0.1.16 set holds the profile `shared-bastion` (a bastion with a key file and
one jump host, `ssh_profiles.settings_json` in the form of a connection's network settings, no link of its own), the connection
"Billing via shared bastion" that links to it (`ssh.profileId` and `ssh.profileName` in its `network_settings_json`, with the route
as a snapshot beside it, which is what an older build connects with), and the profile's secrets under their own account
(`sshprofile:shared-bastion` and its `#jump0`, never under a connection's id). `assert_ssh_profile_and_virtual_keys_of_0_1_16`
(`engine-connect`) reads the profile, the link and the secrets and deletes the profile again (the route is copied back into the
connection); `the_v0_1_16_set_holds_rows_in_the_tables_of_migrations_9_to_11_and_opens_unchanged` (`engine-storage`) pins the row.

### 0.1.16 adds the `tasks` and `task_runs` tables (migration 10)

Saved tasks and their run history. Every set before is checked by
`the_task_tables_of_0_1_16_come_in_empty_and_change_nothing_else` (`engine-storage`: both tables arrive empty, every table that
was there keeps its rows, `min_reader_version` stays). `settings_json` and `schedule_json` are versioned JSON (`v` key) that keeps
the keys it does not know. The v0.1.16 set holds the task "Nightly cleanup" (a SQL script, daily at 02:30, written by the app's own
`spec::settings_json` and `Schedule::to_json`) and two runs of it, one that worked and a later one that failed. The app reads it in
`the_task_of_v0_1_16_reads_with_its_schedule_and_body_and_keeps_the_keys_it_does_not_know` (`tablex-gpui`), the rows in
`engine-storage`.

### 0.1.16 adds the `virtual_keys` table (migration 11)

The primary, unique and foreign keys a user declares on a table or view, kept in tablex only (never sent to the server), one row per
key, keyed by connection id + database + schema + table. Additive: `min_reader_version` stays at 5, so the release that wrote the file
opens it again and ignores the table (a connection that release deletes leaves its rows behind; connection ids are never reused).
Every set before is checked by `the_virtual_keys_table_of_0_1_16_comes_in_empty_and_changes_nothing_else` (`engine-storage`: the table
arrives empty, every table that was there keeps its rows, also after a key was declared, `min_reader_version` stays). The keys are
not part of the exported connection configuration (that file holds only name, type, URI, color and network settings). The v0.1.16 set
holds a primary and a foreign key on `public.order_exports` of the shop connection and a unique key on a database without schemas
(analytics, empty schema); `assert_ssh_profile_and_virtual_keys_of_0_1_16` (`engine-connect`) and the `engine-storage` test above
check them.

### 0.1.16 adds connection presets

A preset (TiDB, YugabyteDB, CockroachDB, TimescaleDB, Dolt, Valkey, Dragonfly, KeyDB, FerretDB) is one more key, `preset`, at the top of
`network_settings_json`; `db_type` stays the driver kind, so an older tablex opens the connection as a plain one of that kind, and a
tunnel save of that build keeps the key. No table, column or migration. `assert_presets_change_nothing_for_old_connections`
(`engine-connect`, every set) pins it: an old connection names no preset, a preset round-trips through the store beside the tunnel
settings, and removing it gives the record back. The v0.1.16 set holds a TiDB connection (MySQL driver) and a CockroachDB one
(PostgreSQL driver), checked in `assert_connections`.

### 0.1.17 adds more presets

Twelve more presets use the same key, with the same compatibility: Amazon Redshift, Neon, Supabase, Materialize and QuestDB
(PostgreSQL driver), SingleStore, StarRocks, Apache Doris and PlanetScale (MySQL driver), Azure SQL Database (SQL Server driver),
Amazon ElastiCache and Amazon MemoryDB (Redis driver). The ids are `redshift`, `neon`, `supabase`, `materialize`, `questdb`,
`singlestore`, `starrocks`, `doris`, `planetscale`, `azuresql`, `elasticache` and `memorydb`. Nothing else is stored: the preset's
quirks are not saved, they follow the id each time the connection opens, and the connect request carries them to the driver as
`quirks` (the PostgreSQL and MySQL drivers 0.1.8 and 0.1.6 read the new ones; an older driver ignores the key and every id it does not
know). `assert_presets_change_nothing_for_old_connections` loops over every preset of the build, so the new ids are in it. The v0.1.17 set
holds five of the twelve (Redshift and QuestDB on the PostgreSQL driver, StarRocks on the MySQL one, Azure SQL Database on the SQL
Server one, ElastiCache on the Redis one with a `rediss://` address, which is how the Secure switch is saved), each as the one key
`preset` in `network_settings_json` and the driver kind in `db_type`; `assert_connections` (`engine-connect`) reads them.

### 0.1.21 adds three more presets

OceanBase and Databend (MySQL driver) and PGlite (PostgreSQL driver) use the same key, with the same compatibility; the ids are
`oceanbase`, `databend` and `pglite`. Nothing else is stored: the preset's quirks follow the id each time the connection opens. The
three new ones (no Explain, no Backup, no TLS by default) are the app's and go to no driver; Databend also sends three quirks that
exist already (`no-prepared-statements`, `no-dml-limit`, `no-read-only-scope`). An older tablex that finds one of the ids reads the
connection as a plain MySQL or PostgreSQL one. `assert_presets_change_nothing_for_old_connections` loops over every preset of the
build, so the new ids are in it; the v0.1.21 set holds one of each (`PRESETS_V0_1_21`).

The PolarDB presets (`polardbmysql` on the MySQL driver, `polardbpostgres` on the PostgreSQL one) are saved the same way; their one quirk
(no TLS by default) is the app's and goes to no driver. The loop above covers them; the set holds none.

The openGauss preset (`opengauss`, on the PostgreSQL driver) is saved the same way. Its quirks are all the app's (Partitions, Backup,
Users & Privileges, Dependencies, TLS by default) and go to no driver: the driver tells an openGauss server by its `version()` when a session
opens, so a plain PostgreSQL connection to one reads its catalog too. The loop above covers it; the set holds none.

### 0.1.16 adds the optional master password

Turning it on adds one file, `master.vault`, to the app data directory (format and version in `engine_connect::vault`), moves the
master key of the `secrets` table out of the OS credential store (or `master.key`) into it, and sets `security.auto_lock_minutes` in
`settings.json` (absent reads as 0). The `secrets` table and every other table are unchanged: no migration, and a user who never
turns it on has none of this, so every set before stays valid as it is. An older tablex that opens data with the vault on finds no
master key (and no per-secret items: they are deleted when it is turned on), so connections that saved their password ask for it on
connect; it never overwrites the vault or the table. Turning the master password off puts the key back and the data reads as
before. The unit checks are `engine-connect/tests/vault_store.rs`. The v0.1.16 set is a vault-on one, made by the app's own
`KeyHomeStore::vault_enable` over the usual set: `master.vault` is 130 bytes (`TXVAULT\0`, format 1, Argon2id with 64 MiB, 3
passes, 1 lane), it holds the same fake master key as the other sets (so the sealed secrets are the same) and opens with the made-up
password `example-master-password` (`FIXTURE_PASSWORD` in `engine-connect/tests/upgrade_compat.rs`, which also documents it), a
wrong one is `WrongPassword`, `master.key` is gone and `key-home` still says `file`. `assert_vault` checks the file, that a new
process starts locked, and that the secrets (the connections' and the SSH profile's) read after the unlock.

### 0.1.16 adds the time zone settings and the column time formats

The settings and the two overrides are described above. The v0.1.16 `settings.json` has `results.datetime_zone` `UTC`,
`results.datetime_offset` `true` with `results.datetime_format` `source`, `query.mongodump_path` / `mongorestore_path`,
`navigation.partitions_under_table` `false` and `security.auto_lock_minutes` 15 (checked by
`the_files_of_v0_1_16_hold_the_time_zone_settings_the_mongo_tools_the_partitions_switch_and_the_idle_lock`, which also reads the
v0.1.15 file: none of them, defaults, and a save writes no `datetime_offset`). The connection "Reports (Berlin time)" has the overrides
`results.datetime_zone` (`Europe/Berlin`) and `connection.session_time_zone` (`+02:00`), checked in `assert_connections`. The set holds
two `column-time` documents (the shop connection with an epoch-millisecond column shown in Berlin with its offset and a date-time
column read in a named zone, the analytics connection with a column of a database without schemas), written by the app's own
`ColumnTimeDoc`; `the_column_time_documents_of_v0_1_16_read_back_and_an_earlier_set_gains_one_without_touching_its_layouts` reads them
and adds one to each earlier set. The set also holds the named diagram of the paragraph above.

### v0.1.10 was reconstructed, not generated

The generators did not exist at v0.1.10. `tablex.db` is made by `engine-storage` code that is
byte-identical to v0.1.10's (`git diff v0.1.10 -- rust-engine/crates/engine-storage` is empty). The
JSON files and the session were written by the generators of the release after it and then had
the fields removed that did not exist at v0.1.10 (`editor.vim_*` (8), `navigation.connection_double_click`,
`expand_on_connect`, `group_by_driver`, `restore_tree_state`, `show_table_stats`; in the sidebar
preferences `folder_filters` and `bookmarks`; in the session `tree`). The remaining key sets were
checked against `git show v0.1.10:<path>` for `Settings` and its five sections,
`SidebarPreferences`, `GpuiSession` and `SessionTab`. The driver store records were written by hand
from `InstalledDriverRecord` (camelCase) of v0.1.10. From the next release on, use the steps above
on the release commit.

### v0.1.9 was written by the release binary (settings, sidebar preferences, session only)

`v0.1.9/tablex/` is a small set, checked by one test of its own
(`the_files_of_v0_1_9_load_with_every_value_and_the_settings_added_since_read_as_defaults` in
`apps/tablex-gpui/src/app/upgrade_compat.rs`), not by the `VERSIONS` loops: it has no connections,
so the checks of the other test files that expect rows do not apply.

* `settings.json`: every setting of v0.1.9 away from its default, in v0.1.9's key set. It was made by
  starting the released `TableX.app` 0.1.9 with `TABLEX_DATA_DIR` (and a throwaway `HOME`) on a file
  filled from the v0.1.10 fixture minus `appearance.error_log_place`; the build read the file and
  wrote it back with the same keys (only the copy-format setting moved, from the old
  `grid-copy-default.json`), so the keys are the ones 0.1.9 itself writes.
* `sidebar-preferences.json`: the format did not change from 0.1.9 to 0.1.10, so this is the
  v0.1.10 file (no `folder_filters`, no `bookmarks`).
* `tablex.db`: created by the same 0.1.9 run (it moved a made-up `gpui-workspace-session.json` in);
  its only content is the session of two tabs. `VACUUM INTO` made it one file. The session text was
  then written out with every field of v0.1.9's `SessionTab` (the run had kept the short made-up
  file as it was), so a load and save leaves it as it is, as with a session 0.1.9 saved itself.

### 0.1.19 adds Redis Sentinels and clusters

No table, column or file changes. A Redis connection that reaches Sentinels or a cluster says so in its own saved URI, as the options
`mode` (`sentinel` or `cluster`), `master`, `nodes` (more `host:port`) and `sentinel_user`; the URI's host is the first Sentinel or seed
node, so an older tablex opens it as a single server there. The Sentinels' password is one more kind of secret, `SecretKind::SentinelPassword`
(a row of `secrets` under the connection's id, service `tablex.connection.sentinel.password`), put into the connect URI as
`sentinel_password` and never kept in the saved one. `assert_redis_deployments_of_0_1_19` (`engine-connect`, every set) pins it: the
Redis connection of an old set names no deployment and reads nothing from the store, a Sentinel URI and its secret round-trip and go with
`delete_all`, and an option a later build writes (`mode=replica&shard=2`) stays in the URI as written and reads as a single server. No set
holds a Sentinel or cluster connection: the generated sets are of released builds, and the checks above write one into each.
