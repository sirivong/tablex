# Third-party licences

tablex is licensed under Apache-2.0 (releases up to 0.1.18: AGPL-3.0-only). The libraries it is built with keep their own licences; this
folder lists the ones its drivers bundle.

## Drivers

Every driver is tablex code and is released under Apache-2.0, like the app (drivers up to 0.1.18 were AGPL-3.0-only). Each one is built
with the client library of its database, which keeps its own licence:

| Driver | Client library it bundles | Licence of that library |
| --- | --- | --- |
| PostgreSQL | `tokio-postgres` | MIT OR Apache-2.0 |
| MySQL, MariaDB | `mysql_async` | MIT OR Apache-2.0 |
| SQLite | `rusqlite`, SQLite | MIT; SQLite is in the public domain |
| MongoDB | `mongodb` | Apache-2.0 |
| Redis | `redis` | BSD-3-Clause |
| DuckDB | `duckdb`, DuckDB | MIT |
| SQL Server | `tiberius` (vendored in `rust-engine/vendor/tiberius`, changed) | MIT OR Apache-2.0 |
| ClickHouse | none (HTTP with `ureq`) | MIT OR Apache-2.0 |
| IBM Db2 | `engine-drda` (our own clean-room DRDA client, `rust-engine/crates/engine-drda`; no IBM client libraries) | Apache-2.0 (the project's own) |
| Oracle | `oracledb` (Oracle's own pure-Rust client, vendored in `rust-engine/vendor/oracledb`, changed; no Oracle Client libraries) | UPL-1.0 OR Apache-2.0 |
| Firebird | `rsfbclient`, `rsfbclient-core`, `rsfbclient-rust` (the pure-Rust Firebird client, vendored in `rust-engine/vendor`, changed; no `fbclient` library), and what it brings in (`encoding-next` MIT, with its `encoding-next-index-*` tables CC0-1.0; `num_enum` BSD-3-Clause OR MIT OR Apache-2.0; `lru-cache` MIT OR Apache-2.0) | MIT |
| Trino | none (HTTP with `ureq`, as ClickHouse) | MIT OR Apache-2.0 |
| Cassandra, ScyllaDB | `scylla`, `scylla-cql`, `scylla-cql-core`, `scylla-macros` (ScyllaDB's Rust CQL driver; `scylla` is vendored in `rust-engine/vendor/scylla`, changed), and what it brings in (`dashmap` MIT, `darling` MIT, `rand_pcg` MIT OR Apache-2.0, `hashbrown` 0.14 MIT OR Apache-2.0) | MIT OR Apache-2.0 |
| Elasticsearch, OpenSearch | none (HTTP with `ureq`, as ClickHouse) | MIT OR Apache-2.0 |
| Kafka | `kafka-protocol` (the codecs of Kafka's wire protocol, generated from its schemas; pure Rust; vendored in `rust-engine/vendor/kafka-protocol`, changed), and what it brings in (`crc` MIT OR Apache-2.0, `crc32c` Apache-2.0 OR MIT, `crc-catalog` MIT OR Apache-2.0, `uuid`, `indexmap`, `bytes`, `anyhow`, `flate2`, `snap` BSD-3-Clause); `lz4_flex` (MIT, the LZ4 frames of messages), `ruzstd` (MIT, the Zstandard frames), `hmac` and `sha2` (SCRAM), `rustls` on `ring` (TLS) | MIT OR Apache-2.0 (`snap` BSD-3-Clause, `lz4_flex` and `ruzstd` MIT) |
| NATS | `async-nats` (the official NATS client, Apache-2.0, on `tokio-rustls` with `ring`), and what it brings in (`nkeys` and `nuid` Apache-2.0, `ed25519-dalek` and `curve25519-dalek` BSD-3-Clause, `signatory` Apache-2.0 OR MIT, `fiat-crypto` MIT OR Apache-2.0 OR BSD-1-Clause, `tryhard` and `serde_nanos` MIT OR Apache-2.0, `tokio-stream` MIT, and from the same crypto stack `ed25519`, `signature`, `der`, `pkcs8`, `spki`, `const-oid` and `pem-rfc7468`, Apache-2.0 OR MIT) | Apache-2.0 |
| DynamoDB | none (HTTP with `ureq`, as ClickHouse; requests are signed in the driver with `hmac` and `sha2`, no AWS SDK) | MIT OR Apache-2.0 |

## Pictures

The logos of the databases and where each one comes from are listed in `apps/tablex-gpui/assets/icons/PROVENANCE.md`. One of them
has a licence of its own: `dragonfly.svg` is the mark of DragonflyDB Ltd. from its
[documentation](https://github.com/dragonflydb/documentation), cropped and recoloured, under
[CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/).

The picture of Amazon DynamoDB (`dynamodb.svg`) is tablex's own drawing, under the app's licence: no AWS artwork is used.

## Vendored code

| Crate | Where | Licence | Change |
| --- | --- | --- | --- |
| `tiberius` 0.13.0 | `rust-engine/vendor/tiberius` | MIT OR Apache-2.0 | see its `PATCHES.md` |
| `scylla` 1.10.0 | `rust-engine/vendor/scylla` | MIT OR Apache-2.0 | rustls without its aws-lc default, see its `PATCHES.md` |
| `kafka-protocol` 0.18.0 | `rust-engine/vendor/kafka-protocol` | MIT OR Apache-2.0 | counts from the wire are bounded and record headers kept as sent, see its `PATCHES.md` |
| `oracledb` 26.0.0-beta.6 | `rust-engine/vendor/oracledb` | UPL-1.0 OR Apache-2.0 | see its `PATCHES.md` |
| `rsfbclient` 0.30.0, `rsfbclient-core` 0.30.0, `rsfbclient-rust` 0.30.0 | `rust-engine/vendor/rsfbclient`, `rust-engine/vendor/rsfbclient-core`, `rust-engine/vendor/rsfbclient-rust` | MIT | see `rust-engine/vendor/rsfbclient/PATCHES.md` |
| `gpui-macros` 0.3.0 | `vendor/gpui-macros` | Apache-2.0 | proc macros (build time only); test teardown changed, see its `PATCHES.md` |

## Parts of the Firebird client under the InterBase Public License

Two files of the vendored Firebird client are not MIT: they are derived from the message tables of the Firebird sources
(`msg/*.h` and `iberror_c.h`), which are subject to the InterBase Public License 1.0 (IPL, a licence based on the Mozilla Public
License 1.1; the text is at <https://www.firebirdsql.org/en/interbase-public-license/>). They came in through `rsfbclient` (MIT):

| File | What it is |
| --- | --- |
| `rust-engine/vendor/rsfbclient-rust/src/consts.rs`, function `gds_to_msg` | the text of the server's error messages, by status code |
| `rust-engine/vendor/rsfbclient-rust/src/firebird_status_map.txt` | the SQLCODE and SQLSTATE of each status code |

Both carry the IPL notice (its Exhibit A) as a header, and stay under the IPL: the rest of `rsfbclient` is MIT. The files are
public source in this repository, which is what the IPL asks of a modification; the changes are listed in
`rust-engine/vendor/rsfbclient/PATCHES.md`. The constants of the client API (`rsfbclient-core/src/ibase.rs`) and the date and time
conversions (`rsfbclient-core/src/date_time.rs`) are written from the public documentation, not from the Firebird sources.
