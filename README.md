<p align="center"><a href="https://portsidelabs.io/sagittarion"><img src="app/assets/icon.png" width="128" alt="Sagittarion logo"></a></p>

<h1 align="center">Sagittarion</h1>

<p align="center">A fast, native SQL editor and database browser for macOS, Windows and Linux.</p>

<p align="center">
<a href="https://github.com/portside-labs/sagittarion/releases/latest"><img src="https://img.shields.io/github/v/release/portside-labs/sagittarion" alt="Latest release"></a>
<a href="https://github.com/portside-labs/sagittarion/releases/latest"><img src="https://img.shields.io/badge/platform-macOS%20%7C%20Windows%20%7C%20Linux-blue" alt="Platforms"></a>
<a href="https://github.com/portside-labs/sagittarion/actions/workflows/ci.yml"><img src="https://github.com/portside-labs/sagittarion/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
<a href="LICENSE"><img src="https://img.shields.io/github/license/portside-labs/sagittarion" alt="License"></a>
</p>

## About

Sagittarion is a free, open-source database GUI written in Rust. It is a
native app (no browser engine), built to query and scroll through millions of
rows without slowing down.

- **Fast on big results.** Rows stream into a compact column store while the
  query runs; the grid draws only what is on screen, so a 10-million-row
  result scrolls as smoothly as a 10-row one. Sorting and searching results
  run in the background.
- **A statement-aware SQL editor.** Runs the selection or the statement under
  the cursor, highlights each dialect, completes keywords, schemas, tables and
  columns as you type, capitalises keywords (or not, your choice), and marks
  where the server says an error is.
- **Saved queries.** Save the queries you keep coming back to (⌘S / Ctrl+S),
  organise them in folders, and find them again by name, folder or SQL (⌘P /
  Ctrl+P).
- **Functions, procedures, triggers and views.** Open one from the sidebar as
  a script that replaces it when run (`CREATE OR REPLACE`, `CREATE OR ALTER`,
  or a drop and create, as each database allows), or start a new one from a
  template.
- **Browse and edit tables.** Server-side paging, sorting and filtering.
  Edits, inserts and deletes are staged, shown as the SQL that will run, and
  applied together in one transaction.
- **Huge schemas.** The sidebar loads lazily and stays quick with tens of
  thousands of tables, views, indexes and functions.
- **Export** results as CSV, TSV, JSON, JSON Lines, SQL inserts or Markdown,
  or copy them in any of those formats.
- **Several connections at once.** Group and colour-code them; tabs come back
  as you left them.
- **Secure by default.** Passwords and tokens live only in the operating
  system's keychain (macOS Keychain, Windows Credential Manager, the Secret
  Service on Linux). TLS uses rustls. SSH tunnels with password, key or agent
  authentication, and host keys you confirm.

No account, no telemetry.

## Download

Get the latest version from
[Releases](https://github.com/portside-labs/sagittarion/releases/latest).

| Platform | Package |
|---|---|
| macOS 11 or newer | `Sagittarion-<version>-arm64.dmg` (Apple silicon) or `-x64.dmg` (Intel); `.zip` of the app as well |
| Windows 10 or newer (x64) | `Sagittarion-<version>-x64-setup.exe`, or the portable `.zip` |
| Linux (x64, glibc 2.35 or newer) | `sagittarion_<version>_amd64.deb` for Debian and Ubuntu, or the `.tar.gz` |

The macOS and Windows builds are not signed with a developer certificate yet.
On macOS, open the app once, then allow it under **System Settings → Privacy
& Security → Open Anyway** (or run
`xattr -dr com.apple.quarantine /Applications/Sagittarion.app`). On Windows,
choose **More info → Run anyway** if SmartScreen asks.

### Coming from Sagittarion 0.x

Version 1.0 is a ground-up rewrite in Rust that replaces the Electron app
(0.x), which is no longer maintained. It is faster, much smaller, and supports
far more databases. The AI features of 0.x (Ask, connectors, local AI
privacy) are not part of 1.0. Connections saved in 0.x are not carried over;
add them again in 1.0.

## Databases

| Database | Notes |
|---|---|
| PostgreSQL | 12 or newer |
| CockroachDB | Self-hosted clusters and CockroachDB Cloud, over TLS or an SSH tunnel |
| SQLite | Local files, or files on another machine over SSH (needs `python3` ≥ 3.5 there) |
| MySQL | Directly or through an SSH tunnel, with TLS |
| MariaDB | Directly or through an SSH tunnel, with TLS |
| MongoDB | Standalone, replica sets and Atlas (`mongodb+srv`); a mongosh-style query language |
| Redis | Redis and Valkey; run commands, browse keys of every type |
| DuckDB | Files or in-memory; Parquet and JSON readers built in |
| ClickHouse | Over the HTTP interface (port 8123/8443) |
| SQL Server | SQL Server and Azure SQL |
| Turso | libSQL over HTTP (`libsql://` / `https://` URL and auth token) |
| Snowflake | Programmatic access token or key-pair authentication |
| ODBC | Any data source with an ODBC driver: a DSN or a connection string |

Network databases can be reached through an SSH tunnel and over TLS
(`disable`, `prefer`, `require`, `verify-ca`, `verify-full`, with CA and
client certificates).

ODBC needs a driver manager: built into Windows; on macOS
`brew install unixodbc`; on Linux the `unixodbc` package. Set
`SAG_ODBC_LIBRARY` to the library's path to use a different one.

## Building from source

Sagittarion needs Rust 1.99 or newer (`rustup update stable`) and a C/C++
compiler (DuckDB is compiled in).

On Linux, install the windowing headers first, e.g. on Debian/Ubuntu:

```bash
sudo apt-get install libxkbcommon-dev libwayland-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libx11-dev libgl1-mesa-dev
```

Then:

```bash
cargo run --release
```

The binary is `target/release/sagittarion` (`sagittarion.exe` on Windows).
Set `SAG_LOG=debug` to see what it does. `packaging/` has the scripts that
turn a build into the packages above; [docs/RELEASING.md](docs/RELEASING.md)
explains how a release is made.

### Project layout

| Path | What it is |
|---|---|
| `app/` | The application: windows, sidebar, tabs, dialogs, settings |
| `crates/core` | The driver contract, the columnar result store, SQL dialects, the script splitter, export |
| `crates/grid` | The virtualized result grid widget |
| `crates/editor` | The SQL editor widget |
| `crates/connect` | Opens a saved connection (SSH, tunnels) with the right driver |
| `crates/ssh` | SSH sessions, tunnels and host-key checks |
| `crates/<database>` | One crate per database driver |
| `packaging/` | macOS app bundle and disk image, Windows installer, Linux packages |

[docs/DRIVERS.md](docs/DRIVERS.md) explains how a driver is written.

### Tests

```bash
cargo test --workspace
```

This includes end-to-end UI tests that drive the whole app headlessly: they
open an SQLite database, run queries, edit and apply changes to a table, save
and organise queries, create a trigger from a template and open its
definition, and open the settings. Run them with `SAG_UI_SNAPSHOTS=1` to save
a picture of each step in `app/snapshots/` (rendering needs a GPU or a
software Vulkan driver such as Mesa's lavapipe).

Tests that need a database server read its address from an environment
variable and are skipped when it is unset: `SAG_TEST_PG`, `SAG_TEST_CRDB`,
`SAG_TEST_MYSQL_URL`, `SAG_TEST_MARIADB_URL`, `SAG_TEST_MONGO_URL`,
`SAG_TEST_REDIS_URL`, `SAG_TEST_CLICKHOUSE_URL`, `SAG_TEST_MSSQL_URL`,
`SAG_TEST_TURSO_URL`, `SAG_TEST_ODBC_CONN` and `SAG_TEST_SSHD`. See the
header of each crate's `tests/*.rs` file, and `.github/workflows/ci.yml` for
a working set of containers. [docs/stress-schema.sql](docs/stress-schema.sql)
fills a PostgreSQL database with tens of thousands of objects, to try the
sidebar on a huge schema.

## Where things are stored

Settings, saved connections (without secrets), saved queries and trusted SSH
host keys are JSON files in the app's configuration folder:

- macOS: `~/Library/Application Support/io.Portside-Labs.Sagittarion`
- Windows: `%APPDATA%\Portside Labs\Sagittarion\config`
- Linux: `~/.config/sagittarion`

Secrets are stored in the system keychain under the service name
`Sagittarion`, and only when you tick "Save password".

## Security vulnerabilities

If you discover a security vulnerability in Sagittarion, please email
[hello@portsidelabs.io](mailto:hello@portsidelabs.io) instead of opening a
public issue.

## License

Sagittarion is open-source software licensed under the [MIT license](LICENSE).

The bundled fonts (IBM Plex Sans, JetBrains Mono, Fira Code, IBM Plex Mono and
Source Code Pro) are distributed under the SIL Open Font License 1.1.

The database logos come from Simple Icons (CC0) and Devicon (MIT); see
[assets/logos](assets/logos/README.md). They are trademarks of their owners.
