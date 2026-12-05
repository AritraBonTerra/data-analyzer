//! Column statistics: DuckDB's SUMMARIZE plus histograms and top values.

use anyhow::Result;
use duckdb::Connection;

use crate::dataset::{
    Column, ColumnKind, Dataset, DistributionTicket, Frame, Latest, ProfileTicket, TopValuesTicket,
    is_list,
};
use crate::nested::plain_time;
use crate::sql::quote_ident;

/// One row of DuckDB's `SUMMARIZE`. Values are text so dates and numbers share a shape.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnSummary {
    pub name: String,
    pub count: u64,
    /// Exact, unlike SUMMARIZE's two-decimal percentage, so one null in millions shows.
    pub nulls: u64,
    pub null_percent: f64,
    /// Approximate (HyperLogLog), which is what makes this fast on big files.
    pub distinct: u64,
    pub min: Option<String>,
    pub max: Option<String>,
    pub mean: Option<String>,
    pub std: Option<String>,
    pub q25: Option<String>,
    pub median: Option<String>,
    pub q75: Option<String>,
}

/// The shape of a column's values: bins for continuous data, counts for the rest.
#[derive(Clone, Debug, PartialEq)]
pub enum Distribution {
    Histogram(Vec<Bin>),
    /// Most common values first. `None` is NULL. `other` counts everything not listed.
    Categories {
        values: Vec<(Option<String>, u64)>,
        other: u64,
    },
    /// No non-null values.
    Empty,
}

/// An equal-width bin. `first`/`last` are the smallest and largest values that
/// fell in it, formatted for the column's type, or `None` when the bin is empty.
#[derive(Clone, Debug, PartialEq)]
pub struct Bin {
    pub count: u64,
    pub first: Option<String>,
    pub last: Option<String>,
}

/// A numeric column with this many distinct values or fewer reads better as categories.
const FEW_DISTINCT: u64 = 12;
/// Rows sampled for header sketches; enough for a faithful shape, fast on any size.
const SKETCH_SAMPLE_ROWS: u64 = 200_000;

/// Profiling methods. Each kind of call (summary, sketches, distribution)
/// is interrupted by the next call of the same kind, which makes the older
/// one return [`Cancelled`](crate::Cancelled): only the view on screen is
/// worth profiling. Each call carries a ticket taken when it was requested,
/// so a worker that starts late returns `Cancelled` without interrupting
/// the request that replaced it.
impl Dataset {
    /// SUMMARIZE for every column of `frame`, as the newest profile request.
    pub fn summarize(&self, frame: &Frame) -> Result<Vec<ColumnSummary>> {
        self.summarize_with(self.profile_ticket(), frame)
    }

    /// Like [`Dataset::summarize`], for a request made with `ticket`: once
    /// a newer ticket is issued, or the profile cancelled, it returns
    /// [`Cancelled`](crate::Cancelled) without starting.
    pub fn summarize_with(
        &self,
        ticket: ProfileTicket,
        frame: &Frame,
    ) -> Result<Vec<ColumnSummary>> {
        let conn = self.connection()?;
        let latest = Latest::start_with(
            &self.summary_interrupt,
            &conn,
            &self.latest_profile,
            ticket.0,
        )?;
        let summaries = summarize(&conn, &format!("SELECT * FROM {}", frame.relation));
        let mut summaries = latest.finish(summaries)?;
        if summaries.is_empty() {
            return Ok(summaries);
        }
        // SUMMARIZE rounds null_percentage to two decimals; count nulls exactly.
        let counts = summaries
            .iter()
            .map(|s| format!("count(*) - count({})", quote_ident(&s.name)))
            .collect::<Vec<_>>()
            .join(", ");
        // A cancel between the two queries reaches an idle connection, so
        // look before starting the second scan.
        latest.check()?;
        let nulls: Vec<i64> = latest.finish(
            conn.query_row(
                &format!("SELECT {counts} FROM {}", frame.relation),
                [],
                |r| (0..summaries.len()).map(|i| r.get(i)).collect(),
            )
            .map_err(Into::into),
        )?;
        for (summary, nulls) in summaries.iter_mut().zip(nulls) {
            summary.nulls = nulls as u64;
            if summary.count > 0 {
                summary.null_percent = nulls as f64 * 100.0 / summary.count as f64;
            }
        }
        Ok(summaries)
    }

    /// Exact distribution for one column, for the stats panel, as the
    /// newest distribution request.
    pub fn distribution(
        &self,
        frame: &Frame,
        column: &Column,
        bins: usize,
        top: usize,
    ) -> Result<Distribution> {
        self.distribution_with(self.distribution_ticket(), frame, column, bins, top)
    }

    /// Like [`Dataset::distribution`], for a request made with `ticket`;
    /// see [`Dataset::summarize_with`].
    pub fn distribution_with(
        &self,
        ticket: DistributionTicket,
        frame: &Frame,
        column: &Column,
        bins: usize,
        top: usize,
    ) -> Result<Distribution> {
        let conn = self.connection()?;
        let latest = Latest::start_with(
            &self.distribution_interrupt,
            &conn,
            &self.latest_distribution,
            ticket.0,
        )?;
        let distribution = distribution(&conn, &latest, &frame.relation, column, bins, top);
        latest.finish(distribution)
    }

    /// A column's distribution with its `top` values, for the column
    /// menu's quick picks, as the newest such request. Exact, like
    /// [`Dataset::distribution`], with a slot of its own so it never
    /// interrupts the stats panel's.
    pub fn top_values(&self, frame: &Frame, column: &Column, top: usize) -> Result<Distribution> {
        self.top_values_with(self.top_values_ticket(), frame, column, top)
    }

    /// Like [`Dataset::top_values`], for a request made with `ticket`;
    /// see [`Dataset::summarize_with`].
    pub fn top_values_with(
        &self,
        ticket: TopValuesTicket,
        frame: &Frame,
        column: &Column,
        top: usize,
    ) -> Result<Distribution> {
        let conn = self.connection()?;
        let latest = Latest::start_with(
            &self.top_values_interrupt,
            &conn,
            &self.latest_top_values,
            ticket.0,
        )?;
        let distribution = distribution(&conn, &latest, &frame.relation, column, 24, top);
        latest.finish(distribution)
    }

    /// Small distributions for every column, computed on a sample, for
    /// column headers, as the newest profile request.
    pub fn sketches(&self, frame: &Frame) -> Result<Vec<Distribution>> {
        self.sketches_with(self.profile_ticket(), frame)
    }

    /// Like [`Dataset::sketches`], for a request made with `ticket`; see
    /// [`Dataset::summarize_with`].
    pub fn sketches_with(&self, ticket: ProfileTicket, frame: &Frame) -> Result<Vec<Distribution>> {
        let conn = self.connection()?;
        let latest = Latest::start_with(
            &self.sketch_interrupt,
            &conn,
            &self.latest_profile,
            ticket.0,
        )?;
        // A temporary table goes with its connection, however this returns.
        let sample = format!("_sample_{}", self.next_id());
        let sampled = conn.execute_batch(&format!(
            "CREATE TEMP TABLE {sample} AS SELECT * FROM {} USING SAMPLE reservoir({SKETCH_SAMPLE_ROWS} ROWS) REPEATABLE (7)",
            frame.relation
        ));
        latest.finish(sampled.map_err(Into::into))?;
        let sketches = frame
            .columns
            .iter()
            .map(|column| {
                latest.check()?;
                // One column that can't be profiled shouldn't hide every other sketch.
                Ok(distribution(&conn, &latest, &sample, column, 24, 3)
                    .unwrap_or(Distribution::Empty))
            })
            .collect::<Result<Vec<_>>>();
        latest.finish(sketches)
    }
}

fn summarize(conn: &Connection, select: &str) -> Result<Vec<ColumnSummary>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT column_name, CAST(\"count\" AS BIGINT), CAST(null_percentage AS DOUBLE),
                CAST(approx_unique AS BIGINT), CAST(min AS VARCHAR), CAST(max AS VARCHAR),
                CAST(avg AS VARCHAR), CAST(std AS VARCHAR), CAST(q25 AS VARCHAR),
                CAST(q50 AS VARCHAR), CAST(q75 AS VARCHAR)
         FROM (SUMMARIZE {select})"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok(ColumnSummary {
            name: r.get(0)?,
            count: r.get::<_, i64>(1)? as u64,
            nulls: 0,
            null_percent: r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
            distinct: r.get::<_, Option<i64>>(3)?.unwrap_or(0) as u64,
            min: r.get(4)?,
            max: r.get(5)?,
            mean: r.get::<_, Option<String>>(6)?.map(|v| tidy_number(&v)),
            std: r.get::<_, Option<String>>(7)?.map(|v| tidy_number(&v)),
            q25: r.get::<_, Option<String>>(8)?.map(|v| tidy_number(&v)),
            median: r.get::<_, Option<String>>(9)?.map(|v| tidy_number(&v)),
            q75: r.get::<_, Option<String>>(10)?.map(|v| tidy_number(&v)),
        })
    })?;
    Ok(rows.collect::<duckdb::Result<_>>()?)
}

/// The distribution of `column` in `relation`: a histogram of `bins` for
/// many distinct numbers or dates, else its `top` values. Takes two
/// statements, and stops between them once `latest` is superseded.
fn distribution(
    conn: &Connection,
    latest: &Latest,
    relation: &str,
    column: &Column,
    bins: usize,
    top: usize,
) -> Result<Distribution> {
    let col = quote_ident(&column.name);
    if let Some(x) = numeric(column) {
        let (lo, hi, distinct): (Option<f64>, Option<f64>, i64) = conn.query_row(
            // Bins span finite values only; ±inf and NaN would make the bin width non-finite.
            &format!(
                "SELECT min({x}) FILTER (isfinite({x})), max({x}) FILTER (isfinite({x})),
                        approx_count_distinct({col}) FROM {relation}"
            ),
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let (Some(lo), Some(hi)) = (lo, hi) else {
            return Ok(Distribution::Empty);
        };
        latest.check()?;
        if distinct as u64 > FEW_DISTINCT && hi > lo && (hi - lo).is_finite() {
            let width = (hi - lo) / bins as f64;
            let bins = histogram(conn, relation, &col, &x, lo, width, bins)?;
            return Ok(Distribution::Histogram(bins));
        }
    }
    categories(conn, relation, &col, top)
}

/// The SQL that histograms bin for `column`: the value itself as a double,
/// or epoch seconds for dates (in UTC for a time with a zone). `None` for
/// columns that can't be binned, lists among them: a `DECIMAL[]` or
/// `TIMESTAMP[]` keeps its element's kind (for filters and bar charts) but
/// is profiled as categories.
pub(crate) fn numeric(column: &Column) -> Option<String> {
    if is_list(&column.sql_type) {
        return None;
    }
    match column.kind {
        ColumnKind::Number => Some(format!("CAST({} AS DOUBLE)", quote_ident(&column.name))),
        ColumnKind::Temporal => Some(format!("CAST(epoch({}) AS DOUBLE)", plain_time(column))),
        _ => None,
    }
}

/// Counts the rows of `relation` in `bins` equal-width bins of `x` (see
/// [`numeric`]) of `width` from `lo`; values past the last bin's end fall
/// in the last bin. Shared by the Stats panel and chart histograms.
pub(crate) fn histogram(
    conn: &Connection,
    relation: &str,
    col: &str,
    x: &str,
    lo: f64,
    width: f64,
    bins: usize,
) -> Result<Vec<Bin>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT least(CAST(floor(({x} - {lo}) / {width}) AS BIGINT), {last}) AS b,
                count(*), CAST(min({col}) AS VARCHAR), CAST(max({col}) AS VARCHAR)
         FROM {relation} WHERE isfinite({x}) GROUP BY 1 ORDER BY 1",
        last = bins - 1,
    ))?;
    let mut out: Vec<Bin> = (0..bins)
        .map(|_| Bin {
            count: 0,
            first: None,
            last: None,
        })
        .collect();
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get(2)?,
            r.get(3)?,
        ))
    })?;
    for row in rows {
        let (b, count, first, last) = row?;
        if let Some(bin) = out.get_mut(b.max(0) as usize) {
            *bin = Bin {
                count: count as u64,
                first,
                last,
            };
        }
    }
    Ok(out)
}

/// The `top` most common values of `col`, in one statement: each row
/// carries the row total (a scalar subquery, much cheaper than a window
/// over every group), so at least one is read even for a `top` of 0. No
/// rows at all is [`Distribution::Empty`].
fn categories(conn: &Connection, relation: &str, col: &str, top: usize) -> Result<Distribution> {
    let mut stmt = conn.prepare(&format!(
        "SELECT v, n, (SELECT count(*) FROM {relation}) FROM (
             SELECT CAST({col} AS VARCHAR) AS v, count(*) AS n FROM {relation} GROUP BY 1
         ) ORDER BY n DESC, v NULLS LAST LIMIT {}",
        top.max(1)
    ))?;
    let mut total = None;
    let mut values = stmt
        .query_map([], |r| {
            total = Some(r.get::<_, i64>(2)? as u64);
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)? as u64))
        })?
        .collect::<duckdb::Result<Vec<_>>>()?;
    let Some(total) = total else {
        return Ok(Distribution::Empty);
    };
    values.truncate(top);
    let listed: u64 = values.iter().map(|(_, n)| n).sum();
    Ok(Distribution::Categories {
        values,
        other: total - listed,
    })
}

/// Trims long decimals from SUMMARIZE's text (e.g. `12.345678901234` → `12.3457`),
/// keeping about five significant digits for values below 1. Leaves dates,
/// other text, and very large or tiny numbers alone.
pub fn tidy_number(value: &str) -> String {
    match value.parse::<f64>() {
        Ok(n) if value.contains('.') && n.abs() < 1e15 && (n == 0.0 || n.abs() >= 1e-8) => {
            let decimals = if n == 0.0 || n.abs() >= 1.0 {
                4
            } else {
                (4 - n.abs().log10().floor() as i32) as usize
            };
            let rounded = format!("{n:.decimals$}");
            rounded
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_string()
        }
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dataset::Slot;
    use crate::{Cancelled, OpenOptions, SqlOutcome};

    /// Runs `test` on a two-row frame and a frame slow to profile, from a
    /// dataset in a fresh directory.
    fn with_frames(name: &str, test: impl FnOnce(&Dataset, &Frame, &Frame)) {
        let dir = std::env::temp_dir().join(format!("da-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("n.csv");
        std::fs::write(&path, "n,label\n1,a\n2,b\n").unwrap();
        let options = OpenOptions {
            cache_dir: dir.join("cache"),
            ..OpenOptions::default()
        };
        let ds = Dataset::open(&path, &options).unwrap();
        let small = ds.materialize(&|_| {}).unwrap();
        let SqlOutcome::Rows(slow) = ds
            .query(
                "SELECT i, i % 1000 AS g, md5(CAST(i AS VARCHAR)) AS s \
                 FROM range(200000) t(i)",
            )
            .unwrap()
        else {
            panic!("no rows");
        };
        test(&ds, &small, &slow);
        drop(ds);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Waits until a call holds `slot`.
    fn started(slot: &Slot) {
        while slot.lock().unwrap().is_none() {
            std::thread::yield_now();
        }
    }

    fn cancelled<T: std::fmt::Debug>(result: Result<T>) {
        let err = result.unwrap_err();
        assert!(err.is::<Cancelled>(), "{err:#}");
    }

    /// A newer summary or sketch call interrupts an older one of its kind,
    /// which returns Cancelled. The newer starts only once the older holds
    /// its slot, so the order is certain.
    #[test]
    fn newer_profile_cancels_older() {
        with_frames("profile-test", |ds, small, slow| {
            std::thread::scope(|scope| {
                let older = scope.spawn(|| ds.summarize(slow));
                started(&ds.summary_interrupt);
                assert_eq!(ds.summarize(small).unwrap().len(), 2);
                cancelled(older.join().unwrap());

                let older = scope.spawn(|| ds.sketches(slow));
                started(&ds.sketch_interrupt);
                assert_eq!(ds.sketches(small).unwrap().len(), 2);
                cancelled(older.join().unwrap());
            });
        });
    }

    /// A worker whose ticket was outdated before it started, by a newer
    /// ticket or a cancel, returns Cancelled without running, and without
    /// interrupting the newer request.
    #[test]
    fn stale_profile_ticket_never_runs() {
        with_frames("profile-ticket-test", |ds, small, slow| {
            let old = ds.profile_ticket();
            let new = ds.profile_ticket();
            std::thread::scope(|scope| {
                let summary = scope.spawn(|| ds.summarize_with(new, slow));
                let sketches = scope.spawn(|| ds.sketches_with(new, slow));
                started(&ds.summary_interrupt);
                started(&ds.sketch_interrupt);
                cancelled(ds.summarize_with(old, small));
                cancelled(ds.sketches_with(old, small));
                assert_eq!(summary.join().unwrap().unwrap().len(), 3);
                assert_eq!(sketches.join().unwrap().unwrap().len(), 3);
            });

            let ticket = ds.profile_ticket();
            ds.cancel_profile();
            cancelled(ds.summarize_with(ticket, small));
            cancelled(ds.sketches_with(ticket, small));
            assert!(ds.summary_interrupt.lock().unwrap().is_none());
            assert!(ds.sketch_interrupt.lock().unwrap().is_none());
        });
    }

    /// The same for the Stats panel's distribution: an older column's
    /// worker starting late returns Cancelled and leaves the current
    /// column's running.
    #[test]
    fn stale_distribution_ticket_never_runs() {
        with_frames("distribution-ticket-test", |ds, small, slow| {
            let old = ds.distribution_ticket();
            let new = ds.distribution_ticket();
            std::thread::scope(|scope| {
                let current =
                    scope.spawn(|| ds.distribution_with(new, slow, &slow.columns[2], 10, 5));
                started(&ds.distribution_interrupt);
                cancelled(ds.distribution_with(old, small, &small.columns[0], 10, 5));
                assert!(matches!(
                    current.join().unwrap().unwrap(),
                    Distribution::Categories { .. }
                ));
            });

            let ticket = ds.distribution_ticket();
            ds.cancel_distribution();
            cancelled(ds.distribution_with(ticket, small, &small.columns[0], 10, 5));
            assert!(ds.distribution_interrupt.lock().unwrap().is_none());
        });
    }

    /// The same for the column menu's quick picks: a menu opened earlier
    /// whose worker starts late never interrupts the newer menu's read.
    #[test]
    fn stale_top_values_ticket_never_runs() {
        with_frames("top-values-ticket-test", |ds, small, slow| {
            let old = ds.top_values_ticket();
            let new = ds.top_values_ticket();
            std::thread::scope(|scope| {
                let current = scope.spawn(|| ds.top_values_with(new, slow, &slow.columns[2], 3));
                started(&ds.top_values_interrupt);
                cancelled(ds.top_values_with(old, small, &small.columns[0], 3));
                assert!(matches!(
                    current.join().unwrap().unwrap(),
                    Distribution::Categories { .. }
                ));
            });

            let ticket = ds.top_values_ticket();
            ds.cancel_distribution();
            cancelled(ds.top_values_with(ticket, small, &small.columns[0], 3));
            assert!(ds.top_values_interrupt.lock().unwrap().is_none());
        });
    }

    #[test]
    fn tidies_numbers() {
        assert_eq!(tidy_number("12.345678901"), "12.3457");
        assert_eq!(tidy_number("-0.5000001"), "-0.5");
        assert_eq!(tidy_number("3.0"), "3");
        assert_eq!(tidy_number("42"), "42");
        assert_eq!(tidy_number("0.000123456789"), "0.00012346");
        assert_eq!(tidy_number("1.234e-08"), "0.00000001234");
        assert_eq!(tidy_number("1.5e-12"), "1.5e-12");
        assert_eq!(
            tidy_number("2024-01-02 03:04:05.5"),
            "2024-01-02 03:04:05.5"
        );
    }
}
