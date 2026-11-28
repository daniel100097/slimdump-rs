//! Round-trip tests: dump a filtered subset with its schema, load it into an
//! empty database, and check the values, the schema and its behaviour there.
//! The `--no-schema` dump is also loaded into a database with a pre-created
//! schema. Further tests cover foreign keys pointing outside the dump, INSERT
//! batching and large MySQL blobs.
//!
//! The SQLite tests always run. The server tests are `#[ignore]`d and need an
//! admin URL whose user may create databases, e.g.
//!
//! ```sh
//! SLIMDUMP_TEST_POSTGRES_URL=postgres://postgres:pw@127.0.0.1:5432/postgres \
//! SLIMDUMP_TEST_MYSQL_URL=mysql://root:pw@127.0.0.1:3306/mysql \
//!     cargo test -- --include-ignored
//! ```

use sqlx::{AnyConnection, Connection, Executor, Row};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CONFIG: &str = r#"{"tables": [
    {"name": "customers", "where": "id IN (1, 2)"},
    {"name": "orders", "where": "customer_id IN (1, 2)"}
]}"#;
const FULL: &str = r#"{"tables": [{"name": "customers"}, {"name": "orders"}]}"#;
const FULL_REVERSED: &str = r#"{"tables": [{"name": "orders"}, {"name": "customers"}]}"#;

/// Value that must arrive intact: quote, backslash, newline, non-ASCII, emoji.
const NOTE: &str = "back\\slash\nünïcødé 日本 😀";

/// Expected value meaning "this statement must fail".
const FAILS: &str = "!";
/// Expected value meaning "this statement must succeed".
const OK: &str = "";

struct Case {
    schema: &'static str,
    data: &'static str,
    /// Queries returning one text value (in the last column) that must be equal
    /// on source and target: schema introspection that bypasses slimdump.
    same_schema: &'static [&'static str],
    /// Run on the pre-created `--no-schema` target before loading.
    no_schema_setup: &'static str,
    /// Run in order on the target: `(sql, expected)` where expected is a value
    /// returned by the query, [`OK`] or [`FAILS`].
    steps: &'static [(&'static str, &'static str)],
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("slimdump-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn connect(url: &str) -> AnyConnection {
    sqlx::any::install_default_drivers();
    AnyConnection::connect(url).await.unwrap()
}

async fn text(conn: &mut AnyConnection, query: &str) -> String {
    let row = sqlx::query(sqlx::AssertSqlSafe(query))
        .fetch_one(conn)
        .await
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    row.try_get(row.len() - 1).unwrap()
}

fn run_slimdump(dir: &Path, url: &str, config: &str, extra: &[&str]) -> Output {
    let config_path = dir.join("dump.json");
    std::fs::write(&config_path, config).unwrap();
    Command::new(env!("CARGO_BIN_EXE_slimdump"))
        .arg("--config")
        .arg(&config_path)
        .args(["--url", url])
        .args(extra)
        .output()
        .unwrap()
}

/// Runs slimdump, which must succeed without any warning, and returns the dump.
fn slimdump(dir: &Path, url: &str, config: &str, extra: &[&str]) -> String {
    let out = run_slimdump(dir, url, config, extra);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stderr.is_empty(),
        "slimdump: {stderr}"
    );
    String::from_utf8(out.stdout).unwrap()
}

async fn load(url: &str, dump: &str) -> Result<(), sqlx::Error> {
    // A fresh connection, dropped afterwards, so a failed load rolls back.
    let mut conn = connect(url).await;
    conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(dump.to_string())))
        .await
        .map(|_| ())
}

/// `src` gets schema and data, `dst` stays empty, `dst2` gets only the schema.
async fn roundtrip(name: &str, [src_url, dst_url, dst2_url]: [&str; 3], case: &Case) {
    let dir = temp_dir(name);
    let mut src = connect(src_url).await;
    src.execute(sqlx::raw_sql(case.schema)).await.unwrap();
    src.execute(sqlx::raw_sql(case.data)).await.unwrap();

    // Schema and data into an empty database.
    let dump = slimdump(&dir, src_url, CONFIG, &[]);
    assert!(
        !dump.contains("skip me"),
        "filtered row was dumped:\n{dump}"
    );
    // One multi-row INSERT per table.
    assert_eq!(dump.matches("INSERT INTO").count(), 2, "{dump}");
    load(dst_url, &dump)
        .await
        .unwrap_or_else(|e| panic!("loading dump failed: {e}\n{dump}"));

    // Dumping the copy must reproduce the original dump byte for byte.
    assert_eq!(slimdump(&dir, dst_url, FULL, &[]), dump);

    // Loading it again replaces the tables: no duplicated rows, and a row
    // changed in between is restored. Also with the tables in reverse order
    // (PostgreSQL: foreign keys between dumped tables in both directions).
    let reload = async |dump: &str| {
        load(dst_url, dump)
            .await
            .unwrap_or_else(|e| panic!("reloading dump failed: {e}\n{dump}"));
    };
    reload(&dump).await;
    assert_eq!(slimdump(&dir, dst_url, FULL, &[]), dump);
    let change = "UPDATE customers SET name = 'changed' WHERE id = 1";
    connect(dst_url).await.execute(change).await.unwrap();
    assert_ne!(slimdump(&dir, dst_url, FULL, &[]), dump);
    reload(&dump).await;
    assert_eq!(slimdump(&dir, dst_url, FULL, &[]), dump);
    let reversed = slimdump(&dir, dst_url, FULL_REVERSED, &[]);
    connect(dst_url).await.execute(change).await.unwrap();
    reload(&reversed).await;
    reload(&reversed).await;
    assert_eq!(slimdump(&dir, dst_url, FULL, &[]), dump);

    // `--no-drop`: the same dump without the DROPs; loading it a second time
    // must fail and change nothing.
    let no_drop = slimdump(&dir, src_url, CONFIG, &["--no-drop"]);
    let without_drops: String = dump
        .lines()
        .filter(|l| !l.starts_with("DROP "))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_eq!(no_drop, without_drops);
    assert!(!no_drop.contains("DROP"), "{no_drop}");
    assert!(
        load(dst_url, &no_drop).await.is_err(),
        "second load succeeded"
    );
    assert_eq!(slimdump(&dir, dst_url, FULL, &[]), dump);

    let mut dst = connect(dst_url).await;
    for query in case.same_schema {
        assert_eq!(
            text(&mut dst, query).await,
            text(&mut src, query).await,
            "{query}"
        );
    }
    for (sql, expected) in case.steps {
        match *expected {
            FAILS => assert!(dst.execute(*sql).await.is_err(), "should fail: {sql}"),
            OK => {
                let r = dst.execute(*sql).await;
                assert!(r.is_ok(), "{sql}: {r:?}");
            }
            _ => assert_eq!(&text(&mut dst, sql).await, expected, "{sql}"),
        }
    }

    // `--no-schema`: data only, loaded into a pre-created schema.
    let data = slimdump(&dir, src_url, CONFIG, &["--no-schema"]);
    assert!(!data.contains("CREATE") && !data.contains("DROP"), "{data}");
    assert_eq!(data.matches("INSERT INTO").count(), 2, "{data}");
    let mut dst2 = connect(dst2_url).await;
    dst2.execute(sqlx::raw_sql(case.schema)).await.unwrap();
    if !case.no_schema_setup.is_empty() {
        dst2.execute(case.no_schema_setup).await.unwrap();
    }
    load(dst2_url, &data)
        .await
        .unwrap_or_else(|e| panic!("loading data failed: {e}\n{data}"));
    assert_eq!(slimdump(&dir, dst2_url, FULL, &["--no-schema"]), data);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sqlite_roundtrip() {
    let dir = temp_dir("sqlite-db");
    let url = |db: &str| format!("sqlite:{}?mode=rwc", dir.join(db).display());
    let (src, dst, dst2) = (url("src.db"), url("dst.db"), url("dst2.db"));
    roundtrip("sqlite", [&src, &dst, &dst2], &Case {
        schema: r#"
            PRAGMA synchronous = OFF; -- fsync makes the test slow on some disks
            CREATE TABLE customers (
                id INTEGER PRIMARY KEY, name TEXT, note TEXT, data BLOB, score REAL,
                price NUMERIC, born DATE, active BOOLEAN, meta JSON, "we""ird" TEXT,
                email TEXT, region TEXT NOT NULL DEFAULT 'eu',
                created TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                name_len INTEGER GENERATED ALWAYS AS (length(name)) VIRTUAL,
                CHECK (price >= 0), UNIQUE (region, email));
            CREATE INDEX customers_name ON customers (name);
            CREATE TABLE orders (
                id INTEGER PRIMARY KEY,
                customer_id INTEGER NOT NULL REFERENCES customers(id) ON DELETE CASCADE,
                total NUMERIC, status TEXT NOT NULL DEFAULT 'new');"#,
        data: r#"
            INSERT INTO customers (id, name, note, data, score, price, born, active, meta, "we""ird", email) VALUES
                (1, 'O''Brien', 'back\slash' || char(10) || 'ünïcødé 日本 😀', X'00FF7F80', 0.1 + 0.2,
                 12.5, '2024-02-29 13:45:00', 1, '{"a": [1, "x''y"]}', 'q', 'a@x'),
                (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
                (3, 'skip me', '', X'', 0, 0, NULL, 0, NULL, NULL, NULL);
            INSERT INTO orders (id, customer_id, total) VALUES (10, 1, 9.99), (11, 3, 1), (12, 2, NULL);"#,
        no_schema_setup: "",
        same_schema: &["SELECT group_concat(type || ' ' || name || ': ' || sql, char(10)) \
                        FROM (SELECT * FROM sqlite_master ORDER BY name)"],
        steps: &[
            ("SELECT name FROM customers WHERE id = 1", "O'Brien"),
            ("SELECT note FROM customers WHERE id = 1", NOTE),
            ("SELECT hex(data) FROM customers WHERE id = 1", "00FF7F80"),
            ("SELECT CAST(score = 0.1 + 0.2 AS TEXT) FROM customers WHERE id = 1", "1"),
            ("SELECT typeof(price) || ':' || price FROM customers WHERE id = 1", "real:12.5"),
            ("SELECT CAST(born AS TEXT) FROM customers WHERE id = 1", "2024-02-29 13:45:00"),
            ("SELECT CAST(meta AS TEXT) FROM customers WHERE id = 1", r#"{"a": [1, "x'y"]}"#),
            ("SELECT \"we\"\"ird\" FROM customers WHERE id = 1", "q"),
            ("SELECT CAST(name_len AS TEXT) FROM customers WHERE id = 1", "7"),
            ("SELECT quote(name) || quote(data) FROM customers WHERE id = 2", "NULLNULL"),
            ("SELECT group_concat(id) FROM (SELECT id FROM customers ORDER BY id)", "1,2"),
            ("SELECT group_concat(id || ':' || quote(total)) FROM (SELECT * FROM orders ORDER BY id)", "10:9.99,12:NULL"),
            // Schema behaviour: defaults, fresh ids, constraints.
            ("INSERT INTO customers (name) VALUES ('new')", OK),
            ("SELECT id || ' ' || region || ' ' || (created > datetime('now', '-1 hour')) \
              FROM customers WHERE name = 'new'", "3 eu 1"),
            ("INSERT INTO orders (customer_id) VALUES (3)", OK),
            ("SELECT id || ' ' || status FROM orders WHERE customer_id = 3", "13 new"),
            ("DELETE FROM customers WHERE id = 3", OK),
            ("SELECT CAST(count(*) AS TEXT) FROM orders WHERE customer_id = 3", "0"),
            ("INSERT INTO orders (customer_id) VALUES (999)", FAILS),
            ("INSERT INTO customers (region, email) VALUES ('eu', 'a@x')", FAILS),
            ("INSERT INTO customers (price) VALUES (-1)", FAILS),
            ("INSERT INTO customers (id) VALUES (1)", FAILS),
        ],
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Creates fresh `slimdump_src` / `slimdump_dst` / `slimdump_dst2` databases
/// next to the admin URL.
async fn server_databases(admin_url: &str) -> [String; 3] {
    let mut admin = connect(admin_url).await;
    let base = admin_url.rsplit_once('/').unwrap().0;
    let dbs = ["slimdump_src", "slimdump_dst", "slimdump_dst2"];
    for db in dbs {
        for sql in [
            format!("DROP DATABASE IF EXISTS {db}"),
            format!("CREATE DATABASE {db}"),
        ] {
            admin.execute(sqlx::AssertSqlSafe(sql)).await.unwrap();
        }
    }
    dbs.map(|db| format!("{base}/{db}"))
}

#[tokio::test]
#[ignore = "needs SLIMDUMP_TEST_POSTGRES_URL"]
async fn postgres_roundtrip() {
    let admin = std::env::var("SLIMDUMP_TEST_POSTGRES_URL").expect("SLIMDUMP_TEST_POSTGRES_URL");
    let [src, dst, dst2] = server_databases(&admin).await;
    roundtrip("postgres", [&src, &dst, &dst2], &Case {
        schema: r#"
            CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy''ish');
            CREATE TABLE customers (
                id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                name text, note text, "we""ird" varchar(20), data bytea,
                price numeric(12,4) CHECK (price >= 0), ratio double precision, r real, big bigint,
                born date, seen timestamp, seen_tz timestamptz, iv interval,
                active boolean, meta json, metab jsonb, tags text[], u uuid,
                email text, region varchar(10) NOT NULL DEFAULT 'eu',
                status mood NOT NULL DEFAULT 'ok', moods mood[],
                created timestamptz NOT NULL DEFAULT now(),
                referrer_id integer REFERENCES customers(id) ON DELETE SET NULL,
                name_len integer GENERATED ALWAYS AS (length(name)) STORED,
                UNIQUE (region, email));
            CREATE INDEX customers_name_idx ON customers (name);
            CREATE INDEX customers_active_price_idx ON customers (price) WHERE active;
            CREATE INDEX customers_lower_email_idx ON customers (lower(email));
            CREATE TABLE orders (
                id serial PRIMARY KEY,
                customer_id integer NOT NULL REFERENCES customers(id) ON DELETE CASCADE,
                total numeric(10,2) CHECK (total > 0),
                status text NOT NULL DEFAULT 'new');"#,
        // Customer 1 refers to customer 2, which comes later in the dump.
        data: r#"
            SET TimeZone = 'Europe/Berlin';
            INSERT INTO customers (name, note, "we""ird", data, price, ratio, r, big, born, seen,
                                   seen_tz, iv, active, meta, metab, tags, u, email, status,
                                   moods, referrer_id) VALUES
                ('O''Brien', E'back\\slash\nünïcødé 日本 😀', 'x"y', '\x00ff7f80'::bytea,
                 12345678.1234, 0.1::float8 + 0.2::float8, 0.123456789, -9223372036854775808,
                 '2024-02-29', '1999-12-31 23:59:59.123456', '2024-06-01 12:00:00',
                 '1 year 2 mons 3 days 04:05:06', true, '{"a": [1, "x''y\\n"]}',
                 '{"k": "v\\\\"}', ARRAY['a''b', 'c,d', NULL], 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11',
                 'a@x', 'happy''ish', '{sad,ok}', 2),
                (NULL, NULL, NULL, NULL, NULL, 'NaN', NULL, NULL, NULL, NULL, NULL, NULL,
                 false, NULL, NULL, NULL, NULL, NULL, 'sad', NULL, NULL),
                ('skip me', '', '', '', 0, 0, 0, 0, 'infinity', NULL, NULL, '0', NULL,
                 'null', '[]', '{}', NULL, NULL, 'ok', NULL, 1);
            INSERT INTO orders (customer_id, total) VALUES (1, 9.99), (3, 1), (2, NULL);"#,
        // Without the schema, foreign keys already exist while rows are inserted,
        // so the forward self-reference needs a deferred constraint.
        no_schema_setup: "ALTER TABLE customers ALTER CONSTRAINT customers_referrer_id_fkey \
                          DEFERRABLE INITIALLY DEFERRED",
        same_schema: &[
            "SELECT string_agg(attrelid::regclass || '.' || attname || ' ' \
                || format_type(atttypid, atttypmod) || ' ' || attnotnull || attidentity::text \
                || attgenerated::text || coalesce(pg_get_expr(adbin, adrelid), ''), E'\\n' \
                ORDER BY attrelid::regclass::text, attnum) \
             FROM pg_attribute LEFT JOIN pg_attrdef ON adrelid = attrelid AND adnum = attnum \
             WHERE attrelid IN ('customers'::regclass, 'orders'::regclass) AND attnum > 0",
            "SELECT string_agg(conrelid::regclass || ' ' || conname || ' ' \
                || pg_get_constraintdef(oid), E'\\n' ORDER BY conrelid::regclass::text, conname) \
             FROM pg_constraint WHERE conrelid IN ('customers'::regclass, 'orders'::regclass)",
            "SELECT string_agg(pg_get_indexdef(indexrelid), E'\\n' \
                ORDER BY pg_get_indexdef(indexrelid)) FROM pg_index \
             WHERE indrelid IN ('customers'::regclass, 'orders'::regclass)",
            "SELECT string_agg(s::text, E'\\n' ORDER BY sequencename) FROM pg_sequences s",
            "SELECT string_agg(d.objid::regclass || ' ' || d.refobjid::regclass || ' ' \
                || d.refobjsubid || d.deptype::text, E'\\n' ORDER BY d.objid::regclass::text) FROM pg_depend d \
             WHERE d.classid = 'pg_class'::regclass AND d.objid IN (SELECT oid FROM pg_class WHERE relkind = 'S')",
            "SELECT string_agg(enumlabel, ',' ORDER BY enumsortorder) FROM pg_enum",
        ],
        steps: &[
            ("SELECT name FROM customers WHERE id = 1", "O'Brien"),
            ("SELECT note FROM customers WHERE id = 1", NOTE),
            ("SELECT \"we\"\"ird\" FROM customers WHERE id = 1", "x\"y"),
            ("SELECT encode(data, 'hex') FROM customers WHERE id = 1", "00ff7f80"),
            ("SELECT price::text FROM customers WHERE id = 1", "12345678.1234"),
            ("SELECT (ratio = 0.1::float8 + 0.2::float8)::text FROM customers WHERE id = 1", "true"),
            ("SELECT (r = 0.123456789::real)::text FROM customers WHERE id = 1", "true"),
            ("SELECT big::text FROM customers WHERE id = 1", "-9223372036854775808"),
            ("SELECT born::text || ' ' || seen::text FROM customers WHERE id = 1",
             "2024-02-29 1999-12-31 23:59:59.123456"),
            ("SELECT (seen_tz = '2024-06-01 10:00:00+00')::text FROM customers WHERE id = 1", "true"),
            ("SELECT iv::text FROM customers WHERE id = 1", "1 year 2 mons 3 days 04:05:06"),
            ("SELECT active::text FROM customers WHERE id = 1", "true"),
            ("SELECT meta::text FROM customers WHERE id = 1", r#"{"a": [1, "x'y\\n"]}"#),
            ("SELECT metab->>'k' FROM customers WHERE id = 1", "v\\\\"),
            ("SELECT tags::text FROM customers WHERE id = 1", r#"{a'b,"c,d",NULL}"#),
            ("SELECT u::text FROM customers WHERE id = 1", "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
            ("SELECT status || ' ' || moods::text || ' ' || referrer_id FROM customers WHERE id = 1",
             "happy'ish {sad,ok} 2"),
            ("SELECT name_len::text FROM customers WHERE id = 1", "7"),
            ("SELECT (name IS NULL AND data IS NULL)::text || ratio::text FROM customers WHERE id = 2",
             "trueNaN"),
            ("SELECT string_agg(id::text, ',' ORDER BY id) FROM customers", "1,2"),
            ("SELECT string_agg(id || ':' || coalesce(total::text, 'NULL'), ',' ORDER BY id) FROM orders",
             "1:9.99,3:NULL"),
            // Schema behaviour: defaults, fresh ids (identity and serial), constraints.
            ("INSERT INTO customers (name) VALUES ('new')", OK),
            ("SELECT id || ' ' || region || ' ' || status || ' ' || (created > now() - interval '1 hour') \
              FROM customers WHERE name = 'new'", "4 eu ok true"),
            ("INSERT INTO orders (customer_id) VALUES (4)", OK),
            ("SELECT id || ' ' || status FROM orders WHERE customer_id = 4", "4 new"),
            ("DELETE FROM customers WHERE id = 4", OK),
            ("SELECT count(*)::text FROM orders WHERE customer_id = 4", "0"),
            ("INSERT INTO orders (customer_id) VALUES (999)", FAILS),
            ("INSERT INTO customers (referrer_id) VALUES (999)", FAILS),
            ("INSERT INTO customers (region, email) VALUES ('eu', 'a@x')", FAILS),
            ("INSERT INTO customers (price) VALUES (-1)", FAILS),
            ("INSERT INTO orders (customer_id, total) VALUES (1, 0)", FAILS),
            ("INSERT INTO customers (status) VALUES ('bogus')", FAILS),
            ("INSERT INTO customers (id) VALUES (1)", FAILS),
            ("DELETE FROM customers WHERE id = 2", OK),
            ("SELECT coalesce(referrer_id::text, 'null') FROM customers WHERE id = 1", "null"),
        ],
    })
    .await;

    // A table outside the dump that depends on a dumped table makes the reload
    // fail (no CASCADE), and the transaction leaves the target unchanged.
    let dir = temp_dir("postgres-dependent");
    let dump = slimdump(&dir, &dst, FULL, &[]);
    let mut conn = connect(&dst).await;
    conn.execute(
        "CREATE TABLE extra (customer_id integer REFERENCES customers(id));
         INSERT INTO extra VALUES (1);
         UPDATE customers SET name = 'changed' WHERE id = 1",
    )
    .await
    .unwrap();
    let before = slimdump(&dir, &dst, FULL, &[]);
    assert_ne!(before, dump);
    let err = load(&dst, &dump).await.expect_err("reload succeeded");
    assert!(err.to_string().contains("depend"), "{err}");
    assert_eq!(slimdump(&dir, &dst, FULL, &[]), before);
    let fks = "SELECT count(*)::text FROM extra JOIN pg_constraint \
               ON conrelid = 'extra'::regclass AND contype = 'f'";
    assert_eq!(text(&mut conn, fks).await, "1");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
#[ignore = "needs SLIMDUMP_TEST_MYSQL_URL"]
async fn mysql_roundtrip() {
    let admin = std::env::var("SLIMDUMP_TEST_MYSQL_URL").expect("SLIMDUMP_TEST_MYSQL_URL");
    let [src, dst, dst2] = server_databases(&admin).await;
    roundtrip("mysql", [&src, &dst, &dst2], &Case {
        schema: r#"
            CREATE TABLE customers (
                id int AUTO_INCREMENT PRIMARY KEY, name varchar(100), note text,
                `we``ird` varchar(20), data varbinary(16), blob_data longblob, fixed binary(4),
                flags bit(5), price decimal(12,4), ratio double, f float, big bigint,
                ubig bigint unsigned, born date, seen datetime(6), seen_ts timestamp(3) NULL,
                t time, active boolean, meta json, kind enum('a', 'b''c'),
                email varchar(100), region varchar(10) NOT NULL DEFAULT 'eu',
                created timestamp NOT NULL DEFAULT CURRENT_TIMESTAMP,
                name_len int GENERATED ALWAYS AS (char_length(name)) VIRTUAL,
                name_up varchar(100) AS (upper(name)) STORED,
                UNIQUE KEY uq_region_email (region, email), KEY idx_name (name),
                CONSTRAINT chk_price CHECK (price >= 0)
            ) DEFAULT CHARSET = utf8mb4;
            CREATE TABLE orders (
                id int AUTO_INCREMENT PRIMARY KEY, customer_id int NOT NULL, total decimal(10,2),
                status varchar(10) NOT NULL DEFAULT 'new',
                FOREIGN KEY (customer_id) REFERENCES customers(id) ON DELETE CASCADE
            ) DEFAULT CHARSET = utf8mb4;"#,
        data: r#"
            SET time_zone = '+02:00';
            INSERT INTO customers (name, note, `we``ird`, data, blob_data, fixed, flags, price,
                                   ratio, f, big, ubig, born, seen, seen_ts, t, active, meta, kind, email) VALUES
                ('O''Brien', CONCAT('back', CHAR(92 USING utf8mb4), 'slash', CHAR(10 USING utf8mb4), 'ünïcødé 日本 😀'), 'x`y',
                 X'00FF7F80275C22', X'00000A0D5C27FF1A', X'00FF', b'10101', 12345678.1234,
                 0.1e0 + 0.2e0, 0.123456789, -9223372036854775808, 18446744073709551615,
                 '2024-02-29', '1999-12-31 23:59:59.123456', '2024-06-01 12:00:00.123',
                 '-838:59:59', true, '{"a": [1, "x''y"]}', 'b''c', 'a@x'),
                (NULL, NULL, NULL, NULL, NULL, NULL, b'0', NULL, NULL, NULL, NULL, NULL, NULL,
                 NULL, NULL, NULL, false, NULL, NULL, NULL),
                ('skip me', '', '', X'', X'', X'', NULL, 0, 0, 0, 0, 0, '2000-01-01',
                 '2000-01-01', NULL, '00:00', NULL, 'null', 'a', NULL);
            INSERT INTO orders (customer_id, total) VALUES (1, 9.99), (3, 1), (2, NULL);"#,
        no_schema_setup: "",
        same_schema: &["SHOW CREATE TABLE customers", "SHOW CREATE TABLE orders"],
        steps: &[
            ("SELECT name FROM customers WHERE id = 1", "O'Brien"),
            ("SELECT note FROM customers WHERE id = 1", NOTE),
            ("SELECT `we``ird` FROM customers WHERE id = 1", "x`y"),
            ("SELECT HEX(data) FROM customers WHERE id = 1", "00FF7F80275C22"),
            ("SELECT HEX(blob_data) FROM customers WHERE id = 1", "00000A0D5C27FF1A"),
            ("SELECT HEX(fixed) FROM customers WHERE id = 1", "00FF0000"),
            ("SELECT CONCAT(BIN(flags)) FROM customers WHERE id = 1", "10101"),
            ("SELECT CONCAT(price) FROM customers WHERE id = 1", "12345678.1234"),
            ("SELECT CONCAT(ratio = 0.1e0 + 0.2e0) FROM customers WHERE id = 1", "1"),
            ("SELECT CONCAT(f = CAST(0.123456789 AS FLOAT)) FROM customers WHERE id = 1", "1"),
            ("SELECT CONCAT(big, ' ', ubig) FROM customers WHERE id = 1",
             "-9223372036854775808 18446744073709551615"),
            ("SELECT CONCAT(born, ' ', seen) FROM customers WHERE id = 1",
             "2024-02-29 1999-12-31 23:59:59.123456"),
            ("SELECT CONCAT(UNIX_TIMESTAMP(seen_ts)) FROM customers WHERE id = 1",
             "1717236000.123"),
            ("SELECT CONCAT(t) FROM customers WHERE id = 1", "-838:59:59"),
            ("SELECT CONCAT(active) FROM customers WHERE id = 1", "1"),
            ("SELECT CAST(meta AS CHAR) FROM customers WHERE id = 1", r#"{"a": [1, "x'y"]}"#),
            ("SELECT CONCAT(kind) FROM customers WHERE id = 1", "b'c"),
            ("SELECT CONCAT(name_len, name_up) FROM customers WHERE id = 1", "7O'BRIEN"),
            ("SELECT CONCAT(name IS NULL, data IS NULL, BIN(flags)) FROM customers WHERE id = 2",
             "110"),
            ("SELECT GROUP_CONCAT(id ORDER BY id) FROM customers", "1,2"),
            ("SELECT GROUP_CONCAT(id, ':', COALESCE(total, 'NULL') ORDER BY id) FROM orders",
             "1:9.99,3:NULL"),
            // Schema behaviour: defaults, fresh ids (AUTO_INCREMENT=4 carried over), constraints.
            ("INSERT INTO customers (name) VALUES ('new')", OK),
            ("SELECT CONCAT(id, ' ', region, ' ', created > NOW() - INTERVAL 1 HOUR) \
              FROM customers WHERE name = 'new'", "4 eu 1"),
            ("INSERT INTO orders (customer_id) VALUES (4)", OK),
            ("SELECT CONCAT(id, ' ', status) FROM orders WHERE customer_id = 4", "4 new"),
            ("DELETE FROM customers WHERE id = 4", OK),
            ("SELECT CONCAT(COUNT(*)) FROM orders WHERE customer_id = 4", "0"),
            ("INSERT INTO orders (customer_id) VALUES (999)", FAILS),
            ("INSERT INTO customers (region, email) VALUES ('eu', 'a@x')", FAILS),
            ("INSERT INTO customers (price) VALUES (-1)", FAILS),
            ("INSERT INTO customers (id) VALUES (1)", FAILS),
        ],
    })
    .await;
}

const FK_SCHEMA: &str = "
    CREATE TABLE parents (id INT PRIMARY KEY, a INT NOT NULL, b INT NOT NULL, UNIQUE (a, b));
    CREATE TABLE children (
        id INT PRIMARY KEY, parent_id INT, pa INT, pb INT, boss_id INT,
        CONSTRAINT fk_parent FOREIGN KEY (parent_id) REFERENCES parents (id),
        CONSTRAINT fk_pair FOREIGN KEY (pa, pb) REFERENCES parents (a, b),
        CONSTRAINT fk_boss FOREIGN KEY (boss_id) REFERENCES children (id));
    INSERT INTO parents VALUES (1, 10, 100), (2, 20, 200);
    INSERT INTO children VALUES (1, 1, 10, 100, NULL), (2, 2, 20, 200, 1), (3, 1, 20, NULL, 2);";

const MISSING: &str = "dumped rows reference rows that are not in the dump";

/// Per scenario: config and expected warnings, where `{L}` / `{U}` stand for the
/// engine's note for a dumped / not dumped parent table. Child 3 has a
/// half-NULL `(pa, pb)`, which never counts as a reference.
const FK_SCENARIOS: [(&str, &[&str]); 4] = [
    (
        r#"{"tables": [{"name": "parents"}, {"name": "children"}]}"#,
        &[],
    ),
    (
        r#"{"tables": [{"name": "parents", "where": "id = 1"}, {"name": "children"}]}"#,
        &[
            "children.(pa, pb) -> parents.(a, b): 1 {M}; {L}",
            "children.parent_id -> parents.id: 1 {M}; {L}",
        ],
    ),
    (
        r#"{"tables": [{"name": "children"}]}"#,
        &[
            "children.(pa, pb) -> parents.(a, b): 2 {M}; {U}",
            "children.parent_id -> parents.id: 3 {M}; {U}",
        ],
    ),
    (
        r#"{"tables": [{"name": "parents"}, {"name": "children", "where": "id >= 2"}]}"#,
        &["children.boss_id -> children.id: 1 {M}; {L}"],
    ),
];

struct FkEngine {
    /// Notes for a dumped / not dumped parent table.
    notes: (&'static str, &'static str),
    /// Query describing the target's foreign keys, and its expected value per scenario.
    state: (&'static str, [&'static str; 4]),
    /// Whether an orphan row is rejected in the target, per scenario.
    orphan_rejected: [bool; 4],
}

fn lines(stderr: &[u8]) -> Vec<String> {
    let mut lines: Vec<String> = String::from_utf8_lossy(stderr)
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    lines
}

/// `fresh(name)` returns the URL of a new empty database.
async fn fk_scenarios<F: AsyncFn(&str) -> String>(name: &str, fresh: F, engine: FkEngine) {
    let dir = temp_dir(name);
    let src = fresh("fk_src").await;
    connect(&src).await.execute(FK_SCHEMA).await.unwrap();
    for (i, (config, warnings)) in FK_SCENARIOS.iter().enumerate() {
        let expected = |prefix: &str, with_note: bool| -> Vec<String> {
            let mut v: Vec<String> = warnings
                .iter()
                .map(|w| {
                    let w = w.replace("{M}", MISSING);
                    let w = if with_note {
                        w
                    } else {
                        w.split("; ").next().unwrap().to_string()
                    };
                    format!(
                        "{prefix}{}",
                        w.replace("{L}", engine.notes.0)
                            .replace("{U}", engine.notes.1)
                    )
                })
                .collect();
            v.sort();
            v
        };

        // Default: warnings, exit 0, and the dump loads into an empty database.
        let out = run_slimdump(&dir, &src, config, &[]);
        assert!(out.status.success(), "scenario {i}");
        assert_eq!(
            lines(&out.stderr),
            expected("slimdump: warning: ", true),
            "scenario {i}"
        );
        let dump = String::from_utf8(out.stdout).unwrap();
        let dst = fresh("fk_dst").await;
        load(&dst, &dump)
            .await
            .unwrap_or_else(|e| panic!("scenario {i}: {e}\n{dump}"));
        let mut conn = connect(&dst).await;
        assert_eq!(
            text(&mut conn, engine.state.0).await,
            engine.state.1[i],
            "scenario {i}"
        );
        let orphan = conn
            .execute("INSERT INTO children (id, parent_id) VALUES (99, 999)")
            .await;
        assert_eq!(
            orphan.is_err(),
            engine.orphan_rejected[i],
            "scenario {i}: {orphan:?}"
        );
        if i == 0 {
            // A clean subset reproduces the schema exactly (no NOT VALID, nothing omitted).
            assert_eq!(slimdump(&dir, &dst, config, &[]), dump);
        }

        // --strict: every dangling key reported, non-zero exit, no output file.
        let file = dir.join("strict.sql");
        let file_arg = file.to_str().unwrap();
        let out = run_slimdump(&dir, &src, config, &["--strict", "--output", file_arg]);
        assert_eq!(out.status.success(), warnings.is_empty(), "scenario {i}");
        assert_eq!(file.exists(), warnings.is_empty(), "scenario {i}");
        let _ = std::fs::remove_file(&file);
        if !warnings.is_empty() {
            let mut want = expected("slimdump: error: ", false);
            want.push(format!(
                "slimdump: error: {} foreign keys reference rows that are not in the dump (--strict)",
                warnings.len()
            ));
            want.sort();
            assert_eq!(lines(&out.stderr), want, "scenario {i}");
        }
    }

    // --no-schema: warnings say that the target must already have the rows.
    let out = run_slimdump(&dir, &src, FK_SCENARIOS[1].0, &["--no-schema"]);
    assert!(out.status.success());
    let note = "the load works only if the target already contains the referenced rows";
    for line in lines(&out.stderr) {
        assert!(
            line.starts_with("slimdump: warning: ") && line.ends_with(note),
            "{line}"
        );
    }
    assert_eq!(lines(&out.stderr).len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sqlite_foreign_keys() {
    let dir = temp_dir("sqlite-fk");
    let n = std::sync::atomic::AtomicUsize::new(0);
    let fresh = async |name: &str| {
        let i = n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!(
            "sqlite:{}?mode=rwc",
            dir.join(format!("{name}{i}.db")).display()
        )
    };
    let note = "loaded with foreign_keys = OFF";
    let keys = "SELECT CAST(count(*) AS TEXT) FROM pragma_foreign_key_list('children')";
    fk_scenarios(
        "sqlite-fk-run",
        fresh,
        FkEngine {
            notes: (note, note),
            state: (keys, ["4", "4", "4", "4"]), // one row per column pair
            // A missing parent table makes every insert fail ("no such table").
            orphan_rejected: [true, true, true, true],
        },
    )
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}

async fn server_fresh(admin_url: &str, name: &str) -> String {
    let mut admin = connect(admin_url).await;
    let db = format!("slimdump_{name}");
    for sql in [
        format!("DROP DATABASE IF EXISTS {db}"),
        format!("CREATE DATABASE {db}"),
    ] {
        admin.execute(sqlx::AssertSqlSafe(sql)).await.unwrap();
    }
    format!("{}/{db}", admin_url.rsplit_once('/').unwrap().0)
}

#[tokio::test]
#[ignore = "needs SLIMDUMP_TEST_POSTGRES_URL"]
async fn postgres_foreign_keys() {
    let admin = std::env::var("SLIMDUMP_TEST_POSTGRES_URL").expect("SLIMDUMP_TEST_POSTGRES_URL");
    let state = "SELECT string_agg(conname || ':' || convalidated, ',' ORDER BY conname) \
                 FROM pg_constraint WHERE contype = 'f'";
    fk_scenarios(
        "postgres-fk",
        async |name: &str| server_fresh(&admin, name).await,
        FkEngine {
            notes: ("foreign key added NOT VALID", "foreign key omitted"),
            state: (
                state,
                [
                    "fk_boss:true,fk_pair:true,fk_parent:true",
                    "fk_boss:true,fk_pair:false,fk_parent:false",
                    "fk_boss:true",
                    "fk_boss:false,fk_pair:true,fk_parent:true",
                ],
            ),
            orphan_rejected: [true, true, false, true],
        },
    )
    .await;
}

#[tokio::test]
#[ignore = "needs SLIMDUMP_TEST_MYSQL_URL"]
async fn mysql_foreign_keys() {
    let admin = std::env::var("SLIMDUMP_TEST_MYSQL_URL").expect("SLIMDUMP_TEST_MYSQL_URL");
    let note = "loaded with FOREIGN_KEY_CHECKS = 0";
    let state = "SELECT CAST(GROUP_CONCAT(CONSTRAINT_NAME ORDER BY CONSTRAINT_NAME) AS CHAR) \
                 FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = DATABASE()";
    let all = "fk_boss,fk_pair,fk_parent";
    fk_scenarios(
        "mysql-fk",
        async |name: &str| server_fresh(&admin, name).await,
        FkEngine {
            notes: (note, note),
            state: (state, [all, all, all, all]),
            // Scenario 2: the key points at a table that does not exist.
            orphan_rejected: [true, true, true, true],
        },
    )
    .await;
}

/// Multi-row INSERT batching: 500 rows or 1 MiB per statement.
#[tokio::test]
async fn sqlite_batches() {
    let dir = temp_dir("sqlite-batches");
    let src = format!("sqlite:{}?mode=rwc", dir.join("src.db").display());
    connect(&src)
        .await
        .execute(
            "PRAGMA synchronous = OFF;
             CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1234)
             INSERT INTO t SELECT i, 'row ' || i || ' it''s' FROM n;
             CREATE TABLE w (id INTEGER PRIMARY KEY, v TEXT);
             INSERT INTO w VALUES (1, hex(zeroblob(300000))), (2, hex(zeroblob(300000))),
                 (3, hex(zeroblob(300000))), (4, hex(zeroblob(1000000))), (5, 'small');",
        )
        .await
        .unwrap();
    // (table, where, statements, rows); rows 1-3 of `w` are 600 kB each (one statement
    // each), row 4 is 2 MB (alone), row 5 is small (new statement after the big one).
    let cases = [
        ("t", "id < 1", 0, 0),
        ("t", "id <= 1", 1, 1),
        ("t", "id <= 500", 1, 500),
        ("t", "id <= 501", 2, 501),
        ("t", "id <= 1234", 3, 1234),
        ("w", "id <= 5", 5, 5),
    ];
    for (i, (table, filter, statements, rows)) in cases.into_iter().enumerate() {
        let config = format!(r#"{{"tables": [{{"name": "{table}", "where": "{filter}"}}]}}"#);
        let dump = slimdump(&dir, &src, &config, &[]);
        assert_eq!(dump.matches("INSERT INTO").count(), statements, "{config}");
        let dst = format!(
            "sqlite:{}?mode=rwc",
            dir.join(format!("dst{i}.db")).display()
        );
        load(&dst, &dump).await.unwrap();
        let query = format!("SELECT CAST(count(*) AS TEXT) FROM {table}");
        assert_eq!(
            text(&mut connect(&dst).await, &query).await,
            rows.to_string()
        );
        let all = format!(r#"{{"tables": [{{"name": "{table}"}}]}}"#);
        assert_eq!(slimdump(&dir, &dst, &all, &[]), dump, "{config}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: MySQL's HEX() returns NULL for results over max_allowed_packet,
/// which was written as NULL. Binary values are now hex-encoded by slimdump.
#[tokio::test]
#[ignore = "needs SLIMDUMP_TEST_MYSQL_URL"]
async fn mysql_large_blob() {
    let admin = std::env::var("SLIMDUMP_TEST_MYSQL_URL").expect("SLIMDUMP_TEST_MYSQL_URL");
    let src = server_fresh(&admin, "blob_src").await;
    let mut conn = connect(&src).await;
    let packet: usize = text(&mut conn, "SELECT CAST(@@max_allowed_packet AS CHAR)")
        .await
        .parse()
        .unwrap();
    let blob: Vec<u8> = (0..packet / 2 + 1024)
        .map(|i| (i * 7 % 256) as u8)
        .collect();
    conn.execute("CREATE TABLE b (id INT PRIMARY KEY, data LONGBLOB)")
        .await
        .unwrap();
    sqlx::query("INSERT INTO b VALUES (1, ?), (2, NULL)")
        .bind(blob.clone())
        .execute(&mut conn)
        .await
        .unwrap();
    let dir = temp_dir("mysql-blob");
    let dump = slimdump(
        &dir,
        &src,
        r#"{"tables": [{"name": "b"}]}"#,
        &["--no-schema"],
    );
    let hex: String = blob.iter().map(|b| format!("{b:02X}")).collect();
    assert!(
        dump.contains(&format!("('1', X'{hex}')")),
        "blob not dumped intact"
    );
    assert!(dump.contains("('2', NULL)"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: QUOTE() leaves carriage returns raw, and the `mysql` client
/// (without `--binary-mode`) turned CRLF inside values into LF on restore.
#[tokio::test]
#[ignore = "needs SLIMDUMP_TEST_MYSQL_URL"]
async fn mysql_carriage_returns() {
    let admin = std::env::var("SLIMDUMP_TEST_MYSQL_URL").expect("SLIMDUMP_TEST_MYSQL_URL");
    let values = [
        "a\r\nb",
        "a\rb",
        "a\\rb",
        "a\\\r\nb",
        "a\r",
        "\r\none\r\ntwo\r\n\r\n",
    ];
    let src = server_fresh(&admin, "crlf_src").await;
    let mut conn = connect(&src).await;
    conn.execute("CREATE TABLE t (id INT PRIMARY KEY, txt TEXT, vc VARCHAR(100))")
        .await
        .unwrap();
    for (id, v) in values.iter().enumerate() {
        sqlx::query("INSERT INTO t VALUES (?, ?, ?)")
            .bind(id as i32)
            .bind(*v)
            .bind(*v)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let dir = temp_dir("mysql-crlf");
    let dump = slimdump(&dir, &src, r#"{"tables": [{"name": "t"}]}"#, &[]);
    assert!(!dump.contains('\r'), "raw carriage return in dump:\n{dump}");

    // What the `mysql` client does to its input.
    let dst = server_fresh(&admin, "crlf_dst").await;
    load(&dst, &dump.replace("\r\n", "\n")).await.unwrap();
    let query = "SELECT CAST(GROUP_CONCAT(HEX(txt), ':', HEX(vc) ORDER BY id) AS CHAR) FROM t";
    let expected: Vec<String> = values
        .iter()
        .map(|v| {
            let hex: String = v.bytes().map(|b| format!("{b:02X}")).collect();
            format!("{hex}:{hex}")
        })
        .collect();
    assert_eq!(
        text(&mut connect(&dst).await, query).await,
        expected.join(",")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `typeof:hex` of every column of every row of `t`, ordered by `id` (SQLite).
const SQLITE_ROWS: &str = "SELECT group_concat(r, ',') FROM (SELECT id || ':' || typeof(v) || ':' \
    || hex(v) || ':' || typeof(n) || ':' || hex(n) AS r FROM t ORDER BY id)";

/// Regression: the `sqlite3` shell drops a CR that precedes the LF ending an
/// input line, and `quote()` stops at an embedded NUL. Both are written as
/// `replace(..., char(13))` / `replace(..., char(0))`.
#[tokio::test]
async fn sqlite_carriage_returns_and_nul() {
    let dir = temp_dir("sqlite-crnul");
    let src = format!("sqlite:{}?mode=rwc", dir.join("src.db").display());
    let many = "line\r\n".repeat(3000);
    let values = [
        "a\r\nb",
        "a\rb",
        "a\r",
        "\r\n",
        "a\\\r\nb",
        "a\\rb",
        &many,
        "a\0b",
        "\0",
        "a\0",
        "x\r\0y\r\n\0",
        // The default tokens as literal characters, next to the real characters.
        "\\r\\r_\r\\0\0'",
    ];
    let mut conn = connect(&src).await;
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v, n INTEGER)")
        .await
        .unwrap();
    for (id, v) in values.iter().enumerate() {
        sqlx::query("INSERT INTO t (id, v) VALUES (?, ?)")
            .bind(id as i64)
            .bind(v.to_string())
            .execute(&mut conn)
            .await
            .unwrap();
    }
    conn.execute("INSERT INTO t VALUES (100, X'0D0A00', 'not a number'), (101, NULL, 7)")
        .await
        .unwrap();
    let dump = slimdump(&dir, &src, r#"{"tables": [{"name": "t"}]}"#, &[]);
    assert!(!dump.contains('\r'), "raw carriage return in dump");
    assert!(!dump.contains('\0'), "raw NUL in dump");

    // What the `sqlite3` shell does to its input.
    let dst = format!("sqlite:{}?mode=rwc", dir.join("dst.db").display());
    load(&dst, &dump.replace("\r\n", "\n")).await.unwrap();
    assert_eq!(
        text(&mut connect(&dst).await, SQLITE_ROWS).await,
        text(&mut conn, SQLITE_ROWS).await
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: `pg_get_expr` writes ordinary string literals, which a target
/// with `standard_conforming_strings = off` reads with backslash escapes, and
/// a target with `array_nulls = off` read the array element NULL as a string.
#[tokio::test]
#[ignore = "needs SLIMDUMP_TEST_POSTGRES_URL"]
async fn postgres_legacy_target_settings() {
    let admin = std::env::var("SLIMDUMP_TEST_POSTGRES_URL").expect("SLIMDUMP_TEST_POSTGRES_URL");
    let src = server_fresh(&admin, "scs_src").await;
    let dst = server_fresh(&admin, "scs_dst").await;
    let mut conn = connect(&src).await;
    conn.execute(
        r"CREATE TABLE t (id int PRIMARY KEY, v text DEFAULT 'it''s \ ok' CHECK (v <> 'a\b'),
              arr text[]);
          CREATE INDEX t_v_idx ON t (id) WHERE v <> 'x\y';
          INSERT INTO t VALUES (1, 'back\slash', ARRAY['a', NULL, 'NULL']);",
    )
    .await
    .unwrap();
    connect(&admin)
        .await
        .execute(
            "ALTER DATABASE slimdump_scs_dst SET standard_conforming_strings = off;
             ALTER DATABASE slimdump_scs_dst SET array_nulls = off",
        )
        .await
        .unwrap();
    let dir = temp_dir("postgres-scs");
    let dump = slimdump(&dir, &src, r#"{"tables": [{"name": "t"}]}"#, &[]);
    // Statement by statement, like psql: PostgreSQL lexes a multi-statement
    // query string as a whole, before the `SET` in it takes effect. (No value
    // here contains ";\n".)
    let mut conn_dst = connect(&dst).await;
    for stmt in dump.split_inclusive(";\n") {
        conn_dst
            .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(stmt.to_string())))
            .await
            .unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
    drop(conn_dst);
    let mut dst = connect(&dst).await;
    assert_eq!(
        text(&mut dst, "SHOW standard_conforming_strings").await,
        "off"
    );
    assert_eq!(text(&mut dst, "SHOW array_nulls").await, "off");
    // Deparsing doubles backslashes when off; compare like the source session.
    dst.execute("SET standard_conforming_strings = on")
        .await
        .unwrap();
    for query in [
        "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 't'::regclass",
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 't'::regclass AND contype = 'c'",
        "SELECT pg_get_indexdef('t_v_idx'::regclass)",
        "SELECT v FROM t",
        "SELECT encode(array_send(arr), 'hex') FROM t",
        "SELECT (arr[2] IS NULL)::text || (arr[3] = 'NULL')::text FROM t",
    ] {
        assert_eq!(
            text(&mut dst, query).await,
            text(&mut conn, query).await,
            "{query}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: an AUTO_INCREMENT value 0 was loaded as a new id, zero dates were
/// rejected by targets with NO_ZERO_DATE / NO_ZERO_IN_DATE, and `where` was
/// evaluated with the driver's PIPES_AS_CONCAT.
#[tokio::test]
#[ignore = "needs SLIMDUMP_TEST_MYSQL_URL"]
async fn mysql_sql_mode() {
    let admin = std::env::var("SLIMDUMP_TEST_MYSQL_URL").expect("SLIMDUMP_TEST_MYSQL_URL");
    let src = server_fresh(&admin, "mode_src").await;
    let mut conn = connect(&src).await;
    conn.execute(
        "SET sql_mode = 'NO_AUTO_VALUE_ON_ZERO';
         CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, d DATE, dt DATETIME, v VARCHAR(10));
         INSERT INTO t VALUES (0, '0000-00-00', '0000-00-00 00:00:00', 'zero'),
             (5, '2024-00-01', '2024-01-00 10:00:00', 'five'), (6, '2024-02-29', NULL, 'six');",
    )
    .await
    .unwrap();
    // CAST AS CHAR: MySQL 8.4 shows `2024-00-01` as `0000-00-00` when a DATE is
    // concatenated directly in a session with NO_ZERO_IN_DATE (its default).
    let rows = "SELECT CAST(GROUP_CONCAT(id, ':', CAST(d AS CHAR), ':', \
                COALESCE(CAST(dt AS CHAR), 'NULL'), ':', v ORDER BY id) AS CHAR) FROM t";
    let expected = text(&mut conn, rows).await;
    let dir = temp_dir("mysql-mode");
    let dump = slimdump(&dir, &src, r#"{"tables": [{"name": "t"}]}"#, &[]);
    // Stand-ins for targets configured with these modes.
    let modes = [
        "STRICT_ALL_TABLES,NO_ZERO_DATE,NO_ZERO_IN_DATE,ANSI_QUOTES,NO_BACKSLASH_ESCAPES,PIPES_AS_CONCAT",
        "",
        "TRADITIONAL",
    ];
    for (i, mode) in modes.iter().enumerate() {
        let dst = server_fresh(&admin, &format!("mode_dst{i}")).await;
        load(&dst, &format!("SET sql_mode = '{mode}';\n{dump}"))
            .await
            .unwrap_or_else(|e| panic!("{mode}: {e}"));
        assert_eq!(
            text(&mut connect(&dst).await, rows).await,
            expected,
            "{mode}"
        );
    }

    // The server evaluates `||` as OR unless its global sql_mode contains
    // PIPES_AS_CONCAT (not by default); the driver adds it to its sessions.
    let config = r#"{"tables": [{"name": "t", "where": "id = 5 || id = 6"}]}"#;
    let data = slimdump(&dir, &src, config, &["--no-schema"]);
    assert!(data.contains("'five'") && data.contains("'six'"), "{data}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: SQLite text that is not valid UTF-8 made the dump fail; it is
/// written as `CAST(X'..' AS TEXT)`.
#[tokio::test]
async fn sqlite_invalid_utf8() {
    let dir = temp_dir("sqlite-utf8");
    let src = format!("sqlite:{}?mode=rwc", dir.join("src.db").display());
    let mut conn = connect(&src).await;
    conn.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v, n INTEGER);
         INSERT INTO t (id, v) VALUES (1, CAST(X'61E962' AS TEXT)), (2, CAST(X'FF' AS TEXT)),
             (3, CAST(X'E282' AS TEXT)), (4, CAST(X'C0AF' AS TEXT)),
             (5, CAST(X'E90D0A0027E90D' AS TEXT)), (6, 'plain'), (7, 'ünï' || char(13, 10, 0)),
             (8, ''), (9, NULL);
         INSERT INTO t VALUES (10, X'E9', CAST(X'E9' AS TEXT));",
    )
    .await
    .unwrap();
    let dump = slimdump(&dir, &src, r#"{"tables": [{"name": "t"}]}"#, &[]);
    assert!(dump.contains("CAST(X'61E962' AS TEXT)"), "{dump}");
    assert!(!dump.contains('\r') && !dump.contains('\0'), "{dump}");
    let dst = format!("sqlite:{}?mode=rwc", dir.join("dst.db").display());
    load(&dst, &dump.replace("\r\n", "\n")).await.unwrap();
    assert_eq!(
        text(&mut connect(&dst).await, SQLITE_ROWS).await,
        text(&mut conn, SQLITE_ROWS).await
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A UTF-16 database keeps its text path (it cannot hold invalid UTF-8).
#[tokio::test]
async fn sqlite_utf16() {
    let dir = temp_dir("sqlite-utf16");
    let src = format!("sqlite:{}?mode=rwc", dir.join("src.db").display());
    let mut conn = connect(&src).await;
    conn.execute("PRAGMA encoding = 'UTF-16le'; CREATE TABLE t (id INTEGER PRIMARY KEY, v)")
        .await
        .unwrap();
    assert_eq!(text(&mut conn, "PRAGMA encoding").await, "UTF-16le");
    for (id, v) in [NOTE, "it's\r\n\0x", "\r", "plain"].iter().enumerate() {
        sqlx::query("INSERT INTO t VALUES (?, ?)")
            .bind(id as i64)
            .bind(v.to_string())
            .execute(&mut conn)
            .await
            .unwrap();
    }
    let dump = slimdump(&dir, &src, r#"{"tables": [{"name": "t"}]}"#, &[]);
    let dst = format!("sqlite:{}?mode=rwc", dir.join("dst.db").display());
    load(&dst, &dump.replace("\r\n", "\n")).await.unwrap();
    let rows = async |conn: &mut AnyConnection| -> Vec<(i64, String, String)> {
        sqlx::query_as("SELECT id, v, typeof(v) FROM t ORDER BY id")
            .fetch_all(conn)
            .await
            .unwrap()
    };
    assert_eq!(rows(&mut connect(&dst).await).await, rows(&mut conn).await);
    assert_eq!(rows(&mut conn).await.len(), 4);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: MariaDB's QUOTE() returns NULL (MySQL 8.4: an error) for some
/// Shift-JIS values, and a byte without a Unicode mapping in the column's
/// charset was dumped as `?`.
#[tokio::test]
#[ignore = "needs SLIMDUMP_TEST_MYSQL_URL"]
async fn mysql_charsets() {
    let admin = std::env::var("SLIMDUMP_TEST_MYSQL_URL").expect("SLIMDUMP_TEST_MYSQL_URL");
    let src = server_fresh(&admin, "cs_src").await;
    let mut conn = connect(&src).await;
    conn.execute(
        r"CREATE TABLE c (id INT PRIMARY KEY, s VARCHAR(20) CHARACTER SET sjis,
              w VARCHAR(20) CHARACTER SET cp1251, g TEXT CHARACTER SET gbk,
              l VARCHAR(20) CHARACTER SET latin1, u3 VARCHAR(20) CHARACTER SET utf8mb3,
              u4 TEXT CHARACTER SET utf8mb4);
          INSERT INTO c VALUES
              (1, '日本語', 'Привет', '中文', 'ünï', 'ü€', '😀'),
              (2, 'a\r\nb''c\\d', 'a\r\nb''c\\d', 'a\r\nb''c\\d', 'a\r\nb''c\\d',
                  'a\r\nb''c\\d', 'a\r\nb''c\\d'),
              (3, CONVERT(UNHEX('27275C5C') USING sjis), CONVERT(UNHEX('98') USING cp1251),
                  NULL, NULL, NULL, NULL),
              (4, CONVERT(UNHEX('27272727') USING sjis), CONVERT(UNHEX('61980D0A62') USING cp1251),
                  '', '', '', ''),
              (5, NULL, NULL, NULL, NULL, NULL, NULL);",
    )
    .await
    .unwrap();
    let rows = "SELECT CAST(GROUP_CONCAT(CONCAT_WS(':', id, COALESCE(HEX(s), 'N'), \
                COALESCE(HEX(w), 'N'), COALESCE(HEX(g), 'N'), COALESCE(HEX(l), 'N'), \
                COALESCE(HEX(u3), 'N'), COALESCE(HEX(u4), 'N')) ORDER BY id) AS CHAR) FROM c";
    let dir = temp_dir("mysql-cs");
    let dump = slimdump(&dir, &src, r#"{"tables": [{"name": "c"}]}"#, &[]);
    assert!(!dump.contains('\r'), "raw carriage return in dump:\n{dump}");
    let dst = server_fresh(&admin, "cs_dst").await;
    load(&dst, &dump.replace("\r\n", "\n")).await.unwrap();
    assert_eq!(
        text(&mut connect(&dst).await, rows).await,
        text(&mut conn, rows).await
    );
    let _ = std::fs::remove_dir_all(&dir);
}
