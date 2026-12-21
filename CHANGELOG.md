# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Row cap (default 1000, `max_rows` in config.toml): rows are streamed and cut client-side at the cap; the TUI result line and `-e` output say when results were cut.
- Statement timeout (default 30 s, `statement_timeout_secs`): QueryWise stops waiting after this long and reports "query timed out after N s". The database may still finish the query, so a write may still be applied. Timed-out queries are not sent to the AI auto-fix. In safe mode on PostgreSQL the server also stops the query (`statement_timeout`). Values above 24 days are capped.

- Byte caps: one cell keeps at most 64 KiB of text (`max_cell_bytes`) and one result at most 16 MiB (`max_result_bytes`). Longer cells are cut on a character boundary and end in `… [truncated, N bytes in all]`; a result stops at the cap. `QueryResult` has `truncated_cells` and `bytes_truncated`, and the TUI result line and `-e` output say when a cap applied. The marker is added on top of the cell cap, column names are not counted, and neither key has an upper bound (a very large value effectively turns the cap off). The first row is bounded too: once it reaches the result cap, its remaining cells shrink to the marker. CSV export writes the shortened cells, and its status line says how many. Closes the gap where 1000 rows of 10 MB text were held in memory (#87).

### Fixed

- SQLite safe mode: the database layer now holds without the SQL policy. While a safe-mode statement runs, SQLite refuses `ATTACH`, `DETACH` and `VACUUM INTO` (which writes a file even on a read-only database) and any `PRAGMA` that changes a setting, including switching `query_only` off. Plain pragma reads and schema introspection still work (#84).
- SQLite: `SELECT *` no longer fails on tables with DATE, TIME, DATETIME, TIMESTAMP or BOOLEAN columns. Values are shown as SQLite stored them (#20).

## [0.1.0] - 2026-06-21

First public release. QueryWise is an AI-powered terminal database client: ask a
question in plain English, get SQL back, see results. Failed queries are
rewritten and retried automatically.

### Added

- Natural-language to SQL via Anthropic Claude, OpenAI, or local Ollama models.
- Self-healing queries: detect errors, rewrite SQL, retry.
- `:explain` (plain-English breakdown) and `:plan` (execution plan) commands.
- PostgreSQL, MySQL, and SQLite support via sqlx, with schema introspection.
- Four-panel ratatui TUI with SQL syntax highlighting.
- Persistent query history, query bookmarks (`:bookmark`, `:bookmarks`, `:run`).
- CSV export and a safe mode that blocks destructive queries.
- Fully offline operation with Ollama.

[0.1.0]: https://github.com/rohitgollarahalli/querywise/releases/tag/v0.1.0
