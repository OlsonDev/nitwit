//! The Logs tab: the daemon's structured log (see `nitwit_common::log`) as a
//! filterable feed of parsed events.
//!
//! The feed merges two sources: the rare events in `events.jsonl` (setting
//! changes, daemon and capture state, errors) and, when the Brightness chip is
//! on, a line derived from the readings each time the applied brightness
//! moves by a couple of percentage points. The readings themselves are in
//! the History tab (`history_view`). Everything is read incrementally from
//! disk, only while the tab is open.

use std::rc::Rc;

use gpui_kit::component::switch::Switch;
use gpui_kit::component::ActiveTheme;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use nitwit_common::log::{self, BrightnessTail, Category, Entry, EventTail, Level, Sample};

use crate::settings_view::SettingsView;

/// The most entries / readings kept in memory (the newest win).
const MAX_ENTRIES: usize = 5_000;
const MAX_SAMPLES: usize = 20_000;
/// How far back the first load of readings reaches.
const HISTORY_MS: i64 = 24 * 3_600_000;

/// Percentage points the applied brightness must move to earn a feed line.
const BRIGHTNESS_STEP: i32 = 2;

pub(crate) const ROW_HEIGHT: Pixels = px(28.0);
/// Fixed so toggling a chip never reflows the row; sized for the longest
/// label, "Brightness".
const CHIP_WIDTH: Pixels = px(96.0);
pub(crate) const TIME_WIDTH: Pixels = px(176.0);

#[derive(Clone, Copy)]
pub struct Filters {
    pub brightness: bool,
    pub settings: bool,
    pub app_state: bool,
    pub verbose: bool,
    pub errors_only: bool,
}

impl Filters {
    fn shows(&self, category: Category) -> bool {
        match category {
            Category::Brightness => self.brightness,
            Category::Settings => self.settings,
            Category::AppState => self.app_state,
            Category::Verbose => self.verbose,
        }
    }

    fn toggle(&mut self, category: Category) {
        let flag = match category {
            Category::Brightness => &mut self.brightness,
            Category::Settings => &mut self.settings,
            Category::AppState => &mut self.app_state,
            Category::Verbose => &mut self.verbose,
        };
        *flag = !*flag;
    }
}

/// One line of the feed.
struct FeedRow {
    t: i64,
    category: Category,
    error: bool,
    text: String,
}

pub struct LogsState {
    events: Option<EventTail>,
    brightness: Option<BrightnessTail>,
    /// Oldest first.
    entries: Vec<Entry>,
    samples: Vec<Sample>,
    pub filters: Filters,
    /// Newest first, filtered; rebuilt when data or filters change.
    feed: Rc<Vec<FeedRow>>,
    dirty: bool,
    loaded: bool,
    feed_scroll: UniformListScrollHandle,
}

impl LogsState {
    pub fn new() -> Self {
        let dir = log::log_dir();
        Self {
            events: dir.clone().map(EventTail::new),
            brightness: dir.map(BrightnessTail::new),
            entries: Vec::new(),
            samples: Vec::new(),
            filters: Filters {
                // The two noisiest categories start hidden.
                brightness: false,
                settings: true,
                app_state: true,
                verbose: false,
                errors_only: false,
            },
            feed: Rc::new(Vec::new()),
            dirty: true,
            loaded: false,
            feed_scroll: UniformListScrollHandle::new(),
        }
    }

    /// Reads whatever the daemon appended since the last call; true if the
    /// visible content changed.
    pub fn refresh(&mut self) -> bool {
        if let Some(tail) = &mut self.events {
            let new = tail.poll();
            if !new.is_empty() {
                self.entries.extend(new);
                let excess = self.entries.len().saturating_sub(MAX_ENTRIES);
                self.entries.drain(..excess);
                self.dirty = true;
            }
        }
        if let Some(tail) = &mut self.brightness {
            let new = tail.poll(log::now_ms() - HISTORY_MS);
            if !new.is_empty() {
                self.samples.extend(new);
                let excess = self.samples.len().saturating_sub(MAX_SAMPLES);
                self.samples.drain(..excess);
                self.dirty = true;
            }
        }
        self.loaded = true;
        self.rebuild()
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn rebuild(&mut self) -> bool {
        if !self.dirty {
            return false;
        }
        self.dirty = false;
        let f = self.filters;

        let mut rows: Vec<FeedRow> = self
            .entries
            .iter()
            .filter(|e| {
                if f.errors_only {
                    e.lvl == Level::Error
                } else {
                    f.shows(e.data.category())
                }
            })
            .map(|e| FeedRow {
                t: e.t,
                category: e.data.category(),
                error: e.lvl == Level::Error,
                text: e.data.describe(),
            })
            .collect();

        // A line each time the applied brightness has moved by
        // `BRIGHTNESS_STEP` points since the last line (smaller wobble, from
        // sensor noise, would drown out everything else).
        if f.brightness && !f.errors_only {
            let mut last: Option<i32> = None;
            for s in &self.samples {
                let pct = (s.applied_frac() * 100.0).round() as i32;
                if last.is_none_or(|prev| (pct - prev).abs() >= BRIGHTNESS_STEP) {
                    let text = match last {
                        Some(prev) => format!(
                            "Brightness {prev}% → {pct}%  (ambient {}, content {})",
                            s.ambient, s.content
                        ),
                        None => format!(
                            "Brightness {pct}%  (ambient {}, content {})",
                            s.ambient, s.content
                        ),
                    };
                    rows.push(FeedRow { t: s.t_ms, category: Category::Brightness, error: false, text });
                    last = Some(pct);
                }
            }
        }

        rows.sort_by_key(|r| std::cmp::Reverse(r.t));
        self.feed = Rc::new(rows);
        true
    }
}

fn category_label(category: Category) -> &'static str {
    match category {
        Category::Brightness => "Brightness",
        Category::Settings => "Settings",
        Category::AppState => "App state",
        Category::Verbose => "Verbose",
    }
}

fn category_color(category: Category, cx: &App) -> Hsla {
    match category {
        Category::Brightness => cx.theme().warning,
        Category::Settings => cx.theme().info,
        Category::AppState => cx.theme().success,
        Category::Verbose => cx.theme().muted_foreground,
    }
}

impl SettingsView {
    /// Loads the log when the tab is opened (and keeps it fresh while open;
    /// see the poll loop).
    pub(crate) fn open_logs_tab(&mut self) {
        self.logs.mark_dirty();
        self.logs.refresh();
    }

    pub(crate) fn logs_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let logs = &self.logs;
        let filters = logs.filters;

        let chip = |category: Category, cx: &mut Context<Self>| {
            let on = filters.shows(category);
            let color = category_color(category, cx);
            div()
                .id(category_label(category))
                .w(CHIP_WIDTH)
                .flex_shrink_0()
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .gap_1p5()
                .rounded_md()
                .border_1()
                .text_sm()
                .cursor_pointer()
                .border_color(if on { color } else { cx.theme().border })
                .when(on, |d| d.bg(cx.theme().secondary))
                .when(!on, |d| d.text_color(cx.theme().muted_foreground))
                // Muted while "Errors only" ignores the chips.
                .when(filters.errors_only, |d| d.opacity(0.5))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.logs.filters.toggle(category);
                    this.logs.mark_dirty();
                    this.logs.rebuild();
                    cx.notify();
                }))
                .child(div().size_2().rounded_full().bg(if on {
                    color
                } else {
                    cx.theme().muted_foreground
                }))
                .child(category_label(category))
        };

        let toolbar = div()
            .flex_shrink_0()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(chip(Category::Settings, cx))
            .child(chip(Category::AppState, cx))
            .child(chip(Category::Brightness, cx))
            .child(chip(Category::Verbose, cx))
            .child(
                div()
                    .ml_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Switch::new("errors-only")
                            .checked(filters.errors_only)
                            .on_change(cx.listener(|this, checked, _window, cx| {
                                this.logs.filters.errors_only = *checked;
                                this.logs.mark_dirty();
                                this.logs.rebuild();
                                cx.notify();
                            })),
                    )
                    // The dot matches the red used for errors in the feed.
                    .child(
                        div()
                            .id("errors-only-label")
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_sm()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.logs.filters.errors_only = !this.logs.filters.errors_only;
                                this.logs.mark_dirty();
                                this.logs.rebuild();
                                cx.notify();
                            }))
                            .child(div().size_2().rounded_full().bg(cx.theme().danger))
                            .child("Errors only"),
                    ),
            );

        let body = self.feed_list(cx);

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(toolbar)
            .child(div().flex_1().min_h_0().child(body))
    }

    pub(crate) fn empty_message(&self, cx: &App, text: &'static str) -> AnyElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .px_8()
            .text_center()
            .text_color(cx.theme().muted_foreground)
            // A definite width, so a long message wraps instead of running off.
            .child(div().w_full().child(text))
            .into_any_element()
    }

    fn feed_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = Rc::clone(&self.logs.feed);
        if rows.is_empty() {
            return self.empty_message(
                cx,
                "Nothing to show. Events appear here as the daemon logs them.",
            );
        }
        let theme = cx.theme().clone();
        let mono = theme.mono_font_family.clone();
        uniform_list("log-feed", rows.len(), move |range, _window, cx| {
            range
                .map(|i| {
                    let row = &rows[i];
                    let color = if row.error {
                        theme.danger
                    } else {
                        category_color(row.category, cx)
                    };
                    div()
                        .h(ROW_HEIGHT)
                        .w_full()
                        .px_4()
                        .flex()
                        .items_center()
                        .gap_3()
                        .text_sm()
                        .border_b_1()
                        .border_color(theme.table_row_border)
                        .child(
                            div()
                                .w(TIME_WIDTH)
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .font_family(mono.clone())
                                .text_color(theme.muted_foreground)
                                .child(log::format_local(row.t)),
                        )
                        .child(div().size_2().flex_shrink_0().rounded_full().bg(color))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_x_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(row.text.clone()),
                        )
                })
                .collect()
        })
        .track_scroll(&self.logs.feed_scroll)
        .size_full()
        .into_any_element()
    }
}
