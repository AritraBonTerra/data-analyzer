//! Parquet columns of types DuckDB reads without extensions (TIMESTAMPTZ,
//! TIMESTAMPTZ_NS, VARIANT, GEOMETRY, lists of them): every step the app
//! takes on a file must work on them. Also checks the memory limit each
//! dataset sets.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use da_core::*;

/// A Parquet file written here, removed with its cache dir on drop.
struct Written {
    file: PathBuf,
    cache: PathBuf,
}

impl Drop for Written {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_dir_all(&self.cache);
    }
}

fn temp_path(suffix: &str) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "da-types-{}-{}{suffix}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Writes 50 rows to Parquet: `n` counts up, `v` is `value` (an SQL
/// expression over `i`), NULL on every 7th row.
fn write_parquet(value: &str) -> Written {
    let written = Written {
        file: temp_path(".parquet"),
        cache: temp_path(""),
    };
    // DuckDB would otherwise download extensions it wants, such as ICU.
    let conn = duckdb::Connection::open_in_memory().unwrap();
    conn.execute_batch(&format!(
        "SET autoinstall_known_extensions = false;
         SET autoload_known_extensions = false;
         COPY (SELECT i AS n, CASE WHEN i % 7 = 3 THEN NULL ELSE {value} END AS v
               FROM range(50) t(i)) TO '{}' (FORMAT parquet)",
        written.file.display()
    ))
    .unwrap();
    written
}

fn open(written: &Written) -> (Dataset, Frame) {
    let dataset = Dataset::open(
        &written.file,
        &OpenOptions {
            cache_dir: written.cache.clone(),
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let frame = dataset.materialize(&|_| {}).unwrap();
    (dataset, frame)
}

/// The column `v` as the grid shows it, and its first value.
fn first_value(dataset: &Dataset, frame: &Frame) -> String {
    let page = dataset.fetch(frame, 0, 10).unwrap();
    assert!(!page.rows.is_empty());
    let value = page.rows[0][1].clone().expect("first value is not NULL");
    assert!(!value.is_empty());
    value
}

/// Every step the app takes on an opened file, on the column `v`: page,
/// sort, filter for the first value, search for it and profile; then a
/// histogram of `n` over the same relation.
fn exercise(written: &Written) -> (Dataset, Frame) {
    let (dataset, frame) = open(written);
    assert_eq!(frame.rows, Some(50));
    let v = frame
        .columns
        .iter()
        .find(|c| c.name == "v")
        .unwrap()
        .clone();
    let value = first_value(&dataset, &frame);

    let sorted = dataset
        .apply(
            &frame,
            &ViewSpec {
                sort: vec![SortKey {
                    column: "v".into(),
                    descending: true,
                }],
                ..ViewSpec::default()
            },
        )
        .unwrap();
    assert_eq!(sorted.rows, Some(50));
    first_value(&dataset, &sorted);

    let equal = dataset
        .apply(
            &frame,
            &ViewSpec {
                filters: vec![Filter {
                    column: "v".into(),
                    op: FilterOp::Equals(value.clone()),
                }],
                ..ViewSpec::default()
            },
        )
        .unwrap();
    assert!(equal.rows.unwrap() >= 1, "{} = {value}", v.sql_type);
    assert_eq!(first_value(&dataset, &equal), value);

    let found = dataset
        .apply(
            &frame,
            &ViewSpec {
                search: value.clone(),
                ..ViewSpec::default()
            },
        )
        .unwrap();
    assert!(found.rows.unwrap() >= 1, "search {value}");

    let summary = dataset.summarize(&frame).unwrap();
    let summary = summary.iter().find(|s| s.name == "v").unwrap();
    assert_eq!(summary.count, 50);
    assert_eq!(summary.nulls, 7);

    let sketches = dataset.sketches(&frame).unwrap();
    assert_ne!(sketches[1], Distribution::Empty, "{} sketch", v.sql_type);
    let distribution = dataset.distribution(&frame, &v, 20, 5).unwrap();
    assert_ne!(distribution, Distribution::Empty);

    let spec = ChartSpec::for_columns(&frame.columns[0], None);
    assert_eq!(spec.kind, ChartKind::Histogram);
    assert!(!dataset.chart(&frame, &spec).unwrap().series.is_empty());
    (dataset, frame)
}

/// Whether the dataset's summary says zoned times are shown in UTC.
fn says_utc(dataset: &Dataset) -> bool {
    dataset
        .summary()
        .is_some_and(|s| s.contains("Times with a zone are shown in UTC."))
}

/// Times with a zone are shown as plain UTC times, so nothing needs ICU and
/// nothing shifts to the computer's zone.
#[test]
fn timestamp_with_time_zone() {
    let written = write_parquet("to_timestamp(1700000000 + i * 86400)");
    let (dataset, frame) = exercise(&written);
    let v = &frame.columns[1];
    assert_eq!(v.sql_type, "TIMESTAMP");
    assert_eq!(first_value(&dataset, &frame), "2023-11-14 22:13:20");
    assert!(says_utc(&dataset));

    let spec = ChartSpec::for_columns(v, None);
    assert_eq!(spec.kind, ChartKind::Line);
    let chart = dataset.chart(&frame, &spec).unwrap();
    let rows: f64 = chart
        .series
        .iter()
        .flat_map(|s| s.points.iter().filter_map(|p| p.y))
        .sum();
    assert_eq!(rows, 43.0);

    // Nothing above loaded ICU, which DuckDB loads for `epoch` on a time with
    // a zone even with autoloading off, whenever some other DuckDB installed it.
    // The check only bites on a machine where ICU is installed.
    let SqlOutcome::Rows(icu) = dataset
        .query("SELECT extension_name FROM duckdb_extensions() WHERE loaded AND extension_name = 'icu'")
        .unwrap()
    else {
        panic!("no rows");
    };
    assert_eq!(icu.rows, Some(0));
}

#[test]
fn timestamp_with_time_zone_in_nanoseconds() {
    let written = write_parquet(
        "CAST(make_timestamp_ns(1700000000123456789 + i * 86400000000000) || '+00' AS TIMESTAMPTZ_NS)",
    );
    let (dataset, frame) = exercise(&written);
    assert_eq!(frame.columns[1].sql_type, "TIMESTAMP_NS");
    assert_eq!(
        first_value(&dataset, &frame),
        "2023-11-14 22:13:20.123456789"
    );
    assert!(says_utc(&dataset));
}

/// Infinities have no count since 1970 to rebuild a UTC time from, so they
/// are kept by name; NULLs and fractions of a second are kept too.
#[test]
fn infinite_times_with_a_zone() {
    for (ty, fraction) in [("TIMESTAMPTZ", ".123456"), ("TIMESTAMPTZ_NS", ".123456789")] {
        let written = write_parquet(&format!(
            "CAST(CASE i % 3 WHEN 0 THEN 'infinity' WHEN 1 THEN '-infinity' \
             ELSE '2024-01-01 10:00:00{fraction}+02' END AS {ty})"
        ));
        let (dataset, frame) = open(&written);
        let page = dataset.fetch(&frame, 0, 4).unwrap();
        let values: Vec<_> = page.rows.into_iter().map(|row| row[1].clone()).collect();
        let expected = |text: &str| Some(text.to_string());
        assert_eq!(
            values,
            [
                expected("infinity"),
                expected("-infinity"),
                expected(&format!("2024-01-01 08:00:00{fraction}")),
                None,
            ],
            "{ty}"
        );
        assert_eq!(dataset.summarize(&frame).unwrap()[1].nulls, 7);
        let distribution = dataset.distribution(&frame, &frame.columns[1], 20, 5);
        assert_ne!(distribution.unwrap(), Distribution::Empty);
    }
}

/// A list of times with a zone is a list like any other, not a time.
#[test]
fn list_of_times_with_a_zone() {
    let written = write_parquet("[to_timestamp(1700000000 + i * 86400)]");
    let (dataset, frame) = open(&written);
    let v = &frame.columns[1];
    assert_eq!(v.kind, ColumnKind::Temporal);
    assert!(!says_utc(&dataset));
    assert_eq!(
        first_value(&dataset, &frame),
        "1 item · ['2023-11-14 22:13:20+00']"
    );
    assert_eq!(dataset.summarize(&frame).unwrap()[1].nulls, 7);
    assert_ne!(
        dataset.distribution(&frame, v, 20, 5).unwrap(),
        Distribution::Empty
    );
}

/// A list keeps its element's kind, so it is offered as a bar chart's X and
/// with range filters, but it is profiled as categories: its values can't
/// be cast to a number or a time for a histogram.
#[test]
fn lists_keep_their_element_kind() {
    for (value, kind, middle) in [
        (
            "[CAST(i % 3 AS DECIMAL(6,2))]",
            ColumnKind::Number,
            "[1.00]",
        ),
        (
            "[TIMESTAMP '2024-01-01' + to_days(CAST(i % 3 AS INTEGER))]",
            ColumnKind::Temporal,
            "['2024-01-02 00:00:00']",
        ),
    ] {
        let written = write_parquet(value);
        let (dataset, frame) = open(&written);
        let v = &frame.columns[1];
        assert_eq!(v.kind, kind, "{}", v.sql_type);

        assert!(ChartKind::Bar.fits_x(v), "{}", v.sql_type);
        let spec = ChartSpec {
            kind: ChartKind::Bar,
            x: Some("v".into()),
            ..ChartSpec::default()
        };
        let chart = dataset.chart(&frame, &spec).unwrap();
        // Three values and the empty one.
        assert_eq!(chart.series[0].points.len(), 4, "{}", v.sql_type);

        let above = dataset
            .apply(
                &frame,
                &ViewSpec {
                    filters: vec![Filter {
                        column: "v".into(),
                        op: FilterOp::GreaterThan(middle.into()),
                    }],
                    ..ViewSpec::default()
                },
            )
            .unwrap();
        // A third of the 43 non-empty rows: i % 3 == 2.
        assert_eq!(above.rows, Some(14), "{}", v.sql_type);

        assert!(matches!(
            dataset.distribution(&frame, v, 20, 5).unwrap(),
            Distribution::Categories { .. }
        ));
        assert!(matches!(
            dataset.sketches(&frame).unwrap()[1],
            Distribution::Categories { .. }
        ));
    }
}

/// Parquet export writes the UTC times the grid shows, without a zone.
#[test]
fn exported_times_are_utc() {
    let written = write_parquet("to_timestamp(1700000000 + i * 86400)");
    let (dataset, frame) = open(&written);
    let out = temp_path(".parquet");
    dataset.export(&frame, &out, ExportFormat::Parquet).unwrap();
    let conn = duckdb::Connection::open_in_memory().unwrap();
    let (ty, first): (String, String) = conn
        .query_row(
            &format!(
                "SELECT typeof(v), CAST(v AS VARCHAR) FROM '{}' LIMIT 1",
                out.display()
            ),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let _ = std::fs::remove_file(&out);
    assert_eq!(
        (ty.as_str(), first.as_str()),
        ("TIMESTAMP", "2023-11-14 22:13:20")
    );
}

#[test]
fn timestamp_with_time_zone_in_csv() {
    let written = Written {
        file: temp_path(".csv"),
        cache: temp_path(""),
    };
    std::fs::write(
        &written.file,
        "id,at\n1,2024-03-01 10:00:00+02\n2,2024-03-02 23:30:00-05\n",
    )
    .unwrap();
    let (dataset, frame) = open(&written);
    assert_eq!(frame.columns[1].sql_type, "TIMESTAMP");
    let page = dataset.fetch(&frame, 0, 2).unwrap();
    assert_eq!(page.rows[0][1].as_deref(), Some("2024-03-01 08:00:00"));
    assert_eq!(page.rows[1][1].as_deref(), Some("2024-03-03 04:30:00"));
}

#[test]
fn variant() {
    let written = write_parquet(
        "CASE WHEN i % 2 = 0 THEN CAST(i AS VARIANT) ELSE CAST('text ' || i AS VARIANT) END",
    );
    exercise(&written);
}

#[test]
fn geometry() {
    let written = write_parquet("CAST('POINT (' || i || ' ' || (i * 2) || ')' AS GEOMETRY)");
    exercise(&written);
}

/// Bytes in a size as DuckDB shows it, like `12.7 GiB`.
fn bytes(shown: &str) -> f64 {
    let (number, unit) = shown.split_once(' ').unwrap();
    let power = ["bytes", "KiB", "MiB", "GiB", "TiB"]
        .iter()
        .position(|u| *u == unit)
        .unwrap();
    number.parse::<f64>().unwrap() * 1024f64.powi(power as i32)
}

/// A dataset's memory limit is three quarters of DuckDB's own default:
/// 60% where DuckDB takes 80% of the same memory, so it never raises it.
#[test]
fn memory_limit_lowers_the_default() {
    let setting = "SELECT current_setting('memory_limit')";
    let written = write_parquet("i");
    let (dataset, _) = open(&written);
    let SqlOutcome::Rows(frame) = dataset.query(setting).unwrap() else {
        panic!("no rows");
    };
    let limit = dataset.fetch(&frame, 0, 1).unwrap().rows[0][0]
        .clone()
        .unwrap();

    let conn = duckdb::Connection::open_in_memory().unwrap();
    let default: String = conn.query_row(setting, [], |r| r.get(0)).unwrap();
    // Both are shown to one decimal, so they agree to within that.
    let ratio = bytes(&limit) / bytes(&default);
    assert!((0.7..=0.8).contains(&ratio), "{limit} of {default}");
}
