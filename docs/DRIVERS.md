# Writing a driver

Every database backend is a crate in `crates/<name>` that implements `sag_core::Driver`
(`crates/core/src/driver.rs`). Read `crates/core/src/{driver,result,schema,config,dialect,value}.rs`
before starting: they are the contract and are not to be changed by driver work.

## Entry point

Network databases (PostgreSQL and CockroachDB, MySQL/MariaDB, MongoDB, Redis, ClickHouse, SQL Server):

```rust
pub async fn connect(config: &sag_core::ConnectionConfig, target: &sag_core::NetTarget)
    -> anyhow::Result<std::sync::Arc<dyn sag_core::Driver>>;
```

Dial `target.host:target.port`, never `config.host` directly: when the connection goes through an SSH
tunnel the app passes `127.0.0.1:<forwarded port>`. TLS must verify and send SNI for `target.tls_host`.
Secrets are in `config.secrets` (`password`, `token`, `key_passphrase`). TLS settings are in
`config.tls` (`SslMode` mirrors libpq: `Disable`, `Prefer`, `Require` = encrypt without verifying,
`VerifyCa` = verify the chain (CA file or system roots), `VerifyFull` = chain and host name).

File/URL/account databases (SQLite, DuckDB, Turso, Snowflake, ODBC):

```rust
pub async fn connect(config: &sag_core::ConnectionConfig) -> anyhow::Result<std::sync::Arc<dyn sag_core::Driver>>;
```

Kind-specific settings are in `config.options` (keys in `sag_core::opt`), read with `config.option(key)`.

## Results: performance matters

The app must load millions of rows quickly. `Driver::execute(sql, ctx)` runs **one statement** (the app
splits scripts with `sag_core::split`) and writes what it produces into `ctx`:

* rows: `let mut w = ctx.rows(columns)`; for each row call one `w.col(i).push_*()` per column
  (`push_i64`, `push_u64`, `push_f64`, `push_bool`, `push_str`, `push_text_bytes`, `push_bytes`,
  `push_null`, `push_value`), then `if !w.end_row() { break }` — `false` means the row limit
  (`ctx.max_rows`) was reached or the run was cancelled. Finish with `w.finish(more)` where `more` says
  rows were left unread. Batches are published to the UI while you stream: never collect everything
  first.
* no rows (DDL/DML): `ctx.done(affected_rows, optional_message, elapsed)`.
* several result sets (procedures): call `ctx.rows` once per set.
* errors: return `Err` (wrap server errors in `sag_core::DbError` with code/position where known).

Store values natively: integers as `push_i64`, floats as `push_f64`, booleans as `push_bool`. Exact
types (decimal, big integers that overflow i64, timestamps, UUIDs, JSON) go as text in the server's own
textual form, so nothing rounds. Set each `ColumnMeta.kind` (`ValueKind`) from real type ids where the
protocol gives them; `ColumnMeta::typed(name, type_name)` classifies a type name otherwise. Avoid
per-cell allocations in the hot loop (no `format!`, no `String` per cell when a `&str` is available).

Check `ctx.is_cancelled()` / the `end_row` result, and stop reading promptly. Implement
`Driver::cancel()` to ask the server to stop (cancel request, `KILL QUERY`, interrupt...).

## Metadata

* `catalog()`: schema (or database) names with object counts per kind, cheaply (one or two queries).
  Mark system schemas `system: true`. Set `default_schema`. `flat: true` for single-schema databases.
* `list_objects(req)`: objects of `req.kind` in `req.schema`, names only (plus `detail` like a function
  signature, `row_estimate` when cheap). Must stay fast with 100k tables.
* `table_details(table)`: columns (name, type, `ValueKind`, nullable, default, pk position,
  read-only for generated/identity-always columns), primary key, indexes, foreign keys, triggers, DDL if
  the server can give it, row estimate, comment, and `rowid` when a pseudo column can address rows.
* `definition(obj)`: source of views, functions, triggers, indexes where available.
* `capabilities()`: dialect, which `ObjectKind`s the sidebar shows, whether `apply` is supported,
  transactions, explain prefix, whether filters are SQL.

The sidebar may call metadata methods while a long query streams on the same driver. Do not let one
block the other: keep a second connection (or a pool) for metadata where the protocol needs it.

## Browsing and editing

`browse` and `count` have SQL defaults in the trait (built by `Dialect::browse_sql`/`count_sql`);
override when the dialect needs it. `apply(changes)` runs every change in **one transaction**; each
update and delete must affect exactly one row, otherwise roll back and return an error naming the
change. `Dialect::change_sql` renders the statements. Return the number of changes applied.

Honour `config.read_only` (session-level read only where the server supports it) and
`ctx.read_only` per statement where possible. Track `in_transaction()` if the server reports it.

## Tests

Unit-test everything that does not need a server. Integration tests that need a server read a URL from
an environment variable (e.g. `SAG_TEST_MYSQL_URL`) and return early (pass) when it is unset. Docker
images already cached here: `postgres:16-alpine`, `redis:7-alpine`, `clickhouse/clickhouse-server:24.8`.
Other images may need pulling; pulls from Docker Hub sometimes hang in this environment, so always use
`timeout 300 docker pull …` and carry on without the server if it fails. Name containers `sag-test-*`
and remove them when done.

## Building

Several crates are built in parallel by different people. Use your own target directory to avoid lock
contention: `CARGO_TARGET_DIR=target/agents/<crate> cargo test -p <crate>`. Only edit files in your
crate(s). Keep `cargo clippy -p <crate> --all-targets` free of warnings and run `cargo fmt -p <crate>`.
