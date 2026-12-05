use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use duckdb::{Connection, InterruptHandle};

use crate::clean::{
    self, Cleaning, Conversion, Decimal, Fit, Mark, NumberFormat, ReadAs, ValueOptions,
};
use crate::encoding::{self, Decode, Encoding};
use crate::excel::{self, Workbook};
use crate::format::{self, FileKind};
use crate::import::{self, Delimiter, Import, ImportPlan, Load, Note, Part, Preview, Scan};
use crate::layout;
use crate::nested::{self, Opened};
use crate::parquet::{self, ParquetDetails};
use crate::sql::{ViewSpec, quote_ident, quote_str};

/// Broad type families, used for alignment, filters and which chart to draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnKind {
    Number,
    Text,
    Temporal,
    Boolean,
    Other,
}

impl ColumnKind {
    pub fn from_sql(sql_type: &str) -> Self {
        let upper = sql_type.to_ascii_uppercase();
        let base = upper.split('(').next().unwrap_or("").trim();
        match base {
            "TINYINT" | "SMALLINT" | "INTEGER" | "BIGINT" | "HUGEINT" | "UTINYINT"
            | "USMALLINT" | "UINTEGER" | "UBIGINT" | "UHUGEINT" | "FLOAT" | "DOUBLE" | "REAL"
            | "DECIMAL" => Self::Number,
            "DATE" => Self::Temporal,
            t if t.starts_with("TIMESTAMP") => Self::Temporal,
            "BOOLEAN" => Self::Boolean,
            "VARCHAR" | "UUID" => Self::Text,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    /// DuckDB's type name, e.g. `BIGINT` or `DECIMAL(18,3)`.
    pub sql_type: String,
    pub kind: ColumnKind,
    /// How [`Dataset::fetch`] shows the values: set on a number column read
    /// from text like `$1,234.00` or `12.6%`, so it shows the way the file
    /// wrote it. Kept by sorted and filtered frames, never on SQL results.
    pub format: Option<NumberFormat>,
}

impl Column {
    pub fn new(name: impl Into<String>, sql_type: impl Into<String>) -> Self {
        let sql_type = sql_type.into();
        Self {
            name: name.into(),
            kind: ColumnKind::from_sql(&sql_type),
            sql_type,
            format: None,
        }
    }
}

/// A queryable set of rows: the file itself, a sorted/filtered copy of it, or a
/// SQL result. Cheap to clone; the UI keeps one per grid and pages through it.
/// Sorted, filtered and SQL frames own a scratch table that the dataset drops
/// once the last clone is gone, so a frame stays readable for as long as you hold it.
#[derive(Clone, Debug)]
pub struct Frame {
    /// Unique within the process, so the UI can drop results for an old frame.
    pub id: u64,
    pub(crate) relation: String,
    pub columns: Arc<[Column]>,
    /// `None` while a CSV/JSON file is still loading and the total is unknown.
    pub rows: Option<u64>,
    _table: Option<Arc<ScratchTable>>,
}

/// Hands its table to [`Dataset::connection`] to drop when the last
/// [`Frame`] using it is dropped.
struct ScratchTable {
    name: String,
    unused: Unused,
}

/// Scratch tables no frame uses any more, dropped by the next
/// [`Dataset::connection`]; those left when the dataset closes go with its
/// session database. Dropping them there, not where the last frame went
/// (often the UI thread), keeps DuckDB work off the UI thread without a
/// thread of its own, which could still be running when the process exits
/// and crash DuckDB as it shuts down.
type Unused = Arc<Mutex<Vec<String>>>;

impl Drop for ScratchTable {
    fn drop(&mut self) {
        self.unused
            .lock()
            .unwrap()
            .push(std::mem::take(&mut self.name));
    }
}

impl std::fmt::Debug for ScratchTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

/// A window of rows rendered as text. `None` is SQL NULL.
#[derive(Clone, Debug)]
pub struct Page {
    pub offset: u64,
    pub rows: Vec<Vec<Option<String>>>,
}

/// One value of a row in full, from [`Dataset::row_values`].
#[derive(Clone, Debug, PartialEq)]
pub struct CellValue {
    /// The value as text, uncut; `None` is SQL NULL.
    pub text: Option<String>,
    /// The value as JSON, for structs, lists, maps, JSON and VARIANT.
    pub json: Option<String>,
}

#[derive(Debug)]
pub enum SqlOutcome {
    Rows(Frame),
    /// A statement with no result set ran, e.g. `CREATE TABLE`.
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Tsv,
    Parquet,
    /// Newline-delimited JSON.
    Json,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Parquet => "parquet",
            Self::Json => "jsonl",
        }
    }
}

/// Orders SQL requests; see [`Dataset::query_ticket`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryTicket(u64);

/// Orders profile requests; see [`Dataset::profile_ticket`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProfileTicket(pub(crate) u64);

/// Orders Stats panel distribution requests; see
/// [`Dataset::distribution_ticket`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DistributionTicket(pub(crate) u64);

/// Orders the column menu's quick-pick reads; see
/// [`Dataset::top_values_ticket`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TopValuesTicket(pub(crate) u64);

/// Orders exports; see [`Dataset::export_ticket`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportTicket(u64);

/// Returned (inside `anyhow::Error`) when work was cancelled or superseded.
/// Check with `err.is::<Cancelled>()` and ignore it.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    /// Where per-file DuckDB scratch databases live, e.g. `~/Library/Caches/<bundle id>`.
    pub cache_dir: PathBuf,
    /// Which part to open, an index into [`Dataset::parts`]. `None` opens the
    /// part with the most data rows.
    pub part: Option<usize>,
    /// How to read the opened part, in place of what was detected. Start from
    /// [`Dataset::plan`] and change what the user changed.
    pub plan: Option<ImportPlan>,
    /// The CSV/TSV delimiter. Ignored for other formats. The parts depend on
    /// it, so a change usually goes with `part: None, plan: None`.
    pub delimiter: Delimiter,
    /// The text encoding of a CSV/TSV file. Ignored for other formats and
    /// for compressed files. Like the delimiter, it changes the parts.
    pub encoding: Encoding,
    /// How values are read: the decimal mark and the type of each column.
    /// Pass [`Dataset::values`] to keep the user's choices on a reopen.
    pub values: ValueOptions,
    /// The parsed sheets of this same Excel file, from [`Dataset::workbook`],
    /// so a reopen for another sheet or plan doesn't read the file again.
    /// `None` reads it. Ignored for another file or format.
    pub workbook: Option<Arc<Workbook>>,
}

/// Longest cell text returned by [`Dataset::fetch`]; the grid can't show more anyway.
const MAX_CELL_CHARS: usize = 2000;
/// Highest fallback level for reading CSV/JSON; see [`Dataset::reader`].
const MAX_LEVEL: u8 = 3;
/// Rows of a CSV/JSON file not loaded yet that the cleaner looks at. They
/// are kept in the table `_preview` until the file is loaded.
const PREVIEW_ROWS: u64 = 5000;

/// One open file. Every method blocks, so call them off the UI thread. Each call
/// uses its own DuckDB connection, so calls from different threads run in parallel.
///
/// The file is exposed to SQL as a view named `data`. CSV/JSON files start as a
/// view over the file (instant preview), and [`Dataset::materialize`] loads them
/// into a table so paging, sorting and stats are fast.
pub struct Dataset {
    path: PathBuf,
    kind: FileKind,
    /// The CSV/TSV text the finder reads: the file, or a UTF-8 copy of it.
    text: PathBuf,
    /// The CSV DuckDB reads: `text`, or the found table written out cleanly
    /// (see [`Dataset::reader`]). A load that finds bytes that aren't UTF-8
    /// late in a big file switches it to a UTF-8 copy.
    source: Mutex<PathBuf>,
    /// Whether `source` is the found table written out by `scan_csv`.
    rewritten: bool,
    /// The CSV reader's `types` option keeping guessed dates text (see
    /// [`Dataset::keep_guessed_dates_as_text`]), or empty.
    text_dates: String,
    /// The encoding the CSV/TSV text was read in; `None` for other formats.
    encoding: Mutex<Option<Encoding>>,
    /// Bytes of a UTF-8 file that weren't UTF-8, read as Windows-1252.
    mended: AtomicU64,
    /// The encoding asked for at open.
    encoding_choice: Encoding,
    /// The decimal mark asked for at open; see [`Dataset::reader`].
    decimal_choice: Decimal,
    /// The value options in effect and what the cleaner made of them.
    clean: Mutex<(ValueOptions, Cleaning)>,
    /// Held while [`Dataset::clean`] decides, so two decisions never overlap.
    cleaning: Mutex<()>,
    /// How struct columns open into dotted columns, decided with the
    /// cleaning from the loaded types; `data` shows them opened.
    opened: Mutex<Opened>,
    import: Import,
    /// An Excel file's parsed sheets, kept for [`Dataset::workbook`] and
    /// previews unless the file is large.
    workbook: Option<Arc<Workbook>>,
    /// The open table or view of a DuckDB file, like `src."main"."sales"`.
    table: Option<String>,
    /// For a folder of Parquet files, the files and how they're read.
    folder: Option<Folder>,
    session_dir: PathBuf,
    root: Mutex<Option<Connection>>,
    loaded: AtomicBool,
    /// Reader fallback level that last worked for CSV/JSON.
    level: Mutex<u8>,
    load_cancelled: AtomicBool,
    load_interrupt: Slot,
    view_interrupt: Slot,
    query_interrupt: Slot,
    /// The running [`Dataset::chart`]; a newer chart interrupts it.
    pub(crate) chart_interrupt: Slot,
    /// The running [`Dataset::summarize`], [`Dataset::sketches`] and
    /// [`Dataset::distribution`]: one each, since the app runs the first
    /// two side by side for the same view.
    pub(crate) summary_interrupt: Slot,
    pub(crate) sketch_interrupt: Slot,
    pub(crate) distribution_interrupt: Slot,
    /// The running [`Dataset::top_values`]: apart from the stats panel's,
    /// so the column menu never interrupts it.
    pub(crate) top_values_interrupt: Slot,
    export_interrupt: Slot,
    /// The most recently issued [`QueryTicket`]; older tickets are stale.
    latest_query: AtomicU64,
    /// The most recently issued [`ProfileTicket`]; older tickets are stale.
    pub(crate) latest_profile: AtomicU64,
    /// The most recently issued [`DistributionTicket`]; older tickets are stale.
    pub(crate) latest_distribution: AtomicU64,
    /// The most recently issued [`TopValuesTicket`]; older tickets are stale.
    pub(crate) latest_top_values: AtomicU64,
    /// The most recently issued [`ExportTicket`]; older tickets are stale.
    latest_export: AtomicU64,
    notice: Mutex<Option<String>>,
    unused: Unused,
}

impl Dataset {
    /// Opens a file far enough to show its schema and first rows. For CSV/JSON
    /// this only sniffs the file; call [`Dataset::materialize`] next.
    pub fn open(path: &Path, options: &OpenOptions) -> Result<Self> {
        // A workbook kept from this file holds its sheets, so the file may be gone.
        let kept = options
            .workbook
            .clone()
            .filter(|w| resolve(path).as_ref() == Some(&w.path));
        let path = match &kept {
            Some(workbook) => workbook.path.clone(),
            None => path
                .canonicalize()
                .with_context(|| format!("couldn't find {}", path.display()))?,
        };
        let folder = path.is_dir().then(|| parquet_folder(&path)).transpose()?;
        let kind = match folder {
            Some(_) => FileKind::Parquet,
            None => FileKind::detect(&path)
                .ok_or_else(|| anyhow!("Data Analyzer can't open this kind of file"))?,
        };

        let session_dir = options.cache_dir.join(format!(
            "session-{}-{}",
            std::process::id(),
            SESSION_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&session_dir)
            .with_context(|| format!("couldn't create {}", session_dir.display()))?;
        let conn = Connection::open(session_dir.join("data.duckdb"))?;
        conn.execute_batch(&format!(
            "SET temp_directory = {};
             SET memory_limit = '{MEMORY_LIMIT}';
             SET preserve_insertion_order = true;
             SET autoinstall_known_extensions = false;
             SET autoload_known_extensions = false;",
            quote_str(&session_dir.join("spill").to_string_lossy()),
        ))?;

        // Text in another encoding, or mended, is read from a UTF-8 copy.
        let text_file = matches!(kind, FileKind::Csv | FileKind::Tsv) && !compressed(&path);
        let decode = if text_file {
            encoding::detect(&path, options.encoding)?
        } else {
            None
        };
        let (text, encoding, mended) = match decode {
            Some(decode) => {
                let copy = session_dir.join("text.csv");
                let found = encoding::transcode(&path, decode, &copy)?;
                let (encoding, mended) = encoding::read_as(decode, found);
                (copy, Some(encoding), mended)
            }
            None => (path.clone(), text_file.then_some(Encoding::Utf8), 0),
        };

        let mut dataset = Self {
            source: Mutex::new(text.clone()),
            text,
            path,
            kind,
            rewritten: false,
            text_dates: String::new(),
            encoding: Mutex::new(encoding),
            mended: AtomicU64::new(mended),
            encoding_choice: options.encoding,
            decimal_choice: options.values.decimal,
            clean: Mutex::new((options.values.clone(), Cleaning::default())),
            cleaning: Mutex::new(()),
            opened: Mutex::new(Opened::default()),
            import: Import::unscanned(),
            workbook: kept,
            table: None,
            folder,
            session_dir,
            root: Mutex::new(Some(conn)),
            loaded: AtomicBool::new(!kind.needs_materialize()),
            level: Mutex::new(0),
            load_cancelled: AtomicBool::new(false),
            load_interrupt: Mutex::new(None),
            view_interrupt: Mutex::new(None),
            query_interrupt: Mutex::new(None),
            chart_interrupt: Mutex::new(None),
            summary_interrupt: Mutex::new(None),
            sketch_interrupt: Mutex::new(None),
            distribution_interrupt: Mutex::new(None),
            top_values_interrupt: Mutex::new(None),
            export_interrupt: Mutex::new(None),
            latest_query: AtomicU64::new(0),
            latest_profile: AtomicU64::new(0),
            latest_distribution: AtomicU64::new(0),
            latest_top_values: AtomicU64::new(0),
            latest_export: AtomicU64::new(0),
            notice: Mutex::new(None),
            unused: Unused::default(),
        };
        dataset.attach(options)?;
        Ok(dataset)
    }

    /// Finds the part to open and creates the `data` view for it.
    fn attach(&mut self, options: &OpenOptions) -> Result<()> {
        let conn = self.connection()?;
        let plan = options.plan.as_ref();
        match self.kind {
            FileKind::Excel => {
                let kept = self.workbook.take();
                let workbook = match &kept {
                    Some(workbook) => workbook.clone(),
                    None => Arc::new(Workbook::read(&self.path)?),
                };
                let sheets = &workbook.sheets;
                if sheets.is_empty() {
                    bail!("the workbook has no sheets");
                }
                let scans: Vec<Scan> = sheets
                    .iter()
                    .map(|(name, range)| {
                        let whole_rows = excel::whole_sheet_rows(range);
                        Scan::new(Some(name.clone()), excel::grid(range), whole_rows)
                    })
                    .collect();
                let (import, load) = Import::new(&scans, options.part, plan, true);
                // The grids are only for finding tables; loading reads the sheet itself.
                drop(scans);
                self.import = import;
                match load {
                    Load::Whole { scan } => excel::load_sheet(&conn, &sheets[scan].1, "_data")?,
                    Load::Table { scan, table } => {
                        excel::load_table(&conn, &sheets[scan].1, &table, "_data")?;
                    }
                }
                self.clean_quietly(&conn);
                let size = std::fs::metadata(&self.path).map_or(u64::MAX, |m| m.len());
                if kept.is_some() || size <= excel::KEEP_LIMIT {
                    self.workbook = Some(workbook);
                }
            }
            FileKind::Parquet => self.clean_quietly(&conn),
            FileKind::Database => {
                conn.execute_batch(&format!(
                    "ATTACH {} AS src (READ_ONLY)",
                    quote_str(&self.path.to_string_lossy())
                ))
                .context("couldn't open the database")?;
                let (parts, tables): (Vec<Part>, Vec<String>) =
                    database_tables(&conn)?.into_iter().unzip();
                if parts.is_empty() {
                    bail!("the database has no tables");
                }
                // A view can name tables that are gone. Opening one says why;
                // by default the first part that reads opens instead.
                let readable = |ix: usize| {
                    conn.prepare(&format!("SELECT * FROM {} LIMIT 0", tables[ix]))
                        .map(drop)
                };
                let mut import = Import::listed(parts, options.part);
                if let Err(err) = readable(import.part) {
                    let other = options
                        .part
                        .is_none()
                        .then(|| (0..tables.len()).find(|&ix| readable(ix).is_ok()))
                        .flatten();
                    match other {
                        Some(ix) => import.part = ix,
                        None => {
                            let label = &import.parts[import.part].label;
                            return Err(err).with_context(|| format!("couldn't read {label}"));
                        }
                    }
                }
                self.table = Some(tables[import.part].clone());
                self.import = import;
                self.clean_quietly(&conn);
            }
            _ => {
                if matches!(self.kind, FileKind::Csv | FileKind::Tsv) {
                    self.scan_csv(options)?;
                    self.keep_guessed_dates_as_text(&conn);
                }
                if self.unwrap_records(&conn) {
                    self.clean_quietly(&conn);
                    return Ok(());
                }
                // Try the strict reader first; relax it only if the first rows
                // fail. They are kept in `_preview` for the cleaner until loaded.
                let mut last_err = None;
                let mut levels = [0, 2, MAX_LEVEL].into_iter().peekable();
                while let Some(&level) = levels.peek() {
                    let attempt = conn.execute_batch(&format!(
                        "CREATE OR REPLACE TABLE _preview AS SELECT * FROM {} LIMIT {PREVIEW_ROWS}",
                        self.reader(level)
                    ));
                    match attempt {
                        Ok(()) => {
                            *self.level.lock().unwrap() = level;
                            self.note_level(level);
                            self.clean_quietly(&conn);
                            return Ok(());
                        }
                        Err(err) if self.recode_after(&err) => {}
                        Err(err) => {
                            last_err = Some(err);
                            levels.next();
                        }
                    }
                }
                return Err(last_err.map_or_else(|| anyhow!("couldn't read the file"), Into::into));
            }
        }
        Ok(())
    }

    /// Runs the table finder over a small plain CSV/TSV file. When the table
    /// isn't simply the whole file, writes it out cleanly for DuckDB to read
    /// instead. Large or compressed files are left exactly as before.
    fn scan_csv(&mut self, options: &OpenOptions) -> Result<()> {
        let tsv = self.kind == FileKind::Tsv;
        let Some((scan, delimiter)) = import::scan_csv(&self.text, tsv, options.delimiter)? else {
            return Ok(());
        };
        let auto = options.delimiter == Delimiter::Auto;
        let (mut import, load) = Import::new(
            std::slice::from_ref(&scan),
            options.part,
            options.plan.as_ref(),
            auto,
        );
        import.delimiter = Some(delimiter);
        self.import = import;
        let table = match load {
            Load::Table { table, .. } => Some(table),
            // No table found, but the user chose a delimiter: split on it anyway.
            Load::Whole { .. } if !auto => layout::whole(&scan.grid),
            Load::Whole { .. } => None,
        };
        if let Some(table) = table {
            let clean = self.session_dir.join("table.csv");
            import::write_csv(&scan, &table, &clean)?;
            *self.source.get_mut().unwrap() = clean;
            self.rewritten = true;
        }
        Ok(())
    }

    /// Loads a JSON file that is one object holding its records, like an
    /// API response, as those records: the table `_data` gets one row per
    /// record, and the object's plain fields become file notes. The object
    /// is read whole here, as DuckDB must read it to reach the records, so
    /// the file is loaded once open. Returns whether it did; a file that
    /// isn't such an object, or can't be read so, is left to read as before.
    fn unwrap_records(&mut self, conn: &Connection) -> bool {
        if self.kind != FileKind::Json
            || compressed(&self.path)
            || !nested::single_object(&self.path)
        {
            return false;
        }
        // The object is one JSON value to DuckDB, which reads at most 16 MB
        // of one by default; let it be as large as the file.
        let source = self.source.lock().unwrap().clone();
        let size = std::fs::metadata(&source).map_or(0, |m| m.len()) + (1 << 20);
        let max_size = format!("maximum_object_size = {}", size.min(u32::MAX.into()));
        let reader = format_reader(
            "read_json",
            &quote_str(&source.to_string_lossy()),
            &[&max_size],
        );
        let unwrapped = (|| -> Result<bool> {
            conn.execute_batch(&format!(
                "CREATE OR REPLACE TABLE _envelope AS SELECT * FROM {reader}"
            ))?;
            let Some((records, count)) = nested::find_records(conn, "_envelope")? else {
                return Ok(false);
            };
            let names = nested::table_names(conn, "_envelope", &records)?;
            conn.execute_batch(&format!(
                "CREATE OR REPLACE TABLE _data AS {}",
                records.select("_envelope", &names)
            ))?;
            self.import.notes = nested::notes(conn, "_envelope")?;
            self.import.summary = Some(records.summary(count));
            Ok(true)
        })();
        let _ = conn.execute_batch("DROP TABLE IF EXISTS _envelope");
        let unwrapped = unwrapped.unwrap_or(false);
        if unwrapped {
            self.loaded.store(true, Ordering::Release);
        } else {
            self.import.notes.clear();
            self.import.summary = None;
            let _ = conn.execute_batch("DROP TABLE IF EXISTS _data");
        }
        unwrapped
    }

    /// Keeps text the CSV columns DuckDB would type as dates or timestamps
    /// from a spelling whose day/month order it guessed: any but a
    /// four-digit year first (`2025-01-02`, `2025/01/02`,
    /// `2025-01-05T10:00:00Z`), which DuckDB reads as it always has. The
    /// cleaner reads the others over the whole column and says when the
    /// order is a guess. Looks at the types DuckDB sniffs and the text of
    /// the first rows of those columns, never the whole file. Typing at the
    /// fallback levels, which sniff every row, is not looked at again.
    fn keep_guessed_dates_as_text(&mut self, conn: &Connection) {
        self.text_dates = String::new();
        let Ok(columns) = describe(conn, &self.reader(0)) else {
            return;
        };
        let dates: Vec<&Column> = columns
            .iter()
            .filter(|c| c.kind == ColumnKind::Temporal)
            .collect();
        let as_text = |columns: &[&Column]| {
            let types: Vec<String> = columns
                .iter()
                .map(|c| format!("{}: 'VARCHAR'", quote_str(&c.name)))
                .collect();
            format!("types = {{{}}}", types.join(", "))
        };
        if dates.is_empty() {
            return;
        }
        // Read as text, those columns' first values say how they are written.
        // A timestamp column with no time of day in sight is dates DuckDB
        // couldn't type as such; the cleaner reads it as dates.
        self.text_dates = as_text(&dates);
        let year_first: Vec<String> = dates
            .iter()
            .map(|c| {
                let col = quote_ident(&c.name);
                let check = format!(r"bool_and(regexp_matches({col}, '^\s*\d{{4}}[-/]'))");
                if c.sql_type == "TIMESTAMP" {
                    format!("{check} AND bool_or(contains({col}, ':'))")
                } else {
                    check
                }
            })
            .collect();
        let sql = format!(
            "SELECT {} FROM (SELECT * FROM {} LIMIT {PREVIEW_ROWS})",
            year_first.join(", "),
            self.reader(0)
        );
        let read = conn.query_row(&sql, [], |row| {
            (0..dates.len())
                .map(|i| row.get::<_, Option<bool>>(i))
                .collect::<duckdb::Result<Vec<_>>>()
        });
        self.text_dates = match read {
            Ok(year_first) => {
                let guessed: Vec<&Column> = dates
                    .iter()
                    .zip(year_first)
                    .filter(|(_, year_first)| *year_first == Some(false))
                    .map(|(column, _)| *column)
                    .collect();
                if guessed.is_empty() {
                    String::new()
                } else {
                    as_text(&guessed)
                }
            }
            Err(_) => String::new(),
        };
    }

    /// The table function that reads the file. Higher levels trade type accuracy
    /// for tolerance: 1 sniffs the whole file, 2 also accepts ragged rows, and 3
    /// reads every column as text.
    fn reader(&self, level: u8) -> String {
        let path = quote_str(&self.source.lock().unwrap().to_string_lossy());
        let mut options: Vec<&str> = Vec::new();
        match self.kind {
            FileKind::Json | FileKind::NdJson => {
                if self.kind == FileKind::NdJson {
                    options.push("format = 'newline_delimited'");
                }
                if level >= MAX_LEVEL {
                    let options = options.iter().map(|o| format!(", {o}")).collect::<String>();
                    return format!("(SELECT json FROM read_json_objects({path}{options}))");
                }
                if level >= 1 {
                    options.push("sample_size = -1");
                }
                format_reader("read_json", &path, &options)
            }
            _ => {
                if self.rewritten {
                    // Written by `scan_csv`: always commas, always a header line.
                    options.extend(["delim = ','", "header = true"]);
                } else if self.kind == FileKind::Tsv {
                    options.push("delim = '\\t'");
                }
                // Dates DuckDB would read with a guessed day/month order, such
                // as `03/04/2025`, stay text for the cleaner, which settles the
                // order over the whole column instead of guessing from a sample.
                if !self.text_dates.is_empty() {
                    options.push(&self.text_dates);
                }
                // DuckDB reads `1.234` as 1.234 whatever the file's mark. With
                // a decimal comma chosen, numbers stay text for the cleaner,
                // which reads them that way; other types are typed as ever.
                // (DuckDB's own `decimal_separator` and `thousands` don't check
                // groups of three, so they would read `1.5` as 15.)
                if self.decimal_choice == Decimal::Comma {
                    options.push(
                        "auto_type_candidates = ['BOOLEAN', 'DATE', 'TIME', 'TIMESTAMP', 'TIMESTAMPTZ', 'VARCHAR']",
                    );
                }
                if (1..MAX_LEVEL).contains(&level) {
                    options.push("sample_size = -1");
                }
                if level >= 2 {
                    options.extend(["strict_mode = false", "null_padding = true"]);
                }
                if level >= MAX_LEVEL {
                    options.push("all_varchar = true");
                }
                format_reader("read_csv", &path, &options)
            }
        }
    }

    /// After a read failed on bytes that aren't UTF-8 further into a file
    /// whose start was, switches to a mended copy of it, with those bytes
    /// read as Windows-1252, so the read can be retried. Returns whether it did.
    fn recode_after(&self, err: &duckdb::Error) -> bool {
        let mut encoding = self.encoding.lock().unwrap();
        if self.encoding_choice != Encoding::Auto
            || *encoding != Some(Encoding::Utf8)
            || self.rewritten
            || !err.to_string().contains("Invalid unicode")
        {
            return false;
        }
        let copy = self.session_dir.join("text.csv");
        match encoding::transcode(&self.text, Decode::MendedUtf8, &copy) {
            Ok(found) => {
                let (read_as, mended) = encoding::read_as(Decode::MendedUtf8, found);
                *self.source.lock().unwrap() = copy;
                *encoding = Some(read_as);
                self.mended.store(mended, Ordering::Release);
                true
            }
            Err(_) => false,
        }
    }

    /// Decides how to read the values of the table `data` shows (see
    /// [`crate::clean`]) under the value options in effect, and makes `data`
    /// show them that way. Before a CSV/JSON file is loaded, it looks at the
    /// first rows only; loading decides again over every row.
    fn clean(&self, conn: &Connection) -> Result<()> {
        // One decision at a time. `self.clean` itself is only held to copy the
        // options out and to store the result, because the UI reads it while
        // drawing and the whole-column check below can take seconds.
        let _deciding = self.cleaning.lock().unwrap();
        let values = self.clean.lock().unwrap().0.clone();
        // Structs open first, by the types of the rows as loaded.
        let raw = self.raw();
        let check_raw = self.check_raw(&raw);
        *self.opened.lock().unwrap() = describe(conn, &check_raw)
            .map(|columns| Opened::new(&columns))
            .unwrap_or_default();
        let from = self.base();
        let check = self.check();
        let auto = !self.kind.is_typed();
        let cleaning = clean::clean(conn, &check, &values, auto, &|| self.delimiter_char(conn))?;
        conn.execute_batch(&format!(
            "CREATE OR REPLACE VIEW data AS {}",
            cleaning.view(&from)
        ))?;
        self.clean.lock().unwrap().1 = cleaning;
        Ok(())
    }

    /// The character that separates the file's fields: as the finder split
    /// it, or for a CSV file it didn't scan, as DuckDB's sniffer reads it (a
    /// comma when it can't). `None` for a file that isn't delimited text.
    fn delimiter_char(&self, conn: &Connection) -> Option<char> {
        match self.kind {
            FileKind::Tsv => return Some('\t'),
            FileKind::Csv => {}
            _ => return None,
        }
        if let Some(delimiter) = self.import.delimiter {
            return Some(char::from(delimiter.byte()));
        }
        let source = quote_str(&self.source.lock().unwrap().to_string_lossy());
        let sniffed = conn.query_row(
            &format!("SELECT Delimiter FROM sniff_csv({source})"),
            [],
            |row| row.get::<_, String>(0),
        );
        Some(sniffed.ok().and_then(|d| d.chars().next()).unwrap_or(','))
    }

    /// [`Dataset::clean`] for opening and loading, where a failure must not
    /// stop the file opening: `data` then shows the table as loaded.
    fn clean_quietly(&self, conn: &Connection) {
        if self.clean(conn).is_err() {
            let from = self.base();
            let _ = conn.execute_batch(&format!(
                "CREATE OR REPLACE VIEW data AS SELECT * FROM {from}"
            ));
            self.clean.lock().unwrap().1 = Cleaning::default();
        }
    }

    /// The rows the cleaner decides on, structs opened: the first rows in
    /// `_preview` before a CSV/JSON file is loaded, else [`Dataset::base`].
    fn check(&self) -> String {
        let opened = self.opened.lock().unwrap();
        opened.wrap(&self.check_raw(&self.raw()))
    }

    /// [`Dataset::check`] as read, before structs are opened.
    fn check_raw(&self, raw: &str) -> String {
        if self.kind.needs_materialize() && !self.is_loaded() {
            "_preview".into()
        } else {
            raw.into()
        }
    }

    /// The relation `data` is made from, structs opened: see [`Dataset::raw`].
    fn base(&self) -> String {
        self.opened.lock().unwrap().wrap(&self.raw())
    }

    /// The rows as read: the loaded table, the Parquet file or folder, the
    /// DuckDB file's table, or the reader of a CSV/JSON file not loaded yet.
    /// A folder's files are matched by column name, so a column some files
    /// lack is empty there, and `key=value` folders add their key as a column
    /// (see [`parquet_folder`]).
    fn raw(&self) -> String {
        match self.kind {
            FileKind::Parquet => match &self.folder {
                Some(folder) => folder.relation.clone(),
                None => format!("read_parquet({})", quote_str(&self.path.to_string_lossy())),
            },
            FileKind::Database => self.table.clone().unwrap_or_default(),
            kind if kind.needs_materialize() && !self.is_loaded() => {
                self.reader(*self.level.lock().unwrap())
            }
            _ => "_data".into(),
        }
    }

    fn note_level(&self, level: u8) {
        let notice = match level {
            2 => Some(
                "Some rows have a different number of fields; missing values are shown as empty.",
            ),
            MAX_LEVEL => {
                Some("Some values didn't match a single type, so every column was loaded as text.")
            }
            _ => None,
        };
        *self.notice.lock().unwrap() = notice.map(String::from);
    }

    /// A connection of its own for one call, after dropping the scratch
    /// tables frames no longer use.
    pub(crate) fn connection(&self) -> Result<Connection> {
        let conn = {
            let root = self.root.lock().unwrap();
            let root = root
                .as_ref()
                .ok_or_else(|| anyhow!("the dataset is closed"))?;
            root.try_clone()?
        };
        let unused = std::mem::take(&mut *self.unused.lock().unwrap());
        for table in unused {
            let _ = conn.execute_batch(&format!("DROP TABLE IF EXISTS {table}"));
        }
        Ok(conn)
    }

    /// The owner a frame holds for `table`, which this dataset made for it.
    fn scratch_table(&self, table: &str) -> Arc<ScratchTable> {
        Arc::new(ScratchTable {
            name: table.to_string(),
            unused: self.unused.clone(),
        })
    }

    /// Ids are unique across all datasets in the process, so a frame from a
    /// previous sheet or file can never be mistaken for a current one.
    pub(crate) fn next_id(&self) -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn kind(&self) -> FileKind {
        self.kind
    }

    /// Whether this is a folder of Parquet files, read as one table.
    pub fn is_folder(&self) -> bool {
        self.folder.is_some()
    }

    /// What the Parquet file's footer says (rows, row groups, codecs, writer,
    /// key/value metadata), or a folder's totals. Reads every footer of a
    /// folder, so call it when asked for, not on open. Fails for other kinds.
    pub fn parquet_details(&self) -> Result<ParquetDetails> {
        if self.kind != FileKind::Parquet {
            bail!("not a Parquet file");
        }
        let files = match &self.folder {
            Some(folder) => file_list(&folder.files),
            None => quote_str(&self.path.to_string_lossy()),
        };
        parquet::details(&self.connection()?, &files, self.is_folder())
    }

    /// The tables in the file: one per table found on each sheet or in the
    /// CSV, plus each sheet with no table, read whole; or each table and
    /// view of a DuckDB file. Always at least one.
    pub fn parts(&self) -> &[Part] {
        &self.import.parts
    }

    /// The open part, an index into [`Dataset::parts`].
    pub fn part(&self) -> usize {
        self.import.part
    }

    /// How the open part was read: detected, or the plan it was opened with.
    /// `None` for files that aren't scanned (Parquet, JSON, DuckDB, large
    /// or compressed CSV), where there's nothing to adjust.
    pub fn plan(&self) -> Option<&ImportPlan> {
        self.import.plan.as_ref()
    }

    /// The delimiter in effect for a scanned CSV/TSV file.
    pub fn delimiter(&self) -> Option<Delimiter> {
        self.import.delimiter
    }

    /// One line saying what the import did, like `Table found on lines 5 to
    /// 45. Set aside 3 title lines, 1 total and 1 note. Read 2 text columns
    /// as numbers.` It covers the encoding, the table found and the values
    /// converted, and records unwrapped or nested fields opened; per-column
    /// detail is in [`Dataset::conversions`]. `None`
    /// when the file was read plainly.
    pub fn summary(&self) -> Option<String> {
        let encoding = match (self.encoding(), self.mended.load(Ordering::Acquire)) {
            (Some(e @ (Encoding::Utf16 | Encoding::Windows1252)), _) => {
                Some(format!("Read as {}, not UTF-8.", e.label()))
            }
            (_, 0) => None,
            (_, 1) => Some("Read 1 byte that isn't UTF-8 as Windows-1252.".into()),
            (_, n) => Some(format!("Read {n} bytes that aren't UTF-8 as Windows-1252.")),
        };
        let opened = self.opened.lock().unwrap().summary();
        let cleaning = self.clean.lock().unwrap().1.summary();
        let sentences: Vec<String> = [encoding, self.import.summary.clone(), opened, cleaning]
            .into_iter()
            .flatten()
            .collect();
        (!sentences.is_empty()).then(|| sentences.join(" "))
    }

    /// The encoding a CSV/TSV file was read in: UTF-8, UTF-16 or
    /// Windows-1252, never `Auto`. `None` for other formats.
    pub fn encoding(&self) -> Option<Encoding> {
        *self.encoding.lock().unwrap()
    }

    /// The value options in effect: what was passed at open, or last set.
    pub fn values(&self) -> ValueOptions {
        self.clean.lock().unwrap().0.clone()
    }

    /// The decimal mark numbers were read with: the one chosen, or what
    /// the file's numbers say. `Point` or `Comma`, never `Auto`.
    pub fn decimal(&self) -> Decimal {
        match self.clean.lock().unwrap().1.mark {
            Mark::Point => Decimal::Point,
            Mark::Comma => Decimal::Comma,
        }
    }

    /// The columns `data` shows differently from how the file was loaded,
    /// in column order: converted to numbers, dates or yes/no (on their own
    /// or by the user's choice), or trimmed of spaces. Before a CSV/JSON
    /// file is loaded, this is what its first rows say.
    pub fn conversions(&self) -> Vec<Conversion> {
        self.clean.lock().unwrap().1.conversions.clone()
    }

    /// Reads values under new options, such as a column's type chosen in
    /// the column menu, without reopening the file. Returns the new
    /// full-file frame. A file still loading keeps the options when done.
    /// A decimal comma reaches columns DuckDB typed as numbers only when
    /// passed at open, in [`OpenOptions::values`].
    pub fn set_values(&self, values: &ValueOptions) -> Result<Frame> {
        let conn = self.connection()?;
        self.clean.lock().unwrap().0 = values.clone();
        self.clean(&conn)?;
        self.frame()
    }

    /// How many values of `column` would read as `read_as`, to show before
    /// the user commits to it. Counts every row once the file is loaded,
    /// the first rows before.
    pub fn fit(&self, column: &str, read_as: ReadAs) -> Result<Fit> {
        let conn = self.connection()?;
        let check = self.check();
        let column = describe(&conn, &check)?
            .into_iter()
            .find(|c| c.name == column)
            .ok_or_else(|| anyhow!("there is no column {column}"))?;
        let mark = self.clean.lock().unwrap().1.mark;
        clean::fit(&conn, &check, &column, read_as, mark)
    }

    /// Every line the open part leaves out, in file order: titles and the
    /// caption above it, notes below it, and totals rows wherever they sat.
    /// Totals rows kept in the data by the plan are not listed. For a JSON
    /// object holding its records, its plain fields, like `status: ok`.
    pub fn notes(&self) -> &[Note] {
        &self.import.notes
    }

    /// The unit a header gave `column`, like `USD` from a `(USD)` units row.
    pub fn unit(&self, column: &str) -> Option<&str> {
        self.import
            .units
            .iter()
            .find(|(name, _)| name == column)
            .map(|(_, unit)| unit.as_str())
    }

    /// The raw rows of the open part's file or sheet, each with its role
    /// under `plan`, for drawing the plan over the file. `None` for files
    /// that aren't scanned, or that can no longer be read. Reads a CSV file,
    /// or a sheet of a workbook not kept, again on each call rather than
    /// keeping a copy of every cell while it is open: it is only called
    /// while the user adjusts the import.
    pub fn preview(&self, plan: &ImportPlan) -> Option<Preview> {
        self.import.plan?;
        let (grid, lines) = match self.kind {
            FileKind::Excel => {
                let grid = match &self.workbook {
                    Some(workbook) => excel::grid(&workbook.sheets.get(self.import.scan)?.1),
                    None => excel::grid(&excel::read_sheet(&self.path, self.import.scan).ok()?),
                };
                (grid, Vec::new())
            }
            _ => {
                let tsv = self.kind == FileKind::Tsv;
                let csv = import::csv_grid(&self.text, tsv, self.import.delimiter?).ok()??;
                (csv.grid, csv.lines)
            }
        };
        self.import.preview(&grid, &lines, plan)
    }

    /// An Excel file's parsed sheets, to pass in [`OpenOptions::workbook`]
    /// when reopening it. `None` for other formats and for workbooks over
    /// 16 MB, which are read again on each open.
    pub fn workbook(&self) -> Option<Arc<Workbook>> {
        self.workbook.clone()
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded.load(Ordering::Acquire)
    }

    /// A message worth showing the user about how the file was read, if any.
    pub fn notice(&self) -> Option<String> {
        self.notice.lock().unwrap().clone()
    }

    /// What `data` reads as on a connection of the app's own: an error once
    /// SQL has dropped it. A frame of the file can't be read after that.
    pub fn data_columns(&self) -> Result<Vec<Column>> {
        describe(&self.connection()?, "data")
    }

    /// The whole file as a frame. Row count is `None` until it's loaded.
    pub fn frame(&self) -> Result<Frame> {
        let conn = self.connection()?;
        let rows = if self.is_loaded() {
            Some(count(&conn, "data")?)
        } else {
            None
        };
        let mut columns = describe(&conn, "data")?;
        {
            let clean = self.clean.lock().unwrap();
            for column in &mut columns {
                column.format = clean.1.format(&column.name);
            }
        }
        Ok(Frame {
            id: self.next_id(),
            relation: "data".into(),
            columns: columns.into(),
            rows,
            _table: None,
        })
    }

    /// Loads a CSV/JSON file into a table, calling `progress` with 0.0–1.0 as it
    /// goes. Returns the new full-file frame. A no-op for Parquet and Excel.
    pub fn materialize(&self, progress: &(dyn Fn(f32) + Sync)) -> Result<Frame> {
        if self.is_loaded() {
            return self.frame();
        }
        let conn = self.connection()?;
        conn.set_query_progress_tracking(true)?;
        *self.load_interrupt.lock().unwrap() = Some(conn.interrupt_handle());
        if self.load_cancelled.load(Ordering::Acquire) {
            return Err(Cancelled.into());
        }

        let start = *self.level.lock().unwrap();
        let mut level = start;
        loop {
            let sql = format!(
                "CREATE OR REPLACE TABLE _data AS SELECT * FROM {}",
                self.reader(level)
            );
            match run_with_progress(&conn, &sql, progress) {
                Ok(()) => break,
                Err(_) if self.load_cancelled.load(Ordering::Acquire) => {
                    return Err(Cancelled.into());
                }
                Err(err) if err.downcast_ref().is_some_and(|e| self.recode_after(e)) => {}
                Err(err) if level >= MAX_LEVEL => return Err(err),
                Err(_) => level += 1,
            }
        }
        *self.level.lock().unwrap() = level;
        self.note_level(level);
        self.loaded.store(true, Ordering::Release);
        self.clean_quietly(&conn);
        conn.execute_batch("DROP TABLE IF EXISTS _preview")?;
        *self.load_interrupt.lock().unwrap() = None;
        progress(1.0);
        self.frame()
    }

    /// Stops a running [`Dataset::materialize`]; it returns [`Cancelled`].
    pub fn cancel_load(&self) {
        self.load_cancelled.store(true, Ordering::Release);
        if let Some(handle) = self.load_interrupt.lock().unwrap().as_ref() {
            handle.interrupt();
        }
    }

    /// Reads `limit` rows starting at `offset`, as text cut to fit a grid cell.
    pub fn fetch(&self, frame: &Frame, offset: u64, limit: u64) -> Result<Page> {
        let mut page = Page {
            offset,
            rows: Vec::new(),
        };
        if frame.columns.is_empty() {
            return Ok(page);
        }
        let conn = self.connection()?;
        let select = frame
            .columns
            .iter()
            .map(|c| cell_expr(c, false))
            .collect::<Vec<_>>()
            .join(", ");
        let mut stmt = conn.prepare(&format!(
            "SELECT {select} FROM {} LIMIT {limit} OFFSET {offset}",
            frame.relation
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            page.rows.push(
                frame
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| read_cell(row, i, c))
                    .collect::<duckdb::Result<_>>()?,
            );
        }
        Ok(page)
    }

    /// Every value of one row in full, for copying and the cell inspector:
    /// nothing is cut, and nested values come with their JSON too.
    pub fn row_values(&self, frame: &Frame, row: u64) -> Result<Vec<CellValue>> {
        if frame.columns.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.connection()?;
        // Each column gives two values: its text, then its JSON or NULL.
        let select = frame
            .columns
            .iter()
            .map(|c| {
                let json = if is_nested(&c.sql_type) {
                    format!("CAST(to_json({}) AS VARCHAR)", quote_ident(&c.name))
                } else {
                    "NULL::VARCHAR".into()
                };
                format!("{}, {json}", cell_expr(c, true))
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut stmt = conn.prepare(&format!(
            "SELECT {select} FROM {} LIMIT 1 OFFSET {row}",
            frame.relation
        ))?;
        let mut rows = stmt.query([])?;
        let Some(values) = rows.next()? else {
            bail!("Row {} is past the end", row + 1);
        };
        frame
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                Ok(CellValue {
                    text: read_cell(values, 2 * i, c)?,
                    json: values.get(2 * i + 1)?,
                })
            })
            .collect()
    }

    /// Sorts and filters `base` into a new frame. A newer call cancels an older
    /// one still running, which then returns [`Cancelled`].
    pub fn apply(&self, base: &Frame, spec: &ViewSpec) -> Result<Frame> {
        if spec.is_empty() {
            return Ok(base.clone());
        }
        let conn = self.connection()?;
        let latest = Latest::start(&self.view_interrupt, &conn);
        let id = self.next_id();
        let table = format!("_view_{id}");
        let created = conn.execute_batch(&format!(
            "CREATE TABLE {table} AS SELECT * FROM {}{}",
            base.relation,
            spec.clauses(&base.columns)
        ));
        if let Err(err) = created {
            return Err(if latest.is_current() {
                err.into()
            } else {
                Cancelled.into()
            });
        }
        let owner = self.scratch_table(&table);
        let rows = count(&conn, &table)?;
        Ok(Frame {
            id,
            relation: table,
            columns: base.columns.clone(),
            rows: Some(rows),
            _table: Some(owner),
        })
    }

    /// The rows of `base` that pass `spec`'s filters and search, read in
    /// place: a subquery rather than a table, so nothing runs until it's
    /// read, and its row count is unknown. For a one-off read like a
    /// column's distribution; sorting is left out.
    pub fn facet(&self, base: &Frame, spec: &ViewSpec) -> Frame {
        let spec = ViewSpec {
            sort: Vec::new(),
            ..spec.clone()
        };
        Frame {
            id: self.next_id(),
            relation: format!(
                "(SELECT * FROM {}{})",
                base.relation,
                spec.clauses(&base.columns)
            ),
            columns: base.columns.clone(),
            rows: None,
            // Keeps `base`'s table, which the subquery reads, alive.
            _table: base._table.clone(),
        }
    }

    /// Runs SQL where the file is the view `data`. Queries that return rows
    /// become a frame you can page, sort and profile like the file itself,
    /// as does one EXPLAIN's plan. Anything else runs as written. SQL can
    /// drop `data`: check [`Dataset::data_columns`].
    pub fn query(&self, sql: &str) -> Result<SqlOutcome> {
        self.query_with(self.query_ticket(), sql)
    }

    /// Claims the next query slot. Take it when the user presses Run (on the UI
    /// thread), then pass it to [`Dataset::query_with`] on a worker, so request
    /// order is fixed before any worker runs.
    pub fn query_ticket(&self) -> QueryTicket {
        QueryTicket(self.latest_query.fetch_add(1, Ordering::AcqRel) + 1)
    }

    /// Like [`Dataset::query`], but returns [`Cancelled`] without running if a
    /// newer ticket was issued or the query was cancelled first. A stale request
    /// never interrupts a newer one, so nothing needs to be retried.
    pub fn query_with(&self, ticket: QueryTicket, sql: &str) -> Result<SqlOutcome> {
        let sql = sql.trim().trim_end_matches(';').trim();
        if sql.is_empty() {
            bail!("type a query first");
        }
        let conn = self.connection()?;
        let latest =
            Latest::start_with(&self.query_interrupt, &conn, &self.latest_query, ticket.0)?;
        let table = format!("_query_{}", self.next_id());
        let as_table =
            // The newline keeps a trailing `-- comment` from swallowing the `)`.
            conn.execute_batch(&format!("CREATE TABLE {table} AS SELECT * FROM ({sql}\n)"));
        let cancelled = || !latest.is_current();
        match as_table {
            Ok(()) => Ok(SqlOutcome::Rows(self.table_frame(&conn, table)?)),
            Err(_) if cancelled() => Err(Cancelled.into()),
            // SQL can't read EXPLAIN as a subquery, so its rows are copied.
            Err(_) if is_one_explain(sql) => match self.explain_into_table(&conn, sql) {
                Ok(frame) => Ok(SqlOutcome::Rows(frame)),
                Err(_) if cancelled() => Err(Cancelled.into()),
                Err(err) => Err(err),
            },
            // Not a SELECT (or a syntax error): run it as written so the user
            // sees DuckDB's own error for what they typed.
            Err(_) => match conn.execute_batch(sql) {
                Ok(()) => Ok(SqlOutcome::Done),
                Err(_) if cancelled() => Err(Cancelled.into()),
                Err(err) => Err(err.into()),
            },
        }
    }

    /// Runs `sql`, one EXPLAIN, and copies its few rows of text into a new
    /// scratch table read as a frame.
    fn explain_into_table(&self, conn: &Connection, sql: &str) -> Result<Frame> {
        let lines = {
            // Preparing takes one statement only.
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query([])?;
            let mut lines = Vec::new();
            while let Some(row) = rows.next()? {
                lines.push((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ));
            }
            lines
        };
        let table = format!("_query_{}", self.next_id());
        conn.execute_batch(&format!(
            "CREATE TABLE {table} (explain_key VARCHAR, explain_value VARCHAR)"
        ))?;
        let mut appender = conn.appender(&table)?;
        for (key, value) in lines {
            appender.append_row([key, value])?;
        }
        appender.flush()?;
        drop(appender);
        self.table_frame(conn, table)
    }

    /// A frame over `table`, a scratch table this dataset just made.
    fn table_frame(&self, conn: &Connection, table: String) -> Result<Frame> {
        let owner = self.scratch_table(&table);
        Ok(Frame {
            id: self.next_id(),
            columns: describe(conn, &table)?.into(),
            rows: Some(count(conn, &table)?),
            relation: table,
            _table: Some(owner),
        })
    }

    /// Stops a running [`Dataset::query`]; it returns [`Cancelled`].
    pub fn cancel_query(&self) {
        let mut slot = self.query_interrupt.lock().unwrap();
        // Also void tickets whose workers haven't started yet.
        self.latest_query.fetch_add(1, Ordering::AcqRel);
        if let Some(handle) = slot.take() {
            handle.interrupt();
        }
    }

    /// Claims the next profile slot, as [`Dataset::query_ticket`] does for
    /// SQL: take it on the UI thread, then pass it to
    /// [`Dataset::summarize_with`] and [`Dataset::sketches_with`] on workers.
    pub fn profile_ticket(&self) -> ProfileTicket {
        ProfileTicket(self.latest_profile.fetch_add(1, Ordering::AcqRel) + 1)
    }

    /// Stops a running [`Dataset::summarize_with`] and
    /// [`Dataset::sketches_with`], and voids tickets whose workers haven't
    /// started yet; they return [`Cancelled`].
    pub fn cancel_profile(&self) {
        cancel(
            &self.latest_profile,
            &[&self.summary_interrupt, &self.sketch_interrupt],
        );
    }

    /// Claims the next distribution slot: take it on the UI thread when the
    /// Stats panel's selection changes, then pass it to
    /// [`Dataset::distribution_with`] on a worker.
    pub fn distribution_ticket(&self) -> DistributionTicket {
        DistributionTicket(self.latest_distribution.fetch_add(1, Ordering::AcqRel) + 1)
    }

    /// Stops a running [`Dataset::distribution_with`] or
    /// [`Dataset::top_values`] and voids tickets whose workers haven't
    /// started yet; they return [`Cancelled`].
    pub fn cancel_distribution(&self) {
        cancel(&self.latest_distribution, &[&self.distribution_interrupt]);
        cancel(&self.latest_top_values, &[&self.top_values_interrupt]);
    }

    /// Claims the next quick-pick slot: take it on the UI thread when the
    /// column menu opens, then pass it to [`Dataset::top_values_with`] on
    /// a worker.
    pub fn top_values_ticket(&self) -> TopValuesTicket {
        TopValuesTicket(self.latest_top_values.fetch_add(1, Ordering::AcqRel) + 1)
    }

    /// Writes every row of `frame` to `path`, calling `progress` with
    /// 0.0–1.0 as it goes.
    pub fn export(
        &self,
        frame: &Frame,
        path: &Path,
        format: ExportFormat,
        progress: &(dyn Fn(f32) + Sync),
    ) -> Result<()> {
        self.export_with(self.export_ticket(), frame, path, format, progress)
    }

    /// Claims the next export slot, as [`Dataset::query_ticket`] does for
    /// SQL: take it on the UI thread, then pass it to
    /// [`Dataset::export_with`] on a worker, so a cancel that lands before
    /// the worker starts still stops it.
    pub fn export_ticket(&self) -> ExportTicket {
        ExportTicket(self.latest_export.fetch_add(1, Ordering::AcqRel) + 1)
    }

    /// Like [`Dataset::export`], but returns [`Cancelled`] without writing if
    /// a newer ticket was issued or the export was cancelled first. Rows go to
    /// a new `.da-export-<id>.partial` next to `path`, renamed over `path`
    /// once complete, so a failed or cancelled export never leaves half a file
    /// or touches one already at `path`, and two exports to one name never
    /// share a staging file. The short name keeps a long `path` exportable.
    pub fn export_with(
        &self,
        ticket: ExportTicket,
        frame: &Frame,
        path: &Path,
        format: ExportFormat,
        progress: &(dyn Fn(f32) + Sync),
    ) -> Result<()> {
        // DuckDB takes the path as text, so a name that isn't would be
        // written somewhere else.
        let Some(target) = path.to_str() else {
            bail!(
                "can't export to {}: its name isn't valid UTF-8",
                path.display()
            );
        };
        // Parquet is read in place, so writing over a file being read would
        // destroy it mid-read.
        if self.kind == FileKind::Parquet
            && let Some(dest) = resolve(path)
        {
            let inputs = match &self.folder {
                Some(folder) => folder.files.as_slice(),
                None => std::slice::from_ref(&self.path),
            };
            if inputs
                .iter()
                .any(|f| f.canonicalize().is_ok_and(|f| f == dest))
            {
                bail!(
                    "can't export onto {}, which the open table reads; choose another name or folder",
                    dest.display()
                );
            }
        }
        let conn = self.connection()?;
        conn.set_query_progress_tracking(true)?;
        let latest =
            Latest::start_with(&self.export_interrupt, &conn, &self.latest_export, ticket.0)?;
        let mut options = match format {
            ExportFormat::Csv => "FORMAT csv, HEADER true".to_string(),
            ExportFormat::Tsv => "FORMAT csv, HEADER true, DELIMITER '\t'".to_string(),
            ExportFormat::Parquet => "FORMAT parquet, COMPRESSION zstd".to_string(),
            ExportFormat::Json => "FORMAT json".to_string(),
        };
        // DuckDB picks text compression from the extension, which the
        // `.partial` name hides, so name it from the final one.
        let extension = path.extension().and_then(|e| e.to_str());
        let compression = match extension.map(str::to_ascii_lowercase).as_deref() {
            Some("gz") => Some("gzip"),
            Some("zst") => Some("zstd"),
            _ => None,
        };
        if let Some(compression) = compression.filter(|_| format != ExportFormat::Parquet) {
            options.push_str(&format!(", COMPRESSION {compression}"));
        }
        let partial = Path::new(target)
            .with_file_name(format!(
                ".da-export-{}-{}.partial",
                std::process::id(),
                self.next_id()
            ))
            .to_string_lossy()
            .into_owned();
        // Claim the staging name first, so a file already there is never
        // overwritten and only this export removes or renames it.
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
            .with_context(|| format!("couldn't write {}", path.display()))?;
        let written = run_with_progress(
            &conn,
            &format!(
                "COPY (SELECT * FROM {}) TO {} ({options})",
                frame.relation,
                quote_str(&partial)
            ),
            progress,
        );
        // A cancel that lands before the COPY starts is forgotten by DuckDB,
        // so the slot, not the result, says whether it was cancelled.
        let renamed = latest.finish(written).and_then(|()| {
            std::fs::rename(&partial, path)
                .with_context(|| format!("couldn't write {}", path.display()))
        });
        if renamed.is_err() {
            let _ = std::fs::remove_file(&partial);
        } else {
            progress(1.0);
        }
        renamed
    }

    /// Stops a running [`Dataset::export_with`] and voids tickets whose
    /// workers haven't started yet; they return [`Cancelled`].
    pub fn cancel_export(&self) {
        cancel(&self.latest_export, &[&self.export_interrupt]);
    }
}

impl Drop for Dataset {
    fn drop(&mut self) {
        self.cancel_load();
        // Close our connection before deleting its files. Connections cloned by
        // calls still running elsewhere keep the database open until they finish.
        if let Ok(root) = self.root.get_mut() {
            root.take();
        }
        let _ = std::fs::remove_dir_all(&self.session_dir);
    }
}

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The memory limit each [`Dataset`] gives DuckDB. Each open window is its
/// own DuckDB instance, so two busy windows claim 120% of memory rather than
/// the 160% of DuckDB's 80% default, and spill to disk past their share.
/// A percentage has the same base as that default, the memory DuckDB finds
/// available (within a cgroup or SLURM limit on Linux), so this only ever
/// lowers it. Half would be safer still, but on a 16 GB Mac it slowed sorting
/// 30M rows by about a third.
const MEMORY_LIMIT: &str = "60%";

/// Whether `sql` is one EXPLAIN: it starts with the word and has no `;`.
fn is_one_explain(sql: &str) -> bool {
    sql.get(..7)
        .is_some_and(|word| word.eq_ignore_ascii_case("explain"))
        && !sql[7..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && !sql.contains(';')
}

/// Deletes scratch databases left by earlier runs that exited without cleaning
/// up. Only removes `session-<pid>-*` folders whose process is gone.
pub fn clean_cache(cache_dir: &Path) {
    remove_sessions(cache_dir, |pid| {
        pid as u32 != std::process::id() && !process_alive(pid)
    });
}

/// Deletes this process's scratch databases. Call on quit, when open datasets
/// won't get dropped; the next launch's [`clean_cache`] is the fallback.
pub fn remove_own_sessions(cache_dir: &Path) {
    remove_sessions(cache_dir, |pid| pid as u32 == std::process::id());
}

fn remove_sessions(cache_dir: &Path, should_remove: impl Fn(i32) -> bool) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("session-"))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<i32>().ok())
        else {
            continue;
        };
        if should_remove(pid) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn process_alive(pid: i32) -> bool {
    // Signal 0 checks existence without sending anything. EPERM means it exists.
    // SAFETY: signal 0 sends nothing.
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    alive || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Where the running call of one kind keeps its interrupt handle.
pub(crate) type Slot = Mutex<Option<Arc<InterruptHandle>>>;

/// Voids every ticket `issued` has numbered so far and interrupts the calls
/// running in `slots`.
fn cancel(issued: &AtomicU64, slots: &[&Slot]) {
    issued.fetch_add(1, Ordering::AcqRel);
    for slot in slots {
        if let Some(handle) = slot.lock().unwrap().take() {
            handle.interrupt();
        }
    }
}

/// One call of a kind where only the newest result matters, like a sort or
/// a chart: the next call of the kind interrupts it.
pub(crate) struct Latest<'a> {
    slot: &'a Slot,
    handle: Arc<InterruptHandle>,
}

impl<'a> Latest<'a> {
    /// Makes the work on `conn` the latest in `slot`, interrupting the call
    /// it replaces.
    pub(crate) fn start(slot: &'a Slot, conn: &Connection) -> Self {
        let handle = conn.interrupt_handle();
        if let Some(previous) = slot.lock().unwrap().replace(handle.clone()) {
            previous.interrupt();
        }
        Self { slot, handle }
    }

    /// Like [`Latest::start`], for a request numbered `ticket` when it was
    /// made: if `issued` has numbered a newer one (or a cancel) since, it
    /// fails with [`Cancelled`] without interrupting anything, so a worker
    /// that starts late never cancels the request that replaced it.
    pub(crate) fn start_with(
        slot: &'a Slot,
        conn: &Connection,
        issued: &AtomicU64,
        ticket: u64,
    ) -> Result<Self> {
        let handle = conn.interrupt_handle();
        let mut current = slot.lock().unwrap();
        if issued.load(Ordering::Acquire) != ticket {
            return Err(Cancelled.into());
        }
        if let Some(previous) = current.replace(handle.clone()) {
            previous.interrupt();
        }
        drop(current);
        Ok(Self { slot, handle })
    }

    /// Whether this is still the latest call. Newer calls replace it, and
    /// cancelling removes it. DuckDB forgets an interrupt that lands
    /// between two statements, so a call running several checks this
    /// between them.
    pub(crate) fn is_current(&self) -> bool {
        self.slot
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.handle))
    }

    /// Fails with [`Cancelled`] once a newer call has started; checked
    /// before each further statement.
    pub(crate) fn check(&self) -> Result<()> {
        self.finish(Ok(()))
    }

    /// `result`, or [`Cancelled`] once a newer call has started, whatever
    /// the result: an interrupted statement fails with DuckDB's own error.
    pub(crate) fn finish<T>(&self, result: Result<T>) -> Result<T> {
        if self.is_current() {
            result
        } else {
            Err(Cancelled.into())
        }
    }
}

/// The tables and views of the DuckDB file attached as `src`, by schema and
/// name, each as a part and the relation to read it from.
fn database_tables(conn: &Connection) -> Result<Vec<(Part, String)>> {
    let mut stmt = conn.prepare(
        "SELECT schema_name, table_name, estimated_size FROM duckdb_tables()
         WHERE database_name = 'src' AND NOT internal
         UNION ALL
         SELECT schema_name, view_name, NULL FROM duckdb_views()
         WHERE database_name = 'src' AND NOT internal
         ORDER BY schema_name, table_name",
    )?;
    let tables = stmt
        .query_map([], |r| {
            let (schema, name): (String, String) = (r.get(0)?, r.get(1)?);
            let rows = r.get::<_, Option<i64>>(2)?;
            // A name with a dot or quote in it is quoted, so `"sales.q1"`
            // and `sales.q1` (table `q1` in schema `sales`) differ.
            let quoted = |s: &str| {
                if s.contains(['.', '"']) {
                    quote_ident(s)
                } else {
                    s.to_string()
                }
            };
            let label = if schema == "main" {
                quoted(&name)
            } else {
                format!("{}.{}", quoted(&schema), quoted(&name))
            };
            let part = Part {
                label,
                rows: rows.map(|n| n as u64),
                estimated: rows.is_some(),
                at: None,
            };
            let relation = format!("src.{}.{}", quote_ident(&schema), quote_ident(&name));
            Ok((part, relation))
        })?
        .collect::<duckdb::Result<_>>()?;
    Ok(tables)
}

/// A folder of Parquet files opened as one table.
struct Folder {
    /// The files read, sorted. Listed at open, so files added later, such as
    /// an export into the folder, don't join the table.
    files: Vec<PathBuf>,
    /// The relation reading `files` (see [`parquet_folder`]).
    relation: String,
}

/// Lists the Parquet files in the folder `dir` and how to read them as one
/// table. Files are matched by column name; files under the same `key=value`
/// folder keys are read together so the keys become columns, and the groups
/// are stacked by name, a key a group lacks being NULL there. Fails when
/// there are no files, when a folder in it can't be read, or when a path
/// would read as a glob.
fn parquet_folder(dir: &Path) -> Result<Folder> {
    let mut files: Vec<PathBuf> = format::parquet_files(dir).collect::<std::io::Result<_>>()?;
    if files.is_empty() {
        bail!("the folder has no Parquet files (.parquet or .pq)");
    }
    if files
        .iter()
        .any(|f| f.to_string_lossy().contains(['*', '?', '[']))
    {
        bail!("can't open a folder whose paths have *, ? or [ in them; rename or move it first");
    }
    files.sort();
    let mut groups: BTreeMap<Vec<&str>, Vec<&PathBuf>> = BTreeMap::new();
    for file in &files {
        let folders = file.strip_prefix(dir).ok().and_then(Path::parent);
        let mut keys: Vec<&str> = folders
            .into_iter()
            .flat_map(Path::components)
            .filter_map(|c| c.as_os_str().to_str()?.split_once('='))
            .map(|(key, _)| key)
            .filter(|key| !key.is_empty())
            .collect();
        keys.sort_unstable();
        groups.entry(keys).or_default().push(file);
    }
    // Each group guesses its key types on its own, so one could read a key as
    // a date and another as a number, and the stack would fail. With several
    // groups the keys are kept as text.
    let autocast = if groups.len() > 1 {
        ", hive_types_autocast = false"
    } else {
        ""
    };
    let reads: Vec<String> = groups
        .into_values()
        .map(|group| {
            format!(
                "read_parquet({}, union_by_name = true{autocast})",
                file_list(group)
            )
        })
        .collect();
    let relation = match reads.as_slice() {
        [one] => one.clone(),
        _ => {
            let selects: Vec<String> = reads.iter().map(|r| format!("SELECT * FROM {r}")).collect();
            format!("({})", selects.join(" UNION ALL BY NAME "))
        }
    };
    Ok(Folder { files, relation })
}

/// `files` as a DuckDB list of strings, like `['/d/a.parquet']`.
fn file_list<'a>(files: impl IntoIterator<Item = &'a PathBuf>) -> String {
    let quoted: Vec<String> = files
        .into_iter()
        .map(|f| quote_str(&f.to_string_lossy()))
        .collect();
    format!("[{}]", quoted.join(", "))
}

/// `path` made absolute with links resolved, through its folder when the
/// file itself is gone. `None` when the folder can't be found either.
fn resolve(path: &Path) -> Option<PathBuf> {
    let path = std::path::absolute(path).ok()?;
    path.canonicalize()
        .ok()
        .or_else(|| Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?)))
}

fn count(conn: &Connection, relation: &str) -> Result<u64> {
    let n: i64 = conn.query_row(&format!("SELECT count(*) FROM {relation}"), [], |r| {
        r.get(0)
    })?;
    Ok(n as u64)
}

/// Whether DuckDB reads `path` decompressing it, going by its name.
pub(crate) fn compressed(path: &Path) -> bool {
    let name = path.to_string_lossy().to_ascii_lowercase();
    name.ends_with(".gz") || name.ends_with(".zst")
}

fn is_float(sql_type: &str) -> bool {
    matches!(sql_type, "FLOAT" | "DOUBLE" | "REAL" | "FLOAT4" | "FLOAT8")
}

/// Whether a DuckDB type is a list or an array, like `BIGINT[]`.
pub(crate) fn is_list(sql_type: &str) -> bool {
    sql_type.ends_with(']')
}

/// Whether a DuckDB type holds structured values that read better as JSON:
/// structs, lists, maps, JSON and VARIANT.
fn is_nested(sql_type: &str) -> bool {
    let upper = sql_type.to_ascii_uppercase();
    is_list(&upper)
        || upper.starts_with("STRUCT")
        || upper.starts_with("MAP")
        || upper == "JSON"
        || upper == "VARIANT"
}

/// The SQL that reads column `c` as text. Floats print with 12 significant
/// digits (full round-trip text is long, and a cut `5.8109…e-05` hides its
/// exponent) and formatted numbers come back as doubles for [`read_cell`] to
/// render. For the grid (`full` false) text is cut to [`MAX_CELL_CHARS`] and
/// lists lead with how many items they hold; `full` gives the whole value.
fn cell_expr(c: &Column, full: bool) -> String {
    let col = quote_ident(&c.name);
    if c.format.is_some() {
        format!("CAST({col} AS DOUBLE)")
    } else if is_float(&c.sql_type) {
        format!("printf('%.12g', {col})")
    } else if full {
        format!("CAST({col} AS VARCHAR)")
    } else if is_list(&c.sql_type) {
        // `2 items · [a, b]`: how many first, then the items.
        format!(
            "len({col}) || CASE len({col}) WHEN 1 THEN ' item · ' ELSE ' items · ' END \
             || left(CAST({col} AS VARCHAR), {MAX_CELL_CHARS})"
        )
    } else {
        format!("left(CAST({col} AS VARCHAR), {MAX_CELL_CHARS})")
    }
}

/// Reads value `i` of `row`, selected by [`cell_expr`] for column `c`.
fn read_cell(row: &duckdb::Row<'_>, i: usize, c: &Column) -> duckdb::Result<Option<String>> {
    match c.format {
        Some(format) => Ok(row.get::<_, Option<f64>>(i)?.map(|v| format.render(v))),
        None => row.get(i),
    }
}

fn format_reader(function: &str, path: &str, options: &[&str]) -> String {
    let options: String = options.iter().map(|o| format!(", {o}")).collect();
    format!("{function}({path}{options})")
}

pub(crate) fn describe(conn: &Connection, relation: &str) -> Result<Vec<Column>> {
    let mut stmt = conn.prepare(&format!("DESCRIBE SELECT * FROM {relation}"))?;
    let columns = stmt
        .query_map([], |r| {
            Ok(Column::new(r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<duckdb::Result<Vec<_>>>()?;
    Ok(columns)
}

/// Runs `sql`, polling DuckDB's progress estimate every 100 ms.
fn run_with_progress(conn: &Connection, sql: &str, progress: &(dyn Fn(f32) + Sync)) -> Result<()> {
    let handle = conn.progress_handle();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(100));
                if let Some(pct) = handle.query_progress().percentage() {
                    progress((pct / 100.0).clamp(0.0, 0.99) as f32);
                }
            }
        });
        let result = conn.execute_batch(sql);
        done.store(true, Ordering::Release);
        result
    })?;
    Ok(())
}
