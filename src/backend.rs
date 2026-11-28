//! Everything that differs between the supported database engines.

use anyhow::{Result, bail};
use sqlx::{AnyConnection, AssertSqlSafe, Row};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Backend {
    Postgres,
    MySql,
    Sqlite,
}

impl Backend {
    pub fn from_url(url: &str) -> Result<Self> {
        let scheme = url.split(':').next().unwrap_or_default();
        Ok(match scheme {
            "postgres" | "postgresql" => Self::Postgres,
            "mysql" | "mariadb" => Self::MySql,
            "sqlite" => Self::Sqlite,
            _ => bail!(
                "unsupported database URL scheme `{scheme}:` (use postgres://, mysql://, mariadb:// or sqlite:)"
            ),
        })
    }

    /// Quotes a table or column name as an identifier.
    pub fn quote_ident(self, name: &str) -> String {
        let q = if self == Self::MySql { '`' } else { '"' };
        let doubled = name.replace(q, &format!("{q}{q}"));
        format!("{q}{doubled}{q}")
    }

    /// Statements that open a read-only snapshot transaction on the connection.
    pub fn begin(self) -> &'static [&'static str] {
        match self {
            Self::Postgres => &[
                "START TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY",
                // Make `::text` output independent of server settings.
                "SET LOCAL DateStyle = 'ISO'",
                "SET LOCAL bytea_output = 'hex'",
            ],
            Self::MySql => &[
                // TIMESTAMP values are converted to the session time zone; pin it.
                "SET time_zone = '+00:00'",
                // The driver adds PIPES_AS_CONCAT to the session; evaluate `where`
                // as the user's own client does (`a = 1 || a = 2` is OR there).
                "SET sql_mode = @@GLOBAL.sql_mode",
                "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
                "START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY",
            ],
            Self::Sqlite => &["PRAGMA query_only = ON", "BEGIN"],
        }
    }

    /// Session settings written at the top of the dump file (may be empty).
    pub fn preamble(self) -> &'static str {
        match self {
            // pg_get_expr() writes ordinary string literals, which need this
            // to keep their backslashes; array literals write NULL elements.
            Self::Postgres => concat!(
                "SET client_encoding = 'UTF8';\n",
                "SET standard_conforming_strings = on;\n",
                "SET array_nulls = on;\n",
            ),
            // Keep the target's sql_mode, but: backslash escapes are needed, zero
            // dates must load, and an AUTO_INCREMENT value 0 must stay 0.
            // TRADITIONAL is removed too, as it would add NO_ZERO_DATE back; its
            // other modes are listed separately in @@sql_mode.
            Self::MySql => concat!(
                "SET NAMES utf8mb4;\n",
                "SET time_zone = '+00:00';\n",
                "SET sql_mode = CONCAT(REPLACE(REPLACE(REPLACE(REPLACE(@@sql_mode, ",
                "'NO_BACKSLASH_ESCAPES', ''), 'NO_ZERO_IN_DATE', ''), 'NO_ZERO_DATE', ''), ",
                "'TRADITIONAL', ''), ',NO_AUTO_VALUE_ON_ZERO');\n",
            ),
            Self::Sqlite => "",
        }
    }

    /// Starts the transaction in the dump file; the dump ends with `COMMIT;`.
    pub fn begin_dump(self) -> &'static str {
        match self {
            Self::MySql => "START TRANSACTION;",
            _ => "BEGIN;",
        }
    }

    /// Whether DDL can run inside the dump's transaction. MySQL/MariaDB commit
    /// implicitly on every DDL statement, so there the schema goes before it.
    pub fn transactional_ddl(self) -> bool {
        self != Self::MySql
    }

    /// DDL for a table as `(drops, before_data, after_data)` statements; `drops`
    /// (PostgreSQL) drops the enum types that `before_data` creates.
    ///
    /// `fk_adjust` lists PostgreSQL foreign keys (by constraint name) that
    /// reference rows missing from the dump, with whether their parent table is
    /// dumped: such a key is added `NOT VALID`, or left out without its parent.
    pub async fn schema(
        self,
        conn: &mut AnyConnection,
        table: &str,
        fk_adjust: &[(String, bool)],
    ) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
        let rows: Vec<(i64, String, String)> = if self == Self::MySql {
            // Canonical output (like mysqldump): ANSI_QUOTES would write
            // "identifiers", NO_TABLE_OPTIONS etc. would drop parts of the DDL.
            sqlx::query("SET sql_mode = ''").execute(&mut *conn).await?;
            let sql = format!("SHOW CREATE TABLE {}", self.quote_ident(table));
            let row = sqlx::query(AssertSqlSafe(sql))
                .fetch_one(&mut *conn)
                .await?;
            sqlx::query("SET sql_mode = @@GLOBAL.sql_mode")
                .execute(&mut *conn)
                .await?;
            vec![(0, String::new(), row.try_get(1)?)]
        } else {
            let sql = if self == Self::Postgres {
                PG_SCHEMA
            } else {
                SQLITE_SCHEMA
            };
            sqlx::query_as(sql)
                .bind(table)
                .fetch_all(&mut *conn)
                .await?
        };
        if rows.is_empty() {
            bail!("table not found");
        }
        let (mut drops, mut before, mut after) = (Vec::new(), Vec::new(), Vec::new());
        for (phase, key, mut stmt) in rows {
            if phase == PG_FOREIGN_KEYS {
                match fk_adjust.iter().find(|(name, _)| *name == key) {
                    Some((_, false)) => continue,
                    Some((_, true)) if !stmt.ends_with("NOT VALID") => stmt += " NOT VALID",
                    _ => {}
                }
            }
            match phase {
                ..0 => &mut drops,
                0..3 => &mut before,
                _ => &mut after,
            }
            .push(stmt + ";");
        }
        Ok((drops, before, after))
    }

    /// Schema mode only: lines before the schema and after the final `COMMIT`
    /// that switch foreign key enforcement off for the load (slimdump checks
    /// the references itself and warns about missing rows).
    pub fn fk_checks_off(self) -> (&'static str, &'static str) {
        match self {
            Self::Postgres => ("", ""),
            Self::MySql => (
                "SET @OLD_FOREIGN_KEY_CHECKS = @@FOREIGN_KEY_CHECKS;\nSET FOREIGN_KEY_CHECKS = 0;\n",
                "SET FOREIGN_KEY_CHECKS = @OLD_FOREIGN_KEY_CHECKS;\n",
            ),
            // Must run outside a transaction; it stays off for the loading connection.
            Self::Sqlite => ("PRAGMA foreign_keys = OFF;\n", ""),
        }
    }

    /// What happens on load (schema mode) to a foreign key that references rows
    /// or a table missing from the dump.
    pub fn fk_note(self, parent_dumped: bool) -> &'static str {
        match (self, parent_dumped) {
            (Self::Postgres, true) => "foreign key added NOT VALID",
            (Self::Postgres, false) => "foreign key omitted",
            (Self::MySql, _) => "loaded with FOREIGN_KEY_CHECKS = 0",
            (Self::Sqlite, _) => "loaded with foreign_keys = OFF",
        }
    }

    /// Whether two table names refer to the same table.
    pub fn same_table(self, a: &str, b: &str) -> bool {
        if self == Self::Sqlite {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    }

    /// Query returning `(constraint, parent table, child column, parent column)`
    /// for the foreign keys of the table bound as the single parameter, one row
    /// per column pair, ordered by constraint and column position.
    pub fn foreign_keys_query(self) -> &'static str {
        match self {
            Self::Postgres => {
                "SELECT c.conname::text, p.relname::text, ca.attname::text, pa.attname::text \
                 FROM pg_constraint c JOIN pg_class p ON p.oid = c.confrelid \
                 CROSS JOIN LATERAL unnest(c.conkey, c.confkey) WITH ORDINALITY AS k(ck, pk, i) \
                 JOIN pg_attribute ca ON ca.attrelid = c.conrelid AND ca.attnum = k.ck \
                 JOIN pg_attribute pa ON pa.attrelid = c.confrelid AND pa.attnum = k.pk \
                 WHERE c.conrelid = quote_ident($1)::regclass AND c.contype = 'f' \
                 ORDER BY c.conname, k.i"
            }
            Self::MySql => {
                "SELECT CAST(CONSTRAINT_NAME AS CHAR), CAST(REFERENCED_TABLE_NAME AS CHAR), \
                 CAST(COLUMN_NAME AS CHAR), CAST(REFERENCED_COLUMN_NAME AS CHAR) \
                 FROM information_schema.KEY_COLUMN_USAGE \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? \
                 AND REFERENCED_TABLE_NAME IS NOT NULL ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION"
            }
            // `to` is NULL when the key references the parent's primary key implicitly.
            Self::Sqlite => {
                "SELECT CAST(id AS TEXT), \"table\", \"from\", coalesce(\"to\", \
                 (SELECT name FROM pragma_table_info(f.\"table\") WHERE pk = f.seq + 1)) \
                 FROM pragma_foreign_key_list(?) f ORDER BY id, seq"
            }
        }
    }

    /// Query returning `(column name, data type)` of the insertable (non-generated)
    /// columns of the table bound as the single parameter, in table order. For
    /// MySQL the data type is followed by the character set, if any (`varchar sjis`).
    pub fn columns_query(self) -> &'static str {
        match self {
            Self::Postgres => {
                "SELECT attname::text, format_type(atttypid, atttypmod) FROM pg_attribute \
                 WHERE attrelid = quote_ident($1)::regclass AND attnum > 0 \
                 AND NOT attisdropped AND attgenerated = '' ORDER BY attnum"
            }
            Self::MySql => {
                "SELECT CAST(COLUMN_NAME AS CHAR), \
                 CAST(CONCAT_WS(' ', DATA_TYPE, CHARACTER_SET_NAME) AS CHAR) \
                 FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? \
                 AND COALESCE(GENERATION_EXPRESSION, '') = '' ORDER BY ORDINAL_POSITION"
            }
            // hidden: 0 = normal, 2/3 = generated (virtual/stored).
            Self::Sqlite => {
                "SELECT name, type FROM pragma_table_xinfo(?) WHERE hidden = 0 ORDER BY cid"
            }
        }
    }

    /// Whether a column is fetched as raw bytes and hex-encoded in Rust instead of
    /// being quoted by the server. MySQL's `HEX()` returns NULL (with only a
    /// warning) when its result exceeds `max_allowed_packet`.
    pub fn raw_binary(self, data_type: &str) -> bool {
        self == Self::MySql && is_mysql_binary(mysql_type(data_type).0)
    }

    /// SQL expression that turns a (quoted) column into a ready-to-write SQL
    /// literal; a NULL value becomes the text `NULL`, never SQL NULL.
    pub fn literal(self, col: &str, data_type: &str) -> String {
        let (data_type, charset) = mysql_type(data_type);
        match self {
            Self::Postgres => format!("quote_nullable({col}::text)"),
            // Text is quoted in Rust (see `push_literal`): quote() stops at a NUL.
            // No other quote() output starts with `t`.
            Self::Sqlite => {
                format!("CASE typeof({col}) WHEN 'text' THEN 't' || {col} ELSE quote({col}) END")
            }
            Self::MySql if data_type.eq_ignore_ascii_case("bit") => {
                format!("COALESCE(CONCAT('b''', BIN({col}), ''''), 'NULL')")
            }
            // FLOAT is printed with only 6 significant digits; widen it to DOUBLE first.
            Self::MySql if data_type.eq_ignore_ascii_case("float") => format!("QUOTE({col} * 1e0)"),
            // Other charsets go through utf8mb4: MariaDB's QUOTE() returns NULL
            // (MySQL 8.4: an error) for some sjis values. A value that does not
            // survive that conversion byte for byte (a byte without a Unicode
            // mapping would become `?`) is written as its bytes, which a text
            // column stores unchanged.
            Self::MySql if !matches!(charset, "" | "utf8mb4" | "utf8mb3" | "utf8" | "latin1") => {
                format!(
                    "IF({col} IS NULL, 'NULL', \
                     IF(CAST(CONVERT(CONVERT({col} USING utf8mb4) USING {charset}) AS BINARY) \
                     = CAST({col} AS BINARY), QUOTE(CONVERT({col} USING utf8mb4)), \
                     CONCAT('_binary X''', HEX({col}), '''')))"
                )
            }
            Self::MySql => format!("QUOTE({col})"),
        }
    }

    /// Appends a literal returned by [`Self::literal`] to a row. MySQL's `QUOTE()`
    /// leaves carriage returns raw, and the `mysql` client (without
    /// `--binary-mode`) turns CRLF into LF, so they are written as `\r`. A raw CR
    /// is never escaped by a backslash, since `QUOTE()` doubles every backslash.
    /// SQLite text arrives unquoted, prefixed by `t`.
    pub fn push_literal(self, line: &mut String, literal: &str) {
        if self == Self::MySql && literal.contains('\r') {
            line.push_str(&literal.replace('\r', "\\r"));
        } else if let (Self::Sqlite, Some(text)) = (self, literal.strip_prefix('t')) {
            push_sqlite_text(line, text);
        } else {
            line.push_str(literal);
        }
    }

    /// Prefix of every INSERT statement.
    pub fn insert_prefix(self, table: &str, cols: &str) -> String {
        // Lets PostgreSQL accept values for GENERATED ALWAYS identity columns.
        let overriding = if self == Self::Postgres {
            " OVERRIDING SYSTEM VALUE"
        } else {
            ""
        };
        format!("INSERT INTO {table} ({cols}){overriding} VALUES")
    }
}

/// Phase of the PostgreSQL foreign key statements (keyed by constraint name).
const PG_FOREIGN_KEYS: i64 = 4;

/// `(phase, key, statement)` rows; phases below 3 run before the data, the rest after.
/// Triggers are skipped on purpose: they would fire while the dump is loaded.
const SQLITE_SCHEMA: &str = "SELECT CASE type WHEN 'table' THEN 0 ELSE 3 END, name, sql FROM sqlite_master \
     WHERE tbl_name = ? AND type IN ('table', 'index') AND sql IS NOT NULL ORDER BY 1, rowid";

/// PostgreSQL has no `SHOW CREATE TABLE`, so the DDL is assembled from the
/// catalog with the server's own deparsing functions. Phases: -1 drop enum
/// types (only used with the table drops), 0 enum types,
/// 1 serial sequences, 2 table with columns and PK/unique/check/exclusion
/// constraints; after the data: 3 sequence ownership, 4 foreign keys (so row
/// order does not matter), 5 other indexes, 6 sequence positions.
const PG_SCHEMA: &str = r#"
WITH tbl AS (SELECT quote_ident($1)::regclass AS oid),
cols AS (
    SELECT a.*, d.adbin FROM pg_attribute a
    LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
    WHERE a.attrelid = (SELECT oid FROM tbl) AND a.attnum > 0 AND NOT a.attisdropped),
seqs AS (  -- sequences owned by a column: serial ('a') or identity ('i')
    SELECT d.objid, d.objid::regclass::text AS name, d.deptype, d.refobjsubid AS attnum,
        ' INCREMENT BY ' || s.seqincrement || ' MINVALUE ' || s.seqmin || ' MAXVALUE ' || s.seqmax
        || ' START WITH ' || s.seqstart || ' CACHE ' || s.seqcache
        || CASE WHEN s.seqcycle THEN ' CYCLE' ELSE ' NO CYCLE' END AS opts,
        format_type(s.seqtypid, NULL) AS type
    FROM pg_depend d JOIN pg_sequence s ON s.seqrelid = d.objid
    WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass
        AND d.refobjid = (SELECT oid FROM tbl) AND d.deptype IN ('a', 'i')),
cons AS (SELECT * FROM pg_constraint WHERE conrelid = (SELECT oid FROM tbl)),
enums AS (SELECT * FROM pg_type t WHERE t.typtype = 'e' AND t.oid IN (
        SELECT atttypid FROM cols UNION SELECT typelem FROM pg_type WHERE oid IN (SELECT atttypid FROM cols))),
stmts(phase, key, stmt) AS (
    SELECT -1, t.typname::text, 'DROP TYPE IF EXISTS ' || t.oid::regtype FROM enums t
    UNION ALL
    SELECT 0, t.typname::text, 'CREATE TYPE ' || t.oid::regtype || ' AS ENUM ('
        || (SELECT string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder)
            FROM pg_enum e WHERE e.enumtypid = t.oid) || ')'
    FROM enums t
    UNION ALL
    SELECT 1, name, 'CREATE SEQUENCE ' || name || ' AS ' || type || opts FROM seqs WHERE deptype = 'a'
    UNION ALL
    SELECT 2, '', 'CREATE TABLE ' || (SELECT oid FROM tbl)::regclass || E' (\n    '
        || string_agg(def, E',\n    ' ORDER BY ord) || E'\n)'
    FROM (
        SELECT c.attnum AS ord, quote_ident(c.attname) || ' ' || format_type(c.atttypid, c.atttypmod)
            || CASE WHEN c.attcollation NOT IN (0, (SELECT typcollation FROM pg_type WHERE oid = c.atttypid))
                THEN ' COLLATE ' || (SELECT quote_ident(collname) FROM pg_collation WHERE oid = c.attcollation)
                ELSE '' END
            || CASE
                WHEN c.attidentity <> '' THEN ' GENERATED '
                    || CASE c.attidentity WHEN 'a' THEN 'ALWAYS' ELSE 'BY DEFAULT' END
                    || ' AS IDENTITY (SEQUENCE NAME ' || s.name || s.opts || ')'
                WHEN c.attgenerated <> '' THEN ' GENERATED ALWAYS AS (' || pg_get_expr(c.adbin, c.attrelid)
                    || CASE c.attgenerated WHEN 's' THEN ') STORED' ELSE ') VIRTUAL' END
                WHEN c.adbin IS NOT NULL THEN ' DEFAULT ' || pg_get_expr(c.adbin, c.attrelid)
                ELSE '' END
            || CASE WHEN c.attnotnull THEN ' NOT NULL' ELSE '' END AS def
        FROM cols c LEFT JOIN seqs s ON s.attnum = c.attnum AND s.deptype = 'i'
        UNION ALL
        SELECT 10000 + row_number() OVER (ORDER BY conname),
            'CONSTRAINT ' || quote_ident(conname) || ' ' || pg_get_constraintdef(oid)
        FROM cons WHERE contype IN ('p', 'u', 'c', 'x')
    ) parts
    UNION ALL
    SELECT 3, s.name, 'ALTER SEQUENCE ' || s.name || ' OWNED BY '
        || (SELECT oid FROM tbl)::regclass || '.' || quote_ident(c.attname)
    FROM seqs s JOIN cols c ON c.attnum = s.attnum WHERE s.deptype = 'a'
    UNION ALL
    SELECT 4, conname::text, 'ALTER TABLE ' || (SELECT oid FROM tbl)::regclass || ' ADD CONSTRAINT '
        || quote_ident(conname) || ' ' || pg_get_constraintdef(oid)
    FROM cons WHERE contype = 'f'
    UNION ALL
    SELECT 5, i.indexrelid::regclass::text, pg_get_indexdef(i.indexrelid) FROM pg_index i
    WHERE i.indrelid = (SELECT oid FROM tbl)
        AND NOT EXISTS (SELECT 1 FROM cons WHERE conindid = i.indexrelid AND contype IN ('p', 'u', 'x'))
    UNION ALL
    SELECT 6, name, 'SELECT setval(' || quote_literal(name) || ', ' || pg_sequence_last_value(objid) || ')'
    FROM seqs WHERE pg_sequence_last_value(objid) IS NOT NULL
)
SELECT phase::int8, key, stmt FROM stmts ORDER BY phase, key"#;

/// Appends a SQLite string literal. SQLite literals have no escapes, and the
/// `sqlite3` shell drops a CR before a line-ending LF, so CR and NUL are
/// written as a token that `replace(..., char(13))` / `char(0)` turns back.
/// Not by concatenation: SQLite limits the expression depth to 1000. A token
/// starts with a backslash, contains no other backslash or quote and does not
/// occur in the value, so no other occurrence can arise from substitution.
fn push_sqlite_text(line: &mut String, text: &str) {
    let token = |default: &str| {
        let mut token = default.to_string();
        while text.contains(&token) {
            token.push('_');
        }
        token
    };
    let mut body = text.replace('\'', "''");
    let mut wrappers = Vec::new();
    for (c, default, code) in [('\r', "\\r", 13), ('\0', "\\0", 0)] {
        if text.contains(c) {
            let token = token(default);
            body = body.replace(c, &token);
            wrappers.push(format!(", '{token}', char({code}))"));
        }
    }
    for _ in &wrappers {
        line.push_str("replace(");
    }
    line.push('\'');
    line.push_str(&body);
    line.push('\'');
    for w in wrappers {
        line.push_str(&w);
    }
}

/// Splits a MySQL `data type charset` from [`Backend::columns_query`].
fn mysql_type(data_type: &str) -> (&str, &str) {
    data_type.split_once(' ').unwrap_or((data_type, ""))
}

fn is_mysql_binary(data_type: &str) -> bool {
    matches!(
        data_type.to_ascii_lowercase().as_str(),
        "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_backend_from_scheme() {
        assert_eq!(
            Backend::from_url("postgresql://u@h/db").unwrap(),
            Backend::Postgres
        );
        assert_eq!(
            Backend::from_url("mariadb://u@h/db").unwrap(),
            Backend::MySql
        );
        assert_eq!(
            Backend::from_url("sqlite:data.db").unwrap(),
            Backend::Sqlite
        );
        assert!(Backend::from_url("oracle://h").is_err());
    }

    #[test]
    fn quotes_identifiers() {
        assert_eq!(Backend::Postgres.quote_ident(r#"we"ird"#), r#""we""ird""#);
        assert_eq!(Backend::MySql.quote_ident("we`ird"), "`we``ird`");
        assert_eq!(Backend::Sqlite.quote_ident("plain"), "\"plain\"");
    }

    #[test]
    fn sqlite_text_literals() {
        let lit = |text: &str| {
            let mut line = String::new();
            Backend::Sqlite.push_literal(&mut line, &format!("t{text}"));
            line
        };
        assert_eq!(lit(""), "''");
        assert_eq!(lit("plain"), "'plain'");
        assert_eq!(lit("it's"), "'it''s'");
        assert_eq!(lit("a\r\nb"), "replace('a\\r\nb', '\\r', char(13))");
        assert_eq!(lit("a\0b"), r"replace('a\0b', '\0', char(0))");
        assert_eq!(
            lit("\r'\0"),
            r"replace(replace('\r''\0', '\r', char(13)), '\0', char(0))"
        );
        // The value already contains the default tokens as characters.
        assert_eq!(
            lit("\\r\\r_\r\\0\0"),
            r"replace(replace('\r\r_\r__\0\0_', '\r__', char(13)), '\0_', char(0))"
        );
        assert_eq!(lit("x\\\r"), r"replace('x\\r', '\r', char(13))");
        // Other literals (quote() output) are written unchanged.
        let mut line = String::new();
        Backend::Sqlite.push_literal(&mut line, "X'0D0A00'");
        assert_eq!(line, "X'0D0A00'");
    }
}
