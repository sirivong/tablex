English | [简体中文](README.zh-CN.md)

<img src=".github/logo.png" align="right" width="80" height="80" alt="tablex" />

# tablex

A fast, native, cross-platform database client written in Rust with [GPUI](https://www.gpui.rs/) and [GPUI Kit](https://gpui-kit.com/).

- One native app for macOS, Linux and Windows. It is developed on macOS; the Linux and Windows builds are previews.
- Database support comes from driver plugins that the app downloads, verifies and loads at run time.
- Results travel as Apache Arrow from the driver to a virtualized grid.

![tablex in the dark and light themes](.github/screenshots/hero.png)

## Databases

<p>
<img src="https://img.shields.io/badge/PostgreSQL-4169E1?logo=postgresql&logoColor=white" alt="PostgreSQL" />
<img src="https://img.shields.io/badge/MySQL-4479A1?logo=mysql&logoColor=white" alt="MySQL" />
<img src="https://img.shields.io/badge/MariaDB-003545?logo=mariadb&logoColor=white" alt="MariaDB" />
<img src="https://img.shields.io/badge/SQL%20Server-CC2927?logo=microsoftsqlserver&logoColor=white" alt="SQL Server" />
<img src="https://img.shields.io/badge/Oracle-F80000?logo=oracle&logoColor=white" alt="Oracle" />
<img src="https://img.shields.io/badge/IBM%20Db2-054ADA?logo=ibm&logoColor=white" alt="IBM Db2" />
<img src="https://img.shields.io/badge/Firebird-F40F02?logo=firebird&logoColor=white" alt="Firebird" />
<img src="https://img.shields.io/badge/Trino-DD00A1?logo=trino&logoColor=white" alt="Trino" />
<img src="https://img.shields.io/badge/Cassandra-1287B1?logo=apachecassandra&logoColor=white" alt="Cassandra" />
<img src="https://img.shields.io/badge/ScyllaDB-6CD5E7?logo=scylladb&logoColor=black" alt="ScyllaDB" />
<img src="https://img.shields.io/badge/DynamoDB-5B6EE1" alt="Amazon DynamoDB" />
<img src="https://img.shields.io/badge/Elasticsearch-00A7A0?logo=elasticsearch&logoColor=white" alt="Elasticsearch" />
<img src="https://img.shields.io/badge/OpenSearch-2F81D8?logo=opensearch&logoColor=white" alt="OpenSearch" />
<img src="https://img.shields.io/badge/Kafka-231F20?logo=apachekafka&logoColor=white" alt="Apache Kafka" />
<img src="https://img.shields.io/badge/NATS-27AAE1?logo=natsdotio&logoColor=white" alt="NATS" />
<img src="https://img.shields.io/badge/SQLite-003B57?logo=sqlite&logoColor=white" alt="SQLite" />
<img src="https://img.shields.io/badge/DuckDB-FFF000?logo=duckdb&logoColor=black" alt="DuckDB" />
<img src="https://img.shields.io/badge/ClickHouse-FFCC01?logo=clickhouse&logoColor=black" alt="ClickHouse" />
<img src="https://img.shields.io/badge/MongoDB-47A248?logo=mongodb&logoColor=white" alt="MongoDB" />
<img src="https://img.shields.io/badge/Redis-DC382D?logo=redis&logoColor=white" alt="Redis" />
<img src="https://img.shields.io/badge/Valkey-6983FF" alt="Valkey" />
<img src="https://img.shields.io/badge/CockroachDB-6933FF?logo=cockroachlabs&logoColor=white" alt="CockroachDB" />
<img src="https://img.shields.io/badge/TiDB-DC150B?logo=tidb&logoColor=white" alt="TiDB" />
<img src="https://img.shields.io/badge/Supabase-3FCF8E?logo=supabase&logoColor=white" alt="Supabase" />
<img src="https://img.shields.io/badge/Amazon%20Redshift-8C4FFF?logo=amazonredshift&logoColor=white" alt="Amazon Redshift" />
<a href="https://tablex-org.github.io/docs/introduction.html#databases"><img src="https://img.shields.io/badge/and%20more-555555" alt="and more" /></a>
</p>

Each database has its own driver, installed from **Driver Manager** inside the app. [The full list](https://tablex-org.github.io/docs/introduction.html#databases) includes the servers and cloud services that speak one of these protocols.

## Features

- Connection tree with folders, search, SSH tunnels and import from other clients.
- Data grid with in-place editing, staged changes, filters, cell and row detail panes, copy and export.
- SQL and MongoDB editors with completion, query history and saved scripts.
- Tabs, split panes with drag and drop, a command palette, table and database diagrams.
- Dashboards of your own queries, and a server dashboard with the process list for the databases that have one.
- Schema and data compare, data transfer, import from CSV and JSON, export to CSV, JSON, XML, Excel and Parquet, backup and restore, scheduled tasks.
- Languages: English, Vietnamese and Simplified Chinese (简体中文, beta). Improvements to any translation are welcome: see [`CONTRIBUTING-translations.md`](CONTRIBUTING-translations.md).
- An AI assistant (Anthropic, OpenAI, OpenAI-compatible servers, Ollama) that reads the schema and runs queries with the access you give each connection; every statement that changes data asks first.
- `tablex-mcp`, a standalone MCP server over your saved connections, installed from Driver Manager → Tools. On macOS, run `tablex-mcp --authorize-keychain` once (or use Allow Keychain access there) so it can read saved passwords without prompting; run it once after installing, and again only if macOS asks after an update (releases are signed with a stable certificate, so an Always Allow normally survives updates). It speaks stdio, or Streamable HTTP with `--http`; see [`apps/tablex-mcp/README.md`](apps/tablex-mcp/README.md).

## Security notes

- On macOS, saved passwords and the master key live in the Keychain. On Linux (Secret Service) and Windows (Credential Manager), any program running as your user can read the stored master key without a prompt.
- An SSH tunnel listens on a local port while it is open, and other users of the same machine can connect to that port, as with `ssh -L`.

## Screenshots

<table>
  <tr>
    <td><img src=".github/screenshots/dashboards.png" alt="A dashboard of saved queries with charts and numbers" /></td>
    <td><img src=".github/screenshots/server-dashboard.png" alt="The Server Dashboard of a PostgreSQL connection" /></td>
  </tr>
  <tr>
    <td align="center">Dashboards from your own queries</td>
    <td align="center">Server Dashboard: sessions, throughput, locks, top queries</td>
  </tr>
  <tr>
    <td><img src=".github/screenshots/assistant-approval.png" alt="The assistant asking before a dangerous statement" /></td>
    <td><img src=".github/screenshots/mongodb.png" alt="A MongoDB collection in the grid" /></td>
  </tr>
  <tr>
    <td align="center">The assistant asks before any change, and says what is dangerous</td>
    <td align="center">MongoDB documents in the same grid</td>
  </tr>
  <tr>
    <td><img src=".github/screenshots/diagram.png" alt="A database diagram" /></td>
    <td><img src=".github/screenshots/data-files.png" alt="CSV, JSON and Parquet files opened as views" /></td>
  </tr>
  <tr>
    <td align="center">Database diagram</td>
    <td align="center">CSV, JSON and Parquet files as tables</td>
  </tr>
  <tr>
    <td><img src=".github/screenshots/query-history.png" alt="Query History with a failed run selected" /></td>
    <td><img src=".github/screenshots/driver-manager.png" alt="Driver Manager listing the database drivers" /></td>
  </tr>
  <tr>
    <td align="center">Query History across every connection</td>
    <td align="center">Drivers installed and updated from Driver Manager</td>
  </tr>
</table>

The screenshots use the app's built-in sample data.

## Download

macOS 12 or later: the `.dmg` for your Mac (Apple silicon or Intel) from the [latest release](https://github.com/tablex-org/tablex/releases/latest). Drag tablex to Applications. The app is not notarized yet, so confirm the first launch with right-click > **Open**. Databases are added from **Driver Manager** inside the app.

**Linux (preview)**: `tablex-<version>-linux-x86_64` or `-linux-aarch64`, as a `.tar.gz` or an `.AppImage`, from the [latest release](https://github.com/tablex-org/tablex/releases/latest). It needs glibc 2.31 or newer (Debian 11, Ubuntu 20.04, RHEL 9 and later), a Wayland or X11 session, and a Vulkan or OpenGL driver. For the AppImage run `chmod +x` on it and start it; the tarball runs from where you unpack it.

**Windows (preview)**: for Windows 10 or 11 on x86_64, or Windows 11 on Arm (`aarch64`), from the same release. Run `tablex-<version>-windows-x86_64-setup.exe` (`-windows-aarch64-setup.exe` on Arm): it installs tablex for your user (no administrator rights, nothing else to install), adds it to the Start menu and Apps > Installed apps, and a newer installer upgrades it in place; uninstalling keeps your connections and settings. Or take the portable `tablex-<version>-windows-x86_64.zip`, unzip it and run `tablex.exe`. Neither is code signed yet, so SmartScreen asks for a confirmation the first time: **More info** > **Run anyway**.

The Windows installer build updates itself from the app (**Install & Restart**). The portable zip and the Linux builds do not: the app tells you about a new release and opens its page.

## Building from source

Requirements: a recent stable Rust toolchain; on Linux the usual GPUI system packages (Wayland / X11, fontconfig, Vulkan).

```bash
# the app
cargo run -p tablex-gpui

# the drivers, built and packaged for local use (the debug app reads dist/drivers/)
rust-engine/scripts/dev-drivers.sh
```

Release-profile build and the macOS bundle:

```bash
cargo build --profile dist -p tablex-gpui
scripts/bundle-macos.sh
```

## Tests

```bash
cargo test -p tablex-gpui -p tablex-mcp
cargo test --manifest-path rust-engine/Cargo.toml
python3 -m unittest discover scripts/tests
```

Tests that need a live database are ignored by default; they read `TABLEX_TEST_*` connection strings. `rust-engine/scripts/README.md` lists the scripts that start the throwaway SSH and TLS servers some of them use.

## Layout

| Path | What |
| --- | --- |
| `apps/tablex-gpui` | The desktop app |
| `apps/tablex-mcp` | The MCP server |
| `rust-engine/crates/dbengine-*` | Driver plugins |
| `rust-engine/crates/engine-*` | Driver host, driver kit, connections, AI and agent layers |
| `rust-engine/scripts`, `scripts` | Driver packaging, release and development tooling |

## Licence

Apache-2.0 since 0.1.19; releases up to 0.1.18 were AGPL-3.0. See `LICENSE` and `NOTICE`. The name and logo are not covered by the licence: see [TRADEMARKS.md](TRADEMARKS.md). The libraries tablex is built with keep their own licences; see `licenses/`.

## Feedback

Use GitHub issues for bug reports, feature requests and development discussion.

## Support

tablex is free and open source. If it saves you time, you can support its development through [GitHub Sponsors](https://github.com/sponsors/huydangg). Companies that sponsor $100 a month get their logo here.
