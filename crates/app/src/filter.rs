//! The column menu that drops down from a header: sort shortcuts, "show
//! stats", how to read the column's values, and a filter editor with quick
//! picks for categorical columns.

use std::sync::Arc;

use da_core::{Column, ColumnKind, Dataset, Distribution, Filter, FilterOp, Fit, Frame, ReadAs};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme, Icon, Sizable, ThemeStyled, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::format::{formatted, group_digits, percent, plural};
use crate::theme::kind_icon;

actions!(filter, [ApplyFilter, DismissFilter]);

const CONTEXT: &str = "FilterEditor";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("enter", ApplyFilter, Some(CONTEXT)),
        KeyBinding::new("escape", DismissFilter, Some(CONTEXT)),
    ]);
}

/// A change to the filters in effect, from the column menu, the Stats
/// panel or the chart. Filters AND together; [`FilterChange::apply_to`]
/// is the one rule for how a change joins them.
#[derive(Clone, Debug, PartialEq)]
pub enum FilterChange {
    /// Replaces the column's filter with the same operator, else joins the
    /// others, so `> 10` and `< 20` both hold and `> 15` replaces `> 10`.
    /// `=` and "is one of" count as one operator.
    Set(Filter),
    /// Ticks or unticks a value (`None` is null) in the column's "is one
    /// of" filter. Null can't join a list, so ticking it replaces the
    /// list with "is empty", and ticking a value replaces "is empty".
    /// The column's `=`, "is one of" and "is empty" filters become one,
    /// in the first one's place; its other filters stay as they are.
    Pick {
        column: String,
        /// How the column's values match, as the SQL matches them.
        by: Match,
        value: Option<String>,
    },
}

impl FilterChange {
    pub fn apply_to(self, filters: &mut Vec<Filter>) {
        match self {
            Self::Set(filter) => {
                match filters
                    .iter_mut()
                    .find(|f| f.column == filter.column && same_operator(&f.op, &filter.op))
                {
                    Some(existing) => *existing = filter,
                    None => filters.push(filter),
                }
            }
            Self::Pick { column, by, value } => {
                let picks = |f: &Filter| f.column == column && is_pick(&f.op);
                let at = filters.iter().position(picks);
                let mut null = false;
                let mut values: Vec<String> = Vec::new();
                for v in picked(filters, &column) {
                    match v {
                        None => null = true,
                        Some(v) if !values.iter().any(|w| by.same(w, &v)) => values.push(v),
                        Some(_) => {}
                    }
                }
                let op = match value {
                    // Unticking null keeps any values.
                    None if null => (!values.is_empty()).then_some(FilterOp::OneOf(values)),
                    None => Some(FilterOp::IsNull),
                    Some(value) => {
                        match values.iter().position(|v| by.same(v, &value)) {
                            Some(ix) => {
                                values.remove(ix);
                            }
                            None => values.push(value),
                        }
                        (!values.is_empty()).then_some(FilterOp::OneOf(values))
                    }
                };
                filters.retain(|f| !picks(f));
                if let Some(op) = op {
                    let at = at.unwrap_or(filters.len());
                    filters.insert(at, Filter { column, op });
                }
            }
        }
    }
}

/// Whether two operators fill the same place on a column, so one replaces the other.
fn same_operator(a: &FilterOp, b: &FilterOp) -> bool {
    let picks = |op: &FilterOp| matches!(op, FilterOp::Equals(_) | FilterOp::OneOf(_));
    (picks(a) && picks(b)) || std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// Whether `op` is what picking values makes: `=`, "is one of" or "is empty".
fn is_pick(op: &FilterOp) -> bool {
    matches!(
        op,
        FilterOp::Equals(_) | FilterOp::OneOf(_) | FilterOp::IsNull
    )
}

/// How a column's picked values match, as `=` matches them once cast to
/// the column's type, so ticking `10.0` unticks `= 10`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Match {
    /// By text, as typed. Also ENUM, BLOB, lists and the rest.
    Text,
    /// Integers and decimals: exactly, by value (`10` is `10.0`).
    Exact,
    /// FLOAT and DOUBLE, as floats.
    Float,
    /// Any spelling DuckDB reads as true or false (`TRUE`, `t`, `yes`, `1`).
    Boolean,
}

impl Match {
    pub fn of(column: &Column) -> Self {
        let ty = column.sql_type.to_ascii_uppercase();
        if ty.trim_end().ends_with(']') {
            return Self::Text;
        }
        match ty.split('(').next().unwrap_or("").trim() {
            "TINYINT" | "SMALLINT" | "INTEGER" | "BIGINT" | "HUGEINT" | "UTINYINT"
            | "USMALLINT" | "UINTEGER" | "UBIGINT" | "UHUGEINT" | "DECIMAL" | "NUMERIC" => {
                Self::Exact
            }
            "FLOAT" | "DOUBLE" | "REAL" => Self::Float,
            "BOOLEAN" => Self::Boolean,
            _ => Self::Text,
        }
    }

    /// Whether two values are the same; text that doesn't read as the
    /// column's type matches only itself.
    pub fn same(self, a: &str, b: &str) -> bool {
        a == b
            || match self {
                Self::Text => false,
                Self::Exact => exact_number(a).is_some_and(|a| exact_number(b) == Some(a)),
                Self::Float => matches!(
                    (a.trim().parse::<f64>(), b.trim().parse::<f64>()),
                    (Ok(a), Ok(b)) if a == b
                ),
                Self::Boolean => boolean(a).is_some_and(|a| boolean(b) == Some(a)),
            }
    }
}

/// A plain decimal number in one spelling: no `+`, leading zeros,
/// trailing fractional zeros or bare `.`, and no `-` on zero. `None` for
/// anything else, exponents included.
fn exact_number(text: &str) -> Option<String> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if whole.len() + fraction.len() == 0 || !all_digits(whole) || !all_digits(fraction) {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    let mut number = String::new();
    if negative && !(whole.is_empty() && fraction.is_empty()) {
        number.push('-');
    }
    number.push_str(if whole.is_empty() { "0" } else { whole });
    if !fraction.is_empty() {
        number.push('.');
        number.push_str(fraction);
    }
    Some(number)
}

/// The boolean DuckDB's cast reads from `text`, any case, if any.
fn boolean(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "true" | "t" | "yes" | "y" | "1" => Some(true),
        "false" | "f" | "no" | "n" | "0" => Some(false),
        _ => None,
    }
}

/// Whether two picks (`None` is null) are the same; see [`Match::same`].
pub fn same_pick(by: Match, a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => by.same(a, b),
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// The values picked on `column`, as quick picks and Stats categories tick
/// them: what its `=`, "is one of" and "is empty" filters let through.
pub fn picked(filters: &[Filter], column: &str) -> Vec<Option<String>> {
    let mut picked = Vec::new();
    for filter in filters.iter().filter(|f| f.column == column) {
        match &filter.op {
            FilterOp::Equals(v) => picked.push(Some(v.clone())),
            FilterOp::OneOf(values) => picked.extend(values.iter().cloned().map(Some)),
            FilterOp::IsNull => picked.push(None),
            _ => {}
        }
    }
    picked
}

/// `filters` without the column's picks, so a list of values to pick
/// from shows them all, not just those already picked.
pub fn without_picks(filters: &[Filter], column: &str) -> Vec<Filter> {
    filters
        .iter()
        .filter(|f| f.column != column || !is_pick(&f.op))
        .cloned()
        .collect()
}

#[derive(Clone, Debug)]
pub enum FilterEvent {
    Change(FilterChange),
    /// Removes every filter on the column.
    Clear(String),
    Sort {
        column: String,
        descending: bool,
    },
    ShowStats(usize),
    /// Pins the column to the left edge, or unpins it.
    Pin {
        column: String,
        pinned: bool,
    },
    /// Read the column's values as this type from now on.
    ReadAs {
        column: String,
        read_as: ReadAs,
    },
    Dismiss,
}

/// What the column menu opens on.
pub struct MenuFor {
    pub col_ix: usize,
    pub column: Column,
    /// The filters on the column; the first is the one to edit.
    pub filters: Vec<Filter>,
    /// Whether the column is pinned to the left edge.
    pub pinned: bool,
    /// The column's header sketch, for quick picks.
    pub sketch: Option<Distribution>,
    /// While the column has picks, the rows the other filters and the
    /// search let through: quick picks come from there instead of the
    /// sketch, so values can be added, not just unticked.
    pub facet: Option<(Arc<Dataset>, Frame)>,
    /// The open file and how the column is read now, when the menu may
    /// change that. `None` for SQL results and Parquet files.
    pub read_as: Option<(Arc<Dataset>, ReadAs)>,
}

/// The Read as choices, in menu order.
const READ_AS: [(ReadAs, &str); 6] = [
    (ReadAs::Auto, "Automatic"),
    (ReadAs::Text, "Text"),
    (ReadAs::Number, "Number"),
    (ReadAs::MonthFirstDate, "Date m/d"),
    (ReadAs::DayFirstDate, "Date d/m"),
    (ReadAs::YesNo, "Yes/No"),
];

/// A Read as choice picked but not applied, and what counting its fit says.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Counted {
    Counting,
    Done(Fit),
    Failed,
}

/// The filter value typed `text` stands for: read in the column's display
/// form (`10%` is 0.1 in a percent column), else the text, trimmed when
/// `op` casts it to the column's type. Text keeps its spaces so it matches
/// exactly; picked values never pass through here, so keep theirs too.
fn typed_value(op: Op, column: &Column, text: &str) -> String {
    if let Some(number) = column.format.and_then(|f| f.parse(text)) {
        return number.to_string();
    }
    let casts = column.kind != ColumnKind::Text
        && column.sql_type != "VARIANT"
        && !matches!(op, Op::Contains | Op::NotContains);
    if casts { text.trim() } else { text }.to_string()
}

/// What reading a column as a picked type would do, like `27 of 30 values
/// fit. The other 3 become empty.`
fn fit_line(fit: Fit) -> String {
    let Fit { values, fit } = fit;
    let misfits = values - fit;
    match (values, fit) {
        (0, _) => "The column has no values to read.".into(),
        (_, 0) => format!(
            "None of the {} fit. The column would be empty.",
            plural(values, "value")
        ),
        _ if misfits == 0 => format!("{} of {} fit.", group_digits(fit), plural(values, "value")),
        _ if misfits == 1 => format!(
            "{} of {} fit. The other one becomes empty.",
            group_digits(fit),
            plural(values, "value")
        ),
        _ => format!(
            "{} of {} fit. The other {} become empty.",
            group_digits(fit),
            plural(values, "value"),
            group_digits(misfits)
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Contains,
    NotContains,
    Equals,
    NotEquals,
    GreaterThan,
    LessThan,
    Between,
    IsNull,
    IsNotNull,
}

impl Op {
    fn label(self) -> &'static str {
        match self {
            Op::Contains => "contains",
            Op::NotContains => "doesn't contain",
            Op::Equals => "=",
            Op::NotEquals => "≠",
            Op::GreaterThan => ">",
            Op::LessThan => "<",
            Op::Between => "between",
            Op::IsNull => "is empty",
            Op::IsNotNull => "is not empty",
        }
    }

    fn for_kind(kind: ColumnKind) -> &'static [Op] {
        match kind {
            ColumnKind::Number | ColumnKind::Temporal => &[
                Op::Equals,
                Op::NotEquals,
                Op::GreaterThan,
                Op::LessThan,
                Op::Between,
                Op::IsNull,
                Op::IsNotNull,
            ],
            ColumnKind::Boolean => &[Op::Equals, Op::NotEquals, Op::IsNull, Op::IsNotNull],
            _ => &[
                Op::Contains,
                Op::NotContains,
                Op::Equals,
                Op::NotEquals,
                Op::IsNull,
                Op::IsNotNull,
            ],
        }
    }

    fn needs_value(self) -> bool {
        !matches!(self, Op::IsNull | Op::IsNotNull)
    }

    /// The operator and its two values, unformatted.
    fn from_filter(op: &FilterOp) -> (Op, String, String) {
        match op {
            FilterOp::Contains(v) => (Op::Contains, v.clone(), String::new()),
            FilterOp::NotContains(v) => (Op::NotContains, v.clone(), String::new()),
            FilterOp::Equals(v) => (Op::Equals, v.clone(), String::new()),
            FilterOp::NotEquals(v) => (Op::NotEquals, v.clone(), String::new()),
            FilterOp::GreaterThan(v) => (Op::GreaterThan, v.clone(), String::new()),
            FilterOp::LessThan(v) => (Op::LessThan, v.clone(), String::new()),
            FilterOp::Between(a, b) => (Op::Between, a.clone(), b.clone()),
            FilterOp::OneOf(values) => (
                Op::Equals,
                values.first().cloned().unwrap_or_default(),
                String::new(),
            ),
            FilterOp::IsNull => (Op::IsNull, String::new(), String::new()),
            FilterOp::IsNotNull => (Op::IsNotNull, String::new(), String::new()),
        }
    }

    /// Values come as [`typed_value`] read them.
    fn to_filter(self, a: &str, b: &str) -> Option<FilterOp> {
        Some(match self {
            Op::IsNull => FilterOp::IsNull,
            Op::IsNotNull => FilterOp::IsNotNull,
            _ if a.trim().is_empty() => return None,
            Op::Contains => FilterOp::Contains(a.into()),
            Op::NotContains => FilterOp::NotContains(a.into()),
            Op::Equals => FilterOp::Equals(a.into()),
            Op::NotEquals => FilterOp::NotEquals(a.into()),
            Op::GreaterThan => FilterOp::GreaterThan(a.into()),
            Op::LessThan => FilterOp::LessThan(a.into()),
            Op::Between => {
                if b.trim().is_empty() {
                    return None;
                }
                FilterOp::Between(a.into(), b.into())
            }
        })
    }
}

pub struct FilterEditor {
    focus_handle: FocusHandle,
    column: Option<Column>,
    col_ix: usize,
    op: Op,
    value: Entity<InputState>,
    value2: Entity<InputState>,
    /// Top values of the column (from the header sketch), for one-click filters.
    quick: Vec<(Option<String>, u64)>,
    quick_total: u64,
    /// The filters on the column, kept up to date as values are picked.
    filters: Vec<Filter>,
    pinned: bool,
    /// The existing filter's values as the fields first show them, and the
    /// values they stand for: a number shown as `12.6%` stays exactly what
    /// it was unless the user edits it.
    shown: [(String, String); 2],
    /// The open file and the column's Read as choice, when it can change.
    read_as: Option<(Arc<Dataset>, ReadAs)>,
    /// A Read as choice picked and not yet applied.
    picked: Option<(ReadAs, Counted)>,
    /// Bumped per pick; a count arriving for an older pick is dropped.
    generation: u64,
    /// Reads the quick picks from a facet; replaced, and so dropped, on reopening.
    quick_read: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl FilterEditor {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let value = cx.new(|cx| InputState::new(window, cx).placeholder("Value"));
        let value2 = cx.new(|cx| InputState::new(window, cx).placeholder("and"));
        let subscriptions = vec![
            cx.subscribe(&value, Self::on_input),
            cx.subscribe(&value2, Self::on_input),
        ];
        Self {
            focus_handle: cx.focus_handle(),
            column: None,
            col_ix: 0,
            op: Op::Contains,
            value,
            value2,
            quick: Vec::new(),
            quick_total: 0,
            filters: Vec::new(),
            pinned: false,
            shown: Default::default(),
            read_as: None,
            picked: None,
            generation: 0,
            quick_read: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    fn on_input(&mut self, _: Entity<InputState>, event: &InputEvent, cx: &mut Context<Self>) {
        if let InputEvent::PressEnter { .. } = event {
            self.apply(&ApplyFilter, cx);
        }
    }

    /// Prepares the menu for a column, pre-filling an existing filter in the
    /// column's display form.
    pub fn open(&mut self, menu: MenuFor, window: &mut Window, cx: &mut Context<Self>) {
        let MenuFor {
            col_ix,
            column,
            filters,
            pinned,
            sketch,
            facet,
            read_as,
        } = menu;
        let ops = Op::for_kind(column.kind);
        let (op, a, b) = filters.first().map(|f| Op::from_filter(&f.op)).unwrap_or((
            ops[0],
            String::new(),
            String::new(),
        ));
        self.op = if ops.contains(&op) { op } else { ops[0] };
        self.filters = filters;
        self.pinned = pinned;
        self.shown = [a, b].map(|v| (formatted(column.format, &v).unwrap_or(v.clone()), v));
        for (input, (text, _)) in [&self.value, &self.value2].into_iter().zip(&self.shown) {
            let text = text.clone();
            input.update(cx, |s, cx| s.set_value(text, window, cx));
        }
        // Picked values show without counts until the facet's arrive.
        self.set_quick(sketch.clone().filter(|_| facet.is_none()));
        self.quick_read = match facet {
            Some((dataset, frame)) => {
                let column = column.clone();
                // Taken here, so a read for a menu opened earlier that
                // starts late never interrupts this one.
                let ticket = dataset.top_values_ticket();
                cx.spawn(async move |this, cx| {
                    let top = cx
                        .background_spawn(async move {
                            dataset.top_values_with(ticket, &frame, &column, 3)
                        })
                        .await;
                    // Reopening drops this task, so a result here is the
                    // open menu's. If the read failed or was cancelled,
                    // the sketch's counts beat picked values alone.
                    let _ = this.update(cx, |this, cx| {
                        this.set_quick(top.ok().or(sketch));
                        cx.notify();
                    });
                })
            }
            None => Task::ready(()),
        };
        self.column = Some(column);
        self.col_ix = col_ix;
        self.read_as = read_as;
        self.picked = None;
        self.generation += 1;
        let value = self.value.clone();
        window.defer(cx, move |window, cx| {
            value.update(cx, |s, cx| s.focus(window, cx));
        });
        cx.notify();
    }

    /// Takes the quick picks from a distribution's top values.
    fn set_quick(&mut self, distribution: Option<Distribution>) {
        (self.quick, self.quick_total) = match distribution {
            Some(Distribution::Categories { values, other }) => {
                let total = values.iter().map(|(_, n)| n).sum::<u64>() + other;
                (values, total)
            }
            _ => (Vec::new(), 0),
        };
    }

    /// The filter value a field's text stands for: the existing value while
    /// the text is as first shown, else what [`typed_value`] reads.
    fn value_of(&self, field: usize, text: &str) -> String {
        let (shown, value) = &self.shown[field];
        if text == shown {
            return value.clone();
        }
        match &self.column {
            Some(column) => typed_value(self.op, column, text),
            None => text.to_string(),
        }
    }

    fn apply(&mut self, _: &ApplyFilter, cx: &mut Context<Self>) {
        let Some(column) = &self.column else {
            return;
        };
        let a = self.value_of(0, &self.value.read(cx).value());
        let b = self.value_of(1, &self.value2.read(cx).value());
        if let Some(op) = self.op.to_filter(&a, &b) {
            cx.emit(FilterEvent::Change(FilterChange::Set(Filter {
                column: column.name.clone(),
                op,
            })));
        }
    }

    /// Ticks or unticks a top value. The menu stays open, so several can
    /// be picked in a row.
    fn pick(&mut self, value: Option<String>, cx: &mut Context<Self>) {
        let Some(column) = &self.column else {
            return;
        };
        let change = FilterChange::Pick {
            column: column.name.clone(),
            by: Match::of(column),
            value,
        };
        change.clone().apply_to(&mut self.filters);
        cx.emit(FilterEvent::Change(change));
        cx.notify();
    }

    /// Picks how to read the column and counts in the background how many
    /// of its values that reads. Picking the current choice, or picking
    /// again after a failed count, starts over.
    pub fn pick_read_as(&mut self, read_as: ReadAs, cx: &mut Context<Self>) {
        let (Some((dataset, current)), Some(column)) = (&self.read_as, &self.column) else {
            return;
        };
        self.generation += 1;
        if read_as == *current {
            self.picked = None;
            cx.notify();
            return;
        }
        self.picked = Some((read_as, Counted::Counting));
        let generation = self.generation;
        let (dataset, name) = (dataset.clone(), column.name.clone());
        cx.spawn(async move |this, cx| {
            let fit = cx
                .background_spawn(async move { dataset.fit(&name, read_as) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                // A count can fail if it races the end of a load; picking again retries.
                let counted = fit.map_or(Counted::Failed, Counted::Done);
                this.picked = Some((read_as, counted));
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Applies the picked Read as choice, once its fit is known.
    pub fn apply_read_as(&mut self, cx: &mut Context<Self>) {
        if let (Some(column), Some((read_as, Counted::Done(_)))) = (&self.column, self.picked) {
            cx.emit(FilterEvent::ReadAs {
                column: column.name.clone(),
                read_as,
            });
        }
    }

    /// Types `text` as the filter's value with the operator labelled `op`
    /// and applies it, as a user would. For the screenshot harness.
    #[cfg(all(test, target_os = "macos"))]
    pub fn type_filter(
        &mut self,
        op: &str,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.op = *Op::for_kind(self.column.as_ref().map_or(ColumnKind::Text, |c| c.kind))
            .iter()
            .find(|o| o.label() == op)
            .unwrap_or_else(|| panic!("no operator {op:?}"));
        self.value
            .update(cx, |s, cx| s.set_value(text.to_string(), window, cx));
        self.apply(&ApplyFilter, cx);
    }

    /// Whether a fit is still being counted. For the screenshot harness.
    #[cfg(all(test, target_os = "macos"))]
    pub fn is_counting(&self) -> bool {
        matches!(self.picked, Some((_, Counted::Counting)))
    }

    fn dismiss(&mut self, _: &DismissFilter, cx: &mut Context<Self>) {
        cx.emit(FilterEvent::Dismiss);
    }

    fn row_button(
        &self,
        id: &'static str,
        icon: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        h_flex()
            .id(id)
            .w_full()
            .h(px(26.))
            .px(px(8.))
            .gap(px(8.))
            .rounded(px(5.))
            .items_center()
            .text_sm()
            .cursor_pointer()
            .hover(|s| s.bg(cx.theme().secondary_hover))
            .child(
                Icon::empty()
                    .path(icon)
                    .size(px(13.))
                    .text_color(cx.theme().muted_foreground),
            )
            .child(label)
    }

    /// A small choice button, filled when `selected`, outlined in the
    /// accent when only `marked`.
    fn chip(
        id: impl Into<ElementId>,
        label: &'static str,
        selected: bool,
        marked: bool,
        cx: &App,
    ) -> Stateful<Div> {
        let accent = crate::theme::palette(cx).accent;
        div()
            .id(id)
            .px(px(7.))
            .h(px(22.))
            .flex()
            .items_center()
            .rounded(px(5.))
            .text_xs()
            .cursor_pointer()
            .border_1()
            .border_color(if selected || marked {
                accent
            } else {
                cx.theme().border
            })
            .when(selected, |this| {
                this.bg(accent.opacity(0.12)).text_color(accent)
            })
            .when(!selected, |this| {
                this.hover(|s| s.bg(cx.theme().secondary_hover))
            })
            .child(label)
    }

    /// The Read as choices, and once one is picked, what it would do and
    /// its Apply button. The choice in effect is outlined.
    fn render_read_as(&self, current: ReadAs, cx: &mut Context<Self>) -> Div {
        let muted = cx.theme().muted_foreground;
        let shown = self.picked.map_or(current, |(read_as, _)| read_as);
        let line = self.picked.map(|(_, counted)| match counted {
            Counted::Counting => ("Counting values…".to_string(), false),
            Counted::Done(fit) => (fit_line(fit), true),
            Counted::Failed => (
                "Couldn't count the values. Pick it again to retry.".into(),
                false,
            ),
        });
        v_flex()
            .child(
                h_flex()
                    .px(px(8.))
                    .flex_wrap()
                    .gap(px(4.))
                    .children(READ_AS.iter().map(|&(read_as, label)| {
                        Self::chip(
                            SharedString::from(format!("read-as-{label}")),
                            label,
                            read_as == shown,
                            read_as == current,
                            cx,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.pick_read_as(read_as, cx)))
                    })),
            )
            .when_some(line, |this, (line, ready)| {
                this.child(
                    h_flex()
                        .px(px(8.))
                        .pt(px(8.))
                        .gap(px(8.))
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(muted)
                                .child(SharedString::from(line)),
                        )
                        .when(ready, |this| {
                            this.child(
                                Self::action_button("apply-read-as", "Apply", cx)
                                    .on_click(cx.listener(|this, _, _, cx| this.apply_read_as(cx))),
                            )
                        }),
                )
            })
    }

    /// The menu's primary button.
    fn action_button(id: &'static str, label: &'static str, cx: &App) -> Stateful<Div> {
        div()
            .id(id)
            .flex_shrink_0()
            .px(px(12.))
            .h(px(24.))
            .flex()
            .items_center()
            .rounded(px(5.))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .bg(cx.theme().primary)
            .text_color(cx.theme().primary_foreground)
            .cursor_pointer()
            .hover(|s| s.bg(cx.theme().primary_hover))
            .child(label)
    }
}

impl EventEmitter<FilterEvent> for FilterEditor {}

impl Focusable for FilterEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for FilterEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(column) = self.column.clone() else {
            return div().into_any_element();
        };
        let ops = Op::for_kind(column.kind);
        let current = self.op;
        let col_ix = self.col_ix;
        let name = column.name.clone();
        let muted = cx.theme().muted_foreground;
        let accent = crate::theme::palette(cx).accent;
        let pinned = self.pinned;

        // The top values, then any value picked that isn't among them.
        let quick_total = self.quick_total.max(1) as f64;
        let picked = picked(&self.filters, &name);
        let by = Match::of(&column);
        let mut entries: Vec<(Option<String>, Option<u64>)> = self
            .quick
            .iter()
            .take(3)
            .map(|(value, count)| (value.clone(), Some(*count)))
            .collect();
        for value in &picked {
            if !entries.iter().any(|(v, _)| same_pick(by, v, value)) {
                entries.push((value.clone(), None));
            }
        }
        let quick: Vec<_> = entries
            .into_iter()
            .enumerate()
            .map(|(ix, (value, count))| {
                let share = count.map(|n| percent(n as f64 / quick_total));
                let checked = picked.iter().any(|p| same_pick(by, p, &value));
                let text: SharedString = match &value {
                    Some(v) if v.is_empty() => "(empty text)".into(),
                    Some(v) => formatted(column.format, v)
                        .unwrap_or_else(|| v.chars().take(40).collect())
                        .into(),
                    None => "null".into(),
                };
                h_flex()
                    .id(("quick", ix))
                    .w_full()
                    .h(px(24.))
                    .px(px(8.))
                    .gap(px(6.))
                    .rounded(px(5.))
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(cx.theme().secondary_hover))
                    .child(
                        div()
                            .size(px(12.))
                            .flex_shrink_0()
                            .text_color(accent)
                            .when(checked, |this| {
                                this.child(Icon::empty().path("icons/check.svg").size(px(12.)))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .when(value.is_none(), |this| this.text_color(muted))
                            .child(text),
                    )
                    .when_some(share, |this, share| {
                        this.child(div().text_xs().text_color(muted).child(share))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.pick(value.clone(), cx)))
            })
            .collect();

        let section_label = |text: &'static str| {
            div()
                .px(px(8.))
                .pt(px(8.))
                .pb(px(4.))
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted)
                .child(text)
        };

        v_flex()
            .id("filter-editor")
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, a: &ApplyFilter, _, cx| this.apply(a, cx)))
            .on_action(cx.listener(|this, a: &DismissFilter, _, cx| this.dismiss(a, cx)))
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(FilterEvent::Dismiss)))
            .occlude()
            .w(px(272.))
            // Fits the window, less the margin it's snapped to (see
            // `Document::render_header_menu`), and scrolls when taller.
            .max_h(window.viewport_size().height - px(16.))
            .overflow_y_scroll()
            .p(px(6.))
            .popover_style(cx)
            .text_color(cx.theme().popover_foreground)
            .child(
                h_flex()
                    .px(px(8.))
                    .pt(px(4.))
                    .pb(px(6.))
                    .gap(px(6.))
                    .items_center()
                    .child(
                        Icon::empty()
                            .path(kind_icon(column.kind))
                            .size(px(12.))
                            .text_color(muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(name.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(crate::format::type_label(&column.sql_type)),
                    ),
            )
            .child(
                self.row_button("sort-asc", "icons/arrow-up.svg", "Sort ascending", cx)
                    .on_click(cx.listener({
                        let name = name.clone();
                        move |_, _, _, cx| {
                            cx.emit(FilterEvent::Sort {
                                column: name.clone(),
                                descending: false,
                            })
                        }
                    })),
            )
            .child(
                self.row_button("sort-desc", "icons/arrow-down.svg", "Sort descending", cx)
                    .on_click(cx.listener({
                        let name = name.clone();
                        move |_, _, _, cx| {
                            cx.emit(FilterEvent::Sort {
                                column: name.clone(),
                                descending: true,
                            })
                        }
                    })),
            )
            .child(
                self.row_button("show-stats", "icons/chart-column.svg", "Show stats", cx)
                    .on_click(
                        cx.listener(move |_, _, _, cx| cx.emit(FilterEvent::ShowStats(col_ix))),
                    ),
            )
            .child(
                self.row_button(
                    "pin",
                    if pinned {
                        "icons/pin-off.svg"
                    } else {
                        "icons/pin.svg"
                    },
                    if pinned { "Unpin column" } else { "Pin column" },
                    cx,
                )
                .on_click(cx.listener({
                    let name = name.clone();
                    move |_, _, _, cx| {
                        cx.emit(FilterEvent::Pin {
                            column: name.clone(),
                            pinned: !pinned,
                        })
                    }
                })),
            )
            .when_some(self.read_as.as_ref().map(|(_, r)| *r), |this, current| {
                this.child(section_label("Read as"))
                    .child(self.render_read_as(current, cx))
            })
            .child(section_label("Filter"))
            .child(
                h_flex()
                    .px(px(8.))
                    .flex_wrap()
                    .gap(px(4.))
                    .children(ops.iter().copied().map(|op| {
                        Self::chip(op.label(), op.label(), op == current, false, cx).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.op = op;
                                cx.notify();
                            }),
                        )
                    })),
            )
            .when(current.needs_value(), |this| {
                this.child(
                    h_flex()
                        .px(px(8.))
                        .pt(px(8.))
                        .gap(px(6.))
                        .child(div().flex_1().child(Input::new(&self.value).small()))
                        .when(current == Op::Between, |this| {
                            this.child(div().flex_1().child(Input::new(&self.value2).small()))
                        }),
                )
            })
            .child(
                h_flex()
                    .px(px(8.))
                    .pt(px(8.))
                    .pb(px(4.))
                    .gap(px(6.))
                    .justify_end()
                    .when(!self.filters.is_empty(), |this| {
                        let name = name.clone();
                        this.child(
                            div()
                                .id("clear-filter")
                                .px(px(10.))
                                .h(px(24.))
                                .flex()
                                .items_center()
                                .rounded(px(5.))
                                .text_xs()
                                .text_color(muted)
                                .cursor_pointer()
                                .hover(|s| s.bg(cx.theme().secondary_hover))
                                .child(if self.filters.len() > 1 {
                                    "Clear filters"
                                } else {
                                    "Clear filter"
                                })
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(FilterEvent::Clear(name.clone()))
                                })),
                        )
                    })
                    .child(
                        Self::action_button("apply-filter", "Apply", cx)
                            .on_click(cx.listener(|this, _, _, cx| this.apply(&ApplyFilter, cx))),
                    ),
            )
            .when(!quick.is_empty(), |this| {
                this.child(section_label("Top values")).children(quick)
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use da_core::{Column, Filter, FilterOp, Fit};

    use super::{FilterChange, Match, Op, fit_line, picked, typed_value, without_picks};

    fn filter(column: &str, op: FilterOp) -> Filter {
        Filter {
            column: column.into(),
            op,
        }
    }

    fn set(filters: &mut Vec<Filter>, column: &str, op: FilterOp) {
        FilterChange::Set(filter(column, op)).apply_to(filters);
    }

    /// Picks `value` on a text column.
    fn pick(filters: &mut Vec<Filter>, column: &str, value: Option<&str>) {
        pick_in(filters, Match::Text, column, value);
    }

    fn pick_in(filters: &mut Vec<Filter>, by: Match, column: &str, value: Option<&str>) {
        FilterChange::Pick {
            column: column.into(),
            by,
            value: value.map(str::to_string),
        }
        .apply_to(filters);
    }

    fn one_of(values: &[&str]) -> FilterOp {
        FilterOp::OneOf(values.iter().map(|v| v.to_string()).collect())
    }

    #[test]
    fn a_new_operator_joins_and_the_same_one_replaces() {
        let mut filters = Vec::new();
        set(&mut filters, "n", FilterOp::GreaterThan("10".into()));
        set(&mut filters, "n", FilterOp::LessThan("20".into()));
        set(&mut filters, "s", FilterOp::Contains("a".into()));
        assert_eq!(
            filters,
            [
                filter("n", FilterOp::GreaterThan("10".into())),
                filter("n", FilterOp::LessThan("20".into())),
                filter("s", FilterOp::Contains("a".into())),
            ]
        );
        // Replaced in place, so its chip keeps its spot.
        set(&mut filters, "n", FilterOp::GreaterThan("15".into()));
        assert_eq!(filters[0], filter("n", FilterOp::GreaterThan("15".into())));
        assert_eq!(filters.len(), 3);
        // `=` takes the place of a list of picked values.
        set(&mut filters, "s", one_of(&["x", "y"]));
        set(&mut filters, "s", FilterOp::Equals("z".into()));
        assert_eq!(filters[3], filter("s", FilterOp::Equals("z".into())));
        assert_eq!(filters.len(), 4);
    }

    #[test]
    fn picks_toggle_values_in_one_list() {
        let mut filters = vec![filter("n", FilterOp::GreaterThan("1".into()))];
        pick(&mut filters, "s", Some("a"));
        assert_eq!(filters[1], filter("s", one_of(&["a"])));
        pick(&mut filters, "s", Some("b"));
        assert_eq!(filters[1], filter("s", one_of(&["a", "b"])));
        assert_eq!(picked(&filters, "s"), [Some("a".into()), Some("b".into())]);
        // Picking again unticks; the last one unticked drops the filter.
        pick(&mut filters, "s", Some("a"));
        assert_eq!(filters[1], filter("s", one_of(&["b"])));
        pick(&mut filters, "s", Some("b"));
        assert_eq!(filters, [filter("n", FilterOp::GreaterThan("1".into()))]);
        // Other filters on the column are left alone.
        set(&mut filters, "s", FilterOp::Contains("x".into()));
        pick(&mut filters, "s", Some("xa"));
        assert_eq!(filters.len(), 3);
        assert_eq!(
            without_picks(&filters, "s"),
            [
                filter("n", FilterOp::GreaterThan("1".into())),
                filter("s", FilterOp::Contains("x".into())),
            ]
        );
    }

    #[test]
    fn equals_becomes_a_list_and_null_stands_alone() {
        let mut filters = vec![filter("s", FilterOp::Equals("a".into()))];
        pick(&mut filters, "s", Some("b"));
        assert_eq!(filters, [filter("s", one_of(&["a", "b"]))]);
        // Null replaces the list, and a value replaces null.
        pick(&mut filters, "s", None);
        assert_eq!(filters, [filter("s", FilterOp::IsNull)]);
        assert_eq!(picked(&filters, "s"), [None]);
        pick(&mut filters, "s", Some("c"));
        assert_eq!(filters, [filter("s", one_of(&["c"]))]);
        // Null picked twice is unpicked.
        pick(&mut filters, "s", None);
        pick(&mut filters, "s", None);
        assert!(filters.is_empty());
        // `= a` picked again is unpicked.
        let mut filters = vec![filter("s", FilterOp::Equals("a".into()))];
        pick(&mut filters, "s", Some("a"));
        assert!(filters.is_empty());
    }

    #[test]
    fn numbers_pick_by_value() {
        let number =
            |filters: &mut Vec<Filter>, value| pick_in(filters, Match::Exact, "n", Some(value));
        // `= 10`, then `20.0` picked, keeps both.
        let mut filters = vec![filter("n", FilterOp::Equals("10".into()))];
        number(&mut filters, "20.0");
        assert_eq!(filters, [filter("n", one_of(&["10", "20.0"]))]);
        // `10.0` unticks `= 10`.
        let mut filters = vec![filter("n", FilterOp::Equals("10".into()))];
        number(&mut filters, "10.0");
        assert!(filters.is_empty());
        // Text stays text: `10.0` isn't `10`.
        let mut filters = vec![filter("s", FilterOp::Equals("10".into()))];
        pick(&mut filters, "s", Some("10.0"));
        assert_eq!(filters, [filter("s", one_of(&["10", "10.0"]))]);
    }

    /// Integers and decimals match exactly, past what an f64 holds; only
    /// FLOAT and DOUBLE columns match as floats.
    #[test]
    fn exact_numbers_match_exactly() {
        let by = |ty| Match::of(&Column::new("n", ty));
        assert_eq!(by("BIGINT"), Match::Exact);
        assert_eq!(by("DECIMAL(38,2)"), Match::Exact);
        assert_eq!(by("DOUBLE"), Match::Float);
        assert_eq!(by("DECIMAL(6,2)[]"), Match::Text);
        let exact = Match::Exact;
        assert!(!exact.same("9007199254740992", "9007199254740993"));
        assert!(!exact.same("0.30000000000000001", "0.3"));
        assert!(exact.same("-010.50", "-10.5"));
        assert!(exact.same("10.", "+10"));
        assert!(exact.same("-0.0", "0"));
        assert!(!exact.same("-1", "1"));
        assert!(!exact.same("1e3", "1000"));
        // A float column can't tell those apart, as DuckDB can't.
        assert!(Match::Float.same("9007199254740992", "9007199254740993"));
        let mut filters = vec![filter("n", FilterOp::Equals("9007199254740992".into()))];
        pick_in(&mut filters, exact, "n", Some("9007199254740993"));
        assert_eq!(
            filters,
            [filter(
                "n",
                one_of(&["9007199254740992", "9007199254740993"])
            )]
        );
    }

    /// Booleans match in any spelling DuckDB reads, so `= TRUE` ticks `true`.
    #[test]
    fn booleans_match_any_spelling() {
        let by = Match::of(&Column::new("b", "BOOLEAN"));
        assert_eq!(by, Match::Boolean);
        for spelling in ["TRUE", "True", "t", "Y", "yes", "1"] {
            assert!(by.same(spelling, "true"), "{spelling}");
            assert!(!by.same(spelling, "false"), "{spelling}");
        }
        assert!(by.same("NO", "false"));
        assert!(!by.same("maybe", "true"));
        let mut filters = vec![filter("b", FilterOp::Equals("TRUE".into()))];
        pick_in(&mut filters, by, "b", Some("true"));
        assert!(filters.is_empty());
    }

    /// The editor trims what's typed where it casts; text keeps its spaces.
    #[test]
    fn typed_values_trim_where_they_cast() {
        let number = Column::new("n", "BIGINT");
        let text = Column::new("s", "VARCHAR");
        assert_eq!(typed_value(Op::Equals, &number, " 10 "), "10");
        assert_eq!(typed_value(Op::Equals, &text, " a "), " a ");
        assert_eq!(typed_value(Op::Contains, &number, " 1"), " 1");
    }

    #[test]
    fn picks_merge_into_one_filter_in_place() {
        let mut filters = Vec::new();
        set(&mut filters, "s", FilterOp::Contains("a".into()));
        set(&mut filters, "s", FilterOp::Equals("East".into()));
        set(&mut filters, "n", FilterOp::GreaterThan("1".into()));
        set(&mut filters, "s", FilterOp::IsNull);
        assert_eq!(picked(&filters, "s"), [Some("East".into()), None]);
        // `= East` and "is empty" become one list with West, where `= East` was.
        pick(&mut filters, "s", Some("West"));
        assert_eq!(
            filters,
            [
                filter("s", FilterOp::Contains("a".into())),
                filter("s", one_of(&["East", "West"])),
                filter("n", FilterOp::GreaterThan("1".into())),
            ]
        );
        // Unticking null beside a value keeps the value.
        let mut filters = vec![
            filter("s", FilterOp::Equals("East".into())),
            filter("s", FilterOp::IsNull),
        ];
        pick(&mut filters, "s", None);
        assert_eq!(filters, [filter("s", one_of(&["East"]))]);
    }

    /// Lists of numbers and times keep the range filters, which DuckDB
    /// applies to them element by element (`> [1.00]`).
    #[test]
    fn lists_offer_range_filters() {
        for ty in [
            "DECIMAL(6,2)[]",
            "TIMESTAMP[]",
            "TIMESTAMP WITH TIME ZONE[]",
        ] {
            let ops = Op::for_kind(Column::new("v", ty).kind);
            for op in [Op::GreaterThan, Op::LessThan, Op::Between] {
                assert!(ops.contains(&op), "{ty} offers {op:?}");
            }
        }
    }

    #[test]
    fn says_how_many_values_fit() {
        let line = |values, fit| fit_line(Fit { values, fit });
        assert_eq!(line(30, 30), "30 of 30 values fit.");
        assert_eq!(
            line(30, 27),
            "27 of 30 values fit. The other 3 become empty."
        );
        assert_eq!(
            line(30, 29),
            "29 of 30 values fit. The other one becomes empty."
        );
        assert_eq!(line(1, 1), "1 of 1 value fit.");
        assert_eq!(
            line(2400, 0),
            "None of the 2,400 values fit. The column would be empty."
        );
        assert_eq!(line(0, 0), "The column has no values to read.");
    }
}
