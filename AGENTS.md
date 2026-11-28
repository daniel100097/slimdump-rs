# AGENTS.md

`slimdump`: Rust CLI that writes partial SQL dumps (schema plus INSERTs of rows
matching per-table `WHERE` conditions from a JSON config; `--no-schema` for data
only) for PostgreSQL, MySQL/MariaDB and SQLite. Keep it small: few dependencies,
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
  and constraint behaviour; `--no-schema`, foreign-key warnings, batching,
  large MySQL blobs, MySQL carriage returns.
- `Dockerfile` – static musl build into a `scratch` image (binary + empty `/tmp`).
- `.github/workflows/ci.yml` – fmt, clippy `-D warnings`, all tests with
  postgres/mariadb services; image build + binary artifact; GHCR push on `v*` tags.

Uses `sqlx` with the `Any` driver; every cell is fetched as a text SQL literal
produced by the database, so no per-type decoding happens in Rust. The one
exception is MySQL binary columns, fetched raw and hex-encoded in Rust.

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
