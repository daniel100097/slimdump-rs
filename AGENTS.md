# AGENTS.md

`slimdump`: Rust CLI that writes partial SQL dumps (schema plus INSERTs of rows
matching per-table `WHERE` conditions from a JSON config; `--no-schema` for data
only; tables are dropped before being created unless `--no-drop`) for PostgreSQL, MySQL/MariaDB and SQLite. Keep it small: few dependencies,
no speculative features.

## Layout

- `src/main.rs` – CLI (clap), connection, snapshot transaction, dump loop.
- `src/backend.rs` – all per-engine SQL: identifier quoting, column listing,
  literal expressions, transaction start, dump header, schema DDL.
- `src/config.rs` – JSON config (`deny_unknown_fields`) + unit tests.
- `src/fk.rs` – dump-time check for foreign keys pointing outside the dump
  (warning, or error with `--strict`).
- `src/progress.rs` – `--progress` output on stderr.
- `tests/roundtrip.rs` – dump → load into empty DB → compare values, schema
  and constraint behaviour; reload over an earlier load and `--no-drop`;
  `--no-schema`, foreign-key warnings, batching, large MySQL blobs, MySQL
  carriage returns, SQLite CR/NUL and invalid UTF-8 text (and a UTF-16
  database), MySQL `sql_mode`, MySQL non-utf8mb4 charsets, PostgreSQL target
  with `standard_conforming_strings = off` / `array_nulls = off`.
- `Dockerfile` – static musl build into a `scratch` image (binary + empty `/tmp`).
- `.github/workflows/ci.yml` – fmt, clippy `-D warnings`, all tests with
  postgres/mariadb services; image build + binary artifact; GHCR push and GitHub release on `v*` tags.

Uses `sqlx` with the `Any` driver; every cell is fetched as a text SQL literal
produced by the database, so no per-type decoding happens in Rust. The
exceptions are MySQL binary columns, fetched raw and hex-encoded in Rust, and
SQLite text, fetched unquoted and quoted in Rust (`quote()` stops at NUL; in
a UTF-8 database all literals are fetched as bytes, so invalid UTF-8 text can
be written as `CAST(X'..' AS TEXT)`).

## Build and test

```sh
cargo build
cargo fmt && cargo clippy --all-targets -- -D warnings
cargo test                     # unit tests + SQLite round-trip
SLIMDUMP_TEST_POSTGRES_URL=postgres://postgres:pw@127.0.0.1:5432/postgres \
SLIMDUMP_TEST_MYSQL_URL=mysql://root:pw@127.0.0.1:3306/mysql \
  cargo test -- --include-ignored   # also PostgreSQL / MySQL / MariaDB
```

The server tests drop and recreate their own `slimdump_*` databases.
