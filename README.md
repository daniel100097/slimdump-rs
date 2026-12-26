<img src="assets/logo.svg" width="64" height="64" alt="slimdump logo">

# slimdump

Partial SQL dumps for PostgreSQL, MySQL/MariaDB and SQLite. Instead of dumping
a whole database, list the tables you want and a `WHERE` condition for each,
e.g. "only these customers and their orders". The dump contains the schema of
those tables plus the matching rows, ready to load into an empty database
(or over an earlier load: the dumped tables are dropped and recreated).

## Usage

```sh
slimdump --config dump.json --url postgres://user:pass@host/db --output out.sql
DATABASE_URL=mysql://user:pass@host/db slimdump --config dump.json > out.sql
slimdump --config dump.json --url sqlite:data.db --no-schema
```

| Option | Meaning |
| --- | --- |
| `--config <file>` | JSON config (below). |
| `--url <url>` | `postgres://` / `postgresql://`, `mysql://` / `mariadb://`, `sqlite:<path>`. Falls back to `DATABASE_URL`. Credentials belong here, never in the config. |
| `--output <file>` | Output file; default stdout. Only written if the dump succeeds. |
| `--no-schema` | Data only (`INSERT`s), for loading into a database that already has the tables. |
| `--no-drop` | No `DROP TABLE IF EXISTS` before the schema: loading fails if a table already exists. |
| `--strict` | Fail (exit 1, no output) instead of warning when dumped rows reference rows that are not in the dump. |
| `--progress` | Show table, rows, rows/s, MB written, percentage and an estimated time left on stderr. |

## Config

```json
{
  "tables": [
    { "name": "customers", "where": "id IN (1, 2, 3)" },
    { "name": "orders", "where": "customer_id IN (1, 2, 3)" },
    { "name": "countries" }
  ]
}
```

- Tables are dumped in the listed order. The order only matters with
  `--no-schema`, where parents must come before children. Tables not listed
  are not dumped. A table may be listed only once.
- `where` is raw SQL inserted verbatim into the query. It is trusted input.
  Without it, the whole table is dumped. `"where": "1 = 0"` dumps only the
  table's schema.
- Unknown fields are rejected, so a typo like `"were"` fails instead of
  silently dumping the whole table.

## What is dumped

All tables are read in one read-only snapshot transaction, so schema and rows
are consistent across tables. Values are quoted by the database itself
(`quote_nullable(col::text)`, `QUOTE(col)` / hex literals for binary columns,
`quote(col)` except for text); MySQL binary columns are fetched as raw bytes
and written as hex literals by slimdump, and SQLite text is quoted by
slimdump. In MySQL/MariaDB dumps carriage returns are written as `\r`, so the
file survives the `mysql` client, which otherwise turns CRLF into LF. SQLite
literals have no escapes, and the `sqlite3` shell drops a CR before LF too, so
SQLite text containing a carriage return or NUL is written as
`replace('a\rb', '\r', char(13))` (likewise `char(0)`). SQLite text that is
not valid UTF-8 is written as `CAST(X'..' AS TEXT)`, which keeps its bytes
only in a UTF-8 target. MySQL/MariaDB character columns in other charsets than
`utf8mb4`, `utf8mb3` and `latin1` are quoted after conversion to utf8mb4, or,
if a value does not survive that conversion byte for byte (e.g. a byte
without a Unicode mapping, which would become `?`), written as
`_binary X'..'`, which the column stores unchanged. A value that is not
NULL is never written as NULL: if the server cannot quote it (e.g. a MySQL
value whose quoted form exceeds `max_allowed_packet`), the dump fails with an
error naming the table and column. Rows are grouped into multi-row `INSERT`s
of at most 500 rows or about 1 MB (a larger single row gets a statement of its
own), written as they are read, so memory use stays flat. Generated columns
are left out of the `INSERT`s; the target recomputes them.

Session settings at the top of the file:

- **PostgreSQL**: `SET standard_conforming_strings = on`, so string literals
  in defaults, checks and indexes keep their backslashes in a target where it
  is off (as `pg_dump` does), and `SET array_nulls = on`, so `NULL` elements
  of arrays stay NULL.
- **MySQL/MariaDB**: the target's `sql_mode` is kept, minus
  `NO_BACKSLASH_ESCAPES` (the literals use backslash escapes),
  `NO_ZERO_DATE` / `NO_ZERO_IN_DATE` / `TRADITIONAL` (so `0000-00-00` loads),
  plus `NO_AUTO_VALUE_ON_ZERO` (so an `AUTO_INCREMENT` value 0 stays 0).
  Strict mode stays as the target has it. `where` is evaluated with the
  server's global `sql_mode` (so `||` means what it means in your own client,
  usually OR), and `SHOW CREATE TABLE` runs with an empty `sql_mode`, as in
  `mysqldump`.

Schema (unless `--no-schema`):

- **SQLite**: the stored `CREATE TABLE` and `CREATE INDEX` statements from
  `sqlite_master`.
- **MySQL/MariaDB**: `SHOW CREATE TABLE` (columns, keys, indexes, checks,
  foreign keys, `AUTO_INCREMENT=` counter).
- **PostgreSQL**: built from the catalog with the server's own deparsing
  functions: columns with full types, `NOT NULL`, defaults, collations,
  identity and generated columns; primary key, unique, check and exclusion
  constraints; foreign keys; indexes (including partial and expression
  indexes); enum types used by the columns; sequences owned by a column
  (`serial`). Foreign keys and indexes are added after the rows, so row order
  does not matter (self-references work). Each owned sequence is set to its
  source position (`setval`), so new rows get fresh ids.

Each dumped table is dropped before it is created (`DROP TABLE IF EXISTS`), so
the same dump can be loaded again and replaces the earlier load. MySQL/MariaDB
and SQLite drop each table right before its `CREATE TABLE`; PostgreSQL drops
all dumped tables in one statement after `BEGIN`, then the enum types the dump
creates (`DROP TYPE IF EXISTS`). There is no `CASCADE`: if a table or view
outside the dump depends on a dumped table or enum type, the PostgreSQL load
fails instead of removing it. Nothing else is dropped, and there is never
`IF NOT EXISTS`. With `--no-drop` (or `--no-schema`) there is no `DROP`: loading
fails at the `CREATE TABLE` of a table that already exists.

## Foreign keys pointing outside the dump

Before writing anything, slimdump checks every foreign key of every dumped
table in the same snapshot: how many dumped rows reference a row that is not
in the dump, because the referenced table is not listed or its `where`
excludes that row. A reference counts only when all its columns are non-NULL.
Each affected foreign key gets one line on stderr, e.g.

```
slimdump: warning: orders.customer_id -> customers.id: 12 dumped rows reference rows that are not in the dump; foreign key added NOT VALID
```

The dump is still written and exits 0. With `--strict` the same findings are
errors: all of them are reported, the exit status is 1 and no output is
written.

So that such a dump still loads (schema mode):

- **PostgreSQL**: a foreign key with dangling rows is added `NOT VALID`: it
  exists and rejects new bad rows, but the loaded rows are not checked
  (`ALTER TABLE ... VALIDATE CONSTRAINT` fails until the missing rows exist). A
  foreign key to a table that is not in the dump is omitted ("foreign key
  omitted"). Foreign keys without dangling rows are created exactly as in the
  source.
- **MySQL/MariaDB**: the file sets `FOREIGN_KEY_CHECKS = 0` before the schema
  and restores the previous value at the end (like `mysqldump`), always in
  schema mode. Table and row order therefore do not matter, and a table whose
  foreign key points at a table missing from the dump can still be created.
  Constraints are not re-checked afterwards: dangling rows stay, and new
  writes are checked normally (a key to a missing table rejects every row
  that sets it).
- **SQLite**: the file starts with `PRAGMA foreign_keys = OFF;` (before
  `BEGIN`, where it has effect), so the load works whatever the loader's
  setting. It is not switched back on: the loading connection keeps
  `foreign_keys = OFF`. `PRAGMA foreign_key_check` lists the dangling rows.

With `--no-schema` the check and the warnings (or `--strict` errors) are the
same, but the target's own constraints are in charge: the load succeeds only
if the target already contains the referenced rows.

## Progress

`--progress` prints to stderr only; the dump itself is identical. On a
terminal one line is updated about once a second, otherwise a line is printed
every 30 seconds and per finished table, plus a final summary. To estimate the
time left it first counts each table's matching rows (an extra `count(*)` pass,
only with this flag); the estimate is by row count across all tables, so it is
approximate when tables have very different row widths.

## Docker

The image is built `FROM scratch` and contains only the static binary (plus
an empty `/tmp` for SQLite's temporary files), about 6 MB.

```sh
docker build -t slimdump .

# Against a server: config and output through a bind mount.
docker run --rm -v "$PWD:/data" slimdump \
  --config /data/dump.json --url postgres://user:pass@db.example.com/app --output /data/out.sql

# Against a SQLite file.
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/data" slimdump \
  --config /data/dump.json --url sqlite:/data/app.db --output /data/out.sql
```

The container runs as root, so files it writes into a mounted directory belong
to root; pass `--user "$(id -u):$(id -g)"` to write them as yourself (the
directory must then be writable by that user). A database on the Docker host
itself is reachable with `--network host` on Linux. Pushing a `v*` tag
publishes the image to `ghcr.io/<owner>/<repo>` and creates a GitHub release
with the static Linux binary; every CI run also uploads that binary as a
workflow artifact.

## Loading and atomicity

```sh
psql -d target -f out.sql                 # add -v ON_ERROR_STOP=1 to stop at the error
mysql target < out.sql
sqlite3 -bail target.db < out.sql
```

- **PostgreSQL**: the whole file is one transaction (`BEGIN` … `COMMIT`),
  drops and schema included. A failing or truncated load leaves nothing
  behind (the old tables stay); psql keeps reading after an error but the
  aborted transaction ends in `ROLLBACK`.
- **SQLite**: the whole file is one transaction, drops included. Load with
  `sqlite3 -bail`: without it the CLI continues after an error (e.g. "table
  already exists" with `--no-drop`) and commits the remaining statements,
  duplicating rows of tables without a primary or unique key. A truncated
  file is rolled back either way.
- **MySQL/MariaDB**: DDL commits implicitly, so the `DROP`s and
  `CREATE TABLE`s come first, outside the transaction, followed by the rows in
  one transaction. The rows are all-or-nothing; the tables are not: a load
  that fails midway has already dropped the old tables, and one that fails
  during the data part leaves empty tables behind. The `mysql` client stops at
  the first error by default; with `--force` it continues, and rows of tables
  without a primary or unique key are duplicated.
- With `--no-schema`, the file is only `INSERT`s in one transaction on every
  engine, and sequences / counters in the target are not touched.
- **Packet size (MySQL/MariaDB)**: the loading server refuses any statement
  larger than its `max_allowed_packet` (16 MB default in MariaDB, 64 MB in
  MySQL 8). Normal statements stay near 1 MB, but a single row is one
  statement and binary values double in size as hex, so a row with a 10 MB
  blob needs about 20 MB: raise `max_allowed_packet` on the target (server
  setting) and in the client (`mysql --max-allowed-packet=...`) for such
  rows.

## Limitations

- Not dumped on any engine: views, triggers (deliberately: they would fire
  during the load), functions/procedures, events, comments, ownership and
  grants.
- PostgreSQL: domains, composite and range types, extension types,
  partitioning and inheritance, row security, sequences not owned by a column
  (a default using one fails to load), and non-default storage/table options
  are not reproduced. Tables are created in the target's current schema, but
  index definitions name the source schema (`public.` normally), so that
  schema must exist in the target.
- MySQL/MariaDB: `SHOW CREATE TABLE` output is engine/version specific (e.g.
  MariaDB 11 collations), so load into the same engine family.
- SQLite: the `AUTOINCREMENT` high-water mark (`sqlite_sequence`) is not
  copied; new rows get `max(id) + 1`, which does not collide but may reuse an
  id the source had already handed out.
- Table names are single identifiers in the default schema / current database;
  schema-qualified names (`other.table`) are not supported.
- With `--no-schema`, rows are inserted in the order the database returns them
  into tables whose constraints are active, so a row referring to a later row
  (self-references, or a child listed before its parent) needs a deferrable
  constraint in the target.
- On failure the exit code is non-zero and `--output` is not written. Output
  already sent to stdout lacks the final `COMMIT;`.

## License

MIT, see [LICENSE](LICENSE).
