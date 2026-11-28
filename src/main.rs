mod backend;
mod config;
mod fk;
mod progress;

use anyhow::{Context, Result, anyhow, bail};
use backend::Backend;
use clap::Parser;
use config::{Config, Table};
use futures_util::TryStreamExt;
use progress::Progress;
use sqlx::{AnyConnection, AssertSqlSafe, Connection, Executor, Row};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

/// Rows per INSERT statement. Older SQLite versions allow at most 500 rows in
/// one VALUES list.
const BATCH_ROWS: usize = 500;
/// A new INSERT statement starts before this many bytes of rows are reached,
/// keeping statements far below MySQL's `max_allowed_packet` (4 MB default in
/// MySQL 5.7, 16 MB in MariaDB). A larger single row gets its own statement.
const BATCH_BYTES: usize = 1 << 20;

/// Dump the schema and selected rows of selected tables as SQL.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// JSON file listing the tables to dump and their WHERE conditions.
    #[arg(long)]
    config: PathBuf,
    /// Only dump data (INSERTs), for loading into an existing schema.
    #[arg(long)]
    no_schema: bool,
    /// Do not drop the dumped tables before creating them (loading then fails
    /// if a table already exists).
    #[arg(long)]
    no_drop: bool,
    /// Fail instead of warning when dumped rows reference rows that are not in the dump.
    #[arg(long)]
    strict: bool,
    /// Show progress, speed and an estimate of the time left on stderr.
    #[arg(long)]
    progress: bool,
    /// Database URL: postgres://, mysql://, mariadb:// or sqlite:<path>.
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    url: String,
    /// Output file (default: stdout).
    #[arg(long)]
    output: Option<PathBuf>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Print the error chain, skipping causes already contained in the previous message.
            let mut msg = String::new();
            for cause in e.chain().map(|c| c.to_string()) {
                if !msg.ends_with(&cause) {
                    msg += if msg.is_empty() { "" } else { ": " };
                    msg += &cause;
                }
            }
            eprintln!("slimdump: error: {msg}");
            ExitCode::FAILURE
        }
    }
}

async fn run(args: &Args) -> Result<()> {
    let config = Config::load(&args.config)?;
    let backend = Backend::from_url(&args.url)?;
    let mut progress = Progress::new(args.progress, config.tables.len());
    sqlx::any::install_default_drivers();
    let mut conn = AnyConnection::connect(&args.url)
        .await
        .context("cannot connect to database")?;
    for stmt in backend.begin() {
        conn.execute(*stmt)
            .await
            .context("cannot start transaction")?;
    }

    // Foreign keys whose referenced rows are not in the dump.
    let findings = fk::check(&mut conn, backend, &config).await?;
    let schema = !args.no_schema;
    let dangling: Vec<_> = findings.iter().filter(|f| f.rows > 0).collect();
    if args.strict && !dangling.is_empty() {
        for f in &dangling {
            eprintln!("slimdump: error: {}", f.describe());
        }
        bail!(
            "{} foreign keys reference rows that are not in the dump (--strict)",
            dangling.len()
        );
    }
    for f in &findings {
        let note = if schema {
            backend.fk_note(f.parent_dumped)
        } else {
            "the load works only if the target already contains the referenced rows"
        };
        if schema || f.rows > 0 {
            eprintln!("slimdump: warning: {}; {note}", f.describe());
        }
    }

    // Schema statements: everything that must exist before the rows, and what
    // is added after them (PostgreSQL foreign keys, indexes, sequences).
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let drop_tables = schema && !args.no_drop;
    // PostgreSQL drops everything first: all tables in one statement, so
    // foreign keys among them do not block it, then the enum types the dump
    // creates. No CASCADE: if anything outside the dump depends on them, the
    // load fails. Elsewhere each table is dropped right before its CREATE.
    let mut drops = Vec::new();
    if drop_tables && backend == Backend::Postgres {
        let names: Vec<String> = config
            .tables
            .iter()
            .map(|t| backend.quote_ident(&t.name))
            .collect();
        drops.push(format!("DROP TABLE IF EXISTS {};", names.join(", ")));
    }
    if schema {
        for table in &config.tables {
            let fk_adjust: Vec<(String, bool)> = findings
                .iter()
                .filter(|f| f.table == table.name)
                .map(|f| (f.constraint.clone(), f.parent_dumped))
                .collect();
            let (d, b, a) = backend
                .schema(&mut conn, &table.name, &fk_adjust)
                .await
                .with_context(|| format!("table `{}`", table.name))?;
            for stmt in d {
                if drop_tables && !drops.contains(&stmt) {
                    drops.push(stmt);
                }
            }
            if drop_tables && backend != Backend::Postgres {
                let name = backend.quote_ident(&table.name);
                before.push(format!("DROP TABLE IF EXISTS {name};"));
            }
            for stmt in b {
                // Shared types (enums) are emitted only once.
                if !before.contains(&stmt) {
                    before.push(stmt);
                }
            }
            after.extend(a);
        }
    }
    let before = drops
        .iter()
        .chain(&before)
        .map(|s| format!("{s}\n"))
        .collect::<String>();
    let (fk_off, fk_restore) = if schema {
        backend.fk_checks_off()
    } else {
        ("", "")
    };

    // Matching rows per table, for the progress estimate (same snapshot).
    let mut total = 0;
    if progress.enabled() {
        for (i, table) in config.tables.iter().enumerate() {
            progress.counting(i, &table.name);
            let sql = format!("SELECT count(*) FROM {} c", fk::subset(backend, table));
            let count: i64 = sqlx::query_scalar(AssertSqlSafe(sql))
                .fetch_one(&mut conn)
                .await
                .with_context(|| format!("table `{}`", table.name))?;
            total += count as u64;
        }
    }
    progress.start_dump(total);

    // Write to a temporary file and only rename it into place once the dump is
    // complete, so a failed run never leaves a plausible-looking partial dump.
    let tmp = args.output.as_ref().map(|p| {
        let mut s = p.clone().into_os_string();
        s.push(".partial");
        PathBuf::from(s)
    });
    let sink: Box<dyn Write> = match &tmp {
        Some(p) => Box::new(
            std::fs::File::create(p).with_context(|| format!("cannot create {}", p.display()))?,
        ),
        None => Box::new(std::io::stdout().lock()),
    };
    let mut out = Counting {
        inner: std::io::BufWriter::new(sink),
        bytes: 0,
    };

    let result = async {
        write!(out, "{}{fk_off}", backend.preamble())?;
        if !backend.transactional_ddl() {
            write!(out, "{before}")?;
        }
        writeln!(out, "{}", backend.begin_dump())?;
        if backend.transactional_ddl() {
            write!(out, "{before}")?;
        }
        for (i, table) in config.tables.iter().enumerate() {
            progress.start_table(i, &table.name, out.bytes);
            dump_table(&mut conn, backend, table, &mut out, &mut progress)
                .await
                .with_context(|| format!("table `{}`", table.name))?;
            progress.finish_table(out.bytes);
        }
        for stmt in &after {
            writeln!(out, "{stmt}")?;
        }
        write!(out, "COMMIT;\n{fk_restore}")?;
        out.flush()?;
        progress.finish(out.bytes);
        Ok(())
    }
    .await;
    drop(out);

    match (result, &tmp, &args.output) {
        (Ok(()), Some(tmp), Some(dest)) => {
            std::fs::rename(tmp, dest).with_context(|| format!("cannot write {}", dest.display()))
        }
        (Err(e), Some(tmp), _) => {
            let _ = std::fs::remove_file(tmp);
            Err(e)
        }
        (result, ..) => result,
    }
}

/// Writes the matching rows of a table as multi-row INSERT statements, row by
/// row as they arrive (nothing is collected in memory).
async fn dump_table(
    conn: &mut AnyConnection,
    backend: Backend,
    table: &Table,
    out: &mut Counting,
    progress: &mut Progress,
) -> Result<()> {
    let columns: Vec<(String, String)> = sqlx::query_as(backend.columns_query())
        .bind(&table.name)
        .fetch_all(&mut *conn)
        .await?;
    if columns.is_empty() {
        bail!("table not found");
    }

    let names: Vec<String> = columns
        .iter()
        .map(|(n, _)| backend.quote_ident(n))
        .collect();
    let raw: Vec<bool> = columns
        .iter()
        .map(|(_, ty)| backend.raw_binary(ty))
        .collect();
    // SQLite text can be invalid UTF-8. In a UTF-8 database the literals are
    // fetched as bytes, and such text is written as `CAST(X'..' AS TEXT)`. A
    // UTF-16 database cannot hold it (and there CAST AS BLOB yields UTF-16).
    let sqlite_bytes = backend == Backend::Sqlite
        && sqlx::query_scalar::<_, String>("PRAGMA encoding")
            .fetch_one(&mut *conn)
            .await?
            == "UTF-8";
    let exprs: Vec<String> = names
        .iter()
        .zip(&columns)
        .zip(&raw)
        .map(|((name, (_, ty)), raw)| {
            if *raw {
                name.clone()
            } else if sqlite_bytes {
                format!("CAST({} AS BLOB)", backend.literal(name, ty))
            } else {
                backend.literal(name, ty)
            }
        })
        .collect();
    let quoted_table = backend.quote_ident(&table.name);
    let mut sql = format!("SELECT {} FROM {quoted_table}", exprs.join(", "));
    if let Some(filter) = &table.filter {
        sql = format!("{sql} WHERE {filter}");
    }

    let prefix = backend.insert_prefix(&quoted_table, &names.join(", "));
    let (mut batch_rows, mut batch_bytes) = (0, 0);
    let mut line = String::new();
    let mut rows = sqlx::query(AssertSqlSafe(sql)).fetch(&mut *conn);
    while let Some(row) = rows.try_next().await? {
        line.clear();
        line.push('(');
        for (i, raw) in raw.iter().enumerate() {
            if i > 0 {
                line.push_str(", ");
            }
            if *raw {
                match row.try_get::<Option<Vec<u8>>, _>(i)? {
                    Some(bytes) => push_hex_literal(&mut line, &bytes),
                    None => line.push_str("NULL"),
                }
            } else {
                // The literal expressions return the text `NULL` for NULL, so
                // SQL NULL means the server failed to quote the value.
                let no_value = || {
                    anyhow!(
                        "column {}: the database returned no quoted value (too large? \
                         e.g. MySQL max_allowed_packet)",
                        names[i]
                    )
                };
                if sqlite_bytes {
                    let bytes: Vec<u8> = row.try_get::<Option<_>, _>(i)?.ok_or_else(no_value)?;
                    match std::str::from_utf8(&bytes) {
                        Ok(literal) => backend.push_literal(&mut line, literal),
                        // Only text (marked `t`) can be invalid UTF-8.
                        Err(_) => {
                            line.push_str("CAST(");
                            push_hex_literal(&mut line, bytes.strip_prefix(b"t").unwrap_or(&bytes));
                            line.push_str(" AS TEXT)");
                        }
                    }
                } else {
                    let literal: String = row.try_get::<Option<_>, _>(i)?.ok_or_else(no_value)?;
                    backend.push_literal(&mut line, &literal);
                }
            }
        }
        line.push(')');

        if batch_rows > 0 && batch_bytes + line.len() > BATCH_BYTES {
            out.write_all(b";\n")?;
            (batch_rows, batch_bytes) = (0, 0);
        }
        if batch_rows == 0 {
            writeln!(out, "{prefix}")?;
        } else {
            out.write_all(b",\n")?;
        }
        out.write_all(line.as_bytes())?;
        batch_rows += 1;
        batch_bytes += line.len();
        if batch_rows == BATCH_ROWS || batch_bytes >= BATCH_BYTES {
            out.write_all(b";\n")?;
            (batch_rows, batch_bytes) = (0, 0);
        }
        progress.row(out.bytes);
    }
    if batch_rows > 0 {
        out.write_all(b";\n")?;
    }
    Ok(())
}

fn push_hex_literal(line: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    line.reserve(bytes.len() * 2 + 3);
    line.push_str("X'");
    for b in bytes {
        line.push(HEX[(b >> 4) as usize] as char);
        line.push(HEX[(b & 15) as usize] as char);
    }
    line.push('\'');
}

/// Output writer that counts the bytes written (for `--progress`).
struct Counting {
    inner: std::io::BufWriter<Box<dyn Write>>,
    bytes: u64,
}

impl Write for Counting {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
