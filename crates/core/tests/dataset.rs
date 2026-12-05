use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use da_core::*;

/// A fresh scratch directory per test; removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "da-core-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn open(&self, path: &Path) -> Dataset {
        Dataset::open(
            path,
            &OpenOptions {
                cache_dir: self.0.join("cache"),
                ..Default::default()
            },
        )
        .unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn cells(page: &Page) -> Vec<Vec<String>> {
    page.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|c| c.clone().unwrap_or_else(|| "∅".into()))
                .collect()
        })
        .collect()
}

fn names(frame: &Frame) -> Vec<&str> {
    frame.columns.iter().map(|c| c.name.as_str()).collect()
}

#[test]
fn csv_previews_then_materializes() {
    let s = Scratch::new();
    let path = s.write(
        "people.csv",
        "id,name,score\n1,Ada,9.5\n2,Grace,\n3,Linus,7\n",
    );
    let ds = s.open(&path);
    assert!(!ds.is_loaded());

    let preview = ds.frame().unwrap();
    assert_eq!(preview.rows, None);
    assert_eq!(names(&preview), ["id", "name", "score"]);
    assert_eq!(
        cells(&ds.fetch(&preview, 0, 2).unwrap())[1],
        ["2", "Grace", "∅"]
    );

    let progress = std::sync::Mutex::new(Vec::new());
    let frame = ds
        .materialize(&|p| progress.lock().unwrap().push(p))
        .unwrap();
    assert!(ds.is_loaded());
    assert_eq!(frame.rows, Some(3));
    assert_eq!(*progress.lock().unwrap().last().unwrap(), 1.0);
    let kinds: Vec<_> = frame.columns.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        [ColumnKind::Number, ColumnKind::Text, ColumnKind::Number]
    );
    assert_eq!(
        cells(&ds.fetch(&frame, 2, 10).unwrap()),
        [["3", "Linus", "7"]]
    );
    assert_eq!(ds.notice(), None);
}

#[test]
fn csv_with_late_type_change_falls_back_instead_of_failing() {
    let s = Scratch::new();
    // 30k numeric rows, then text: past the sniffer's default sample.
    let mut csv = String::from("a,b\n");
    for i in 0..30_000 {
        csv.push_str(&format!("{i},x\n"));
    }
    csv.push_str("oops,y\n");
    let path = s.write("late.csv", &csv);
    let ds = s.open(&path);
    let frame = ds.materialize(&|_| {}).unwrap();
    assert_eq!(frame.rows, Some(30_001));
    let last = ds.fetch(&frame, 30_000, 1).unwrap();
    assert_eq!(cells(&last), [["oops", "y"]]);
}

#[test]
fn floats_print_compactly() {
    let s = Scratch::new();
    let path = s.write(
        "f.csv",
        "x\n0.0000581092822151589\n501.00073403878823\n0.1\n1e20\n\n",
    );
    let ds = s.open(&path);
    let frame = ds.materialize(&|_| {}).unwrap();
    assert_eq!(frame.columns[0].sql_type, "DOUBLE");
    assert_eq!(
        cells(&ds.fetch(&frame, 0, 10).unwrap()),
        [
            ["5.81092822152e-05"],
            ["501.000734039"],
            ["0.1"],
            ["1e+20"],
            ["∅"]
        ]
    );
}

#[test]
fn ragged_csv_opens() {
    let s = Scratch::new();
    // Mostly well-formed, with one short row and one long row past the sniff sample.
    let mut csv = String::from("a,b,c\n");
    for i in 0..30_000 {
        csv.push_str(&format!("{i},x,y\n"));
    }
    csv.push_str("short,row\nlong,row,with,extra\n");
    let ds = s.open(&s.write("ragged.csv", &csv));
    let frame = ds.materialize(&|_| {}).unwrap();
    assert_eq!(names(&frame), ["a", "b", "c"]);
    assert_eq!(frame.rows, Some(30_002), "{frame:?}");
    assert_eq!(
        cells(&ds.fetch(&frame, 30_000, 1).unwrap()),
        [["short", "row", "∅"]]
    );
    assert!(ds.notice().is_some());
}

#[test]
fn tsv_and_ndjson() {
    let s = Scratch::new();
    let tsv = s.write("t.tsv", "x\ty\n1\thello, world\n");
    let ds = s.open(&tsv);
    let frame = ds.materialize(&|_| {}).unwrap();
    assert_eq!(
        cells(&ds.fetch(&frame, 0, 5).unwrap()),
        [["1", "hello, world"]]
    );

    let ndjson = s.write("t.jsonl", "{\"a\":1,\"b\":\"x\"}\n{\"a\":2,\"b\":null}\n");
    let ds = s.open(&ndjson);
    let frame = ds.materialize(&|_| {}).unwrap();
    assert_eq!(frame.rows, Some(2));
    assert_eq!(
        cells(&ds.fetch(&frame, 0, 5).unwrap()),
        [["1", "x"], ["2", "∅"]]
    );
}

#[test]
fn json_array() {
    let s = Scratch::new();
    let path = s.write("a.json", r#"[{"k":"a","v":1.5},{"k":"b","v":2}]"#);
    let ds = s.open(&path);
    let frame = ds.materialize(&|_| {}).unwrap();
    assert_eq!(frame.rows, Some(2));
    assert_eq!(names(&frame), ["k", "v"]);
}

#[test]
fn parquet_is_ready_immediately() {
    let s = Scratch::new();
    let csv = s.write("src.csv", "n,s\n1,a\n2,b\n3,c\n");
    let pq = s.0.join("out.parquet");
    let ds = s.open(&csv);
    let frame = ds.materialize(&|_| {}).unwrap();
    ds.export(&frame, &pq, ExportFormat::Parquet, &|_| {})
        .unwrap();

    let ds = s.open(&pq);
    assert!(ds.is_loaded());
    let frame = ds.frame().unwrap();
    assert_eq!(frame.rows, Some(3));
    assert_eq!(cells(&ds.fetch(&frame, 1, 1).unwrap()), [["2", "b"]]);
}

/// Whether an export left a staging file (`.da-export-*.partial`) beside `path`.
fn partial_left(path: &Path) -> bool {
    std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().starts_with(".da-export-"))
}

#[test]
fn every_export_format_round_trips_with_progress() {
    let s = Scratch::new();
    let csv = s.write("src.csv", "n,s\n1,a\n2,b\n3,\"c, d\"\n");
    let ds = s.open(&csv);
    let frame = ds.materialize(&|_| {}).unwrap();
    for format in [
        ExportFormat::Csv,
        ExportFormat::Tsv,
        ExportFormat::Parquet,
        ExportFormat::Json,
    ] {
        let out = s.0.join(format!("out.{}", format.extension()));
        let last = std::sync::Mutex::new(0.0);
        ds.export(&frame, &out, format, &|p| *last.lock().unwrap() = p)
            .unwrap();
        assert_eq!(*last.lock().unwrap(), 1.0, "{format:?}");
        assert!(!partial_left(&out), "{format:?}");
        let back = s.open(&out);
        assert_eq!(
            back.materialize(&|_| {}).unwrap().rows,
            Some(3),
            "{format:?}"
        );
    }
    let tsv = std::fs::read_to_string(s.0.join("out.tsv")).unwrap();
    assert!(tsv.starts_with("n\ts\n1\ta\n"), "{tsv:?}");

    // Compressed by the final name, not the `.partial` one written first.
    for name in ["out.csv.gz", "OUT.CSV.GZ"] {
        let gz = s.0.join(name);
        ds.export(&frame, &gz, ExportFormat::Csv, &|_| {}).unwrap();
        assert_eq!(std::fs::read(&gz).unwrap()[..2], [0x1f, 0x8b], "{name}");
    }

    // A file that happens to have the old staging name is left alone.
    let other = s.write("mine.csv.partial", "not ours");
    ds.export(&frame, &s.0.join("mine.csv"), ExportFormat::Csv, &|_| {})
        .unwrap();
    assert_eq!(std::fs::read_to_string(&other).unwrap(), "not ours");

    // A name near the filesystem's limit still exports.
    let long = s.0.join(format!("{}.csv", "x".repeat(247)));
    ds.export(&frame, &long, ExportFormat::Csv, &|_| {})
        .unwrap();
    assert!(long.exists() && !partial_left(&long));
}

#[test]
fn a_cancelled_export_leaves_no_file_and_keeps_the_old_one() {
    let s = Scratch::new();
    let csv = s.write("src.csv", "n\n1\n");
    let ds = s.open(&csv);
    // Enough rows that the export is still running when progress first reports.
    let SqlOutcome::Rows(big) = ds.query("SELECT range AS n FROM range(2000000)").unwrap() else {
        panic!("expected rows");
    };
    let out = s.write("out.csv", "keep me");
    let err = ds
        .export(&big, &out, ExportFormat::Csv, &|_| ds.cancel_export())
        .unwrap_err();
    assert!(err.is::<Cancelled>(), "{err:#}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "keep me");
    assert!(!partial_left(&out));

    // A cancel that lands before the worker starts stops it too.
    let fresh = s.0.join("fresh.csv");
    let ticket = ds.export_ticket();
    ds.cancel_export();
    let err = ds
        .export_with(ticket, &big, &fresh, ExportFormat::Csv, &|_| {})
        .unwrap_err();
    assert!(err.is::<Cancelled>(), "{err:#}");
    assert!(!fresh.exists() && !partial_left(&fresh));
}

#[test]
fn xlsx_and_xls_load_with_types() {
    for name in ["fruit.xlsx", "fruit.xls"] {
        let s = Scratch::new();
        let ds = s.open(&fixture(name));
        assert!(ds.is_loaded(), "{name}");
        assert_eq!(ds.parts()[ds.part()].label, "Fruit", "{name}");
        let frame = ds.frame().unwrap();
        assert_eq!(frame.rows, Some(3), "{name}");
        assert_eq!(
            names(&frame),
            ["id", "name", "price", "when", "ok", "mixed"],
            "{name}"
        );
        let types: Vec<&str> = frame.columns.iter().map(|c| c.sql_type.as_str()).collect();
        assert_eq!(
            types,
            [
                "BIGINT",
                "VARCHAR",
                "DOUBLE",
                "TIMESTAMP",
                "BOOLEAN",
                "VARCHAR"
            ],
            "{name}"
        );
        assert_eq!(
            cells(&ds.fetch(&frame, 0, 1).unwrap())[0],
            ["1", "apple", "1.5", "2024-01-02 03:04:05", "true", "10"],
            "{name}"
        );
        assert_eq!(cells(&ds.fetch(&frame, 1, 1).unwrap())[0][2], "∅", "{name}");
    }
}

#[test]
fn empty_sheet_opens() {
    let s = Scratch::new();
    let ds = Dataset::open(
        &fixture("fruit.xlsx"),
        &OpenOptions {
            cache_dir: s.0.join("cache"),
            part: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(ds.part(), 1);
    assert_eq!(ds.frame().unwrap().rows, Some(0));
}

fn numbers(s: &Scratch) -> (Dataset, Frame) {
    let mut csv = String::from("n,label,day\n");
    for i in 0..100 {
        csv.push_str(&format!(
            "{i},{},2024-01-{:02}\n",
            if i % 3 == 0 { "fizz" } else { "other" },
            i % 28 + 1
        ));
    }
    csv.push_str(",,\n");
    let ds = s.open(&s.write("n.csv", &csv));
    let frame = ds.materialize(&|_| {}).unwrap();
    (ds, frame)
}

#[test]
fn sort_filter_and_search() {
    let s = Scratch::new();
    let (ds, base) = numbers(&s);

    let spec = ViewSpec {
        sort: vec![SortKey {
            column: "n".into(),
            descending: true,
        }],
        filters: vec![Filter {
            column: "n".into(),
            op: FilterOp::GreaterThan("90".into()),
        }],
        search: String::new(),
    };
    let view = ds.apply(&base, &spec).unwrap();
    assert_eq!(view.rows, Some(9));
    assert_eq!(cells(&ds.fetch(&view, 0, 1).unwrap())[0][0], "99");

    let spec = ViewSpec {
        search: "FIZZ".into(),
        ..Default::default()
    };
    assert_eq!(ds.apply(&base, &spec).unwrap().rows, Some(34));

    let spec = ViewSpec {
        filters: vec![Filter {
            column: "label".into(),
            op: FilterOp::IsNull,
        }],
        ..Default::default()
    };
    assert_eq!(ds.apply(&base, &spec).unwrap().rows, Some(1));

    let spec = ViewSpec {
        filters: vec![Filter {
            column: "day".into(),
            op: FilterOp::Between("2024-01-01".into(), "2024-01-02".into()),
        }],
        ..Default::default()
    };
    assert_eq!(ds.apply(&base, &spec).unwrap().rows, Some(8));

    // An empty spec is the base frame itself.
    assert_eq!(ds.apply(&base, &ViewSpec::default()).unwrap().id, base.id);
}

#[test]
fn summaries_and_distributions() {
    let s = Scratch::new();
    let (ds, frame) = numbers(&s);

    let summary = ds.summarize(&frame).unwrap();
    assert_eq!(summary.len(), 3);
    assert_eq!(summary[0].name, "n");
    assert_eq!(summary[0].min.as_deref(), Some("0"));
    assert_eq!(summary[0].max.as_deref(), Some("99"));
    assert!(
        (summary[0].null_percent - 0.99).abs() < 0.01,
        "{:?}",
        summary[0]
    );

    match ds.distribution(&frame, &frame.columns[0], 10, 5).unwrap() {
        Distribution::Histogram(bins) => {
            assert_eq!(bins.len(), 10);
            assert_eq!(bins.iter().map(|b| b.count).sum::<u64>(), 100);
            assert_eq!(bins[0].first.as_deref(), Some("0"));
        }
        other => panic!("{other:?}"),
    }
    match ds.distribution(&frame, &frame.columns[1], 10, 5).unwrap() {
        Distribution::Categories { values, other } => {
            assert_eq!(values[0], (Some("other".into()), 66));
            assert_eq!(values[1], (Some("fizz".into()), 34));
            assert_eq!(other, 0);
        }
        other => panic!("{other:?}"),
    }
    // No rows at all, with or without a total to count against.
    let none = ds
        .apply(
            &frame,
            &ViewSpec {
                search: "no such value".into(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(none.rows, Some(0));
    for column in none.columns.iter() {
        assert_eq!(
            ds.distribution(&none, column, 10, 5).unwrap(),
            Distribution::Empty
        );
    }

    // No values listed still counts the rows.
    let SqlOutcome::Rows(one) = ds.query("SELECT 'a' AS v").unwrap() else {
        panic!("no rows");
    };
    assert_eq!(
        ds.distribution(&one, &one.columns[0], 10, 0).unwrap(),
        Distribution::Categories {
            values: Vec::new(),
            other: 1
        }
    );

    let sketches = ds.sketches(&frame).unwrap();
    assert_eq!(sketches.len(), 3);
    assert!(
        matches!(sketches[2], Distribution::Histogram(_)),
        "{:?}",
        sketches[2]
    );
}

#[test]
fn stats_work_with_columns_named_like_aliases() {
    let s = Scratch::new();
    let mut csv = String::from("v,b,n\n");
    for i in 0..50 {
        csv.push_str(&format!("{},{},{i}\n", i % 3, i % 5));
    }
    let ds = s.open(&s.write("alias.csv", &csv));
    let frame = ds.materialize(&|_| {}).unwrap();
    assert_eq!(ds.sketches(&frame).unwrap().len(), 3);
    assert!(matches!(
        ds.distribution(&frame, &frame.columns[2], 10, 5).unwrap(),
        Distribution::Histogram(_)
    ));
}

#[test]
fn histograms_skip_infinite_values() {
    let s = Scratch::new();
    let mut csv = String::from("x\n");
    for i in 1..=20 {
        csv.push_str(&format!("{i}.5\n"));
    }
    csv.push_str("inf\n-inf\nnan\n");
    let ds = s.open(&s.write("inf.csv", &csv));
    let frame = ds.materialize(&|_| {}).unwrap();
    assert_eq!(frame.columns[0].sql_type, "DOUBLE");
    match ds.distribution(&frame, &frame.columns[0], 10, 5).unwrap() {
        Distribution::Histogram(bins) => {
            assert_eq!(bins.iter().map(|b| b.count).sum::<u64>(), 20);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        ds.sketches(&frame).unwrap()[0],
        Distribution::Histogram(_)
    ));
}

#[test]
fn huge_ranges_fall_back_to_top_values() {
    let s = Scratch::new();
    let mut csv = String::from("x\n-1e308\n1e308\n");
    for i in 0..20 {
        csv.push_str(&format!("{i}.5\n"));
    }
    let ds = s.open(&s.write("huge.csv", &csv));
    let frame = ds.materialize(&|_| {}).unwrap();
    assert!(matches!(
        ds.distribution(&frame, &frame.columns[0], 10, 5).unwrap(),
        Distribution::Categories { .. }
    ));
}

#[test]
fn counts_sparse_nulls_exactly() {
    let s = Scratch::new();
    let mut csv = String::from("x\n");
    for i in 0..100_000 {
        csv.push_str(&format!("{i}\n"));
    }
    csv.push('\n'); // one null in 100,001 rows rounds to 0.00% in SUMMARIZE
    let ds = s.open(&s.write("sparse.csv", &csv));
    let frame = ds.materialize(&|_| {}).unwrap();
    let summary = &ds.summarize(&frame).unwrap()[0];
    assert_eq!(summary.nulls, 1);
    assert!(summary.null_percent > 0.0);
}

#[test]
fn sql_queries() {
    let s = Scratch::new();
    let (ds, _) = numbers(&s);

    let SqlOutcome::Rows(frame) = ds
        .query("SELECT label, count(*) AS c FROM data GROUP BY label ORDER BY c DESC;")
        .unwrap()
    else {
        panic!("expected rows");
    };
    assert_eq!(names(&frame), ["label", "c"]);
    assert_eq!(frame.rows, Some(3));
    assert_eq!(cells(&ds.fetch(&frame, 0, 1).unwrap()), [["other", "66"]]);

    assert!(matches!(
        ds.query("SUMMARIZE data").unwrap(),
        SqlOutcome::Rows(_)
    ));
    let commented = ds.query("SELECT 1 AS x -- trailing comment").unwrap();
    assert!(matches!(commented, SqlOutcome::Rows(f) if f.rows == Some(1)));
    assert!(matches!(
        ds.query("CREATE TABLE t AS SELECT 1 AS x").unwrap(),
        SqlOutcome::Done
    ));
    let err = ds.query("SELEC nope").unwrap_err().to_string();
    assert!(err.to_lowercase().contains("syntax"), "{err}");
}

/// `Dataset::frame()` counts the rows as they are now, rows SQL added
/// among them.
#[test]
fn frame_counts_rows_sql_added() {
    let s = Scratch::new();
    let (ds, before) = numbers(&s);
    assert_eq!(before.rows, Some(101));
    assert!(matches!(
        ds.query("INSERT INTO _data SELECT * FROM _data").unwrap(),
        SqlOutcome::Done
    ));
    assert_eq!(ds.frame().unwrap().rows, Some(202));
}

#[test]
fn sql_shows_what_commands_return() {
    let s = Scratch::new();
    let (ds, _) = numbers(&s);
    // DuckDB reads these as subqueries, so they come back typed.
    for sql in [
        "DESCRIBE data",
        "SHOW TABLES",
        "SUMMARIZE data",
        "PIVOT (SELECT n % 2 AS odd, label FROM data) ON odd USING count(*)",
    ] {
        let SqlOutcome::Rows(frame) = ds.query(sql).unwrap() else {
            panic!("{sql}: expected rows");
        };
        assert!(frame.rows.is_some_and(|n| n >= 1), "{sql}");
    }
    let SqlOutcome::Rows(described) = ds.query("DESCRIBE data").unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(described.rows, Some(3));
    assert_eq!(
        cells(&ds.fetch(&described, 0, 1).unwrap())[0][..2],
        ["n", "BIGINT"]
    );
    // One EXPLAIN's plan, as text.
    for sql in ["EXPLAIN SELECT 1", "explain\nSELECT n FROM data;"] {
        let SqlOutcome::Rows(plan) = ds.query(sql).unwrap() else {
            panic!("{sql}: expected rows");
        };
        assert_eq!(names(&plan), ["explain_key", "explain_value"], "{sql}");
        assert!(!ds.fetch(&plan, 0, 1).unwrap().rows.is_empty(), "{sql}");
    }
    // Everything else just runs: commands, writes, several statements.
    for sql in [
        "CALL checkpoint()",
        "PRAGMA version",
        "CREATE TABLE mine AS SELECT * FROM data",
        "UPDATE mine SET n = 0",
        "SELECT 1; SELECT 2",
        "EXPLAIN SELECT 1; SELECT 42",
    ] {
        assert!(matches!(ds.query(sql).unwrap(), SqlOutcome::Done), "{sql}");
    }
    // Errors are about the query as typed, not the table it's copied into.
    let err = ds.query("SELECT nope FROM data").unwrap_err().to_string();
    assert!(err.contains("nope") && !err.contains("_query_"), "{err}");
}

/// SQL can drop `data`; [`Dataset::data_columns`] tells, and reopening the
/// file reads it afresh.
#[test]
fn sql_that_drops_data_is_found_and_reopening_mends_it() {
    for sql in [
        "DROP VIEW data",
        "DROP TABLE _data",
        // Swaps the session's own database out from under every connection.
        "ATTACH ':memory:' AS m; USE m; DETACH data",
    ] {
        let s = Scratch::new();
        let (ds, _) = numbers(&s);
        // Your own tables, from `data` too, leave it be.
        ds.query("CREATE TABLE mine AS SELECT * FROM data").unwrap();
        assert!(ds.data_columns().is_ok(), "{sql}");
        let _ = ds.query(sql);
        assert!(ds.data_columns().is_err(), "{sql}");
        let path = ds.path().to_path_buf();
        drop(ds);
        let reopened = s.open(&path);
        assert_eq!(
            reopened.materialize(&|_| {}).unwrap().rows,
            Some(101),
            "{sql}"
        );
    }
}

#[test]
fn frames_stay_readable_while_held() {
    let s = Scratch::new();
    let (ds, base) = numbers(&s);
    let filter = |n: &str| ViewSpec {
        filters: vec![Filter {
            column: "n".into(),
            op: FilterOp::LessThan(n.into()),
        }],
        ..Default::default()
    };
    let scratch_tables = |ds: &Dataset| {
        let SqlOutcome::Rows(frame) = ds
            .query("SELECT table_name FROM duckdb_tables() WHERE table_name LIKE '\\_view\\_%' ESCAPE '\\'")
            .unwrap()
        else {
            panic!("expected rows");
        };
        frame.rows.unwrap()
    };

    let first = ds.apply(&base, &filter("5")).unwrap();
    let second = ds.apply(&base, &filter("3")).unwrap();
    // A newer view doesn't invalidate one the UI (or an export) still holds.
    assert_eq!(ds.fetch(&first, 0, 10).unwrap().rows.len(), 5);
    assert_eq!(ds.fetch(&second, 0, 10).unwrap().rows.len(), 3);
    assert_eq!(scratch_tables(&ds), 2);
    drop(first);
    drop(second);
    // The dataset's next call drops the tables no frame holds.
    assert_eq!(scratch_tables(&ds), 0);
}

#[test]
fn cancelled_query_returns_promptly() {
    let s = Scratch::new();
    let (ds, _) = numbers(&s);
    let ds = std::sync::Arc::new(ds);
    let worker = {
        let ds = ds.clone();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let result = ds.query("SELECT sum(i * i % 7) FROM range(20000000000) t(i)");
            (result, started.elapsed())
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(300));
    ds.cancel_query();
    let (result, elapsed) = worker.join().unwrap();
    assert!(result.unwrap_err().is::<Cancelled>());
    assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
}

/// A frame that takes seconds to profile in a debug build.
fn slow_to_profile(ds: &Dataset) -> Frame {
    let sql = "SELECT i, i % 1000 AS g, i * 0.5 AS h, md5(CAST(i AS VARCHAR)) AS s, \
               DATE '2020-01-01' + CAST(i % 3000 AS INTEGER) AS d FROM range(200000) t(i)";
    let SqlOutcome::Rows(frame) = ds.query(sql).unwrap() else {
        panic!("no rows");
    };
    frame
}

/// The app profiles a view's summary and sketches side by side, with one
/// ticket, while the Stats panel computes a distribution: they must not
/// interrupt each other.
#[test]
fn summary_and_sketches_run_side_by_side() {
    let s = Scratch::new();
    let (ds, _) = numbers(&s);
    let slow = slow_to_profile(&ds);
    let ticket = ds.profile_ticket();
    std::thread::scope(|scope| {
        let summary = scope.spawn(|| ds.summarize_with(ticket, &slow));
        let sketches = ds.sketches_with(ticket, &slow);
        let distribution = ds.distribution(&slow, &slow.columns[1], 10, 5);
        assert_eq!(sketches.unwrap().len(), 5);
        assert!(matches!(
            distribution.unwrap(),
            Distribution::Categories { .. } | Distribution::Histogram(_)
        ));
        assert_eq!(summary.join().unwrap().unwrap().len(), 5);
    });
}

#[test]
fn tsv_export_round_trips() {
    let s = Scratch::new();
    let (ds, frame) = numbers(&s);
    let out = s.0.join("out.tsv");
    ds.export(&frame, &out, ExportFormat::Tsv, &|_| {}).unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(text.starts_with("n\tlabel\tday\n"), "{text}");
    let back = s.open(&out);
    let back_frame = back.materialize(&|_| {}).unwrap();
    assert_eq!(names(&back_frame), ["n", "label", "day"]);
    assert_eq!(back_frame.rows, frame.rows);
}

#[test]
fn stale_query_tickets_never_run() {
    let s = Scratch::new();
    let (ds, _) = numbers(&s);
    let older = ds.query_ticket();
    let newer = ds.query_ticket();
    // The older request's worker starts late: it must give up, not interrupt.
    let stale = ds.query_with(older, "CREATE TABLE side_effect AS SELECT 1 AS x");
    assert!(stale.unwrap_err().is::<Cancelled>());
    assert!(matches!(
        ds.query_with(newer, "SELECT 1 AS x").unwrap(),
        SqlOutcome::Rows(_)
    ));
    let tables = ds.query("SELECT * FROM duckdb_tables() WHERE table_name = 'side_effect'");
    let SqlOutcome::Rows(frame) = tables.unwrap() else {
        panic!()
    };
    assert_eq!(frame.rows, Some(0));

    // Cancel voids a ticket whose worker hasn't started.
    let pending = ds.query_ticket();
    ds.cancel_query();
    assert!(
        ds.query_with(pending, "SELECT 1")
            .unwrap_err()
            .is::<Cancelled>()
    );
}

#[test]
fn exports_filtered_view() {
    let s = Scratch::new();
    let (ds, base) = numbers(&s);
    let spec = ViewSpec {
        filters: vec![Filter {
            column: "n".into(),
            op: FilterOp::LessThan("3".into()),
        }],
        ..Default::default()
    };
    let view = ds.apply(&base, &spec).unwrap();
    let out = s.0.join("out.csv");
    ds.export(&view, &out, ExportFormat::Csv, &|_| {}).unwrap();
    let text = std::fs::read_to_string(out).unwrap();
    assert_eq!(text.lines().count(), 4, "{text}");
    assert!(text.starts_with("n,label,day"));
}

#[test]
fn cancel_load() {
    let s = Scratch::new();
    let mut csv = String::from("a,b\n");
    for i in 0..2_000_000 {
        csv.push_str(&format!("{i},{}\n", i * 7));
    }
    let ds = std::sync::Arc::new(s.open(&s.write("big.csv", &csv)));
    let worker = {
        let ds = ds.clone();
        std::thread::spawn(move || ds.materialize(&|_| {}))
    };
    ds.cancel_load();
    let result = worker.join().unwrap();
    assert!(result.unwrap_err().is::<Cancelled>());
}

#[test]
fn session_files_are_removed_on_drop() {
    let s = Scratch::new();
    let path = s.write("x.csv", "a\n1\n");
    let ds = s.open(&path);
    let cache = s.0.join("cache");
    assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 1);
    drop(ds);
    assert_eq!(std::fs::read_dir(&cache).unwrap().count(), 0);
}

#[test]
fn removes_own_sessions_on_quit() {
    let s = Scratch::new();
    let cache = s.0.join("cache");
    let ds = s.open(&s.write("x.csv", "a\n1\n"));
    std::fs::create_dir_all(cache.join("session-1-0")).unwrap(); // pid 1 (launchd) is alive
    remove_own_sessions(&cache);
    let left: Vec<_> = std::fs::read_dir(&cache)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(left, ["session-1-0"]);
    drop(ds);
}

#[test]
fn frame_ids_are_unique_across_datasets() {
    let s = Scratch::new();
    let first = s.open(&fixture("fruit.xlsx")).frame().unwrap();
    let second = s.open(&fixture("fruit.xlsx")).frame().unwrap();
    assert_ne!(first.id, second.id);
}

#[test]
fn rejects_unknown_files() {
    let s = Scratch::new();
    let path = s.write("x.png", "nope");
    let err = Dataset::open(
        &path,
        &OpenOptions {
            cache_dir: s.0.clone(),
            ..Default::default()
        },
    );
    assert!(err.is_err());
}

#[test]
fn row_values_come_back_whole() {
    let s = Scratch::new();
    let ds = s.open(&s.write("t.csv", "a\n1\n"));
    let SqlOutcome::Rows(frame) = ds
        .query(
            "SELECT * FROM (VALUES \
             (repeat('x', 10000), [1, 2, 3], NULL::VARCHAR, {'a': 1, 'b': 'two'}, 0.1::DOUBLE), \
             ('short', [4], 'set', NULL, 2.5)) t(long, list, maybe, s, f)",
        )
        .unwrap()
    else {
        panic!("no rows");
    };

    // The grid's text is cut and counts list items; the full value is not.
    let grid = &ds.fetch(&frame, 0, 1).unwrap().rows[0];
    assert!(grid[0].as_ref().unwrap().len() < 10_000);
    assert_eq!(grid[1].as_deref(), Some("3 items · [1, 2, 3]"));

    let row = ds.row_values(&frame, 0).unwrap();
    assert_eq!(row[0].text.as_ref().map(String::len), Some(10_000));
    assert_eq!(row[0].json, None);
    assert_eq!(row[1].text.as_deref(), Some("[1, 2, 3]"));
    assert_eq!(row[1].json.as_deref(), Some("[1,2,3]"));
    assert_eq!(row[2].text, None);
    let json: serde_json::Value = serde_json::from_str(row[3].json.as_deref().unwrap()).unwrap();
    assert_eq!(json, serde_json::json!({"a": 1, "b": "two"}));
    // Floats keep their 12 significant digits.
    assert_eq!(row[4].text.as_deref(), Some("0.1"));

    let second = ds.row_values(&frame, 1).unwrap();
    assert_eq!(second[0].text.as_deref(), Some("short"));
    assert_eq!(second[1].text.as_deref(), Some("[4]"));
    // A NULL struct has no JSON either.
    assert_eq!(
        (second[3].text.clone(), second[3].json.clone()),
        (None, None)
    );
    assert!(ds.row_values(&frame, 2).is_err());
}
