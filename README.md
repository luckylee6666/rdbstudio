<p align="center">
  <img src="src-tauri/icons/icon.svg" width="160" height="160" alt="rdbstudio otter holding a jade stone" />
</p>

<h1 align="center">rdbstudio</h1>

<p align="center">
  <strong>English</strong> · <a href="README.zh-CN.md">中文</a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="License: MIT" /></a>
  <a href="https://tauri.app"><img src="https://img.shields.io/badge/Tauri-2.0-blueviolet?logo=tauri" alt="Tauri" /></a>
  <a href="https://react.dev"><img src="https://img.shields.io/badge/React-18-61dafb?logo=react" alt="React" /></a>
  <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/Rust-1.88+-dea584?logo=rust" alt="Rust" /></a>
</p>

<p align="center"><strong>Modern cross-platform database GUI</strong> — A Navicat-style SQL workbench for SQLite, PostgreSQL, MySQL, Redis, Apache IoTDB, and MongoDB, built with Tauri 2 + React + sqlx.</p>

> **v0.4.0** adds MongoDB document editing, read-only Apache IoTDB queries, and visual UNION editing. macOS (Apple Silicon) and Windows x64 installers on the [Releases](https://github.com/luckylee6666/rdbstudio/releases) page.

## Features

**Query & analyze**
- SQL editor (CodeMirror 6): column-aware autocomplete, SQL formatting, snippets library
- Multi-statement scripts use a transaction by default, with failing statements pinpointed; explicit transaction control is preserved and MySQL implicit commits are reported
- Visual query builder for SQLite / PostgreSQL / MySQL: joins, nested filters, grouping/HAVING, sorting, pagination and SQL-editor handoff
- Typed named parameters, batch parameter sets and a reusable local parameter library, with native database binding
- Query cancellation mid-flight; results capped at 10k rows with an explicit truncation banner (no more frozen UI on `SELECT *`)
- **Visual EXPLAIN**: PostgreSQL / MySQL / SQLite query plans rendered as an auto-laid-out node graph, sharing the source query session
- Query history with re-run, result export as CSV / JSON / SQL INSERT
- Loaded-result profiling, pivot tables, 20 chart types, exact decimal aggregates, continuous numeric/UTC axes and calculated fields; reusable analysis configurations with explicit field mapping

**Data & schema**
- Virtualized data grid: inline editing (multi-row-match writes are rejected server-side), FK value jump, copy row as INSERT / CSV / JSON, pretty JSON cell viewer
- Table designer with live DDL preview; create table / schema, rename, truncate, duplicate structure
- ER diagram with automatic layout
- Offline relational models with ordered composite keys, named unique constraints, foreign-key actions, undo/redo and JSON interchange
- Model-to-DDL preview/export and connected-database metadata import with explicit omission review; see [model scope and limits](docs/offline-models.md)
- CSV import (batched multi-row INSERTs with per-row error reporting) and table export
- **Whole-database dump & restore**: SQLite via `VACUUM INTO`, PostgreSQL via `pg_dump`/`psql`, MySQL via `mysqldump`/`mysql` — client binaries auto-discovered, passwords never touch the command line. Failed or cancelled exports preserve existing backups. MySQL includes routines/events and hex-encoded binary values, and omits global GTID state for ordinary data restores (not replication provisioning).

**MongoDB**

Choose MongoDB and enter a single server host and port (default 27017). For authenticated connections enter a username, password, and authentication database (default `admin`). Open the document browser to select a database and collection, filter with Extended JSON, or page through results. Writable connections support inserting, replacing, and deleting individual documents. A read-only connection can browse and filter.

**Apache IoTDB (tree model)**

Choose Apache IoTDB and enter the DataNode host, native RPC port (default 6667), username and password. Expand the connection and open the IoTDB workspace to browse databases, devices and timeseries or run a single read-only `SHOW` or `SELECT`. This driver supports plain Thrift RPC in tree mode. Table mode, TLS, writes and schema design are pending.

**Redis**
- Type-aware key viewer (string / hash / list / set / zset / stream / JSON) with TTL, paginated SCAN
- In-place value editing; field/member renames run as **guarded atomic Lua scripts** (no clobbering, no lost values)

**Connections & safety**
- Connection groups (drag-and-drop), environment color tags, pin favorites
- **Read-only mode** enforced server-side across every write path — including data-modifying CTEs
- SSH tunnels (key / agent / password¹), SSL/TLS with certificate verification modes
- Passwords stored in the system keychain (macOS Keychain / Windows Credential Manager), never in config files
- Corrupt config/history files are quarantined instead of silently wiped

**Workspace**
- Tabs, editor buffers, and layout persist across restarts
- Heavy workspace panels and analysis tools load on demand while preserving query sessions and tab state
- Command palette (open any table / key / action), sidebar live filter for large schemas
- Bilingual UI (中文 / English), dark & light themes

¹ SSH password auth is macOS/Linux only; Windows uses key files or ssh-agent.

## Install

### Pre-built (unsigned)

Tagged releases publish installers to [Releases](https://github.com/luckylee6666/rdbstudio/releases):

- **macOS arm64** — `.dmg` (Apple Silicon)
- **Windows x64** — `.msi` (en-US / zh-CN) or `.exe` setup

The builds are not code-signed yet, so first launch needs one extra step:

- **macOS**: double-click shows "Apple could not verify…" → click **Done** → **System Settings → Privacy & Security** → scroll down → **Open Anyway**. (The app is ad-hoc signed, so it will *not* show the dead-end "app is damaged" dialog.)
- **Windows**: SmartScreen → **More info** → **Run anyway**. Windows 10 may prompt to install the WebView2 runtime; Windows 11 ships it.

Signed / notarized builds will land once code-signing certificates are in place.

### Build from source

Requires:
- **Rust** 1.88+ (`rustup install stable`)
- **Node** 20+ and **pnpm** 10+
- **OS deps**: see [Tauri prerequisites](https://tauri.app/start/prerequisites/)

```bash
git clone git@github.com:luckylee6666/rdbstudio.git
cd rdbstudio
pnpm install
pnpm tauri dev     # dev mode
pnpm tauri build   # release bundle in src-tauri/target/release/bundle/
```

## Keyboard shortcuts

| Action | Mac | Windows / Linux |
|---|---|---|
| Run query (or selection) | ⌘↵ | Ctrl+Enter |
| Format SQL | ⌘⇧F | Ctrl+Shift+F |
| Command palette | ⌘K | Ctrl+K |
| New query tab | ⌘T | Ctrl+T |
| Close tab | ⌘W | Ctrl+W |
| Toggle sidebar | ⌘B | Ctrl+B |
| Toggle theme | ⌘/ | Ctrl+/ |
| Editor find (CodeMirror) | ⌘F | Ctrl+F |

See **Settings → Shortcuts** in-app for the full list.

## Additional workbench capabilities

Query-tab sessions and transaction controls, multiple/pinned results, index and foreign-key editing, database objects and privileges, bounded schema/data synchronization and transfer, global data search, Excel/JSON/XML imports, form and binary editing, Redis pagination/Pub/Sub/Streams/cluster status, backup progress, and an in-app updater client.

Object tools include PostgreSQL sequence options and MySQL event schedules. Sequence values retain integer precision and restart requires confirmation; events are created disabled and use a separate enable action. Event forms support simple interval units and a single SQL statement (use `CALL` for compound logic); an unchanged legacy compound body can be preserved while editing its schedule or comment.

Table copying defaults to a native mode for a new table on the same connection and in the same schema. It supports tables without primary keys, duplicate rows, and data beyond the portable mode's 10,000-row / 16 MiB limits; rows stay inside the database instead of passing through JSON. Preview the SQL and object omissions, then copy an execution-time snapshot with phase/elapsed-time progress and cancellation before final commit or publication. SQLite/PostgreSQL use a transaction; MySQL supports InnoDB and uses a private staging table with an atomic rename. Foreign keys, triggers, sequence behavior, and cleanup permissions vary by engine; see the [copy scope and limits](docs/navicat-gap-audit.md#2026-10-18-同连接原生表复制). The existing portable mode retains its primary-key, type, and size limits.

See [the implementation and scope](docs/navicat-gap-audit.md) and [release signing setup](docs/release-signing.md) before using migrations or publishing signed updates.

## Roadmap

- Code-signed + notarized builds; auto-update channel
- More complete schema migrations for complex constraints, indexes, generated columns and partitions
- Redis cluster topology operations and transparent routing
- Streaming execution and richer progress/cancellation for large synchronization jobs

See the [Navicat comparison and review](docs/navicat-gap-audit.md) for scope and validation limits.

## Tech stack

- **Frontend**: Tauri 2 + React 18 + TypeScript + Vite 6 + Tailwind 3 + Radix UI
- **Editor**: CodeMirror 6 (`@codemirror/lang-sql`)
- **Diagrams**: `@xyflow/react` + dagre
- **State**: Zustand (persisted workspace)
- **Backend**: Rust + sqlx 0.8 (sqlite / postgres / mysql) + redis 0.27 + tokio + keyring + csv

## Contributing

1. Fork → branch → commit → PR.
2. Run `pnpm test` (Vitest) and `cd src-tauri && cargo test` before pushing.
3. Keep TypeScript `tsc --noEmit` clean — no `any` unless justified in a comment.

## License

MIT — see [LICENSE](LICENSE).

Not affiliated with PremiumSoft / Navicat. "Navicat" is a trademark of its respective owner; rdbstudio is an independent, open-source alternative inspired by its interface conventions.
