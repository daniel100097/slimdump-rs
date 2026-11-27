//! `--progress`: table, rows, speed, bytes and an estimate of the time left, on stderr.

use std::io::IsTerminal;
use std::time::{Duration, Instant};

pub struct Progress {
    enabled: bool,
    /// On a terminal one line is redrawn in place; otherwise whole lines are
    /// printed at a low rate, so logs stay short.
    tty: bool,
    start: Instant,
    dump_start: Instant,
    tables: usize,
    /// Expected rows over all tables (counted up front).
    total: u64,
    /// Rows written in finished tables.
    done: u64,
    table: String,
    table_index: usize,
    table_rows: u64,
    table_start: Instant,
    checked_bytes: u64,
    last_draw: Instant,
    line_open: bool,
}

impl Progress {
    pub fn new(enabled: bool, tables: usize) -> Self {
        let now = Instant::now();
        Self {
            enabled,
            tty: std::io::stderr().is_terminal(),
            start: now,
            dump_start: now,
            tables,
            total: 0,
            done: 0,
            table: String::new(),
            table_index: 0,
            table_rows: 0,
            table_start: now,
            checked_bytes: 0,
            last_draw: now,
            line_open: false,
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Announces that the rows of a table are being counted.
    pub fn counting(&mut self, index: usize, name: &str) {
        if self.tty {
            self.draw(&format!(
                "counting rows: {name} ({}/{})",
                index + 1,
                self.tables
            ));
        } else if index == 0 {
            eprintln!("slimdump: counting rows in {} tables", self.tables);
        }
    }

    pub fn start_dump(&mut self, total: u64) {
        self.total = total;
        self.dump_start = Instant::now();
    }

    pub fn start_table(&mut self, index: usize, name: &str, bytes: u64) {
        self.table = name.to_string();
        self.table_index = index;
        self.table_rows = 0;
        self.table_start = Instant::now();
        self.checked_bytes = bytes;
        if self.enabled && self.tty {
            self.draw(&self.status(bytes));
        }
    }

    /// Called once per written row; only looks at the clock every 1024 rows
    /// (or after 64 MB).
    #[inline]
    pub fn row(&mut self, bytes: u64) {
        self.table_rows += 1;
        if self.enabled
            && (self.table_rows.is_multiple_of(1024) || bytes - self.checked_bytes > 64 << 20)
        {
            self.checked_bytes = bytes;
            let interval = Duration::from_secs(if self.tty { 1 } else { 30 });
            if self.last_draw.elapsed() >= interval {
                self.draw(&self.status(bytes));
            }
        }
    }

    pub fn finish_table(&mut self, bytes: u64) {
        if self.enabled {
            self.draw(&format!("{} - done", self.status(bytes)));
            self.end_line();
        }
        self.done += self.table_rows;
        self.table_rows = 0;
    }

    pub fn finish(&mut self, bytes: u64) {
        if self.enabled {
            self.end_line();
            eprintln!(
                "slimdump: done: {} rows in {} tables, {}, {:.1}s",
                self.done,
                self.tables,
                mb(bytes),
                self.start.elapsed().as_secs_f64()
            );
        }
    }

    fn status(&self, bytes: u64) -> String {
        let table_secs = self.table_start.elapsed().as_secs_f64();
        let rows = self.done + self.table_rows;
        let mut line = format!(
            "{} ({}/{}): {} rows, {:.0} rows/s, {} written",
            self.table,
            self.table_index + 1,
            self.tables,
            self.table_rows,
            self.table_rows as f64 / table_secs.max(0.001),
            mb(bytes)
        );
        if self.total > 0 {
            let percent = 100.0 * rows as f64 / self.total as f64;
            let elapsed = self.dump_start.elapsed().as_secs_f64();
            let rate = rows as f64 / elapsed.max(0.001);
            line += &format!(", {percent:.0}% of all rows");
            // The first seconds give no usable rate.
            if rows > 0 && elapsed >= 2.0 {
                let left = self.total.saturating_sub(rows) as f64 / rate;
                line += &format!(", about {} left", duration(left));
            }
        }
        line
    }

    fn draw(&mut self, line: &str) {
        self.last_draw = Instant::now();
        if self.tty {
            eprint!("\rslimdump: {line}\x1b[K");
            self.line_open = true;
        } else {
            eprintln!("slimdump: {line}");
        }
    }

    /// Ends an in-place line, so following output (warnings, errors) starts on its own line.
    pub fn end_line(&mut self) {
        if self.line_open {
            eprintln!();
            self.line_open = false;
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.end_line();
    }
}

fn duration(secs: f64) -> String {
    let s = secs.round() as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}
