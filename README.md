# SimpleDatabase Rust

[![CI](https://github.com/clancey/SimpleDatabaseRust/actions/workflows/ci.yml/badge.svg)](https://github.com/clancey/SimpleDatabaseRust/actions/workflows/ci.yml)

Rust port of the old C# `SimpleDatabase` library with a Tauri demo for smooth, grouped scrolling over SQLite-backed data.

## Workspace

- `crates/simple_database` - reusable Rust SQLite library.
- `apps/simple_database_demo` - Tauri sample app with contacts/songs datasets, grouped virtual scrolling, quick jump, cache controls, runtime debug metrics, and animated diff updates.
- The demo includes a lazy **1M Contacts** dataset that generates 1,000,000 grouped SQLite rows locally the first time it is selected.
- The demo also includes a GitHub repository sample: enter `owner/repo` or a GitHub URL, sync Issues, Pull Requests, and Discussions into a separate SQLite database for that repo, then browse each screen with local SQLite search.

## Library highlights

- `SimpleDatabase` wraps SQLite with WAL mode, table/index creation, grouped queries, flat row windows, CRUD helpers, transactions for batch inserts, and explicit typed errors.
- `TableConfig`/`TableSpec` replace C# attributes with Rust metadata for table name, primary key, group column, order column, and index creation.
- `GroupInfo` preserves the C# query descriptor concept: group/order columns, descending flags, filters, raw `FROM`/join fragments, named parameters, and limits.
- Cache limits are explicit and adjustable through `CacheConfig`; row, object, and group caches are bounded instead of waiting for OS memory warnings.
- Writes emit structured `ChangeSet` notifications with `RowChange` before/after payloads so UI layers can animate inserts, updates, deletes, and refreshes.

## Run checks

```sh
npm run setup
npm test
npm run frontend:build
```

The full million-row seed path is covered by an ignored smoke test because it intentionally creates a large temporary database:

```sh
cargo test -p simple_database_demo million_dataset_seed_creates_exact_count -- --ignored
```

## Run the Tauri demo

```sh
npm run setup
npm start
```

`npm start` and `npm run dev` launch the real Tauri desktop app. The Vite-only web server is only an internal Tauri helper exposed as `npm --prefix apps/simple_database_demo run web:dev`.

The **Add animated row** button inserts directly into SQLite. The library invalidates bounded caches, emits a `ChangeSet`, the Tauri backend forwards it as a `database-change` event, and the frontend applies the diff with insert/update/delete animations instead of resetting the whole UI.

The demo shows a runtime debug HUD while it runs, including frontend FPS, Tauri process CPU/RAM, JS heap availability, rendered DOM row count, and client row-cache size.

For GitHub sync, public Issues and Pull Requests use the REST API. Discussions use GitHub GraphQL and require a token with access to the repository; without a token the app still syncs Issues and PRs and notes that Discussions were skipped.
