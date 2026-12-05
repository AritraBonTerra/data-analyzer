//! One open file: owns the dataset and the frames derived from it, and
//! coordinates the grid, search, filters, chart and stats panels and SQL drawer. Every
//! dataset call runs on the background executor; results are matched against
//! generation counters so stale work is dropped.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use da_core::{
    Cancelled, CellValue, Column, ColumnKind, ColumnSummary, Conversion, Dataset, Decimal,
    Delimiter, Distribution, Encoding, ExportFormat, FileKind, Filter, FilterOp, Frame, Guessed,
    ImportPlan, OpenOptions, ParquetDetails, Part, ReadAs, RowRole, SortKey, SqlOutcome,
    ValueOptions, ViewSpec, Workbook, tidy_number,
};
use futures::StreamExt;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::DropdownMenu;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::table::{DataTable, TableEvent, TableSelection, TableState};
use gpui_kit::component::{
    ActiveTheme, FocusableExt, Icon, Sizable, Size, ThemeStyled, TitleBar, WindowExt, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use serde::Deserialize;

use crate::chart::{self, ChartEvent, ChartPanel};
use crate::filter::{self as filters, FilterChange, FilterEditor, FilterEvent, MenuFor};
use crate::format::{formatted, group_digits, percent, plural, type_label};
use crate::grid::{GridDelegate, GridEvent, PREVIEW_ROWS};
use crate::history::HistoryStore;
use crate::import::{ImportEvent, ImportPanel, Reading};
use crate::keymap;
use crate::platform;
use crate::sql::{QueryStatus, SqlEvent, SqlPanel};
use crate::stats::{StatsEvent, StatsPanel};
use crate::theme::{self, HEADER_HEIGHT, ROW_HEIGHT, STATS_WIDTH, TOOLBAR_HEIGHT, tabular};

actions!(
    document,
    [
        ToggleStats,
        ToggleChart,
        ToggleSql,
        Find,
        Copy,
        Export,
        ShowFileData,
        ClearFilters,
        CancelLoad,
        CopyCell,
        CopyRow,
        GoToRow,
        AdjustImport,
        /// Reads the file again from disk, keeping how it's read.
        Reload,
        /// Escape: closes the cell inspector, the "Go to row" field, the
        /// file notes or the details.
        Dismiss,
        /// Space or a double-click: shows the selected cell's whole value.
        Inspect,
    ]
);

/// Export formats as an action payload (the core enum has no serde derive).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum ExportKind {
    Csv,
    Tsv,
    Parquet,
    Json,
}

impl From<ExportKind> for ExportFormat {
    fn from(kind: ExportKind) -> Self {
        match kind {
            ExportKind::Csv => ExportFormat::Csv,
            ExportKind::Tsv => ExportFormat::Tsv,
            ExportKind::Parquet => ExportFormat::Parquet,
            ExportKind::Json => ExportFormat::Json,
        }
    }
}

#[derive(Action, Clone, Debug, PartialEq, Eq, Deserialize)]
#[action(namespace = document, no_json)]
pub struct ExportAs(pub ExportKind);

/// The key context of a document window; shortcuts in `keymap` bound here
/// work only while a document has focus.
pub const CONTEXT: &str = "Document";
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(220);
const SQL_HEIGHT: f32 = 210.0;
/// The share of the grid's height the chart panel takes when open.
const CHART_SHARE: f32 = 0.45;
/// The most text the cell inspector draws; Copy value still copies it all.
const INSPECT_MAX_BYTES: usize = 1 << 20;

pub fn init(cx: &mut App) {
    cx.bind_keys([
        // The panel, find and export shortcuts can be changed, so they're in `keymap`.
        KeyBinding::new(cmd_or_ctrl!("c"), Copy, Some("DataTable")),
        KeyBinding::new("space", Inspect, Some("DataTable")),
        KeyBinding::new("escape", Dismiss, Some(CONTEXT)),
    ]);
}

#[derive(Clone, Debug)]
enum DocState {
    Opening,
    Failed(String),
    Ready,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Load {
    /// Nothing to load, or loading finished.
    Done,
    Loading(f32),
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    File,
    Query,
}

/// What's being computed in the background, for the status bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Busy {
    Idle,
    Sorting,
    Filtering,
    Searching,
    Querying,
    Reading,
}

impl Busy {
    fn label(self) -> &'static str {
        match self {
            Busy::Idle => "",
            Busy::Sorting => "Sorting…",
            Busy::Filtering => "Filtering…",
            Busy::Searching => "Searching…",
            Busy::Querying => "Running query…",
            Busy::Reading => "Reading values…",
        }
    }
}

/// How the user chose to read the file. They outlive the dataset, so a
/// reopen can pass them on; each way of reopening keeps what still applies:
/// - Apply in Adjust import sets the plan and decimal mark, keeping the rest.
/// - A new delimiter or encoding finds the tables anew, so the plan and the
///   column types go; the decimal mark stays.
/// - Another tab drops the plan and column types, which belong to the
///   table they were made for; delimiter, encoding and decimal mark stay.
/// - Reset to detected drops everything.
/// - Load anyway, after a cancelled load, keeps everything.
#[derive(Clone, Debug, Default, PartialEq)]
struct Choices {
    /// How the open part is read; `None` reads it as detected.
    plan: Option<ImportPlan>,
    reading: Reading,
    /// Read as choices by column name; columns not listed are automatic.
    types: std::collections::BTreeMap<String, ReadAs>,
}

impl Choices {
    /// For another part of the file.
    fn switch_part(&mut self) {
        self.plan = None;
        self.types.clear();
    }

    /// For a new delimiter or encoding: the tables are found anew.
    fn redetect(&mut self, reading: Reading) {
        self.switch_part();
        self.reading = reading;
    }

    /// Whether the user changed how the file is read, leaving out column
    /// types, which the strip's summary already reflects.
    fn adjusted(&self) -> bool {
        self.plan.is_some() || self.reading != Reading::default()
    }

    fn values(&self) -> ValueOptions {
        ValueOptions {
            decimal: self.reading.decimal,
            types: self.types.clone(),
        }
    }

    /// The options to open `part` with, all but the cache directory.
    fn options(&self, part: Option<usize>) -> OpenOptions {
        OpenOptions {
            part,
            plan: self.plan,
            delimiter: self.reading.delimiter,
            encoding: self.reading.encoding,
            values: self.values(),
            ..Default::default()
        }
    }
}

/// A Parquet file's footer details for File notes, read in the background
/// the first time File notes opens.
enum ParquetInfo {
    Unread,
    Reading,
    Read(Result<ParquetDetails, String>),
}

/// SUMMARIZE + sketches for one view, shared with the header and stats panel.
struct Profile {
    key: ProfileKey,
    summaries: Arc<Vec<ColumnSummary>>,
    sketches: Arc<Vec<Distribution>>,
}

/// Which rows a view holds, which is all its profile depends on: sorting
/// keeps the key, so the headers and the Stats panel keep their numbers.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProfileKey {
    /// The id of the frame the view derives from: the file or a SQL result.
    base: u64,
    /// The [`Document::data_epoch`] the rows were read in.
    epoch: u64,
    filters: Vec<Filter>,
    search: String,
}

impl ProfileKey {
    /// The key of the view `spec` makes of the frame with id `base`, read
    /// in `epoch`.
    fn new(base: u64, epoch: u64, spec: &ViewSpec) -> Self {
        Self {
            base,
            epoch,
            filters: spec.filters.clone(),
            search: spec.search.trim().to_string(),
        }
    }
}

/// The epoch for a view landing now, given the current `epoch`. A view
/// that `overlapped` SQL takes an epoch no other view shares, and `epoch`
/// moves past it, so the next view never reuses its profile.
fn landed_epoch(epoch: &mut u64, overlapped: bool) -> u64 {
    if overlapped {
        *epoch += 2;
        *epoch - 1
    } else {
        *epoch
    }
}

/// Whether SQL that ended with `outcome` moves [`Document::data_epoch`]:
/// only for the part it was started in (`opened_in`, still `open_now`), and
/// only if it may have written rows. That is a statement with no result set
/// (`Ok(Done)`), or a failed or cancelled batch, which may have run some of
/// its statements first. A `;` inside a string literal reads as a batch,
/// which only costs a re-profile. A single SELECT that returned rows or
/// failed changed nothing, since DuckDB runs each statement atomically.
fn sql_moves_epoch(
    outcome: &anyhow::Result<SqlOutcome>,
    sql: &str,
    opened_in: u64,
    open_now: u64,
) -> bool {
    let batch = || {
        sql.trim_end_matches(|c: char| c == ';' || c.is_whitespace())
            .contains(';')
    };
    opened_in == open_now
        && match outcome {
            Ok(SqlOutcome::Done) => true,
            Ok(SqlOutcome::Rows(_)) => false,
            Err(_) => batch(),
        }
}

/// What a view change needs to know of SQL: how many runs have started, how
/// many haven't landed, and the [`Document::data_epoch`]. See [`SqlMark::overlaps`].
#[derive(Clone, Copy, Debug, PartialEq)]
struct SqlMark {
    started: u64,
    running: usize,
    epoch: u64,
}

impl SqlMark {
    /// Whether SQL may have changed rows while a view change ran, from the
    /// mark taken as it began (`self`) to the one where it lands (`now`):
    /// SQL was running at either end, started in between, or moved the
    /// epoch. Such a view gets a fresh key, so it profiles anew rather
    /// than reuse a profile cached for rows that may have changed.
    fn overlaps(self, now: SqlMark) -> bool {
        self.running > 0
            || now.running > 0
            || now.started != self.started
            || now.epoch != self.epoch
    }
}

/// What a file looked like on disk, to notice when it changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl Stamp {
    /// The file's stamp now; `None` for a folder or a file that's gone.
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
        Some(Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }

    /// `now`, if the file changed since `self`. A file that's gone has
    /// nothing to reload, so it doesn't count.
    fn changed(self, now: Option<Self>) -> Option<Self> {
        now.filter(|now| *now != self)
    }
}

/// The cell inspector: one value in full, opened by a double-click or Space.
struct Inspector {
    frame_id: u64,
    row: u64,
    col: usize,
    name: String,
    sql_type: String,
    /// `None` while the value loads.
    value: Option<Result<Inspected, String>>,
}

/// A value as the inspector shows it. Built on a background thread, so
/// rendering only clones these shared strings.
struct Inspected {
    /// The value as the engine writes it, which Copy value copies; `None` is NULL.
    text: Option<SharedString>,
    /// What the inspector draws: `text`, or the value indented when it is
    /// JSON, cut at [`INSPECT_MAX_BYTES`].
    shown: SharedString,
    /// Whether `shown` is JSON, drawn in a monospace font.
    json: bool,
    /// Whether `shown` stops short of the whole value.
    cut: bool,
}

impl Inspected {
    /// Shows structured values as indented JSON: the engine's JSON for
    /// nested types, or text that is a JSON object or array.
    fn new(value: CellValue) -> Self {
        let text = value.text.map(SharedString::from);
        let indented = value
            .json
            .as_deref()
            .or(text.as_deref())
            .and_then(indent_json);
        let json = indented.is_some();
        let whole = indented.as_deref().or(text.as_deref()).unwrap_or_default();
        let shown = capped(whole, INSPECT_MAX_BYTES);
        let cut = shown.len() < whole.len();
        let shown = match &text {
            // Plain text that fits is drawn as it is, sharing its string.
            Some(text) if !json && !cut => text.clone(),
            _ => SharedString::from(shown.to_string()),
        };
        Self {
            text,
            shown,
            json,
            cut,
        }
    }
}

/// Counts copies across every window, since they share one clipboard: a
/// copy read in the background writes only if no copy came after it.
static COPY_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Claims the next copy's number.
fn next_copy() -> u64 {
    COPY_GENERATION.fetch_add(1, Ordering::AcqRel) + 1
}

/// Whether copy `generation` is still the latest, in any window.
fn is_latest_copy(generation: u64) -> bool {
    COPY_GENERATION.load(Ordering::Acquire) == generation
}

/// `text` with each JSON object or array member on its own line, indented
/// two spaces a level, or `None` when it isn't a JSON object or array: it
/// must start with `{` or `[`, balance its brackets outside strings and hold
/// nothing but JSON tokens. Only whitespace changes, so big numbers,
/// duplicate keys and strings stay exactly as written.
fn indent_json(text: &str) -> Option<String> {
    let text = text.trim();
    if !text.starts_with(['{', '[']) {
        return None;
    }
    // Only real JSON: `[New York]` balances too, but isn't. Parsing to
    // nothing keeps big numbers and duplicate keys from mattering here.
    serde_json::from_str::<serde::de::IgnoredAny>(text).ok()?;
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n("  ", depth));
    };
    let mut out = String::with_capacity(text.len() * 2);
    // The closing brackets still owed, innermost last.
    let mut open = Vec::new();
    let (mut in_string, mut escaped) = (false, false);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if open.is_empty() && !out.is_empty() {
            // More after the outermost value closed.
            return None;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '{' | '[' => {
                let close = if c == '{' { '}' } else { ']' };
                out.push(c);
                while chars.next_if(|c| c.is_whitespace()).is_some() {}
                // An empty object or array stays on one line.
                if chars.next_if_eq(&close).is_some() {
                    out.push(close);
                } else {
                    open.push(close);
                    newline(&mut out, open.len());
                }
            }
            '}' | ']' => {
                if open.pop() != Some(c) {
                    return None;
                }
                newline(&mut out, open.len());
                out.push(c);
            }
            ',' => {
                out.push(c);
                newline(&mut out, open.len());
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            // Numbers, `true`, `false` and `null`.
            c if c.is_ascii_alphanumeric() || matches!(c, '-' | '+' | '.') => out.push(c),
            _ => return None,
        }
    }
    (open.is_empty() && !in_string).then_some(out)
}

/// At most the first `max` bytes of `text`, cut at a character boundary.
fn capped(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let end = (0..=max)
        .rev()
        .find(|&i| text.is_char_boundary(i))
        .unwrap_or(0);
    &text[..end]
}

/// An export running in the background, shown in the status bar.
struct Exporting {
    dataset: Arc<Dataset>,
    progress: f32,
    /// Which export this is; progress and results of another are dropped.
    generation: u64,
}

pub struct Document {
    focus_handle: FocusHandle,
    path: PathBuf,
    name: SharedString,
    state: DocState,
    dataset: Option<Arc<Dataset>>,
    /// The file's kind, set when it first opens and kept while it reopens.
    kind: Option<FileKind>,
    /// The whole file.
    base: Option<Frame>,
    /// The last SQL result, when the grid is showing one, and its query.
    query_frame: Option<Frame>,
    query_sql: Option<String>,
    /// The frame on screen: the base, a sorted/filtered copy, or a query result.
    view: Option<Frame>,
    /// Which rows `view` holds.
    view_key: Option<ProfileKey>,
    source: Source,
    spec: ViewSpec,
    load: Load,
    notice: Option<String>,
    /// The file on disk when it was last opened, or when the user dismissed
    /// a change to it; `None` for a folder.
    stamp: Option<Stamp>,
    /// The file's newer stamp, once a check found it changed on disk.
    changed_on_disk: Option<Stamp>,
    exporting: Option<Exporting>,
    export_generation: u64,
    /// The file's parts (tables and sheets), shown as tabs.
    parts: Vec<Part>,
    /// The open part, or `None` until the first open picks one.
    part: Option<usize>,
    choices: Choices,
    /// An Excel file's parsed sheets, passed to every reopen (another sheet,
    /// a new plan, a reset) so it isn't read again. Set it to `None` before
    /// [`Document::open_part`] to read the file afresh.
    workbook: Option<Arc<Workbook>>,
    /// Whether the Adjust import panel has taken over the grid's place.
    adjusting: bool,
    /// Where the open File notes popover is anchored, if it is open.
    notes_at: Option<Point<Pixels>>,
    parquet: ParquetInfo,
    /// Where the open Details popover is anchored, if it is open.
    details_at: Option<Point<Pixels>>,
    inspector: Option<Inspector>,
    /// Focused while the inspector is open, so Escape reaches [`Dismiss`].
    /// Focus moving anywhere else closes the inspector.
    inspector_focus: FocusHandle,
    /// Set when the inspector opens; the next render focuses it (it needs the window).
    focus_inspector: bool,
    /// Counts clipboard copies, so a row read for an older copy doesn't
    /// overwrite a newer one.
    busy: Busy,
    apply_generation: u64,
    /// Separate from `apply_generation`, so sorting or filtering while SQL runs
    /// doesn't drop the query's result and leave its panel stuck on "Running".
    query_generation: u64,
    /// SQL runs started, and those whose outcome hasn't landed; see [`SqlMark`].
    sql_started: u64,
    sql_running: usize,
    open_generation: u64,
    /// Bumped when a new whole-file frame shows `data` readable, so checks
    /// of `data` taken before it can't put back the reopen notice.
    data_checks: u64,
    /// Bumped per request to read values another way.
    values_generation: u64,
    profile: Option<Profile>,
    /// The profile being computed, so a view isn't profiled twice at once.
    profiling: Option<ProfileKey>,
    /// Bumped per profile request; results for an older one are dropped.
    profile_generation: u64,
    /// Part of every [`ProfileKey`], so a cached profile isn't reused after
    /// rows may have changed under unchanged frame ids. Moves when a part is
    /// opened and when SQL that may have written ends (see
    /// [`sql_moves_epoch`]), e.g. a `DELETE` on the app's own copy of the
    /// file (`_data`) or on a SQL result's table (`_query_*`). Moving it
    /// re-reads and re-profiles nothing: the grid and stats on screen stay
    /// as they were and refresh on the next sort, filter or search, as
    /// before profiles were kept. A Parquet file replaced on disk changes
    /// rows without moving it; reopening the file does.
    data_epoch: u64,
    /// The selected column, as an index into the view's columns.
    selected_column: Option<usize>,
    /// Columns pinned to the grid's left edge, by name, in the order
    /// pinned. They stay pinned through sorts, filters and SQL results
    /// that have them, and go when another part is opened.
    pinned: Vec<String>,
    /// Where the open column menu is anchored, if one is open.
    header_menu: Option<Point<Pixels>>,
    /// A column menu to initialise on the next render (it needs the window).
    pending_menu: Option<MenuFor>,
    /// Errors from background work, shown as toasts on the next render.
    pending_errors: Vec<String>,
    show_stats: bool,
    show_chart: bool,
    show_sql: bool,

    table: Entity<TableState<GridDelegate>>,
    search: Entity<InputState>,
    search_task: Task<()>,
    /// Set by [`Document::reset_spec`]; the next render empties the search field.
    clear_search_input: bool,
    /// The "Go to row" field in the status bar.
    goto: Entity<InputState>,
    goto_open: bool,
    filter_editor: Entity<FilterEditor>,
    stats: Entity<StatsPanel>,
    chart: Entity<ChartPanel>,
    sql: Entity<SqlPanel>,
    import: Entity<ImportPanel>,
    _subscriptions: Vec<Subscription>,
}

impl Document {
    /// Redraws the grid's columns when the zoom changes. The table keeps
    /// column widths as drawn, so they're converted back to actual size (with
    /// any resizing by hand) and drawn again at the new zoom.
    fn follow_zoom(cx: &mut Context<Self>) -> Subscription {
        let mut zoom = theme::zoom(cx);
        cx.observe_global::<gpui_kit::component::Theme>(move |this, cx| {
            let before = std::mem::replace(&mut zoom, theme::zoom(cx));
            if before == zoom {
                return;
            }
            this.table.update(cx, |table, cx| {
                let widths = GridDelegate::drawn_widths(table, before);
                table.delegate_mut().set_widths(widths);
                table.refresh(cx);
            });
        })
    }

    pub fn new(path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name: SharedString = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string())
            .into();
        window.set_window_title(&name);

        let table = cx.new(|cx| {
            TableState::new(GridDelegate::new(), window, cx)
                .cell_selectable(true)
                .row_header(false)
                .col_selectable(false)
                .col_movable(false)
                .sortable(false)
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search all columns"));
        let goto = cx.new(|cx| InputState::new(window, cx).placeholder("Row number"));
        let filter_editor = cx.new(|cx| FilterEditor::new(window, cx));
        let stats = cx.new(|_| StatsPanel::new());
        let chart = cx.new(|_| ChartPanel::new());
        let sql = cx.new(|cx| SqlPanel::new(window, cx));
        let import = cx.new(|cx| ImportPanel::new(window, cx));

        let inspector_focus = cx.focus_handle();
        let subscriptions = vec![
            // Find, Go to row, the SQL drawer and the like take focus; the
            // inspector gives way rather than linger over them.
            // Switching to another app blurs it too, so that keeps it open.
            cx.on_blur(&inspector_focus, window, |this, window, cx| {
                if window.is_window_active() && this.inspector.take().is_some() {
                    cx.notify();
                }
            }),
            cx.subscribe(&table, Self::on_grid_event),
            cx.subscribe(&table, Self::on_table_event),
            cx.subscribe(&search, Self::on_search_event),
            cx.subscribe(&goto, Self::on_goto_event),
            cx.subscribe_in(&filter_editor, window, Self::on_filter_event),
            cx.subscribe(&stats, Self::on_stats_event),
            cx.subscribe_in(&chart, window, Self::on_chart_event),
            cx.subscribe_in(&sql, window, Self::on_sql_event),
            cx.subscribe_in(&import, window, Self::on_import_event),
            Self::follow_zoom(cx),
        ];

        let mut this = Self {
            focus_handle: cx.focus_handle(),
            path,
            name,
            state: DocState::Opening,
            dataset: None,
            kind: None,
            base: None,
            query_frame: None,
            query_sql: None,
            view: None,
            view_key: None,
            source: Source::File,
            spec: ViewSpec::default(),
            load: Load::Done,
            notice: None,
            stamp: None,
            changed_on_disk: None,
            exporting: None,
            export_generation: 0,
            parts: Vec::new(),
            part: None,
            choices: Choices::default(),
            workbook: None,
            adjusting: false,
            notes_at: None,
            parquet: ParquetInfo::Unread,
            details_at: None,
            inspector: None,
            inspector_focus,
            focus_inspector: false,
            busy: Busy::Idle,
            apply_generation: 0,
            query_generation: 0,
            sql_started: 0,
            sql_running: 0,
            open_generation: 0,
            data_checks: 0,
            values_generation: 0,
            profile: None,
            profiling: None,
            profile_generation: 0,
            data_epoch: 0,
            selected_column: None,
            pinned: Vec::new(),
            header_menu: None,
            pending_menu: None,
            pending_errors: Vec::new(),
            show_stats: false,
            show_chart: false,
            show_sql: false,
            table,
            search,
            search_task: Task::ready(()),
            clear_search_input: false,
            goto,
            goto_open: false,
            filter_editor,
            stats,
            chart,
            sql,
            import,
            _subscriptions: subscriptions,
        };
        this.open_part(None, cx);
        this
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    // ----- opening and loading -------------------------------------------------

    /// Opens (or re-opens, for another part) the file in the background,
    /// with the user's choices. `None` lets the engine pick the part with
    /// the most data.
    pub(crate) fn open_part(&mut self, part: Option<usize>, cx: &mut Context<Self>) {
        if let Some(old) = self.dataset.take() {
            old.cancel_load();
            old.cancel_query();
            old.cancel_profile();
            old.cancel_distribution();
        }
        self.sql.update(cx, |panel, cx| {
            panel.set_status(QueryStatus::Idle, cx);
            panel.set_data_dropped(false, cx);
        });
        self.state = DocState::Opening;
        self.base = None;
        self.view = None;
        self.view_key = None;
        self.query_frame = None;
        self.source = Source::File;
        self.reset_spec();
        self.profile = None;
        self.profiling = None;
        self.load = Load::Done;
        // A part read from the kept workbook is the file as it was, so its
        // stamp and any changed-on-disk notice stay; otherwise there are no
        // disk checks until the reopen takes a new stamp.
        let kept = self.workbook.is_some();
        if !kept {
            self.changed_on_disk = None;
            self.stamp = None;
        }
        self.selected_column = None;
        self.pinned.clear();
        self.part = part;
        self.adjusting = false;
        self.notes_at = None;
        self.parquet = ParquetInfo::Unread;
        self.details_at = None;
        self.inspector = None;
        self.busy = Busy::Idle;
        // Results from the old dataset's filters, queries or profiles must not land here.
        self.apply_generation += 1;
        self.query_generation += 1;
        self.profile_generation += 1;
        self.data_epoch += 1;
        self.open_generation += 1;
        let generation = self.open_generation;
        self.table.update(cx, |table, cx| {
            table.delegate_mut().clear();
            table.refresh(cx);
        });
        self.stats.update(cx, |stats, cx| stats.clear(cx));
        self.chart.update(cx, |chart, cx| chart.clear(cx));
        self.import.update(cx, |panel, cx| panel.clear(cx));

        let path = self.path.clone();
        let options = OpenOptions {
            workbook: self.workbook.clone(),
            ..self.choices.options(part)
        };
        cx.spawn(async move |this, cx| {
            let opened = cx
                .background_spawn(async move {
                    let options = OpenOptions {
                        cache_dir: platform::cache_dir(),
                        ..options
                    };
                    // Before reading, so a change made while opening shows.
                    let stamp = (!kept).then(|| Stamp::of(&path));
                    let dataset = Dataset::open(&path, &options)?;
                    let frame = dataset.frame()?;
                    Ok::<_, anyhow::Error>((Arc::new(dataset), frame, stamp))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.open_generation != generation {
                    return;
                }
                match opened {
                    Ok((dataset, frame, stamp)) => {
                        if let Some(stamp) = stamp {
                            this.stamp = stamp;
                        }
                        this.kind = Some(dataset.kind());
                        this.parts = dataset.parts().to_vec();
                        this.part = Some(dataset.part());
                        this.workbook = dataset.workbook();
                        // File > Adjust Import… follows whether there is a plan.
                        crate::refresh_menus(cx);
                        this.notice = dataset.notice();
                        this.state = DocState::Ready;
                        this.dataset = Some(dataset.clone());
                        this.base = Some(frame.clone());
                        let key = ProfileKey::new(frame.id, this.data_epoch, &ViewSpec::default());
                        this.show_frame(frame, key, cx);
                        // A search typed while opening is applied once
                        // every row is in: now, or by `show_base` after
                        // the load, since the reader may yet fail on a row.
                        if !dataset.is_loaded() {
                            this.start_load(cx);
                        } else if this.spec.is_empty() {
                            this.profile_view(cx);
                        } else {
                            this.apply(Busy::Searching, cx);
                        }
                    }
                    Err(err) => this.state = DocState::Failed(format!("{err:#}")),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Opens another part of the file, as clicking its tab does.
    pub(crate) fn show_part(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.part != Some(ix) {
            self.choices.switch_part();
            self.open_part(Some(ix), cx);
        }
    }

    /// Reads the file again, as it is on disk now, with the same part and
    /// import choices. Sort, filters and SQL results go, as on every reopen.
    fn reload(&mut self, _: &Reload, _: &mut Window, cx: &mut Context<Self>) {
        // Drop the kept Excel workbook, so the file is read again.
        self.workbook = None;
        self.open_part(self.part, cx);
    }

    /// Checks in the background whether the file changed on disk since it
    /// was opened, and if so offers to reload it. Called when the window
    /// becomes active.
    pub(crate) fn check_disk(&mut self, cx: &mut Context<Self>) {
        let Some(stamp) = self.stamp else {
            return;
        };
        let path = self.path.clone();
        let generation = self.open_generation;
        cx.spawn(async move |this, cx| {
            let now = cx.background_spawn(async move { Stamp::of(&path) }).await;
            let _ = this.update(cx, |this, cx| {
                // A reopen since the check started takes its own stamp.
                if this.open_generation == generation && this.stamp == Some(stamp) {
                    this.changed_on_disk = stamp.changed(now);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Hides the changed-on-disk notice until the file changes again.
    fn dismiss_change(&mut self, cx: &mut Context<Self>) {
        if let Some(now) = self.changed_on_disk.take() {
            self.stamp = Some(now);
        }
        cx.notify();
    }

    /// Loads a CSV/JSON file fully, reporting progress to the status bar.
    fn start_load(&mut self, cx: &mut Context<Self>) {
        let Some(dataset) = self.dataset.clone() else {
            return;
        };
        self.load = Load::Loading(0.0);
        let generation = self.open_generation;
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<f32>();

        cx.spawn(async move |this, cx| {
            while let Some(progress) = rx.next().await {
                let _ = this.update(cx, |this, cx| {
                    if this.open_generation == generation && this.load != Load::Done {
                        this.load = Load::Loading(progress);
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    dataset.materialize(&move |p| {
                        let _ = tx.unbounded_send(p);
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.open_generation != generation {
                    return;
                }
                match loaded {
                    Ok(frame) => {
                        this.load = Load::Done;
                        this.notice = this.dataset.as_ref().and_then(|d| d.notice());
                        this.show_base(frame, cx);
                    }
                    Err(err) if err.is::<Cancelled>() => this.load = Load::Cancelled,
                    Err(err) => {
                        this.load = Load::Cancelled;
                        this.notify_error(format!("Couldn't load the whole file: {err:#}"), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Makes `frame` the whole file, once the load or a "Read as" lands, and
    /// shows it with the sort, filters and search re-applied. A SQL result on
    /// screen stays ("Back to file" shows the new frame); it is profiled if it
    /// wasn't yet, as while loading. SQL never calls this: rows it writes into
    /// the app's copy show on the next view change (see `data_epoch`).
    /// Reading the frame means `data` is readable again, so the reopen
    /// notice goes, along with any older check that would bring it back.
    fn show_base(&mut self, frame: Frame, cx: &mut Context<Self>) {
        self.base = Some(frame.clone());
        self.data_checks += 1;
        self.sql
            .update(cx, |panel, cx| panel.set_data_dropped(false, cx));
        if self.source == Source::Query {
            self.profile_view(cx);
        } else if self.spec.is_empty() {
            let key = ProfileKey::new(frame.id, self.data_epoch, &self.spec);
            self.show_frame(frame, key, cx);
            self.profile_view(cx);
        } else {
            self.apply(Busy::Filtering, cx);
        }
    }

    /// Reads `column` as `read_as` from now on (`Auto` forgets the choice),
    /// without reopening the file. A filter on the column goes: its values
    /// were typed for the old type.
    pub(crate) fn read_column_as(
        &mut self,
        column: String,
        read_as: ReadAs,
        cx: &mut Context<Self>,
    ) {
        if read_as == ReadAs::Auto {
            self.choices.types.remove(&column);
        } else {
            self.choices.types.insert(column.clone(), read_as);
        }
        self.spec.filters.retain(|f| f.column != column);
        self.sync_spec_to_grid(cx);
        self.read_values(cx);
    }

    /// Makes the dataset read values as the choices say, in the background,
    /// then shows the new whole-file frame.
    fn read_values(&mut self, cx: &mut Context<Self>) {
        let Some(dataset) = self.dataset.clone() else {
            return;
        };
        let values = self.choices.values();
        // A sort or filter still running derives from the base frame about
        // to be replaced, and `read_column_as` may have just dropped its
        // filter. `show_base` re-applies only when some remain, so without
        // this an older result could land after the new base and put back
        // the old column types. A SQL result's sort doesn't use the base.
        // (Not unit-tested: it needs a window and a worker held mid-flight.)
        if self.source == Source::File {
            self.apply_generation += 1;
        }
        self.values_generation += 1;
        let (generation, open) = (self.values_generation, self.open_generation);
        self.busy = Busy::Reading;
        cx.spawn(async move |this, cx| {
            let (read, now) = cx
                .background_spawn(async move {
                    let read = dataset.set_values(&values);
                    (read, dataset.values())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.open_generation != open {
                    return;
                }
                // Requests can finish out of order, and the last to run is what
                // the dataset reads. If that isn't the latest choice, ask again.
                if now != this.choices.values() {
                    this.read_values(cx);
                    return;
                }
                if this.values_generation != generation {
                    return;
                }
                this.busy = Busy::Idle;
                match read {
                    Ok(frame) => this.show_base(frame, cx),
                    Err(err) => {
                        this.notify_error(
                            format!("Couldn't read the values that way: {err:#}"),
                            cx,
                        );
                        // The filter dropped for it goes from the view too.
                        this.apply(Busy::Filtering, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn close_details(&mut self, cx: &mut Context<Self>) {
        self.details_at = None;
        cx.notify();
    }

    fn cancel_load(&mut self, _: &CancelLoad, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(dataset) = &self.dataset {
            dataset.cancel_load();
        }
        self.load = Load::Cancelled;
        cx.notify();
    }

    /// Switches the grid to `frame`, which holds the rows `key` says,
    /// keeping column widths when the columns match.
    fn show_frame(&mut self, frame: Frame, key: ProfileKey, cx: &mut Context<Self>) {
        let Some(dataset) = self.dataset.clone() else {
            return;
        };
        self.view = Some(frame.clone());
        self.view_key = Some(key);
        let sort = self.spec.sort.clone();
        let filtered: Vec<String> = self.spec.filters.iter().map(|f| f.column.clone()).collect();
        let empty_message = if !self.spec.is_empty() {
            "No rows match. Try loosening a filter or clearing the search."
        } else if self.source == Source::Query {
            "The query returned no rows."
        } else if self.parts.len() > 1 {
            "This table is empty."
        } else {
            "This file has no rows."
        };
        let zoom = theme::zoom(cx);
        self.table.update(cx, |table, cx| {
            // The table reports widths as drawn; the delegate keeps them at actual size.
            let widths = GridDelegate::drawn_widths(table, zoom);
            let delegate = table.delegate_mut();
            delegate.set_frame(dataset, frame, widths);
            delegate.set_sort(sort);
            delegate.set_filtered(filtered);
            delegate.set_empty_message(empty_message);
            table.refresh(cx);
            table.delegate_mut().refetch(cx);
            cx.notify();
        });
        self.sync_header_profile(cx);
        self.refresh_stats(cx);
        self.refresh_chart(cx);
        cx.notify();
    }

    /// Computes the summary and sketches for the view frame in the
    /// background, unless the view's rows are profiled or being profiled
    /// already. A newer request interrupts an older one still running.
    fn profile_view(&mut self, cx: &mut Context<Self>) {
        let (Some(dataset), Some(frame), Some(key)) = (
            self.dataset.clone(),
            self.view.clone(),
            self.view_key.clone(),
        ) else {
            return;
        };
        if !dataset.is_loaded() || self.profiling.as_ref() == Some(&key) {
            return;
        }
        if self.current_profile().is_some() {
            // Back to the profiled rows: what is running is for rows gone.
            if self.profiling.take().is_some() {
                self.profile_generation += 1;
                dataset.cancel_profile();
            }
            return;
        }
        self.profiling = Some(key.clone());
        self.profile_generation += 1;
        let generation = self.profile_generation;
        // Taken now, so a worker that starts after a newer request (or the
        // cancel above) never runs.
        let ticket = dataset.profile_ticket();
        cx.spawn(async move |this, cx| {
            let (summaries, sketches) = {
                let (d1, f1) = (dataset.clone(), frame.clone());
                let (d2, f2) = (dataset, frame);
                futures::join!(
                    cx.background_spawn(async move { d1.summarize_with(ticket, &f1) }),
                    cx.background_spawn(async move { d2.sketches_with(ticket, &f2) })
                )
            };
            let _ = this.update(cx, |this, cx| {
                // An older request's result, even its cancellation, means nothing now.
                if this.profile_generation != generation {
                    return;
                }
                this.profiling = None;
                if this.view_key.as_ref() != Some(&key) {
                    return;
                }
                match (summaries, sketches) {
                    (Ok(summaries), Ok(sketches)) => {
                        this.profile = Some(Profile {
                            key,
                            summaries: Arc::new(summaries),
                            sketches: Arc::new(sketches),
                        });
                        this.sync_header_profile(cx);
                        this.refresh_stats(cx);
                    }
                    // Only a newer request or a cancel stops one, and both
                    // moved the generation on.
                    (Err(err), _) | (_, Err(err)) if err.is::<Cancelled>() => {}
                    (Err(err), _) | (_, Err(err)) => {
                        eprintln!("profiling failed: {err:#}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The profile, if it is for the rows on screen.
    fn current_profile(&self) -> Option<&Profile> {
        self.profile
            .as_ref()
            .filter(|p| Some(&p.key) == self.view_key.as_ref())
    }

    /// Pushes the profile for the current view into the grid headers.
    fn sync_header_profile(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.current_profile() else {
            return;
        };
        let (summaries, sketches) = (profile.summaries.clone(), profile.sketches.clone());
        self.table.update(cx, |table, cx| {
            if table.delegate_mut().set_profiles(&summaries, &sketches) {
                table.refresh(cx);
            }
            cx.notify();
        });
    }

    fn summary_for(&self, column: &Column) -> Option<ColumnSummary> {
        self.current_profile()?
            .summaries
            .iter()
            .find(|s| s.name == column.name)
            .cloned()
    }

    fn sketch_for(&self, col: usize) -> Option<Distribution> {
        self.current_profile()?.sketches.get(col).cloned()
    }

    // ----- sort, filter, search --------------------------------------------------

    /// Re-derives the view from the current spec and shows it when it lands.
    fn apply(&mut self, busy: Busy, cx: &mut Context<Self>) {
        let Some(dataset) = self.dataset.clone() else {
            return;
        };
        let source = match self.source {
            Source::Query => self.query_frame.clone(),
            Source::File => self.base.clone(),
        };
        let Some(source) = source else {
            return;
        };
        self.apply_generation += 1;
        let generation = self.apply_generation;
        self.sync_spec_to_grid(cx);
        // SQL running now, or starting before the view lands, may change
        // the rows under it; see `landed_key`.
        let began = self.sql_mark();
        let spec = self.spec.clone();
        if spec.is_empty() {
            self.busy = Busy::Idle;
            let key = self.landed_key(source.id, began, &spec);
            self.show_frame(source, key, cx);
            self.profile_view(cx);
            return;
        }
        self.busy = busy;
        cx.spawn(async move |this, cx| {
            let applied = cx
                .background_spawn({
                    let (source, spec) = (source.clone(), spec.clone());
                    async move { dataset.apply(&source, &spec) }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.apply_generation != generation {
                    return;
                }
                this.busy = Busy::Idle;
                match applied {
                    Ok(frame) => {
                        let key = this.landed_key(source.id, began, &spec);
                        this.show_frame(frame, key, cx);
                        this.profile_view(cx);
                    }
                    // Only an older worker racing ahead can cancel the newest request.
                    Err(err) if err.is::<Cancelled>() => this.apply(busy, cx),
                    Err(err) => this.notify_error(format!("{err:#}"), cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn sql_mark(&self) -> SqlMark {
        SqlMark {
            started: self.sql_started,
            running: self.sql_running,
            epoch: self.data_epoch,
        }
    }

    /// The key of a view of the frame with id `base`, landing now for a
    /// change that `began` at that mark. If SQL overlapped it (see
    /// [`SqlMark::overlaps`]), the frame may hold rows from before a write,
    /// so it gets an epoch of its own and later views start past it.
    fn landed_key(&mut self, base: u64, began: SqlMark, spec: &ViewSpec) -> ProfileKey {
        let overlapped = began.overlaps(self.sql_mark());
        ProfileKey::new(base, landed_epoch(&mut self.data_epoch, overlapped), spec)
    }

    /// Shows the pending sort and filter state in the headers right away,
    /// before the derived frame lands.
    fn sync_spec_to_grid(&mut self, cx: &mut Context<Self>) {
        let sort = self.spec.sort.clone();
        let filtered: Vec<String> = self.spec.filters.iter().map(|f| f.column.clone()).collect();
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate_mut();
            delegate.set_sort(sort);
            delegate.set_filtered(filtered);
            cx.notify();
        });
    }

    /// Scrolls to and selects a 1-based row number.
    fn go_to_row(&mut self, _: &GoToRow, window: &mut Window, cx: &mut Context<Self>) {
        self.goto_open = true;
        self.goto.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    fn dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.inspector.is_some() {
            self.close_inspector(window, cx);
            return;
        }
        if self.notes_at.take().is_some() || self.details_at.take().is_some() {
            cx.notify();
        }
        if self.goto_open {
            self.goto_open = false;
            self.table.read(cx).focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    fn on_goto_event(&mut self, _: Entity<InputState>, event: &InputEvent, cx: &mut Context<Self>) {
        match event {
            InputEvent::PressEnter { .. } => {
                let text = self.goto.read(cx).value().replace(',', "");
                let rows = self.table.read(cx).delegate().rows();
                let has_columns = self.view.as_ref().is_some_and(|f| !f.columns.is_empty());
                if let (Ok(n), true) = (text.trim().parse::<u64>(), rows > 0) {
                    let row = (n.clamp(1, rows) - 1) as usize;
                    self.table.update(cx, |table, cx| {
                        table.scroll_to_row(row, cx);
                        if has_columns {
                            table.set_selected_cell(row, 1, cx);
                        }
                    });
                }
                self.goto_open = false;
                cx.notify();
            }
            InputEvent::Blur => {
                self.goto_open = false;
                cx.notify();
            }
            _ => {}
        }
    }

    fn toggle_sort(&mut self, col: usize, additive: bool, cx: &mut Context<Self>) {
        let Some(name) = self.column_name(col) else {
            return;
        };
        let existing = self.spec.sort.iter().position(|k| k.column == name);
        match (existing, additive) {
            (Some(ix), _) => {
                if self.spec.sort[ix].descending {
                    self.spec.sort.remove(ix);
                } else {
                    self.spec.sort[ix].descending = true;
                }
            }
            (None, true) => self.spec.sort.push(SortKey {
                column: name,
                descending: false,
            }),
            (None, false) => {
                self.spec.sort = vec![SortKey {
                    column: name,
                    descending: false,
                }]
            }
        }
        self.apply(Busy::Sorting, cx);
    }

    fn set_sort(&mut self, column: String, descending: bool, cx: &mut Context<Self>) {
        self.spec.sort = vec![SortKey { column, descending }];
        self.apply(Busy::Sorting, cx);
    }

    fn remove_sort(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.spec.sort.len() {
            self.spec.sort.remove(ix);
            self.apply(Busy::Sorting, cx);
        }
    }

    /// Changes the filters as [`FilterChange::apply_to`] says.
    fn add_filter(&mut self, change: FilterChange, cx: &mut Context<Self>) {
        change.apply_to(&mut self.spec.filters);
        self.apply(Busy::Filtering, cx);
        // Ticks the picked values in the Stats panel right away.
        self.refresh_stats(cx);
    }

    /// Pins the column to the grid's left edge, after any pinned already,
    /// or unpins it.
    fn pin_column(&mut self, column: &str, pinned: bool, cx: &mut Context<Self>) {
        self.pinned.retain(|name| name != column);
        if pinned {
            self.pinned.push(column.to_string());
        }
        let (pinned, zoom) = (self.pinned.clone(), theme::zoom(cx));
        self.table.update(cx, |table, cx| {
            // The selected cell or column stays on its column, wherever that moves.
            let selected = match table.selection() {
                TableSelection::Cell(row, col) => Some((Some(row), col)),
                TableSelection::Column(col) => Some((None, col)),
                _ => None,
            }
            .and_then(|(row, col)| Some((row, table.delegate().data_col(col)?)));
            // Widths resized by hand live in the table; keep them through the reorder.
            let widths = GridDelegate::drawn_widths(table, zoom);
            let delegate = table.delegate_mut();
            delegate.set_widths(widths);
            delegate.set_pinned(pinned);
            table.refresh(cx);
            if let Some((row, col)) = selected
                && let Some(col) = table.delegate().table_col(col)
            {
                match row {
                    Some(row) => table.set_selected_cell(row, col, cx),
                    None => table.set_selected_col(col, cx),
                }
            }
            cx.notify();
        });
    }

    fn remove_filter(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.spec.filters.len() {
            self.spec.filters.remove(ix);
            self.apply(Busy::Filtering, cx);
        }
    }

    /// Drops sort, filters and search, including a search still being typed, so
    /// the toolbar matches the grid. Callers re-show or re-apply the view.
    fn reset_spec(&mut self) {
        self.spec = ViewSpec::default();
        self.search_task = Task::ready(());
        self.clear_search_input = true;
    }

    fn clear_filters(&mut self, _: &ClearFilters, window: &mut Window, cx: &mut Context<Self>) {
        self.spec = ViewSpec::default();
        self.search.update(cx, |s, cx| s.set_value("", window, cx));
        self.apply(Busy::Filtering, cx);
    }

    fn column_name(&self, col: usize) -> Option<String> {
        self.view
            .as_ref()
            .and_then(|f| f.columns.get(col))
            .map(|c| c.name.clone())
    }

    fn on_search_event(
        &mut self,
        _: Entity<InputState>,
        event: &InputEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                let text = self.search.read(cx).value().to_string();
                self.search_task = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(SEARCH_DEBOUNCE).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.spec.search != text {
                            this.spec.search = text;
                            this.apply(Busy::Searching, cx);
                        }
                    });
                });
            }
            InputEvent::PressEnter { .. } => {
                let text = self.search.read(cx).value().to_string();
                if self.spec.search != text {
                    self.spec.search = text;
                    self.apply(Busy::Searching, cx);
                }
            }
            _ => {}
        }
    }

    fn find(&mut self, _: &Find, window: &mut Window, cx: &mut Context<Self>) {
        self.search.update(cx, |s, cx| s.focus(window, cx));
    }

    // ----- grid events -----------------------------------------------------------

    fn on_grid_event(
        &mut self,
        _: Entity<TableState<GridDelegate>>,
        event: &GridEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            GridEvent::SortClicked { col, additive } => self.toggle_sort(*col, *additive, cx),
            GridEvent::HeaderMenu { col, position } => self.open_header_menu(*col, *position, cx),
        }
    }

    fn on_table_event(
        &mut self,
        _: Entity<TableState<GridDelegate>>,
        event: &TableEvent,
        cx: &mut Context<Self>,
    ) {
        let delegate = self.table.read(cx).delegate();
        match *event {
            TableEvent::SelectCell(_, col) => {
                if let Some(col) = delegate.data_col(col) {
                    self.select_column(col, cx);
                }
            }
            TableEvent::DoubleClickedCell(row, col) => {
                if let Some(col) = delegate.data_col(col) {
                    self.inspect_cell(row as u64, col, cx);
                }
            }
            _ => {}
        }
    }

    fn select_column(&mut self, col: usize, cx: &mut Context<Self>) {
        if self.selected_column == Some(col) {
            return;
        }
        self.selected_column = Some(col);
        self.refresh_stats(cx);
        cx.notify();
    }

    fn open_header_menu(&mut self, col: usize, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(column) = self.view.as_ref().and_then(|f| f.columns.get(col).cloned()) else {
            return;
        };
        let existing = self
            .spec
            .filters
            .iter()
            .filter(|f| f.column == column.name)
            .cloned()
            .collect();
        let pinned = self.pinned.contains(&column.name);
        let sketch = self.sketch_for(col);
        let facet = self
            .dataset
            .clone()
            .filter(|d| d.is_loaded())
            .and_then(|d| {
                let (frame, _) = self.picks_facet(&d, &column.name)?;
                Some((d, frame))
            });
        // Columns of the file itself can be read another way; Parquet and
        // DuckDB columns are typed already.
        let read_as = self
            .dataset
            .clone()
            .filter(|d| self.source == Source::File && !d.kind().is_typed())
            .map(|d| {
                let current = self.choices.types.get(&column.name).copied();
                (d, current.unwrap_or_default())
            });
        self.header_menu = Some(position);
        // The editor needs the window to focus its input, so it's set up in render.
        self.pending_menu = Some(MenuFor {
            col_ix: col,
            column,
            filters: existing,
            pinned,
            sketch,
            facet,
            read_as,
        });
        cx.notify();
    }

    // ----- panel events -----------------------------------------------------------

    fn on_filter_event(
        &mut self,
        _: &Entity<FilterEditor>,
        event: &FilterEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Picking a value keeps the menu open for the next.
        if !matches!(event, FilterEvent::Change(FilterChange::Pick { .. })) {
            self.header_menu = None;
        }
        match event {
            FilterEvent::Change(change) => self.add_filter(change.clone(), cx),
            FilterEvent::Clear(column) => {
                self.spec.filters.retain(|f| &f.column != column);
                self.apply(Busy::Filtering, cx);
            }
            FilterEvent::Sort { column, descending } => {
                self.set_sort(column.clone(), *descending, cx)
            }
            FilterEvent::ShowStats(col) => {
                self.show_stats = true;
                self.selected_column = Some(*col);
                self.refresh_stats(cx);
                crate::refresh_menus(cx);
            }
            FilterEvent::ReadAs { column, read_as } => {
                self.read_column_as(column.clone(), *read_as, cx)
            }
            FilterEvent::Pin { column, pinned } => self.pin_column(column, *pinned, cx),
            FilterEvent::Dismiss => {}
        }
        cx.notify();
    }

    fn on_stats_event(
        &mut self,
        _: Entity<StatsPanel>,
        event: &StatsEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            StatsEvent::Filter(change) => self.add_filter(change.clone(), cx),
            StatsEvent::Close => {
                self.show_stats = false;
                crate::refresh_menus(cx);
                cx.notify();
            }
        }
    }

    /// While values of `column` are picked, the rows every other filter
    /// and the search let through, and their key: what the Stats panel and
    /// the column menu list values from, so values not picked yet can
    /// still be picked. Making a facet is free; reading one is what costs.
    fn picks_facet(&self, dataset: &Dataset, column: &str) -> Option<(Frame, ProfileKey)> {
        if filters::picked(&self.spec.filters, column).is_empty() {
            return None;
        }
        let source = match self.source {
            Source::Query => self.query_frame.as_ref(),
            Source::File => self.base.as_ref(),
        }?;
        let spec = ViewSpec {
            filters: filters::without_picks(&self.spec.filters, column),
            ..self.spec.clone()
        };
        let key = ProfileKey::new(source.id, self.data_epoch, &spec);
        Some((dataset.facet(source, &spec), key))
    }

    /// Points the stats panel at the selected column of the current view.
    fn refresh_stats(&mut self, cx: &mut Context<Self>) {
        if !self.show_stats {
            return;
        }
        let (Some(dataset), Some(frame), Some(key)) = (
            self.dataset.clone(),
            self.view.clone(),
            self.view_key.clone(),
        ) else {
            return;
        };
        let Some(column) = self
            .selected_column
            .and_then(|col| frame.columns.get(col).cloned())
        else {
            self.stats.update(cx, |stats, cx| stats.clear(cx));
            return;
        };
        if !dataset.is_loaded() {
            return;
        }
        let summary = self.summary_for(&column);
        let picked = filters::picked(&self.spec.filters, &column.name);
        let (frame, key) = self
            .picks_facet(&dataset, &column.name)
            .unwrap_or((frame, key));
        self.stats.update(cx, |stats, cx| {
            stats.set_picked(picked, cx);
            if stats.column() == Some(&column) && stats.key() == Some(&key) {
                stats.set_summary(summary, cx);
            } else {
                stats.show(dataset, frame, key, column, summary, cx);
            }
        });
    }

    fn toggle_stats(&mut self, _: &ToggleStats, _: &mut Window, cx: &mut Context<Self>) {
        self.show_stats = !self.show_stats;
        if self.show_stats && self.selected_column.is_none() {
            self.selected_column = Some(0);
        }
        self.refresh_stats(cx);
        crate::refresh_menus(cx);
        cx.notify();
    }

    /// What the chart panel draws from: the frame on screen, once the file
    /// is fully loaded.
    fn chart_source(&self) -> Option<chart::Source> {
        let dataset = self.dataset.clone().filter(|d| d.is_loaded())?;
        let base = match self.source {
            Source::Query => self.query_frame.as_ref(),
            Source::File => self.base.as_ref(),
        }?;
        Some(chart::Source {
            dataset,
            frame: self.view.clone()?,
            view: self.spec.clone(),
            query: match self.source {
                Source::Query => self.query_sql.clone(),
                Source::File => None,
            },
            base: (base.id, base.rows),
        })
    }

    /// Points the chart panel at the frame on screen.
    fn refresh_chart(&mut self, cx: &mut Context<Self>) {
        if !self.show_chart {
            return;
        }
        if let Some(source) = self.chart_source() {
            self.chart.update(cx, |chart, cx| chart.show(source, cx));
        }
    }

    fn toggle_chart(&mut self, _: &ToggleChart, _: &mut Window, cx: &mut Context<Self>) {
        self.show_chart = !self.show_chart;
        if self.show_chart
            && let Some(source) = self.chart_source()
        {
            let selected = self.selected_column.and_then(|col| self.column_name(col));
            self.chart
                .update(cx, |chart, cx| chart.open(source, selected.as_deref(), cx));
        }
        crate::refresh_menus(cx);
        cx.notify();
    }

    pub fn chart_shown(&self) -> bool {
        self.show_chart
    }

    fn on_chart_event(
        &mut self,
        _: &Entity<ChartPanel>,
        event: &ChartEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ChartEvent::AddFilter(filter) => self.add_filter(FilterChange::Set(filter.clone()), cx),
            ChartEvent::ShowSql(sql) => {
                self.show_sql = true;
                self.sql.update(cx, |panel, cx| {
                    panel.set_query(sql.clone(), window, cx);
                    panel.focus(window, cx);
                });
                crate::refresh_menus(cx);
            }
            ChartEvent::Close => {
                self.show_chart = false;
                crate::refresh_menus(cx);
            }
        }
        cx.notify();
    }

    fn toggle_sql(&mut self, _: &ToggleSql, window: &mut Window, cx: &mut Context<Self>) {
        self.show_sql = !self.show_sql;
        if self.show_sql {
            self.sql.update(cx, |sql, cx| sql.focus(window, cx));
        }
        crate::refresh_menus(cx);
        cx.notify();
    }

    pub fn stats_shown(&self) -> bool {
        self.show_stats
    }

    pub fn sql_shown(&self) -> bool {
        self.show_sql
    }

    fn on_sql_event(
        &mut self,
        _: &Entity<SqlPanel>,
        event: &SqlEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SqlEvent::Run(sql) => self.run_query(sql.clone(), cx),
            SqlEvent::Cancel => {
                if let Some(dataset) = &self.dataset {
                    dataset.cancel_query();
                }
            }
            SqlEvent::ShowFile => self.show_file_data(&ShowFileData, cx),
            SqlEvent::Reopen => self.open_part(self.part, cx),
        }
    }

    /// Tags a check of `data`: its result may set the reopen notice only
    /// while the tag still matches, i.e. the file wasn't reopened and no
    /// whole-file frame has shown `data` readable since.
    fn data_check(&self) -> (u64, u64) {
        (self.open_generation, self.data_checks)
    }

    fn run_query(&mut self, sql: String, cx: &mut Context<Self>) {
        let Some(dataset) = self.dataset.clone() else {
            return;
        };
        self.sql
            .update(cx, |panel, cx| panel.set_status(QueryStatus::Running, cx));
        self.busy = Busy::Querying;
        self.query_generation += 1;
        let generation = self.query_generation;
        self.sql_started += 1;
        self.sql_running += 1;
        let check = self.data_check();
        // Taken now, on the UI thread, so a late-starting older worker can't
        // interrupt this query (see `Dataset::query_with`).
        let ticket = dataset.query_ticket();
        let sql_text = sql.clone();
        let opened_in = self.open_generation;
        cx.spawn(async move |this, cx| {
            let (outcome, elapsed, dropped) = cx
                .background_spawn(async move {
                    let started = Instant::now();
                    let outcome = dataset.query_with(ticket, &sql);
                    let elapsed = started.elapsed();
                    // Whatever ran, `data` may be gone: offer to reopen, never
                    // reopen for the user, who may have tables of their own.
                    (outcome, elapsed, dataset.data_columns().is_err())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.sql_running -= 1;
                // Nothing is re-read or re-profiled here; the next view
                // change computes a key under the new epoch.
                if sql_moves_epoch(&outcome, &sql_text, opened_in, this.open_generation) {
                    this.data_epoch += 1;
                }
                // Even a superseded query may have dropped `data`.
                if this.data_check() == check {
                    this.sql
                        .update(cx, |panel, cx| panel.set_data_dropped(dropped, cx));
                }
                if this.query_generation != generation {
                    return;
                }
                this.busy = Busy::Idle;
                // Tests and screenshots run without the app-wide history.
                if outcome.is_ok() && cx.has_global::<HistoryStore>() {
                    cx.global_mut::<HistoryStore>().push(&sql_text);
                }
                let status = match outcome {
                    Ok(SqlOutcome::Rows(frame)) => {
                        // The result replaces the grid, so pending sorts/filters are stale.
                        this.apply_generation += 1;
                        let rows = frame.rows.unwrap_or(0);
                        this.source = Source::Query;
                        this.reset_spec();
                        this.query_frame = Some(frame.clone());
                        this.query_sql = Some(sql_text);
                        this.selected_column = None;
                        let key = ProfileKey::new(frame.id, this.data_epoch, &this.spec);
                        this.show_frame(frame, key, cx);
                        this.profile_view(cx);
                        QueryStatus::Rows { rows, elapsed }
                    }
                    Ok(SqlOutcome::Done) => QueryStatus::Done { elapsed },
                    Err(err) if err.is::<Cancelled>() => QueryStatus::Idle,
                    Err(err) => QueryStatus::Error(format!("{err:#}")),
                };
                this.sql
                    .update(cx, |panel, cx| panel.set_status(status, cx));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn show_file_data(&mut self, _: &ShowFileData, cx: &mut Context<Self>) {
        if self.source == Source::File {
            return;
        }
        self.source = Source::File;
        self.reset_spec();
        self.selected_column = None;
        self.busy = Busy::Idle;
        self.apply_generation += 1;
        // Going back to the file abandons a query that is still running,
        // which may yet have written rows.
        self.query_generation += 1;
        if let Some(dataset) = &self.dataset {
            dataset.cancel_query();
        }
        if let Some(base) = self.base.clone() {
            let key = self.landed_key(base.id, self.sql_mark(), &ViewSpec::default());
            self.show_frame(base, key, cx);
            self.profile_view(cx);
        }
        self.sql
            .update(cx, |panel, cx| panel.set_status(QueryStatus::Idle, cx));
        cx.notify();
    }

    // ----- adjust import -----------------------------------------------------------

    /// Whether File > Adjust Import… applies: the open part has a plan to edit.
    pub fn can_adjust_import(&self) -> bool {
        matches!(self.state, DocState::Ready)
            && self.dataset.as_ref().is_some_and(|d| d.plan().is_some())
    }

    /// Opens the Adjust import panel in place of the grid.
    fn adjust_import(&mut self, _: &AdjustImport, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dataset) = self.dataset.clone().filter(|_| self.can_adjust_import()) else {
            return;
        };
        self.adjusting = true;
        self.notes_at = None;
        self.details_at = None;
        let reading = self.choices.reading;
        self.import
            .update(cx, |panel, cx| panel.open(dataset, reading, window, cx));
        cx.notify();
    }

    fn on_import_event(
        &mut self,
        _: &Entity<ImportPanel>,
        event: &ImportEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ImportEvent::Apply(plan, decimal) => self.apply_plan(*plan, *decimal, cx),
            ImportEvent::Redetect(reading) => {
                self.choices.redetect(*reading);
                self.open_part(None, cx);
            }
            ImportEvent::Reset => self.reset_import(cx),
            ImportEvent::Cancel => self.adjusting = false,
        }
        // Every event closes the panel; the grid takes focus back so the
        // document's shortcuts (⌘R, ⌘F…) work without a click.
        self.table.read(cx).focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Reads the open part under `plan` and `decimal`, as Apply in Adjust
    /// import does. Nothing is reopened when neither changed.
    fn apply_plan(&mut self, plan: ImportPlan, decimal: Decimal, cx: &mut Context<Self>) {
        let same_plan = self.dataset.as_ref().and_then(|d| d.plan()) == Some(&plan);
        if same_plan && decimal == self.choices.reading.decimal {
            self.adjusting = false;
        } else {
            self.choices.plan = Some(plan);
            self.choices.reading.decimal = decimal;
            self.open_part(self.part, cx);
        }
    }

    /// Show totals and Hide totals in the strip: the open part's plan with
    /// totals rows kept in the data or set aside.
    pub(crate) fn keep_totals(&mut self, keep: bool, cx: &mut Context<Self>) {
        let Some(plan) = self.dataset.as_ref().and_then(|d| d.plan().copied()) else {
            return;
        };
        let decimal = self.choices.reading.decimal;
        self.apply_plan(
            ImportPlan {
                keep_totals: keep,
                ..plan
            },
            decimal,
            cx,
        );
        cx.notify();
    }

    /// Reopens the file as detected, forgetting every choice. Parts found
    /// with a chosen delimiter or encoding may not exist under Auto.
    fn reset_import(&mut self, cx: &mut Context<Self>) {
        let reading = self.choices.reading;
        let part = if reading.delimiter == Delimiter::Auto && reading.encoding == Encoding::Auto {
            self.part
        } else {
            None
        };
        self.choices = Choices::default();
        self.open_part(part, cx);
    }

    // ----- copy and export -------------------------------------------------------

    /// Writes `text` to the clipboard as the latest copy.
    fn write_clipboard(&mut self, text: String, cx: &mut Context<Self>) {
        next_copy();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let selection = self.table.read(cx).selection();
        self.copy_selection(selection, cx);
    }

    fn copy_cell(&mut self, _: &CopyCell, _: &mut Window, cx: &mut Context<Self>) {
        if let Some((row, col)) = self.table.read(cx).right_clicked_cell() {
            self.copy_selection(TableSelection::Cell(row, col), cx);
        }
    }

    fn copy_row(&mut self, _: &CopyRow, _: &mut Window, cx: &mut Context<Self>) {
        if let Some((row, _)) = self.table.read(cx).right_clicked_cell() {
            self.copy_selection(TableSelection::Row(row), cx);
        }
    }

    /// Copies a cell or a row in full, read in the background, or a
    /// column's name. A row's values are joined by tabs. A row read that
    /// finishes after a newer copy leaves the clipboard alone.
    fn copy_selection(&mut self, selection: TableSelection, cx: &mut Context<Self>) {
        let delegate = self.table.read(cx).delegate();
        let (row, col) = match selection {
            TableSelection::Cell(row, col) => match delegate.data_col(col) {
                Some(col) => (row, Some(col)),
                None => return,
            },
            TableSelection::Row(row) => (row, None),
            TableSelection::Column(col) => {
                if let Some(name) = delegate.data_col(col).and_then(|c| self.column_name(c)) {
                    self.write_clipboard(name, cx);
                }
                return;
            }
            _ => return,
        };
        let (Some(dataset), Some(frame)) = (self.dataset.clone(), delegate.frame().cloned()) else {
            return;
        };
        // A row copies in the order shown, pinned columns first.
        let order = delegate.display_columns().to_vec();
        let generation = next_copy();
        cx.spawn(async move |this, cx| {
            let values = cx
                .background_spawn(async move { dataset.row_values(&frame, row as u64) })
                .await;
            let values = match values {
                Ok(values) => values,
                Err(err) => {
                    let _ = this.update(cx, |this, cx| {
                        if is_latest_copy(generation) {
                            this.notify_error(format!("Couldn't copy: {err:#}"), cx);
                        }
                    });
                    return;
                }
            };
            let text = match col {
                Some(col) => values
                    .into_iter()
                    .nth(col)
                    .and_then(|v| v.text)
                    .unwrap_or_default(),
                None => order
                    .iter()
                    .map(|&c| values.get(c).and_then(|v| v.text.as_deref()).unwrap_or(""))
                    .collect::<Vec<_>>()
                    .join("\t"),
            };
            let _ = this.update(cx, |_, cx| {
                if is_latest_copy(generation) {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            });
        })
        .detach();
    }

    // ----- cell inspector --------------------------------------------------------

    /// Space: inspects the selected cell.
    fn inspect(&mut self, _: &Inspect, _: &mut Window, cx: &mut Context<Self>) {
        let table = self.table.read(cx);
        if let TableSelection::Cell(row, col) = table.selection()
            && let Some(col) = table.delegate().data_col(col)
        {
            self.inspect_cell(row as u64, col, cx);
        }
    }

    /// Opens the inspector on frame column `col` of `row`, reading the
    /// value in full in the background.
    fn inspect_cell(&mut self, row: u64, col: usize, cx: &mut Context<Self>) {
        let delegate = self.table.read(cx).delegate();
        let (Some(dataset), Some(frame)) = (self.dataset.clone(), delegate.frame().cloned()) else {
            return;
        };
        let Some(column) = frame.columns.get(col) else {
            return;
        };
        self.inspector = Some(Inspector {
            frame_id: frame.id,
            row,
            col,
            name: column.name.clone(),
            sql_type: column.sql_type.clone(),
            value: None,
        });
        self.focus_inspector = true;
        self.notes_at = None;
        self.details_at = None;
        let frame_id = frame.id;
        cx.spawn(async move |this, cx| {
            let value = cx
                .background_spawn(async move {
                    dataset
                        .row_values(&frame, row)
                        .map_err(|err| err.to_string())
                        .and_then(|values| {
                            values
                                .into_iter()
                                .nth(col)
                                .ok_or_else(|| "The column is gone".to_string())
                        })
                        .map(Inspected::new)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Another cell may have been inspected meanwhile.
                if let Some(inspector) = this.inspector.as_mut()
                    && (inspector.frame_id, inspector.row, inspector.col) == (frame_id, row, col)
                {
                    inspector.value = Some(value);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn close_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.inspector = None;
        self.table.read(cx).focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn export(&mut self, _: &Export, window: &mut Window, cx: &mut Context<Self>) {
        self.export_as(&ExportAs(ExportKind::Csv), window, cx);
    }

    /// Asks for a destination with the native save panel, then writes the
    /// current view there, with progress and Cancel in the status bar. The
    /// format follows the chosen extension. One export runs at a time.
    fn export_as(&mut self, action: &ExportAs, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(dataset), Some(frame)) = (self.dataset.clone(), self.view.clone()) else {
            return;
        };
        if self.exporting.is_some() {
            window.push_notification(
                Notification::info("Wait for the export to finish, or cancel it first."),
                cx,
            );
            return;
        }
        let format: ExportFormat = action.0.into();
        let stem = self
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "export".into());
        let suffix = match self.source {
            Source::Query => "-query",
            Source::File if !self.spec.is_empty() => "-filtered",
            Source::File => "",
        };
        let suggested = format!("{stem}{suffix}.{}", format.extension());
        let directory = self
            .path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(std::env::temp_dir);
        let receiver = cx.prompt_for_new_path(&directory, Some(&suggested));

        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = receiver.await else {
                return;
            };
            let format = match path.extension().and_then(|e| e.to_str()) {
                Some("parquet" | "pq") => ExportFormat::Parquet,
                Some("json" | "jsonl" | "ndjson") => ExportFormat::Json,
                Some("tsv" | "tab") => ExportFormat::Tsv,
                Some("csv" | "txt") => ExportFormat::Csv,
                _ => format,
            };
            // The ticket is taken here, on the UI thread, so a Cancel
            // clicked before the worker starts still stops it.
            let Ok((ticket, generation)) = this.update(cx, |this, cx| {
                this.export_generation += 1;
                this.exporting = Some(Exporting {
                    dataset: dataset.clone(),
                    progress: 0.0,
                    generation: this.export_generation,
                });
                cx.notify();
                (dataset.export_ticket(), this.export_generation)
            }) else {
                return;
            };
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<f32>();
            let progress = this.clone();
            cx.spawn(async move |cx| {
                while let Some(p) = rx.next().await {
                    let _ = progress.update(cx, |this, cx| {
                        if let Some(export) = &mut this.exporting
                            && export.generation == generation
                        {
                            export.progress = p;
                            cx.notify();
                        }
                    });
                }
            })
            .detach();

            let rows = frame.rows.unwrap_or(0);
            let exported = cx
                .background_spawn({
                    let path = path.clone();
                    async move {
                        dataset.export_with(ticket, &frame, &path, format, &move |p| {
                            let _ = tx.unbounded_send(p);
                        })
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this
                    .exporting
                    .as_ref()
                    .is_some_and(|export| export.generation == generation)
                {
                    this.exporting = None;
                }
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match exported {
                    Ok(()) => {
                        let reveal = path.clone();
                        window.push_notification(
                            Notification::success(format!(
                                "Exported {} to {name}",
                                plural(rows, "row")
                            ))
                            .on_click(move |_, _, cx| cx.reveal_path(&reveal)),
                            cx,
                        );
                    }
                    Err(err) if err.is::<Cancelled>() => {}
                    Err(err) => window.push_notification(
                        Notification::error(format!("Export failed: {err:#}")),
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Stops the running export; it leaves no file behind.
    fn cancel_export(&mut self, cx: &mut Context<Self>) {
        if let Some(export) = self.exporting.take() {
            export.dataset.cancel_export();
        }
        cx.notify();
    }

    fn notify_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.pending_errors.push(message);
        cx.notify();
    }

    // ----- rendering -------------------------------------------------------------

    fn render_toolbar(&mut self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let kind = crate::welcome::kind_label(&self.path);
        let size = std::fs::metadata(&self.path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| human_bytes(m.len()))
            .unwrap_or_default();
        // Parquet has no import strip, so its File notes open from here.
        let parquet = self
            .dataset
            .as_ref()
            .is_some_and(|d| d.kind() == FileKind::Parquet);
        let focus = self.focus_handle.clone();

        TitleBar::new()
            .h(theme::scaled(TOOLBAR_HEIGHT, cx))
            .children(crate::menu_bar(window, cx))
            .child(
                h_flex()
                    .w_full()
                    .h_full()
                    .pr(px(10.))
                    .pl(px(2.))
                    .gap(px(10.))
                    .items_center()
                    .child(
                        Icon::empty()
                            .path(crate::welcome::file_icon(&self.path))
                            .size(px(16.))
                            .text_color(cx.theme().primary),
                    )
                    .child(
                        h_flex()
                            .items_baseline()
                            .gap(px(8.))
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(self.name.clone()),
                            )
                            .child(div().text_xs().text_color(muted).whitespace_nowrap().child(
                                SharedString::from(if size.is_empty() {
                                    kind.to_string()
                                } else {
                                    format!("{kind} · {size}")
                                }),
                            ))
                            .when(parquet, |this| {
                                this.child(
                                    Button::new("parquet-details")
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::empty().path("icons/info.svg"))
                                        .tooltip("Parquet details")
                                        .toggled(self.notes_at.is_some())
                                        .on_click(cx.listener(
                                            |this, event: &ClickEvent, _, cx| {
                                                this.toggle_notes(event.position(), cx)
                                            },
                                        )),
                                )
                            }),
                    )
                    .child(div().flex_1())
                    .child(
                        div().w(px(240.)).child(
                            Input::new(&self.search).small().cleanable(true).prefix(
                                Icon::empty()
                                    .path("icons/search.svg")
                                    .size(px(13.))
                                    .text_color(muted),
                            ),
                        ),
                    )
                    .child(
                        Button::new("toggle-sql")
                            .ghost()
                            .small()
                            .icon(Icon::empty().path("icons/terminal.svg"))
                            .label("SQL")
                            .tooltip(keymap::tooltip("SQL drawer", "sql", cx))
                            .toggled(self.show_sql)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_sql(&ToggleSql, window, cx)
                            })),
                    )
                    .child(
                        Button::new("toggle-stats")
                            .ghost()
                            .small()
                            .icon(Icon::empty().path("icons/chart-column.svg"))
                            .label("Stats")
                            .tooltip(keymap::tooltip("Column stats", "stats", cx))
                            .toggled(self.show_stats)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_stats(&ToggleStats, window, cx)
                            })),
                    )
                    .child(
                        Button::new("toggle-chart")
                            .ghost()
                            .small()
                            .icon(Icon::empty().path("icons/chart-line.svg"))
                            .label("Chart")
                            .tooltip(keymap::tooltip("Chart", "chart", cx))
                            .toggled(self.show_chart)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_chart(&ToggleChart, window, cx)
                            })),
                    )
                    .child(
                        Button::new("export")
                            .ghost()
                            .small()
                            .icon(Icon::empty().path("icons/download.svg"))
                            .label("Export")
                            .dropdown_caret(true)
                            .dropdown_menu(move |menu, _, _| {
                                menu.action_context(focus.clone())
                                    .menu("CSV…", Box::new(ExportAs(ExportKind::Csv)))
                                    .menu("TSV…", Box::new(ExportAs(ExportKind::Tsv)))
                                    .menu("Parquet…", Box::new(ExportAs(ExportKind::Parquet)))
                                    .menu("JSON Lines…", Box::new(ExportAs(ExportKind::Json)))
                            }),
                    ),
            )
    }

    /// A strip under the toolbar saying `text`.
    fn notice_bar(text: impl Into<SharedString>, cx: &mut Context<Self>) -> Div {
        let palette = theme::palette(cx);
        h_flex()
            .px(px(12.))
            .py(px(5.))
            .gap(px(8.))
            .items_center()
            .bg(palette.warning.opacity(0.1))
            .border_b_1()
            .border_color(palette.warning.opacity(0.25))
            .text_xs()
            .text_color(cx.theme().foreground)
            .child(
                Icon::empty()
                    .path("icons/info.svg")
                    .size(px(13.))
                    .text_color(palette.warning),
            )
            .child(text.into())
    }

    /// What the dataset has to say about how the file was read.
    fn render_notice(&self, cx: &mut Context<Self>) -> Option<Div> {
        let text = self.notice.clone()?;
        Some(Self::notice_bar(text, cx))
    }

    /// "This file changed on disk", with Reload and a dismiss button.
    fn render_changed(&self, cx: &mut Context<Self>) -> Option<Div> {
        self.changed_on_disk?;
        let palette = theme::palette(cx);
        Some(
            Self::notice_bar("This file changed on disk", cx)
                .child(
                    div()
                        .id("reload-changed")
                        .text_color(cx.theme().link)
                        .cursor_pointer()
                        .hover(|s| s.text_color(cx.theme().link_hover))
                        .child("Reload")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.reload(&Reload, window, cx)),
                        ),
                )
                .child(div().flex_1())
                .child(
                    div()
                        .id("dismiss-changed")
                        .size(px(18.))
                        .rounded(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(cx.theme().muted_foreground)
                        .cursor_pointer()
                        .hover(|s| {
                            s.bg(palette.warning.opacity(0.2))
                                .text_color(cx.theme().foreground)
                        })
                        .child(Icon::empty().path("icons/x.svg").size(px(10.)))
                        .on_click(cx.listener(|this, _, _, cx| this.dismiss_change(cx))),
                ),
        )
    }

    /// Tabs for the file's parts, when it has more than one or is a DuckDB
    /// file (whose one tab names its table): each label with its row count,
    /// scrolling sideways when they don't fit. DuckDB's estimates show as
    /// `≈`, except on the open tab once its rows are counted.
    fn render_parts(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let database = self.kind == Some(FileKind::Database);
        if self.parts.is_empty() || (self.parts.len() < 2 && !database) {
            return None;
        }
        let palette = theme::palette(cx);
        let muted = cx.theme().muted_foreground;
        Some(
            h_flex()
                .id("parts")
                .px(px(10.))
                .gap(px(2.))
                .flex_shrink_0()
                .items_end()
                .overflow_x_scroll()
                .bg(palette.chrome)
                .border_b_1()
                .border_color(cx.theme().border)
                .children(self.parts.iter().enumerate().map(|(ix, part)| {
                    let selected = self.part == Some(ix);
                    let counted = self
                        .base
                        .as_ref()
                        .and_then(|f| f.rows)
                        .filter(|_| selected && (part.estimated || part.rows.is_none()));
                    let rows = match (counted, part.rows) {
                        (Some(rows), _) => Some(group_digits(rows)),
                        (None, Some(rows)) if part.estimated => {
                            Some(format!("≈{}", group_digits(rows)))
                        }
                        (None, rows) => rows.map(group_digits),
                    };
                    h_flex()
                        .id(("part", ix))
                        .flex_shrink_0()
                        .gap(px(6.))
                        .px(px(10.))
                        .pt(px(7.))
                        .pb(px(6.))
                        .text_xs()
                        .whitespace_nowrap()
                        .cursor_pointer()
                        .border_b_2()
                        .border_color(if selected {
                            palette.accent
                        } else {
                            transparent_black()
                        })
                        .text_color(if selected {
                            cx.theme().foreground
                        } else {
                            muted
                        })
                        .when(selected, |this| this.font_weight(FontWeight::MEDIUM))
                        .hover(|s| s.text_color(cx.theme().foreground))
                        .child(SharedString::from(part.label.clone()))
                        .when_some(rows, |this, rows| {
                            this.child(
                                div()
                                    .font_weight(FontWeight::NORMAL)
                                    .font_features(tabular())
                                    .text_color(muted.opacity(0.8))
                                    .child(SharedString::from(rows)),
                            )
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.show_part(ix, cx);
                        }))
                })),
        )
    }

    /// The quiet line saying what the import did, with its Details, File
    /// notes, Show or Hide totals and Adjust import actions. Absent for a
    /// file read plainly.
    fn render_import_strip(&self, cx: &mut Context<Self>) -> Option<Div> {
        let dataset = self.dataset.as_ref()?;
        let conversions = dataset.conversions();
        let text = if self.adjusting {
            "Adjusting import. The grid updates when you apply.".to_string()
        } else {
            strip_text(
                dataset.summary().as_deref(),
                self.choices.adjusted(),
                &conversions,
            )?
        };
        let palette = theme::palette(cx);
        let link = |id: &'static str, label: &'static str, cx: &mut Context<Self>| {
            div()
                .id(id)
                .flex_shrink_0()
                .text_color(palette.accent)
                .cursor_pointer()
                .hover(|s| s.text_color(cx.theme().foreground))
                .child(label)
        };
        let show_actions = !self.adjusting;
        // Totals set aside can be shown; totals kept by choice can be hidden.
        let totals = if dataset.notes().iter().any(|n| n.role == RowRole::Total) {
            Some(("show-totals", "Show totals", true))
        } else if dataset.plan().is_some_and(|p| p.keep_totals) {
            Some(("hide-totals", "Hide totals", false))
        } else {
            None
        };
        Some(
            h_flex()
                .px(px(12.))
                .py(px(5.))
                .gap(px(8.))
                .flex_shrink_0()
                .items_center()
                .bg(palette.accent.opacity(0.08))
                .border_b_1()
                .border_color(palette.accent.opacity(0.2))
                .text_xs()
                .text_color(cx.theme().foreground)
                .child(
                    Icon::empty()
                        .path("icons/table.svg")
                        .size(px(13.))
                        .text_color(palette.accent)
                        .flex_shrink_0(),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(text)),
                )
                .when(show_actions && !conversions.is_empty(), |this| {
                    this.child(link("details", "Details", cx).on_click(cx.listener(
                        |this, event: &ClickEvent, _, cx| {
                            this.details_at = match this.details_at {
                                Some(_) => None,
                                None => Some(event.position()),
                            };
                            this.notes_at = None;
                            cx.notify();
                        },
                    )))
                })
                .when(show_actions && !dataset.notes().is_empty(), |this| {
                    this.child(link("file-notes", "File notes", cx).on_click(cx.listener(
                        |this, event: &ClickEvent, _, cx| this.toggle_notes(event.position(), cx),
                    )))
                })
                .when_some(
                    totals.filter(|_| show_actions),
                    |this, (id, label, keep)| {
                        this.child(link(id, label, cx).on_click(
                            cx.listener(move |this, _, _, cx| this.keep_totals(keep, cx)),
                        ))
                    },
                )
                .when(show_actions && dataset.plan().is_some(), |this| {
                    this.child(
                        link("adjust-import", "Adjust import", cx).on_click(cx.listener(
                            |this, _, window, cx| this.adjust_import(&AdjustImport, window, cx),
                        )),
                    )
                }),
        )
    }

    /// Opens File notes anchored at `at`, or closes it if open. The first
    /// time for a Parquet file, its details are read in the background.
    fn toggle_notes(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.notes_at = match self.notes_at {
            Some(_) => None,
            None => Some(at),
        };
        self.details_at = None;
        self.read_parquet_details(cx);
        cx.notify();
    }

    /// Reads the open Parquet file's details for File notes, once per open.
    fn read_parquet_details(&mut self, cx: &mut Context<Self>) {
        let Some(dataset) = self.dataset.clone() else {
            return;
        };
        if dataset.kind() != FileKind::Parquet || !matches!(self.parquet, ParquetInfo::Unread) {
            return;
        }
        self.parquet = ParquetInfo::Reading;
        let generation = self.open_generation;
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async move { dataset.parquet_details() })
                .await
                .map_err(|err| format!("{err:#}"));
            let _ = this.update(cx, |this, cx| {
                if this.open_generation == generation {
                    this.parquet = ParquetInfo::Read(read);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The "Parquet file" section of File notes: what the footer says, or a
    /// folder's totals. Key/value metadata too long to read shows its size.
    fn render_parquet(&self, folder: bool, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let row = |label: &str, value: String| {
            h_flex()
                .gap(px(10.))
                .py(px(3.))
                .items_start()
                .child(
                    div()
                        .w(px(110.))
                        .flex_shrink_0()
                        .text_color(muted)
                        .truncate()
                        .child(SharedString::from(label.to_string())),
                )
                .child(div().flex_1().min_w_0().child(SharedString::from(value)))
        };
        let mut rows = Vec::new();
        match &self.parquet {
            ParquetInfo::Unread | ParquetInfo::Reading => {
                rows.push(row("", "Reading…".into()));
            }
            ParquetInfo::Read(Err(err)) => rows.push(row("Couldn't read", err.clone())),
            ParquetInfo::Read(Ok(d)) => {
                if folder {
                    rows.push(row("Files", group_digits(d.files)));
                }
                rows.push(row("Rows", group_digits(d.rows)));
                rows.push(row("Row groups", group_digits(d.row_groups)));
                rows.push(row("Compression", d.compression.join(", ")));
                rows.push(row("Compressed size", human_bytes(d.compressed_bytes)));
                if let Some(by) = &d.created_by {
                    rows.push(row("Created by", by.clone()));
                }
                rows.extend(d.key_values.iter().map(|kv| {
                    let value = kv
                        .value
                        .clone()
                        .unwrap_or_else(|| format!("{} of data", human_bytes(kv.bytes)));
                    row(&kv.key, value)
                }));
            }
        }
        v_flex()
            .child(
                div()
                    .py(px(4.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(if folder {
                        "Parquet folder"
                    } else {
                        "Parquet file"
                    }),
            )
            .children(rows)
    }

    /// The File notes popover: each set-aside line with its number and role.
    /// For JSON, the fields beside the records, each `key: value` alone.
    /// For Parquet, a section with what the file's footer says.
    fn render_notes(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let position = self.notes_at?;
        let dataset = self.dataset.as_ref()?;
        let parquet = (dataset.kind() == FileKind::Parquet)
            .then(|| self.render_parquet(dataset.is_folder(), cx));
        let notes = dataset.notes();
        let muted = cx.theme().muted_foreground;
        let json = dataset.kind() == FileKind::Json;
        let heading = if json {
            "Fields set aside from the records"
        } else if dataset.delimiter().is_some() {
            "Lines set aside from the table"
        } else {
            "Rows set aside from the table"
        };
        let copy_text = notes
            .iter()
            .map(|n| {
                if json {
                    n.text.clone()
                } else {
                    format!("{}\t{}", n.row, n.text)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let rows = notes.iter().map(|note| {
            let role = match note.role {
                RowRole::Title => "TITLE",
                RowRole::Total => "TOTAL",
                _ => "NOTE",
            };
            h_flex()
                .gap(px(10.))
                .py(px(4.))
                .items_start()
                .when(!json, |this| {
                    this.child(
                        div()
                            .w(px(28.))
                            .flex_shrink_0()
                            .text_right()
                            .font_features(tabular())
                            .text_color(muted)
                            .child(SharedString::from(note.row.to_string())),
                    )
                    .child(
                        div()
                            .w(px(40.))
                            .flex_shrink_0()
                            .pt(px(1.))
                            .text_size(theme::scaled(10., cx))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted.opacity(0.8))
                            .child(role),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(SharedString::from(note.text.clone())),
                )
        });
        Some(
            deferred(
                anchored()
                    .position(point(position.x + px(10.), position.y + px(12.)))
                    .anchor(Anchor::TopRight)
                    .snap_to_window_with_margin(px(8.))
                    .child(
                        v_flex()
                            .id("file-notes-popover")
                            .occlude()
                            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                this.notes_at = None;
                                cx.notify();
                            }))
                            .w(px(440.))
                            .max_h(px(360.))
                            .overflow_y_scroll()
                            .p(px(10.))
                            .popover_style(cx)
                            .text_xs()
                            .text_color(cx.theme().popover_foreground)
                            .child(
                                h_flex()
                                    .pb(px(6.))
                                    .mb(px(2.))
                                    .gap(px(10.))
                                    .items_center()
                                    .border_b_1()
                                    .border_color(cx.theme().border)
                                    .child(
                                        div()
                                            .flex_1()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("File notes"),
                                    )
                                    .when(!notes.is_empty(), |this| {
                                        this.child(div().text_color(muted).child(heading)).child(
                                            div()
                                                .id("copy-notes")
                                                .text_color(theme::palette(cx).accent)
                                                .cursor_pointer()
                                                .hover(|s| s.text_color(cx.theme().foreground))
                                                .child("Copy")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.write_clipboard(copy_text.clone(), cx);
                                                    this.notes_at = None;
                                                    cx.notify();
                                                })),
                                        )
                                    }),
                            )
                            .children(rows)
                            .children(parquet),
                    ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }

    /// The Details popover, if it is open.
    fn render_details(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let position = self.details_at?;
        let conversions = self.dataset.as_ref()?.conversions();
        Some(crate::details::render(
            &conversions,
            &self.choices.types,
            position,
            cx,
        ))
    }

    /// The cell inspector, if it is open: the column, its type and the value
    /// in a scrolling box, near the top of the window. It takes focus as it
    /// opens (see `render`), so Escape closes it.
    fn render_inspector(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let inspector = self.inspector.as_ref()?;
        let muted = cx.theme().muted_foreground;
        let (body, copy) = match &inspector.value {
            None => (div().text_color(muted).child("Reading…"), None),
            Some(Err(err)) => (div().text_color(muted).child(err.clone()), None),
            Some(Ok(Inspected { text: None, .. })) => (
                div().text_color(muted).italic().child("NULL"),
                Some(SharedString::default()),
            ),
            Some(Ok(Inspected {
                text: Some(text),
                shown,
                json,
                cut,
            })) => {
                let body = div()
                    .whitespace_normal()
                    .child(shown.clone())
                    .when(*json, |this| {
                        this.font_family(cx.theme().mono_font_family.clone())
                    })
                    .when(*cut, |this| {
                        this.child(
                            div()
                                .pt(px(6.))
                                .text_color(muted)
                                .child("Showing the first 1 MB. Copy value copies all of it."),
                        )
                    });
                (body, Some(text.clone()))
            }
        };
        let width = (window.viewport_size().width - px(48.)).min(px(640.));
        let position = point(
            window.viewport_size().width / 2.,
            theme::scaled(TOOLBAR_HEIGHT + 24., cx),
        );
        Some(
            deferred(
                anchored()
                    .position(position)
                    .anchor(Anchor::TopCenter)
                    .snap_to_window_with_margin(px(8.))
                    .child(
                        v_flex()
                            .id("cell-inspector")
                            .track_focus(&self.inspector_focus)
                            .occlude()
                            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                                this.close_inspector(window, cx);
                            }))
                            .w(width)
                            .p(px(10.))
                            .gap(px(8.))
                            .popover_style(cx)
                            .text_xs()
                            .text_color(cx.theme().popover_foreground)
                            .child(
                                h_flex()
                                    .pb(px(6.))
                                    .gap(px(10.))
                                    .items_center()
                                    .border_b_1()
                                    .border_color(cx.theme().border)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(SharedString::from(inspector.name.clone())),
                                    )
                                    .child(div().text_color(muted).child(format!(
                                        "{} · row {}",
                                        type_label(&inspector.sql_type),
                                        group_digits(inspector.row + 1)
                                    )))
                                    .children(copy.map(|copy| {
                                        div()
                                            .id("copy-value")
                                            .text_color(theme::palette(cx).accent)
                                            .cursor_pointer()
                                            .hover(|s| s.text_color(cx.theme().foreground))
                                            .child("Copy value")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.write_clipboard(copy.to_string(), cx);
                                            }))
                                    })),
                            )
                            .child(
                                div()
                                    .id("cell-inspector-value")
                                    .max_h(px(420.))
                                    .overflow_y_scroll()
                                    .child(body),
                            ),
                    ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }

    /// Removable chips for the active sort keys, filters and query.
    fn render_chips(&self, cx: &mut Context<Self>) -> Option<Div> {
        if self.spec.sort.is_empty() && self.spec.filters.is_empty() && self.source == Source::File
        {
            return None;
        }
        let palette = theme::palette(cx);
        let chip = |id: ElementId, icon: &'static str, text: String, cx: &mut Context<Self>| {
            h_flex()
                .id(id)
                .h(px(22.))
                .pl(px(7.))
                .pr(px(4.))
                .gap(px(5.))
                .items_center()
                .rounded(px(6.))
                .bg(palette.accent.opacity(0.1))
                .border_1()
                .border_color(palette.accent.opacity(0.3))
                .text_xs()
                .text_color(cx.theme().foreground)
                .child(
                    Icon::empty()
                        .path(icon)
                        .size(px(11.))
                        .text_color(palette.accent),
                )
                .child(
                    div()
                        .max_w(px(260.))
                        .truncate()
                        .child(SharedString::from(text)),
                )
        };
        let remove = |cx: &mut Context<Self>| {
            div()
                .size(px(16.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .hover(|s| {
                    s.bg(palette.accent.opacity(0.2))
                        .text_color(cx.theme().foreground)
                })
                .child(Icon::empty().path("icons/x.svg").size(px(10.)))
        };

        let mut chips: Vec<AnyElement> = Vec::new();
        if self.source == Source::Query {
            chips.push(
                chip(
                    "chip-query".into(),
                    "icons/terminal.svg",
                    "SQL result".into(),
                    cx,
                )
                .child(
                    remove(cx).id("remove-query").on_click(
                        cx.listener(|this, _, _, cx| this.show_file_data(&ShowFileData, cx)),
                    ),
                )
                .into_any_element(),
            );
        }
        for (ix, key) in self.spec.sort.iter().enumerate() {
            let text = format!("{} {}", key.column, if key.descending { "↓" } else { "↑" });
            chips.push(
                chip(
                    ("chip-sort", ix).into(),
                    "icons/arrow-up-down.svg",
                    text,
                    cx,
                )
                .child(
                    remove(cx)
                        .id(("remove-sort", ix))
                        .on_click(cx.listener(move |this, _, _, cx| this.remove_sort(ix, cx))),
                )
                .into_any_element(),
            );
        }
        for (ix, filter) in self.spec.filters.iter().enumerate() {
            let column = self
                .view
                .as_ref()
                .and_then(|f| f.columns.iter().find(|c| c.name == filter.column));
            let text = format!("{} {}", filter.column, describe_filter(&filter.op, column));
            chips.push(
                chip(("chip-filter", ix).into(), "icons/funnel.svg", text, cx)
                    .child(
                        remove(cx).id(("remove-filter", ix)).on_click(
                            cx.listener(move |this, _, _, cx| this.remove_filter(ix, cx)),
                        ),
                    )
                    .into_any_element(),
            );
        }

        Some(
            h_flex()
                .px(px(10.))
                .py(px(6.))
                .gap(px(6.))
                .flex_wrap()
                .items_center()
                .bg(palette.chrome)
                .border_b_1()
                .border_color(cx.theme().border)
                .children(chips)
                .child(
                    div()
                        .id("clear-all")
                        .ml(px(4.))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .cursor_pointer()
                        .hover(|s| s.text_color(cx.theme().foreground))
                        .child("Clear all")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_file_data(&ShowFileData, cx);
                            this.clear_filters(&ClearFilters, window, cx);
                        })),
                ),
        )
    }

    fn render_status(&self, cx: &mut Context<Self>) -> Div {
        let palette = theme::palette(cx);
        let muted = cx.theme().muted_foreground;
        let columns = self.view.as_ref().map_or(0, |f| f.columns.len() as u64);
        let base_rows = match self.source {
            Source::Query => self.query_frame.as_ref().and_then(|f| f.rows),
            Source::File => self.base.as_ref().and_then(|f| f.rows),
        };
        let view_rows = self.view.as_ref().and_then(|f| f.rows);
        let adjusting = self
            .adjusting
            .then(|| self.import.read(cx).status())
            .flatten();

        let rows_text = match (view_rows, base_rows) {
            _ if matches!(self.state, DocState::Opening) => "Opening…".to_string(),
            _ if adjusting.is_some() => adjusting.unwrap_or_default(),
            (Some(v), Some(b)) if v != b => format!(
                "{} of {} rows · {}",
                group_digits(v),
                group_digits(b),
                plural(columns, "column")
            ),
            (Some(v), _) => format!("{} · {}", plural(v, "row"), plural(columns, "column")),
            (None, _) => format!(
                "Previewing the first {} rows · {}",
                group_digits(PREVIEW_ROWS),
                plural(columns, "column")
            ),
        };

        let load: Option<AnyElement> = match self.load {
            Load::Done => None,
            Load::Loading(progress) => Some(self.progress_bar(
                "cancel-load",
                format!("Loading {}", percent(progress as f64)),
                progress,
                |this, window, cx| this.cancel_load(&CancelLoad, window, cx),
                cx,
            )),
            Load::Cancelled => Some(
                h_flex()
                    .gap(px(8.))
                    .text_xs()
                    .text_color(muted)
                    .child("Load cancelled · showing the preview")
                    .child(
                        div()
                            .id("retry-load")
                            .text_color(cx.theme().link)
                            .cursor_pointer()
                            .hover(|s| s.text_color(cx.theme().link_hover))
                            .child("Load anyway")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let part = this.part;
                                this.open_part(part, cx);
                            })),
                    )
                    .into_any_element(),
            ),
        };

        let export = self.exporting.as_ref().map(|export| {
            self.progress_bar(
                "cancel-export",
                format!("Exporting {}", percent(export.progress as f64)),
                export.progress,
                |this, _, cx| this.cancel_export(cx),
                cx,
            )
        });

        let busy = (self.busy != Busy::Idle).then(|| {
            h_flex()
                .gap(px(6.))
                .items_center()
                .text_xs()
                .text_color(muted)
                .child(Spinner::new().xsmall())
                .child(self.busy.label())
        });

        let table = self.table.read(cx);
        let selection = match table.selection() {
            TableSelection::Cell(row, col) => table
                .delegate()
                .data_col(col)
                .and_then(|col| self.column_name(col))
                .map(|name| format!("Row {} · {name}", group_digits(row as u64 + 1))),
            TableSelection::Row(row) => Some(format!("Row {}", group_digits(row as u64 + 1))),
            _ => None,
        };

        h_flex()
            .h(px(26.))
            .px(px(12.))
            .gap(px(16.))
            .flex_shrink_0()
            .items_center()
            .bg(palette.chrome)
            .border_t_1()
            .border_color(cx.theme().border)
            .text_xs()
            .font_features(tabular())
            .text_color(muted)
            .map(|this| {
                if self.goto_open {
                    this.child(
                        h_flex()
                            .gap(px(6.))
                            .items_center()
                            .child("Go to row")
                            .child(div().w(px(120.)).child(Input::new(&self.goto).xsmall())),
                    )
                } else {
                    this.child(
                        div()
                            .id("rows-text")
                            .whitespace_nowrap()
                            .cursor_pointer()
                            .hover(|s| s.text_color(cx.theme().foreground))
                            .child(SharedString::from(rows_text))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.go_to_row(&GoToRow, window, cx)
                            })),
                    )
                }
            })
            .children(load)
            .children(export)
            .child(div().flex_1())
            .children(busy)
            .when_some(selection, |this, text| {
                this.child(div().whitespace_nowrap().child(SharedString::from(text)))
            })
    }

    /// A progress bar, its `label` and a Cancel link that calls `cancel`,
    /// for the status bar.
    fn progress_bar(
        &self,
        id: &'static str,
        label: String,
        progress: f32,
        cancel: fn(&mut Self, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = theme::palette(cx);
        h_flex()
            .gap(px(8.))
            .items_center()
            .child(
                div()
                    .w(px(120.))
                    .h(px(4.))
                    .rounded_full()
                    .bg(palette.chart_track)
                    .child(
                        div()
                            .h_full()
                            .w(relative(progress.clamp(0.02, 1.0)))
                            .rounded_full()
                            .bg(palette.accent),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .font_features(tabular())
                    .text_color(cx.theme().muted_foreground)
                    .min_w(px(84.))
                    .whitespace_nowrap()
                    .child(SharedString::from(label)),
            )
            .child(
                div()
                    .id(id)
                    .text_xs()
                    .text_color(cx.theme().link)
                    .cursor_pointer()
                    .hover(|s| s.text_color(cx.theme().link_hover))
                    .child("Cancel")
                    .on_click(cx.listener(move |this, _, window, cx| cancel(this, window, cx))),
            )
            .into_any_element()
    }

    fn render_failed(&self, message: &str, cx: &mut Context<Self>) -> Div {
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .px(px(40.))
            .child(
                Icon::empty()
                    .path("icons/file-x.svg")
                    .size(px(36.))
                    .text_color(cx.theme().muted_foreground.opacity(0.6)),
            )
            .child(
                div()
                    .text_base()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(SharedString::from(format!("Couldn't open {}", self.name))),
            )
            .child(
                div()
                    .max_w(px(520.))
                    .text_sm()
                    .text_center()
                    .text_color(cx.theme().muted_foreground)
                    // DuckDB follows its reason with pages of reader settings.
                    .child(SharedString::from(
                        message.split("\n\n").next().unwrap_or(message).to_string(),
                    )),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    // A choice made in Adjust import may be why it failed.
                    .when(self.choices.adjusted(), |this| {
                        this.child(
                            Button::new("reset-import")
                                .small()
                                .label("Reset Import")
                                .on_click(cx.listener(|this, _, _, cx| this.reset_import(cx))),
                        )
                    })
                    .child(
                        Button::new("open-another")
                            .small()
                            .label("Open Another File…")
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(crate::Open), cx);
                            }),
                    ),
            )
    }

    fn render_header_menu(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let position = self.header_menu?;
        if let Some(menu) = self.pending_menu.take() {
            self.filter_editor
                .update(cx, |editor, cx| editor.open(menu, window, cx));
        }
        Some(
            deferred(
                anchored()
                    .position(point(position.x + px(10.), position.y + px(12.)))
                    .anchor(Anchor::TopRight)
                    .snap_to_window_with_margin(px(8.))
                    .child(self.filter_editor.clone()),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}

/// Hooks for the screenshot harness (`crate::shots`).
#[cfg(all(test, target_os = "macos"))]
impl Document {
    /// Selects the column called `name`, as clicking one of its cells does.
    pub(crate) fn select_column_named(&mut self, name: &str, cx: &mut Context<Self>) {
        let col = self
            .view
            .as_ref()
            .and_then(|f| f.columns.iter().position(|c| c.name == name))
            .unwrap_or_else(|| panic!("{} has no column named {name:?}", self.name));
        self.select_column(col, cx);
    }

    /// Selects row `row`'s cell in the column called `name`, as a click does.
    pub(crate) fn select_cell_named(
        &mut self,
        row: usize,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let columns = self.view.as_ref().map_or(0, |f| f.columns.len());
        let col = self
            .view
            .as_ref()
            .and_then(|f| f.columns.iter().position(|c| c.name == name))
            .unwrap_or_else(|| panic!("{} has no column named {name:?}", self.name));
        self.table.update(cx, |table, cx| {
            let delegate = table.delegate();
            // The grid has a column per data column, plus the row numbers.
            let grid_col = (0..=columns)
                .find(|&ix| delegate.data_col(ix) == Some(col))
                .expect("the column is in the grid");
            table.set_selected_cell(row, grid_col, cx);
            table.focus_handle(cx).focus(window, cx);
        });
    }

    /// What the document is still waiting for, or `None` once everything it
    /// shows has landed: the file, the full load, the profile, the visible
    /// rows and the stats panel's chart.
    pub(crate) fn pending_work(&self, cx: &App) -> Option<&'static str> {
        match self.state {
            DocState::Opening => return Some("opening the file"),
            DocState::Failed(_) => return None,
            DocState::Ready => {}
        }
        if matches!(self.load, Load::Loading(_)) {
            return Some("loading the whole file");
        }
        if self.exporting.is_some() {
            return Some("exporting");
        }
        if self.inspector.as_ref().is_some_and(|i| i.value.is_none()) {
            return Some("reading the inspected value");
        }
        if self.busy != Busy::Idle {
            return Some(self.busy.label());
        }
        let loaded = self.dataset.as_ref().is_some_and(|d| d.is_loaded());
        if loaded && self.view_key.is_some() && self.current_profile().is_none() {
            return Some("profiling the columns");
        }
        if !self.table.read(cx).delegate().visible_rows_loaded() {
            return Some("fetching the visible rows");
        }
        if self.show_stats && self.stats.read(cx).is_loading() {
            return Some("computing the stats panel");
        }
        if self.show_chart && self.chart.read(cx).is_loading() {
            return Some("drawing the chart");
        }
        if self.adjusting && self.import.read(cx).is_loading() {
            return Some("previewing the import");
        }
        if self.header_menu.is_some() && self.filter_editor.read(cx).is_counting() {
            return Some("counting values that fit");
        }
        None
    }

    /// Opens the column menu of the column called `name`, as its header's
    /// menu button does.
    pub(crate) fn open_menu_named(&mut self, name: &str, cx: &mut Context<Self>) {
        let col = self
            .view
            .as_ref()
            .and_then(|f| f.columns.iter().position(|c| c.name == name))
            .unwrap_or_else(|| panic!("{} has no column named {name:?}", self.name));
        self.open_header_menu(
            col,
            point(px(360.), theme::scaled(TOOLBAR_HEIGHT + 64., cx)),
            cx,
        );
    }

    /// The chart panel, for steps that set its fields as a user would.
    pub(crate) fn chart_panel(&self) -> Entity<ChartPanel> {
        self.chart.clone()
    }

    /// The SQL drawer, for steps that use it as a user would.
    pub(crate) fn sql_panel(&self) -> Entity<SqlPanel> {
        self.sql.clone()
    }

    /// Runs `sql` from the SQL drawer, as Run does.
    pub(crate) fn run_sql(&mut self, sql: &str, cx: &mut Context<Self>) {
        self.run_query(sql.to_string(), cx);
    }

    /// Searches the grid, as typing in the search field does.
    pub(crate) fn search_for(&mut self, text: &str, cx: &mut Context<Self>) {
        self.spec.search = text.to_string();
        self.apply(Busy::Searching, cx);
    }

    /// Changes the filters, as a column menu, a Stats category or a click
    /// on a chart bar does.
    pub(crate) fn filter_by(&mut self, change: FilterChange, cx: &mut Context<Self>) {
        self.add_filter(change, cx);
    }

    /// Pins the column called `name`, as its menu's "Pin column" does.
    pub(crate) fn pin(&mut self, name: &str, cx: &mut Context<Self>) {
        self.pin_column(name, true, cx);
    }

    /// Scrolls the grid to its last column.
    pub(crate) fn scroll_to_last_column(&mut self, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            let last = table.delegate().column_count();
            table.scroll_to_col(last, cx);
        });
    }

    /// The column menu, for steps that use it as a user would.
    pub(crate) fn filter_editor(&self) -> Entity<FilterEditor> {
        self.filter_editor.clone()
    }

    /// Opens the Details popover, as clicking "Details" does, anchored
    /// below the strip's right end.
    pub(crate) fn show_details(&mut self, window: &Window, cx: &mut Context<Self>) {
        let right = window.viewport_size().width - px(12.);
        self.details_at = Some(point(right, theme::scaled(TOOLBAR_HEIGHT + 20., cx)));
        cx.notify();
    }

    /// The Adjust import panel, for steps that edit it as a user would.
    pub(crate) fn import_panel(&self) -> Entity<ImportPanel> {
        self.import.clone()
    }

    /// Opens the File notes popover, as clicking "File notes" does, anchored
    /// below the strip's right end.
    pub(crate) fn show_notes(&mut self, window: &Window, cx: &mut Context<Self>) {
        let right = window.viewport_size().width - px(12.);
        self.notes_at = Some(point(right, theme::scaled(TOOLBAR_HEIGHT + 20., cx)));
        self.read_parquet_details(cx);
        cx.notify();
    }
}

/// What the import strip says: the engine's summary, led by "Adjusted
/// import." when the user changed how the file is read, and followed by the
/// columns whose day/month order or decimal mark is a guess. When the
/// summary has nothing to say but columns still show differently (spaces
/// trimmed, say), it says so, so Details can be reached. `None` hides it.
fn strip_text(summary: Option<&str>, adjusted: bool, conversions: &[Conversion]) -> Option<String> {
    let guessed = |what: Guessed| {
        conversions
            .iter()
            .filter(|c| c.guessed == Some(what))
            .map(|c| c.column.as_str())
            .collect::<Vec<_>>()
    };
    let mut sentences: Vec<String> = Vec::new();
    if adjusted {
        sentences.push("Adjusted import.".into());
    }
    match summary {
        Some(summary) => sentences.push(summary.into()),
        None if !conversions.is_empty() => sentences.push(format!(
            "Tidied the values of {}.",
            plural(conversions.len() as u64, "column")
        )),
        None => {}
    }
    for (what, sentence) in [
        (Guessed::DateOrder, "Month or day first in"),
        (Guessed::DecimalMark, "The decimal mark in"),
    ] {
        let columns = guessed(what);
        if !columns.is_empty() {
            sentences.push(format!("{sentence} {} is a guess.", columns.join(", ")));
        }
    }
    (!sentences.is_empty()).then(|| sentences.join(" "))
}

/// Like [`FilterOp::describe`], with a number column's values shown as
/// it shows them (`format`), or with long decimals trimmed. Other
/// columns' values show as they are.
fn describe_filter(op: &FilterOp, column: Option<&Column>) -> String {
    let format = column.and_then(|c| c.format);
    let numeric = column.is_some_and(|c| c.kind == ColumnKind::Number);
    let show = |v: &str| match formatted(format, v) {
        Some(shown) => shown,
        None if numeric => tidy_number(v),
        None => v.to_string(),
    };
    match op {
        FilterOp::Between(a, b) => format!("{} – {}", show(a), show(b)),
        other => other.describe_with(show),
    }
}

/// `2_400_000_000` → `2.4 GB`.
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 10.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        if let Some(dataset) = &self.dataset {
            dataset.cancel_load();
            dataset.cancel_query();
            dataset.cancel_profile();
            dataset.cancel_distribution();
        }
        if let Some(export) = &self.exporting {
            export.dataset.cancel_export();
        }
    }
}

impl Focusable for Document {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Document {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Errors raised from background work are shown as toasts here, where
        // the window is available.
        if std::mem::take(&mut self.clear_search_input) {
            self.search.update(cx, |s, cx| s.set_value("", window, cx));
        }
        if std::mem::take(&mut self.focus_inspector) && self.inspector.is_some() {
            self.inspector_focus.focus(window, cx);
        }
        for message in std::mem::take(&mut self.pending_errors) {
            window.push_notification(Notification::error(message), cx);
        }

        let body: AnyElement = match self.state.clone() {
            DocState::Failed(message) => self.render_failed(&message, cx).into_any_element(),
            DocState::Opening => v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(Spinner::new().small())
                .child("Opening…")
                .into_any_element(),
            DocState::Ready if self.adjusting => self.import.clone().into_any_element(),
            DocState::Ready => h_flex()
                .flex_1()
                .min_h_0()
                .items_stretch()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .when(self.show_chart, |this| {
                            this.child(
                                div()
                                    .h(relative(CHART_SHARE))
                                    .flex_shrink_0()
                                    .child(self.chart.clone()),
                            )
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .text_size(theme::scaled(13., cx))
                                .child(
                                    DataTable::new(&self.table)
                                        .focus_ring(false)
                                        .bordered(false)
                                        .with_size(Size::Size(theme::scaled(ROW_HEIGHT, cx)))
                                        .header_row_height(theme::scaled(HEADER_HEIGHT, cx)),
                                ),
                        )
                        .when(self.show_sql, |this| {
                            this.child(
                                div()
                                    .h(theme::scaled(SQL_HEIGHT, cx))
                                    .flex_shrink_0()
                                    .child(self.sql.clone()),
                            )
                        }),
                )
                .when(self.show_stats, |this| {
                    this.child(
                        div()
                            .w(theme::scaled(STATS_WIDTH, cx))
                            .flex_shrink_0()
                            .child(self.stats.clone()),
                    )
                })
                .into_any_element(),
        };

        v_flex()
            .id("document")
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::toggle_stats))
            .on_action(cx.listener(Self::toggle_chart))
            .on_action(cx.listener(Self::toggle_sql))
            .on_action(cx.listener(Self::find))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::copy_cell))
            .on_action(cx.listener(Self::copy_row))
            .on_action(cx.listener(Self::export))
            .on_action(cx.listener(Self::export_as))
            .on_action(cx.listener(Self::clear_filters))
            .on_action(cx.listener(Self::cancel_load))
            .on_action(cx.listener(Self::go_to_row))
            .on_action(cx.listener(Self::dismiss))
            .on_action(cx.listener(Self::inspect))
            .on_action(cx.listener(Self::adjust_import))
            .on_action(cx.listener(Self::reload))
            .on_action(
                cx.listener(|this, action: &ShowFileData, _, cx| this.show_file_data(action, cx)),
            )
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_toolbar(window, cx))
            .children(self.render_changed(cx))
            .children(self.render_notice(cx))
            .children(self.render_parts(cx))
            .children(self.render_import_strip(cx))
            .children(self.render_chips(cx))
            .child(body)
            .child(self.render_status(cx))
            .children(self.render_header_menu(window, cx))
            .children(self.render_notes(cx))
            .children(self.render_details(cx))
            .children(self.render_inspector(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use da_core::{
        Column, Conversion, Decimal, Delimiter, Encoding, Filter, FilterOp, Guessed, ImportPlan,
        NumberFormat, ReadAs, Rows, SortKey, SqlOutcome, ViewSpec,
    };

    use super::{
        Choices, Inspected, ProfileKey, Reading, SqlMark, Stamp, capped, describe_filter,
        indent_json, landed_epoch, sql_moves_epoch, strip_text,
    };

    #[test]
    fn the_inspector_indents_json() {
        // What the inspector draws, whether as JSON, and what Copy value copies.
        let inspected = |text: Option<&str>, json: Option<&str>| {
            let value = Inspected::new(da_core::CellValue {
                text: text.map(Into::into),
                json: json.map(Into::into),
            });
            (
                value.shown.to_string(),
                value.json,
                value.text.map(|t| t.to_string()),
            )
        };
        // A struct's JSON from the engine; Copy value copies the engine's text.
        assert_eq!(
            inspected(Some("{'a': 1}"), Some(r#"{"a":1}"#)),
            ("{\n  \"a\": 1\n}".into(), true, Some("{'a': 1}".into()))
        );
        // Text that is a JSON array.
        assert_eq!(
            inspected(Some("[1,2]"), None),
            ("[\n  1,\n  2\n]".into(), true, Some("[1,2]".into()))
        );
        // Plain text, a bare JSON number and text that only looks like JSON stay as they are.
        assert_eq!(
            inspected(Some("hello"), None),
            ("hello".into(), false, Some("hello".into()))
        );
        assert_eq!(
            inspected(Some("42"), Some("42")),
            ("42".into(), false, Some("42".into()))
        );
        assert_eq!(
            inspected(Some("[oops"), None),
            ("[oops".into(), false, Some("[oops".into()))
        );
        assert_eq!(inspected(None, None), (String::new(), false, None));
    }

    #[test]
    fn indenting_json_changes_only_whitespace() {
        // Big numbers aren't rounded and duplicate keys aren't merged.
        let text = r#"{"n": 18446744073709551617, "a": 1, "a": 2.50}"#;
        assert_eq!(
            indent_json(text).as_deref(),
            Some("{\n  \"n\": 18446744073709551617,\n  \"a\": 1,\n  \"a\": 2.50\n}")
        );
        // Brackets, commas, colons and escaped quotes inside strings are left alone.
        let text = r#"["a, [b]: {c}", "say \"hi\", ok\\", true]"#;
        assert_eq!(
            indent_json(text).as_deref(),
            Some("[\n  \"a, [b]: {c}\",\n  \"say \\\"hi\\\", ok\\\\\",\n  true\n]")
        );
        // Nesting indents a level; empty containers stay on one line.
        assert_eq!(
            indent_json(r#"{"a":[1,{}],"b":[ ]}"#).as_deref(),
            Some("{\n  \"a\": [\n    1,\n    {}\n  ],\n  \"b\": []\n}")
        );
        // Unbalanced, mismatched, trailing or non-JSON text isn't JSON.
        for text in [
            "[1, 2",
            "[1}",
            "{\"a\": 1}}",
            "[1] [2]",
            "[\"open]",
            "{'a': 1}",
            "[New York]",
            "plain",
        ] {
            assert_eq!(indent_json(text), None, "{text}");
        }
    }

    #[test]
    fn capped_text_ends_on_a_character() {
        assert_eq!(capped("short", 10), "short");
        assert_eq!(capped("héllo", 2), "h");
        assert_eq!(capped("héllo", 3), "hé");
    }

    #[test]
    fn a_change_on_disk_is_a_new_time_or_size() {
        let at = |secs| Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
        let seen = Stamp {
            modified: at(100),
            len: 10,
        };
        assert_eq!(seen.changed(Some(seen)), None);
        let touched = Stamp {
            modified: at(200),
            ..seen
        };
        assert_eq!(seen.changed(Some(touched)), Some(touched));
        let grown = Stamp { len: 11, ..seen };
        assert_eq!(seen.changed(Some(grown)), Some(grown));
        // Nothing to reload once the file is gone.
        assert_eq!(seen.changed(None), None);
    }

    #[test]
    fn a_profile_is_kept_across_sorts_only() {
        let spec = ViewSpec {
            filters: vec![Filter {
                column: "a".into(),
                op: FilterOp::IsNull,
            }],
            search: "x".into(),
            ..ViewSpec::default()
        };
        let key = ProfileKey::new(1, 0, &spec);
        let sorted = ViewSpec {
            sort: vec![SortKey {
                column: "a".into(),
                descending: true,
            }],
            ..spec.clone()
        };
        assert_eq!(ProfileKey::new(1, 0, &sorted), key);
        let padded = ViewSpec {
            search: " x ".into(),
            ..spec.clone()
        };
        assert_eq!(ProfileKey::new(1, 0, &padded), key);

        assert_ne!(ProfileKey::new(2, 0, &spec), key);
        assert_ne!(ProfileKey::new(1, 1, &spec), key);
        let unfiltered = ViewSpec {
            filters: Vec::new(),
            ..spec.clone()
        };
        assert_ne!(ProfileKey::new(1, 0, &unfiltered), key);
        let searched = ViewSpec {
            search: "xy".into(),
            ..spec
        };
        assert_ne!(ProfileKey::new(1, 0, &searched), key);
    }

    #[test]
    fn only_sql_that_may_have_written_moves_the_epoch() {
        let failed = || Err(anyhow::anyhow!("no such column"));
        assert!(sql_moves_epoch(
            &Ok(SqlOutcome::Done),
            "DELETE FROM _data",
            3,
            3
        ));
        // A typo or a stopped single SELECT changed nothing; nor did a trailing `;`.
        assert!(!sql_moves_epoch(
            &failed(),
            "SELECT nope FROM _data;  ",
            3,
            3
        ));
        // A batch may have run its first statements before the error.
        assert!(sql_moves_epoch(
            &failed(),
            "DELETE FROM _data; SELECT nope",
            3,
            3
        ));
        // A query from a part that is no longer open says nothing about this one.
        assert!(!sql_moves_epoch(
            &Ok(SqlOutcome::Done),
            "DELETE FROM _data",
            2,
            3
        ));
    }

    #[test]
    fn a_view_change_overlapping_sql_gets_a_fresh_key() {
        let idle = SqlMark {
            started: 4,
            running: 0,
            epoch: 2,
        };
        // An ordinary sort or filter, no SQL near it: the cached profile holds.
        assert!(!idle.overlaps(idle));
        // SQL running as the change began, or still running as it lands.
        let running = SqlMark { running: 1, ..idle };
        assert!(running.overlaps(idle));
        assert!(idle.overlaps(running));
        // SQL that started and ended in between, even a plain SELECT.
        assert!(idle.overlaps(SqlMark { started: 5, ..idle }));
        // SQL that moved the epoch in between.
        assert!(idle.overlaps(SqlMark { epoch: 3, ..idle }));

        // The overlapping view's epoch is its own: the next view doesn't share it.
        let mut epoch = 7;
        let overlapping = landed_epoch(&mut epoch, true);
        let next = landed_epoch(&mut epoch, false);
        assert_ne!(overlapping, 7);
        assert_ne!(overlapping, next);
        assert_eq!(landed_epoch(&mut epoch, false), next);
    }

    #[test]
    fn the_strip_says_when_the_import_was_adjusted() {
        assert_eq!(strip_text(None, false, &[]), None);
        assert_eq!(
            strip_text(Some("Table found."), false, &[]).as_deref(),
            Some("Table found.")
        );
        assert_eq!(
            strip_text(Some("5 total rows kept in the data."), true, &[]).as_deref(),
            Some("Adjusted import. 5 total rows kept in the data.")
        );
        assert_eq!(
            strip_text(None, true, &[]).as_deref(),
            Some("Adjusted import.")
        );
    }

    #[test]
    fn the_strip_points_at_details() {
        let conversion = |column: &str, read_as, guessed| Conversion {
            column: column.into(),
            read_as,
            notes: vec!["any wording".into()],
            guessed,
        };
        // Only spaces trimmed: the summary is quiet, but Details has a row.
        let trimmed = [conversion("name", ReadAs::Text, None)];
        assert_eq!(
            strip_text(None, false, &trimmed).as_deref(),
            Some("Tidied the values of 1 column.")
        );
        // What was guessed, whatever the notes say.
        let guessed = [
            conversion("placed", ReadAs::MonthFirstDate, Some(Guessed::DateOrder)),
            conversion("weight", ReadAs::Number, Some(Guessed::DecimalMark)),
        ];
        assert_eq!(
            strip_text(Some("Read 1 text column as dates."), false, &guessed).as_deref(),
            Some(
                "Read 1 text column as dates. Month or day first in placed is a guess. \
                 The decimal mark in weight is a guess."
            )
        );
    }

    #[test]
    fn reopening_keeps_the_choices_that_still_apply() {
        let plan = ImportPlan {
            header: Some(Rows { first: 2, last: 2 }),
            data: Rows { first: 3, last: 9 },
            keep_totals: false,
        };
        let chosen = Choices {
            plan: Some(plan),
            reading: Reading {
                delimiter: Delimiter::Semicolon,
                encoding: Encoding::Windows1252,
                decimal: Decimal::Comma,
            },
            types: [("zip".to_string(), ReadAs::Number)].into(),
        };
        let options = chosen.options(Some(1));
        assert_eq!(options.part, Some(1));
        assert_eq!(options.plan, Some(plan));
        assert_eq!(options.encoding, Encoding::Windows1252);
        assert_eq!(options.values.decimal, Decimal::Comma);
        assert_eq!(options.values.types.get("zip"), Some(&ReadAs::Number));

        // Another tab: the table's own choices go, the file's stay.
        let mut tab = chosen.clone();
        tab.switch_part();
        assert_eq!(tab.plan, None);
        assert!(tab.types.is_empty());
        assert_eq!(tab.reading, chosen.reading);
        assert!(tab.adjusted());

        // A new encoding finds the tables anew.
        let mut redetected = chosen.clone();
        let reading = Reading {
            encoding: Encoding::Utf8,
            ..chosen.reading
        };
        redetected.redetect(reading);
        assert_eq!(redetected.plan, None);
        assert!(redetected.types.is_empty());
        assert_eq!(redetected.reading.decimal, Decimal::Comma);

        // Reset to detected is the default: nothing chosen, nothing adjusted.
        assert!(!Choices::default().adjusted());
        assert_eq!(Choices::default().options(None).values, Default::default());
    }

    #[test]
    fn chips_show_numbers_as_their_column_does() {
        let number = |format| Column {
            format,
            ..Column::new("n", "DOUBLE")
        };
        let percent = number(Some(NumberFormat::Percent { decimals: 1 }));
        let between = FilterOp::Between("0.1".into(), "0.25".into());
        assert_eq!(describe_filter(&between, Some(&percent)), "10.0% – 25.0%");
        assert_eq!(describe_filter(&between, None), "0.1 – 0.25");
        let dollars = number(Some(NumberFormat::Currency {
            symbol: '$',
            decimals: 0,
        }));
        assert_eq!(
            describe_filter(&FilterOp::GreaterThan("1000".into()), Some(&dollars)),
            "> $1,000"
        );
        assert_eq!(
            describe_filter(&FilterOp::Contains("abc".into()), Some(&dollars)),
            "contains “abc”"
        );
        // Long decimals are trimmed on number columns only; text picks stay as written.
        let picks = FilterOp::OneOf(vec!["1.123456789".into(), "007.50".into()]);
        assert_eq!(
            describe_filter(&picks, Some(&number(None))),
            "is 1.1235, 7.5"
        );
        assert_eq!(
            describe_filter(&picks, Some(&Column::new("s", "VARCHAR"))),
            "is 1.123456789, 007.50"
        );
    }
}
