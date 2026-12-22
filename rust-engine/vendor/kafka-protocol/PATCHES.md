# Vendored kafka-protocol 0.18.0

A copy of the `kafka-protocol` crate 0.18.0 from crates.io (MIT OR Apache-2.0, licences in this
directory) minus its `tests/` directory, lock file and dev-dependencies (the `#[cfg(test)]` modules
in the sources stay), with these changes (the reason for the copy). The workspace uses it through
`[patch.crates-io]` in `rust-engine/Cargo.toml`.

1. **A count from the wire allocates nothing it cannot fill.** Arrays, the headers and the records of
   a batch were preallocated with the number the reply claims (`Vec::with_capacity(n)`,
   `IndexMap::with_capacity(n)`, `records.reserve(n)`), and strings and byte fields with their claimed
   length (`vec![0; n]`), so a reply of a few bytes, even the unauthenticated `ApiVersions` one, could
   abort the process. A capacity is now capped by what the remaining bytes can hold
   (`bounded_capacity` in `src/protocol/buf.rs`), and a length past them is an error before the
   allocation (`src/protocol/types.rs`, `src/records.rs`).

2. **Record headers are kept as sent** (`Record::headers` in `src/records.rs`): an
   `IndexMap<StrBytes, _>` kept only the last value of a repeated name, both reading and writing, and
   one name that is not UTF-8 failed the whole batch. It is now a `Vec<(Bytes, Option<Bytes>)>` in the
   order of the wire. Of the in-source tests, `lookup_header_via_u8_slice` (a lookup by name in the
   map) is removed, and those of `src/compression/snappy.rs` build their records without `IndexMap`.
3. **A record's offset and time do not overflow** (`src/records.rs`): the batch's base plus the
   record's delta is checked (an error past the largest offset) and the time saturates.
4. **Warnings allowed** (`[lints]` in `Cargo.toml`): cargo caps the lints of a registry crate and not
   of a path one, and the generated code warns in hundreds of places. No source file changed for it.

The first three are small and could go upstream; drop this directory and the `[patch]` entry when it does.
