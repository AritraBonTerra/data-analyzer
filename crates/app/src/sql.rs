//! The SQL drawer: a small highlighted editor, Run/Cancel, History, and
//! the error from the last query. Results show in the document's grid.

use std::time::Duration;

use gpui_kit::component::input::{Editor, EditorState, InputEvent};
use gpui_kit::component::{ActiveTheme, Icon, ThemeStyled, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::history::HistoryStore;
use crate::theme::{self, tabular};

actions!(sql, [RunQuery, CancelQuery]);

/// The SQL editor's key context. Run and Cancel are bound in `keymap`.
pub const CONTEXT: &str = "SqlPanel";

#[derive(Clone, Debug)]
pub enum SqlEvent {
    Run(String),
    Cancel,
    /// Leave the query result and show the file's rows again.
    ShowFile,
    /// Reopen the file, after its table became unreadable.
    Reopen,
}

/// What the panel knows about the last run, for the status line.
#[derive(Clone, Debug, Default)]
pub enum QueryStatus {
    #[default]
    Idle,
    Running,
    Rows {
        rows: u64,
        elapsed: Duration,
    },
    Done {
        elapsed: Duration,
    },
    Error(String),
}

pub struct SqlPanel {
    focus_handle: FocusHandle,
    editor: Entity<EditorState>,
    status: QueryStatus,
    /// Whether the History popover is open.
    history_open: bool,
    /// Whether `data` can't be read, so the drawer offers to reopen the file.
    data_dropped: bool,
    _subscriptions: Vec<Subscription>,
}

impl SqlPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("sql")
                .line_number(false)
                .placeholder("SELECT * FROM data LIMIT 100")
        });
        let subscriptions =
            vec![
                cx.subscribe_in(&editor, window, |_, _, event: &InputEvent, window, cx| {
                    // The editor's own ⌘Enter binding sits deeper than any command's
                    // and takes the key first, so pass it on to whichever command has
                    // ⌘Enter now (Run Query unless it was changed). Other shortcuts
                    // reach their commands directly.
                    if let InputEvent::PressEnter {
                        secondary: true, ..
                    } = event
                        && let Some(command) = crate::keymap::owner("secondary-enter", cx)
                    {
                        window.dispatch_action(command.action(), cx);
                    }
                }),
            ];
        Self {
            focus_handle: cx.focus_handle(),
            editor,
            status: QueryStatus::Idle,
            history_open: false,
            data_dropped: false,
            _subscriptions: subscriptions,
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| e.focus(window, cx));
    }

    /// Puts `sql` in the editor without running it, as Show SQL does.
    pub fn set_query(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |e, cx| e.set_value(sql, window, cx));
    }

    pub fn set_status(&mut self, status: QueryStatus, cx: &mut Context<Self>) {
        self.status = status;
        cx.notify();
    }

    /// Shows or hides the notice that the file's table can't be read.
    pub fn set_data_dropped(&mut self, dropped: bool, cx: &mut Context<Self>) {
        self.data_dropped = dropped;
        cx.notify();
    }

    /// Opens or closes the History popover, as clicking History does.
    pub(crate) fn toggle_history(&mut self, cx: &mut Context<Self>) {
        self.history_open = !self.history_open;
        cx.notify();
    }

    pub fn is_running(&self) -> bool {
        matches!(self.status, QueryStatus::Running)
    }

    fn run(&mut self, _: &RunQuery, cx: &mut Context<Self>) {
        let sql = self.editor.read(cx).value().to_string();
        cx.emit(SqlEvent::Run(sql));
    }

    fn cancel(&mut self, _: &CancelQuery, cx: &mut Context<Self>) {
        cx.emit(SqlEvent::Cancel);
    }

    /// The History popover: past queries, newest first. Clicking one puts
    /// it in the editor, ready to edit or run.
    fn render_history(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.history_open {
            return None;
        }
        let queries = cx
            .try_global::<HistoryStore>()
            .map(|store| store.history.queries.clone())
            .unwrap_or_default();
        let muted = cx.theme().muted_foreground;
        let items = queries.into_iter().enumerate().map(|(ix, sql)| {
            let line = sql.split_whitespace().collect::<Vec<_>>().join(" ");
            div()
                .id(("sql-history-item", ix))
                .px(px(8.))
                .py(px(5.))
                .rounded(px(4.))
                .cursor_pointer()
                .hover(|s| s.bg(cx.theme().secondary_hover))
                .font_family(cx.theme().mono_font_family.clone())
                .truncate()
                .child(SharedString::from(line))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.history_open = false;
                    this.set_query(sql.clone(), window, cx);
                    this.focus(window, cx);
                }))
        });
        Some(
            deferred(
                // Just below the History button, kept inside the window.
                anchored()
                    .position_mode(AnchoredPositionMode::Local)
                    .position(point(px(0.), px(28.)))
                    .snap_to_window_with_margin(px(8.))
                    .child(
                        v_flex()
                            .id("sql-history")
                            .occlude()
                            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                this.history_open = false;
                                cx.notify();
                            }))
                            .w(px(440.))
                            .max_h(px(320.))
                            .overflow_y_scroll()
                            .p(px(6.))
                            .popover_style(cx)
                            .text_xs()
                            .text_color(cx.theme().popover_foreground)
                            .child(
                                div()
                                    .px(px(8.))
                                    .pt(px(2.))
                                    .pb(px(6.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("History"),
                            )
                            .map(|this| {
                                let mut items = items.peekable();
                                if items.peek().is_none() {
                                    this.child(
                                        div()
                                            .px(px(8.))
                                            .pb(px(4.))
                                            .text_color(muted)
                                            .child("Queries you run show here."),
                                    )
                                } else {
                                    this.children(items)
                                }
                            }),
                    ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }

    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        primary: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        h_flex()
            .id(id)
            .h(px(24.))
            .px(px(10.))
            .gap(px(5.))
            .items_center()
            .rounded(px(5.))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .map(|this| {
                if primary {
                    this.bg(cx.theme().primary)
                        .text_color(cx.theme().primary_foreground)
                        .hover(|s| s.bg(cx.theme().primary_hover))
                } else {
                    this.border_1()
                        .border_color(cx.theme().border)
                        .text_color(cx.theme().foreground)
                        .hover(|s| s.bg(cx.theme().secondary_hover))
                }
            })
            .child(label)
    }
}

/// How long a query took: `0.42 s`, `12.3 s`, `2 min 5 s`.
fn elapsed_text(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs_f64();
    if seconds < 10.0 {
        format!("{seconds:.2} s")
    } else if seconds < 60.0 {
        format!("{seconds:.1} s")
    } else {
        let whole = elapsed.as_secs();
        format!("{} min {} s", whole / 60, whole % 60)
    }
}

/// Drops DuckDB's trailing "Error code" line, which says nothing to a user.
fn tidy_error(message: &str) -> String {
    message
        .lines()
        .filter(|line| !line.trim_start().starts_with("Error code"))
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_string()
}

impl EventEmitter<SqlEvent> for SqlPanel {}

impl Focusable for SqlPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SqlPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = theme::palette(cx);
        let muted = cx.theme().muted_foreground;
        let running = self.is_running();
        let status: Option<AnyElement> = match &self.status {
            QueryStatus::Idle => None,
            QueryStatus::Running => Some(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Running…")
                    .into_any_element(),
            ),
            QueryStatus::Rows { rows, elapsed } => Some(
                h_flex()
                    .gap(px(8.))
                    .text_xs()
                    .font_features(tabular())
                    .text_color(muted)
                    .child(SharedString::from(format!(
                        "{} · {}",
                        crate::format::plural(*rows, "row"),
                        elapsed_text(*elapsed)
                    )))
                    .child(
                        div()
                            .id("show-file")
                            .text_color(cx.theme().link)
                            .cursor_pointer()
                            .hover(|s| s.text_color(cx.theme().link_hover))
                            .child("Back to file")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(SqlEvent::ShowFile))),
                    )
                    .into_any_element(),
            ),
            QueryStatus::Done { elapsed } => Some(
                div()
                    .text_xs()
                    .font_features(tabular())
                    .text_color(muted)
                    .child(SharedString::from(format!(
                        "Statement ran in {}. It returned no rows.",
                        elapsed_text(*elapsed)
                    )))
                    .into_any_element(),
            ),
            QueryStatus::Error(_) => None,
        };
        let error = match &self.status {
            QueryStatus::Error(message) => Some(tidy_error(message)),
            _ => None,
        };
        let history_open = self.history_open;
        let history = self.render_history(cx);

        v_flex()
            .id("sql-panel")
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, a: &RunQuery, _, cx| this.run(a, cx)))
            .on_action(cx.listener(|this, a: &CancelQuery, _, cx| this.cancel(a, cx)))
            .size_full()
            .bg(cx.theme().background)
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .h(px(34.))
                    .px(px(12.))
                    .flex_shrink_0()
                    .items_center()
                    .justify_between()
                    .bg(palette.chrome)
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(muted)
                                    .child("SQL"),
                            )
                            .child(
                                h_flex()
                                    .gap(px(4.))
                                    .text_xs()
                                    .text_color(muted)
                                    .child("The file is the table")
                                    .child(
                                        div()
                                            .px(px(5.))
                                            .rounded(px(4.))
                                            .bg(cx.theme().secondary)
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_color(cx.theme().foreground)
                                            .child("data"),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap(px(10.))
                            .items_center()
                            .children(status)
                            .when(running, |this| {
                                this.child(
                                    self.button("cancel-query", "Cancel", false, cx).on_click(
                                        cx.listener(|this, _, _, cx| this.cancel(&CancelQuery, cx)),
                                    ),
                                )
                            })
                            .child(
                                div()
                                    .relative()
                                    .child(
                                        self.button("sql-history-button", "History", false, cx)
                                            // On press, like the press outside that closes the
                                            // popover: a press that finds it just closed by
                                            // that leaves it closed rather than reopening it.
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    if this.history_open == history_open {
                                                        this.toggle_history(cx);
                                                    }
                                                }),
                                            ),
                                    )
                                    .children(history),
                            )
                            .child(
                                self.button("run-query", "Run", true, cx)
                                    .children(theme::shortcut_hint("run_query", cx).map(|hint| {
                                        hint.text_color(cx.theme().primary_foreground.opacity(0.7))
                                    }))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.run(&RunQuery, cx)),
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .text_size(theme::scaled(13., cx))
                    .child(Editor::new(&self.editor).appearance(false).h_full()),
            )
            .when(self.data_dropped, |this| {
                let warning = theme::palette(cx).warning;
                this.child(
                    h_flex()
                        .id("sql-data-dropped")
                        .flex_shrink_0()
                        .px(px(12.))
                        .py(px(6.))
                        .gap(px(8.))
                        .items_center()
                        .border_t_1()
                        .border_color(warning.opacity(0.25))
                        .bg(warning.opacity(0.1))
                        .text_xs()
                        .text_color(cx.theme().foreground)
                        .child(
                            Icon::empty()
                                .path("icons/info.svg")
                                .size(px(13.))
                                .text_color(warning),
                        )
                        .child(div().flex_1().child(
                            "The app can't read the file's table any more. Reopening the \
                             file brings it back and starts a fresh SQL session, so tables \
                             you made are discarded.",
                        ))
                        .child(
                            self.button("sql-reopen", "Reopen", false, cx)
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(SqlEvent::Reopen))),
                        ),
                )
            })
            .when_some(error, |this, message| {
                this.child(
                    h_flex()
                        .id("sql-error")
                        .flex_shrink_0()
                        .max_h(px(110.))
                        .overflow_y_scroll()
                        .px(px(12.))
                        .py(px(8.))
                        .gap(px(8.))
                        .items_start()
                        .border_t_1()
                        .border_color(cx.theme().danger.opacity(0.3))
                        .bg(cx.theme().danger.opacity(0.06))
                        .child(
                            Icon::empty()
                                .path("icons/circle-alert.svg")
                                .size(px(14.))
                                .text_color(cx.theme().danger)
                                .mt(px(1.)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(cx.theme().danger)
                                .child(SharedString::from(message)),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn elapsed_reads_at_a_glance() {
        use std::time::Duration;

        use super::elapsed_text;

        assert_eq!(elapsed_text(Duration::from_millis(420)), "0.42 s");
        assert_eq!(elapsed_text(Duration::from_millis(12_340)), "12.3 s");
        assert_eq!(elapsed_text(Duration::from_secs(125)), "2 min 5 s");
    }

    /// ⌘Enter typed in the editor, which the editor's own binding takes
    /// first, goes to whichever command has ⌘Enter: Run Query by default,
    /// Cancel Query once it's given ⌘Enter, and nothing once no command has it.
    #[cfg(target_os = "macos")]
    #[test]
    fn cmd_enter_in_the_editor_follows_the_keymap() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::Arc;

        use gpui_kit::{
            AppContext, Keystroke, OperatingSystem, TestAppContext, TestDispatcher,
            VisualTestContext,
        };

        use super::{SqlEvent, SqlPanel};
        use crate::keymap;

        let dir = std::env::temp_dir().join(format!("da-sql-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cx = TestAppContext::build_with_text_system(
            TestDispatcher::new(0),
            None,
            Arc::new(gpui_apple::AppleTextSystem::new()),
        );
        let app_cx = cx.clone();
        let events = Rc::new(RefCell::new(Vec::new()));
        let (window, panel) = app_cx.update(|cx| {
            gpui_kit::init(cx);
            crate::settings::init(dir.join("settings.json"), cx);
            // Changing a shortcut rebuilds the menus, which read these.
            cx.set_global(crate::Windows::default());
            cx.set_global(crate::recent::RecentStore::load(dir.join("recent.json")));
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| SqlPanel::new(window, cx))
            })
            .unwrap()
        });
        let seen = events.clone();
        app_cx.update(|cx| {
            cx.subscribe(&panel, move |_, event: &SqlEvent, _| {
                seen.borrow_mut().push(match event {
                    SqlEvent::Run(_) => "run",
                    SqlEvent::Cancel => "cancel",
                    SqlEvent::ShowFile => "show file",
                    SqlEvent::Reopen => "reopen",
                })
            })
            .detach()
        });
        let mut cx = VisualTestContext::from_window(window, &cx);
        cx.update(|window, cx| panel.update(cx, |panel, cx| panel.focus(window, cx)));
        cx.run_until_parked();

        cx.simulate_keystrokes("cmd-enter");
        assert_eq!(*events.borrow(), ["run"]);

        let cmd_enter = Keystroke::parse_with_os("cmd-enter", OperatingSystem::Mac).unwrap();
        cx.update(|_, cx| keymap::assign("cancel_query", Some(&cmd_enter), cx));
        cx.simulate_keystrokes("cmd-enter");
        assert_eq!(*events.borrow(), ["run", "cancel"]);

        cx.update(|_, cx| keymap::assign("cancel_query", None, cx));
        cx.simulate_keystrokes("cmd-enter");
        assert_eq!(*events.borrow(), ["run", "cancel"]);

        let _ = std::fs::remove_dir_all(dir);
        // Dropping the app deadlocks in gpui-base's text-layout cleanup (see
        // `settings_window`'s keyboard test), so it's leaked.
        std::mem::forget(cx);
        std::mem::forget(app_cx);
    }
}
