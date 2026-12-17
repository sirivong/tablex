# Vendored scylla 1.10.0

A copy of the `scylla` crate 1.10.0 from crates.io (MIT OR Apache-2.0, licences in this directory;
the Rust CQL driver of ScyllaDB, fully compatible with Apache Cassandra) minus its tests, benchmarks,
lock file and dev-dependencies, with one change (the reason for the copy). The workspace uses it
through `[patch.crates-io]` in `rust-engine/Cargo.toml`; `scylla-cql` and `scylla-cql-core` come from
crates.io unchanged.

1. **No aws-lc.** The `rustls-023` feature took `rustls` and `tokio-rustls` with their default
   features, which select the aws-lc-rs provider and pull `aws-lc-sys` (a C library built with CMake)
   into the driver. The copy takes both with `default-features = false` (`Cargo.toml`), so the
   provider is the caller's: the Cassandra driver passes `ring`, like every other driver, in the
   `ClientConfig` it hands to `SessionBuilder::tls_context`. No source file changed.

It is small and could go upstream; drop this directory and the `[patch]` entry when it does.
