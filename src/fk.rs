//! Dump-time check for foreign keys whose referenced rows are not in the dump.

use crate::backend::Backend;
use crate::config::{Config, Table};
use anyhow::{Context, Result};
use sqlx::{AnyConnection, AssertSqlSafe};

/// A foreign key of a dumped table whose parent table is not dumped, or that
/// references rows the dump does not contain.
pub struct Finding {
    pub table: String,
    pub constraint: String,
    pub columns: Vec<String>,
    pub parent: String,
    pub parent_columns: Vec<String>,
    /// Dumped rows whose reference (all columns non-NULL) has no match in the dump.
    pub rows: i64,
    pub parent_dumped: bool,
}

impl Finding {
    pub fn describe(&self) -> String {
        let what = if self.rows > 0 {
            format!(
                "{} dumped rows reference rows that are not in the dump",
                self.rows
            )
        } else {
            "references a table that is not in the dump".to_string()
        };
        let child = columns(&self.table, &self.columns);
        let parent = columns(&self.parent, &self.parent_columns);
        format!("{child} -> {parent}: {what}")
    }
}

fn columns(table: &str, cols: &[String]) -> String {
    match cols {
        [col] => format!("{table}.{col}"),
        _ => format!("{table}.({})", cols.join(", ")),
    }
}

/// The dumped rows of a table as a derived table, so its `where` stays in its
/// own scope (and an `ORDER BY ... LIMIT` in it keeps working).
pub fn subset(backend: Backend, table: &Table) -> String {
    let name = backend.quote_ident(&table.name);
    match &table.filter {
        Some(filter) => format!("(SELECT * FROM {name} WHERE {filter}\n)"),
        None => format!("(SELECT * FROM {name})"),
    }
}

/// Checks every foreign key of every dumped table.
pub async fn check(
    conn: &mut AnyConnection,
    backend: Backend,
    config: &Config,
) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for table in &config.tables {
        let context = || format!("table `{}`", table.name);
        let rows: Vec<(String, String, String, String)> =
            sqlx::query_as(backend.foreign_keys_query())
                .bind(&table.name)
                .fetch_all(&mut *conn)
                .await
                .with_context(context)?;
        let mut fks: Vec<Finding> = Vec::new();
        for (constraint, parent, column, parent_column) in rows {
            match fks.last_mut() {
                Some(fk) if fk.constraint == constraint => {
                    fk.columns.push(column);
                    fk.parent_columns.push(parent_column);
                }
                _ => fks.push(Finding {
                    table: table.name.clone(),
                    constraint,
                    columns: vec![column],
                    parent,
                    parent_columns: vec![parent_column],
                    rows: 0,
                    parent_dumped: false,
                }),
            }
        }

        for mut fk in fks {
            let q = |c: &String| backend.quote_ident(c);
            let parent = config
                .tables
                .iter()
                .find(|t| backend.same_table(&t.name, &fk.parent));
            let not_null: Vec<String> = fk
                .columns
                .iter()
                .map(|c| format!("c.{} IS NOT NULL", q(c)))
                .collect();
            let mut sql = format!(
                "SELECT count(*) FROM {} c WHERE {}",
                subset(backend, table),
                not_null.join(" AND ")
            );
            if let Some(parent) = parent {
                let matches: Vec<String> = fk
                    .columns
                    .iter()
                    .zip(&fk.parent_columns)
                    .map(|(c, p)| format!("p.{} = c.{}", q(p), q(c)))
                    .collect();
                sql += &format!(
                    " AND NOT EXISTS (SELECT 1 FROM {} p WHERE {})",
                    subset(backend, parent),
                    matches.join(" AND ")
                );
            }
            fk.rows = sqlx::query_scalar(AssertSqlSafe(sql))
                .fetch_one(&mut *conn)
                .await
                .with_context(context)?;
            fk.parent_dumped = parent.is_some();
            if fk.rows > 0 || !fk.parent_dumped {
                findings.push(fk);
            }
        }
    }
    Ok(findings)
}
