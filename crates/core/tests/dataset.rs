use std::path::{Path, PathBuf};
use std::sync::Arc;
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
    ds.export(&frame, &pq, ExportFormat::Parquet).unwrap();

    let ds = s.open(&pq);
    assert!(ds.is_loaded());
    let frame = ds.frame().unwrap();
    assert_eq!(frame.rows, Some(3));
    assert_eq!(cells(&ds.fetch(&frame, 1, 1).unwrap()), [["2", "b"]]);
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

#[test]
fn tsv_export_round_trips() {
    let s = Scratch::new();
    let (ds, frame) = numbers(&s);
    let out = s.0.join("out.tsv");
    ds.export(&frame, &out, ExportFormat::Tsv).unwrap();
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
    ds.export(&view, &out, ExportFormat::Csv).unwrap();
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

/// Reopening another sheet with the workbook the first open kept reads
/// nothing from the file: it matches a cold open even once the file is
/// deleted, while an open without it fails.
#[test]
fn reopens_a_workbook_without_reading_it_again() {
    let s = Scratch::new();
    let copy = s.0.join("monthly.xlsx");
    std::fs::copy(fixture("messy/27_monthly_sheets.xlsx"), &copy).unwrap();
    let options = |workbook| OpenOptions {
        cache_dir: s.0.join("cache"),
        part: Some(1),
        workbook,
        ..Default::default()
    };
    let first = Dataset::open(
        &copy,
        &OpenOptions {
            part: Some(0),
            ..options(None)
        },
    )
    .unwrap();
    let workbook = first.workbook().expect("a small workbook is kept");
    let cold = Dataset::open(&copy, &options(None)).unwrap();

    std::fs::remove_file(&copy).unwrap();
    assert!(Dataset::open(&copy, &options(None)).is_err());
    let warm = Dataset::open(&copy, &options(Some(workbook.clone()))).unwrap();
    assert!(warm.workbook().is_some_and(|w| Arc::ptr_eq(&w, &workbook)));

    assert_eq!(warm.parts(), cold.parts());
    assert_eq!(warm.part(), 1);
    assert_eq!(warm.summary(), cold.summary());
    let (warm_frame, cold_frame) = (warm.frame().unwrap(), cold.frame().unwrap());
    assert_eq!(warm_frame.columns, cold_frame.columns);
    assert_eq!(warm_frame.rows, cold_frame.rows);
    assert_eq!(
        cells(&warm.fetch(&warm_frame, 0, 100).unwrap()),
        cells(&cold.fetch(&cold_frame, 0, 100).unwrap())
    );
    let plan = cold.plan().unwrap();
    assert_eq!(warm.preview(plan), cold.preview(plan));
}

/// A DuckDB file opens read-only with one part per table and view, the
/// largest table first on screen, and stays byte for byte as it was.
#[test]
fn opens_each_table_and_view_of_a_duckdb_file() {
    let s = Scratch::new();
    let path = s.0.join("shop.duckdb");
    duckdb::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE sales AS SELECT range AS id, range * 2 AS amount FROM range(5);
             CREATE VIEW big_sales AS SELECT * FROM sales WHERE amount > 4;
             CREATE SCHEMA crm;
             CREATE TABLE crm.customers AS
                 SELECT * FROM (VALUES ('Ann', '2025-01-02'), ('Bo', '2025-02-03')) t(name, since);
             ALTER TABLE crm.customers ADD COLUMN seen TIMESTAMPTZ;
             UPDATE crm.customers SET seen = to_timestamp(1700000000);",
        )
        .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let open = |part| {
        Dataset::open(
            &path,
            &OpenOptions {
                cache_dir: s.0.join("cache"),
                part,
                ..Default::default()
            },
        )
        .unwrap()
    };

    let dataset = open(None);
    assert_eq!(dataset.kind(), FileKind::Database);
    let parts: Vec<(&str, Option<u64>, bool)> = dataset
        .parts()
        .iter()
        .map(|p| (p.label.as_str(), p.rows, p.estimated))
        .collect();
    assert_eq!(
        parts,
        [
            ("crm.customers", Some(2), true),
            ("big_sales", None, false),
            ("sales", Some(5), true)
        ]
    );
    assert_eq!(dataset.part(), 2);
    assert!(dataset.is_loaded());
    assert_eq!(dataset.plan(), None);

    for (part, rows) in [(0, 2), (1, 2), (2, 5)] {
        let dataset = open(Some(part));
        assert_eq!(dataset.frame().unwrap().rows, Some(rows), "part {part}");
    }
    // Text that reads as dates stays text, as stored; zoned times show in UTC.
    let customers = open(Some(0));
    let frame = customers.frame().unwrap();
    assert_eq!(frame.columns[1].sql_type, "VARCHAR");
    assert_eq!(frame.columns[2].sql_type, "TIMESTAMP");
    let page = customers.fetch(&frame, 0, 1).unwrap();
    assert_eq!(cells(&page)[0][2], "2023-11-14 22:13:20");

    // The file can't be changed, but its other tables can be queried.
    assert!(
        dataset
            .query("INSERT INTO src.sales VALUES (9, 18)")
            .is_err()
    );
    match dataset.query("SELECT * FROM src.crm.customers").unwrap() {
        SqlOutcome::Rows(frame) => assert_eq!(frame.rows, Some(2)),
        SqlOutcome::Done => panic!("expected rows"),
    }
    drop(dataset);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn a_duckdb_file_with_no_tables_says_so() {
    let s = Scratch::new();
    let path = s.0.join("empty.duckdb");
    drop(duckdb::Connection::open(&path).unwrap());
    let err = Dataset::open(
        &path,
        &OpenOptions {
            cache_dir: s.0.join("cache"),
            ..Default::default()
        },
    )
    .err()
    .unwrap();
    assert_eq!(err.to_string(), "the database has no tables");
}

/// A view whose table is gone doesn't stop the file opening: by default a
/// sibling that reads opens instead, and choosing the view says why it fails.
#[test]
fn a_broken_duckdb_view_falls_back_or_says_why() {
    let s = Scratch::new();
    let path = s.0.join("views.duckdb");
    duckdb::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE gone AS SELECT 1 AS id;
             CREATE VIEW a_broken AS SELECT * FROM gone;
             CREATE VIEW b_valid AS SELECT 2 AS id;
             DROP TABLE gone;",
        )
        .unwrap();
    let open = |part| {
        Dataset::open(
            &path,
            &OpenOptions {
                cache_dir: s.0.join("cache"),
                part,
                ..Default::default()
            },
        )
    };

    let dataset = open(None).unwrap();
    assert_eq!(dataset.parts().len(), 2);
    assert_eq!(dataset.part(), 1);
    assert_eq!(dataset.frame().unwrap().rows, Some(1));

    let err = format!("{:#}", open(Some(0)).err().unwrap());
    assert!(err.starts_with("couldn't read a_broken: "), "{err}");
    assert!(err.contains("gone"), "{err}");
}

/// Names with dots or quotes in them are quoted in tab labels, so a table
/// called `sales.q1`, table `q1` in schema `sales` and table `q1"` in schema
/// `"sales` all read differently.
#[test]
fn dotted_duckdb_names_are_quoted_in_labels() {
    let s = Scratch::new();
    let path = s.0.join("dots.duckdb");
    duckdb::Connection::open(&path)
        .unwrap()
        .execute_batch(
            r#"CREATE TABLE "sales.q1" AS SELECT 1 AS id;
               CREATE SCHEMA sales;
               CREATE TABLE sales.q1 AS SELECT 1 AS id;
               CREATE TABLE sales."q1.eu" AS SELECT 1 AS id;
               CREATE SCHEMA """sales";
               CREATE TABLE """sales"."q1""" AS SELECT 1 AS id;"#,
        )
        .unwrap();
    let dataset = Dataset::open(
        &path,
        &OpenOptions {
            cache_dir: s.0.join("cache"),
            ..Default::default()
        },
    )
    .unwrap();
    let labels: Vec<&str> = dataset.parts().iter().map(|p| p.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            r#""""sales"."q1""""#,
            r#""sales.q1""#,
            "sales.q1",
            r#"sales."q1.eu""#
        ]
    );
}
