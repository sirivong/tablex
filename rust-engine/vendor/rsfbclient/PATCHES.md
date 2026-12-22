# Vendored rsfbclient 0.30.0 (rsfbclient, rsfbclient-core, rsfbclient-rust)

Three copies, side by side in `vendor/`, of the crates of the Rust Firebird client at version 0.30.0
(`v0.30.0` of `fernandobatels/rsfbclient`, MIT, `LICENSE.txt` in each directory) minus their tests,
examples, native client, services API, derive macros, events tests and connection-string parser. The
Firebird driver (`dbengine-firebird`) depends on `rsfbclient` by path, with the pure Rust protocol only
(no `fbclient` library, no embedded mode). The patches below are in the three copies:

| copy | what it is |
|---|---|
| `vendor/rsfbclient-core` | types, traits, charsets, constants |
| `vendor/rsfbclient-rust` | the wire protocol (Srp / Srp256 login, ChaCha64 / ChaCha / Arc4 wire encryption, statements, blobs, arrays, cancel) |
| `vendor/rsfbclient` | the high-level API (connections, transactions, statement cache, paged cursors) |

Upstream has no release after 0.30.0 (2026-11-30), so the copy is the tag, and the one upstream
change we take is taken from `master` (patch 3); the other patches have no upstream commit. The
`Legacy_Auth` answer of `master` (#242, 2026-12-09) is not taken: Firebird 3 and later only.

1. **The user name in the attach request is normalised** (`rsfbclient-rust`, `client.rs`,
   `attach_database` and `create_database`). The user was upper-cased only in the connect packet, which
   is what the server reads with wire encryption on; with it off the server reads the name of the attach
   request, and a lower-case user failed (`login` refused). The same rule as in the connect packet is
   applied: upper case, unless the name is in double quotes.
2. **Text is read to its end whatever it holds, and a reply that could not be read closes the
   connection** (`rsfbclient-core` `Charset::decode_lossy`, `rsfbclient-rust` `wire.rs`, `xsqlda.rs`,
   `client.rs`). A text column of `CHARACTER SET NONE` carries the bytes as they were stored, which need
   not be valid in the connection's charset: the strict decode failed in the middle of a row and left
   the rest of the row on the stream, where the next call read it as its own reply (an endless row of
   misread op codes). Now text and the names of columns are decoded lossily (a byte that is no text
   is U+FFFD), `OCTETS` columns stay bytes (`SqlType::Octets`), and `NONE` is a connection charset of
   its own (`charset::NONE`). Any failure of `fetch`, `execute2` and `stream_raw` other than an error
   the server reported (a whole reply, `FbError::Sql`) closes the client
   (`RustFbClient::drop_if_out_of_step`): every later call fails with "Client not connected" instead
   of misreading the stream. `RustFbClient::is_attached` and `SimpleConnection::is_attached` tell a caller
   that it did. Tests: `wire::tests::text_that_is_no_utf8_is_read_lossily_and_octets_stay_bytes`,
   `client::out_of_step_tests`, `charset::tests`.
3. **Connect and I/O timeouts** (`rsfbclient-core` `FirebirdClientDbOps::set_io_timeout`,
   `rsfbclient-rust` `client.rs`, `rsfbclient` `Connection::set_io_timeout`,
   `SimpleConnection::set_io_timeout`). Taken from upstream's `master`, the change of 2026-12-09
   ("Bounded connect, tuned keep-alive and an opt-in I/O timeout for the pure-Rust client", #244,
   `eefed6c`), applied to the tag: the TCP connect is bounded for each address, keep-alive probes after
   30 s idle (a dead peer ends a long wait within about a minute), and `set_io_timeout` bounds every read
   and write of an attachment. Beyond upstream: the connect timeout is a setting
   (`RustFbClientAttachmentConfig::connect_timeout`, `builder.connect_timeout(..)`, default 15 s) and
   also bounds every read and write of the login, until the attachment is made. Adds the `socket2`
   dependency.
4. **The plan of a statement** (`rsfbclient-core` `FirebirdClientSqlOps::info_sql`, `StatementPlan`,
   `read_statement_plan`; `rsfbclient-rust` `info_sql`; `rsfbclient` `Statement::info_sql`,
   `Statement::plan`, `Connection::statement_plan`, `SimpleConnection::statement_plan`). A generic
   `isc_dsql_sql_info` call on a prepared statement, and the plan read with it: the legacy plan and,
   when the server answers the item (Firebird 3 and later), the explained plan. The explained plan is
   asked for apart, so a server without it does not cost the legacy plan. Test:
   `statement_info::plan_tests`.
5. **`TIME` is a time of day** (`rsfbclient-core` `SqlType::Time`, `rsfbclient-rust` `xsqlda.rs`,
   `wire.rs`, `blr.rs`, `raw.rs`). A `TIME` column was asked for as a timestamp, so the server added
   the date of the day (`2026-12-10 23:59:59.1234`). It is asked for as a `TIME` now and decoded to
   `SqlType::Time(NaiveTime)`. A `Time` parameter is sent as a timestamp on 1970-01-01, which the server
   cuts down to the time. Test: `wire::tests::a_time_column_is_a_time_of_day_without_a_date`.
6. **Fewer dependencies.** `url` and `percent-encoding` (with `idna` and the ICU crates) are gone: the
   connection-string parser (`conn_string.rs`, `from_string`) is removed, the driver parses its own URI.
   `pwhash` (and with it `blowfish`, `md5` and the rest of crypt(3)) is gone: the legacy wire protocols 10
   to 12 (plain or crypt(3) password) are no longer offered (`ProtocolVersion::OFFERED` starts at 13,
   Firebird 3), so there is no `Legacy_Auth`; a server that speaks nothing newer is told so. `rand` is
   replaced by `getrandom` for the login's key. `rsfbclient-derive` (the `IntoParams` macro), `regex`
   (not used), `rsfbclient-native` and the services API (native client only) are not part of the copy;
   the features `linking`, `dynamic_loading` and `native_client` are declared empty so the code that
   names them still reads, and stay off. Tests that need a live server (`mk_tests_default!`) are
   removed; the self-contained ones are kept.
7. **ChaCha and ChaCha64 wire encryption** (`rsfbclient-rust` `wirecrypt.rs`, `client.rs` `srp_auth`;
   was `arc4.rs`: the client spoke Arc4 only). The server's reply to the login proof lists its
   `WireCryptPlugin` and the IV of each ChaCha plugin; the client takes the first plugin of that list
   it speaks (ChaCha64, ChaCha or Arc4; a reply without a list, Firebird 3, is Arc4), sends it in
   `op_crypt` and switches both directions to it. The key of ChaCha is the SHA-256 of the login's
   session key (Arc4 uses the session key itself); ChaCha is IETF ChaCha20 (12-byte IV, 32-bit
   counter) and ChaCha64 the original (8-byte IV, 64-bit counter), both from the `chacha20` crate,
   counters from 0. A server that lists nothing the client speaks is refused with the list in the
   message. Tests: `wirecrypt::*`, and the live tests `a_server_with_one_wire_encryption_plugin_connects_with_it`
   (Firebird 4 and 5, each plugin alone with `WireCrypt = Required`).
8. **Paged cursors are public on `SimpleConnection` and carry the column descriptors**
   (`rsfbclient`, `connection/simple.rs`, `connection/paged.rs`). `query_paged` and `resume_paged_query`
   were compiled for tests only; `PagedQuery::column_descriptors()` returns what the server says about
   each output column (type, subtype, scale, length) read when the cursor was opened, so a result with
   no row still has its types.
9. **The client's wire encryption level is a setting** (`rsfbclient-rust` `WireCrypt`,
   `RustFbClientAttachmentConfig::wire_crypt`, `builder.wire_crypt(..)`). The connect packet always said
   "enabled"; it says `Disabled`, `Enabled` (the default) or `Required` now, and the server refuses a
   pair that cannot agree. Firebird 3 with no encryption (a client with `Disabled`, or a server
   with `WireCrypt = Disabled`) works since patch 21.
10. **A `BLOB` of any subtype can be read** (`rsfbclient-rust` `xsqlda.rs`, `wire.rs`). Only subtypes 0
    and 1 were, and a statement with another (`SELECT * FROM RDB$PROCEDURES` has `RDB$PROCEDURE_BLR`,
    subtype 2) failed to prepare with "Unsupported column type". Subtype 1 reads as text, every other
    as bytes.
11. **A status code the client has no message for shows its code** (`rsfbclient-rust` `wire.rs`): "Error
    message not found (gds code 335544351)" instead of a bare "Error message not found".
12. **Lints.** The three crates allow the style lints and the deprecated chrono calls their code had
   before (crate-level `#![allow(..)]` in each `lib.rs`), so `cargo clippy -D warnings` passes without
   rewriting upstream code.
13. **`wire_crypt = required` is enforced by the client** (`rsfbclient-rust` `client.rs`,
    `FirebirdWireConnection::connect`). Encryption is switched on only after the Srp login of an
    `op_cond_accept`; a peer that answered `op_accept` or `op_accept_data` carried the whole session in
    clear text even at `Required`. Now the connect fails when the level is `Required` and the stream is
    not encrypted. Test: `connect_tests::required_wire_encryption_refuses_a_peer_that_never_sets_it_up`.
14. **Any read that goes out of step closes the client** (`rsfbclient-rust` `client.rs`). Only `fetch`,
    `execute2` and `stream_raw` did (patch 2); `execute`, `prepare_statement`, `info_sql`, the
    transaction operations, the array and blob reads did not, and the next call read the rest of the
    cut reply as its own. `read_with` now sets `FirebirdWireConnection::desynced` on any error that is not
    a server error (`FbError::Sql`), and `RustFbClient::with_conn` (every call goes through it) closes
    the client when it is set: later calls fail with "Client not connected". Test:
    `out_of_step_tests::an_unexpected_op_code_closes_the_client_whichever_call_read_it`.
15. **Blobs have limits, and rows that are skipped never read theirs** (`rsfbclient-core`
    `FirebirdClientSqlOps::skip_rows` and `set_blob_limits`, `FbError::Refused`; `rsfbclient-rust`
    `client.rs`; `rsfbclient` `SimpleConnection::set_blob_limits`, `PagedQuery::skip`). The blobs of a
    fetched batch were all read before its first row was handed out, whatever the caller wanted of
    it, with no limit. Now a row keeps its blob ids (`PrefetchedRow::Parsed`) until it is asked for, and
    its blobs are read a window of rows at a time (1 row at first, doubling up to 32 blobs, so the
    look-ahead row of a page costs one or two rows' blobs, not thirty); `skip_rows` / `PagedQuery::skip` pass over rows without opening them.
    `set_blob_limits(cell, statement)` bounds one blob and all the blobs read for one executed statement:
    a blob past either is refused with `FbError::Refused` while its segments arrive (the segments already
    asked for are read, so the connection stays in step and is kept). Blobs the server inlines (up to
    64 KB) are not counted. Tests: `pipeline_tests::a_blob_over_the_cell_limit_is_refused_without_reading_it_to_its_end`,
    `the_blobs_of_a_statement_share_a_budget_charged_as_they_arrive`, `skipped_rows_never_open_their_blobs`.
16. **No environment variables.** `FB_FETCH_BATCH` (200), `FB_MAX_PROTOCOL` (19) and `FB_INLINE_BLOB_SIZE`
    (65535) were read by the client; they are constants now. (`USER` and `USERNAME`, the client's user
    name in the connect packet, are still read.)
17. **One deadline for the connect** (`rsfbclient-rust` `client.rs`: `connect_tcp_until`,
    `LoginDeadline`). The lookup of the host name (on a thread, left behind when it is too slow), the TCP
    connect to each address (an equal share of what is left), the login and the attach share the connect
    timeout: when it passes, a watchdog shuts the socket down, so a peer that answers a byte at a time
    cannot stretch the login to the sum of its reads. A cancel waits at most 2 s for the writer of the
    wire (`lock_within`) instead of for ever behind a stuck write. Test:
    `connect_tests::a_login_that_is_answered_a_byte_at_a_time_ends_at_the_deadline`.
    The peer is asked for before the socket is cloned: a clone made earlier can fail to shut down on Windows.
18. **Dates and times are converted with chrono, and `ibase` is a short list** (`rsfbclient-core`
    `date_time.rs`, `ibase.rs`). The conversions were ported from the Firebird sources (with their
    comments) and panicked on a value out of range; they are written again from the documented
    representation (`ISC_DATE`: days from 17 November 1858, `ISC_TIME`: 1/10000 s from midnight), return
    an error for a value chrono cannot hold, and are tested against known values. `ibase.rs` was the
    bindgen output of `ibase.h` (2 700 lines, almost all unused); it is now the 112 numeric constants the
    client uses, each group citing the public document it comes from. The messages of
    `rsfbclient-rust` (`consts.rs`, function `gds_to_msg`, and `firebird_status_map.txt`) come from sources
    under the InterBase Public License 1.0 and carry its notice; see `licenses/README.md`.
19. **A plan that does not fit is marked, and column names read lossily** (`rsfbclient-core`
    `statement_info.rs`). A reply cut by `isc_info_truncated` read as "no plan"; `StatementPlan::truncated`
    says so now (an item of the reply holds at most 64 KB, so a bigger buffer cannot help). The names of
    columns, fields, relations and owners of `describe_statement` are decoded lossily, like all text
    (patch 2), where a name that is no text in the connection's charset failed the statement.

20. **A statement is prepared once** (`rsfbclient` `Connection::run_statement`, `StatementRun`). The
    driver asked the server for the type of a statement that is not a plain read
    (`prepare_statement_type`), then prepared it again to run it (and a third time to describe an
    `EXECUTE PROCEDURE`). `run_statement` prepares it once and runs it the way its type says: a `SELECT`
    is only prepared (the caller opens it with `query_paged`), a procedure that returns values is run for
    its row and its columns, anything else for the rows it affected.

21. **Firebird 3 logs in without wire encryption** (`rsfbclient-rust` `client.rs`
    `read_attach_response`, `wire.rs` `build_dpb`). With no encryption Firebird 3 answers the connect
    with `op_accept_data`, `Srp` and no salt or key, and refuses an `op_cont_auth` (and a proof in the
    attach, which it has no salt for) as "unavailable database". The attach (or create) now carries
    an empty `isc_dpb_specific_auth_data`; the server answers it with `op_cont_auth` (asks for the
    public key, then the proof) and the client answers each once before it reads the `op_response`.
    A continuation that names another plugin is not followed. Firebird 4 and 5 send the salt and
    key in the accept and are unchanged. Test: `a_login_without_wire_encryption_connects`.

22. **I/O timeouts are set on the stream itself** (`rsfbclient-rust` `client.rs` `bound_io`,
    `wirecrypt.rs` `CryptStream::socket`). The limits of a statement, a probe and a disconnect were set
    on a clone of the socket, on the assumption that a clone shares them; on Windows a timeout set on a
    duplicated handle does not reach the original, so a silent server was waited for for ever. Test:
    `connect_tests::a_bounded_read_on_a_silent_peer_fails_in_time` (it hung on Windows).

All of this is small and could go upstream; drop these directories when upstream has it.
