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

use gpui_kit::assets::IconName;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Icon, Sizable};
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

/// Consecutive readings that must differ by no more than [`SETTLED_WITHIN`]
/// points for a ramp to count as finished.
const SETTLED_READINGS: usize = 3;
const SETTLED_WITHIN: f64 = 0.3;

/// One feed line per brightness change: from the last level logged to the
/// level the panel settles at once the smoothing has finished its ramp,
/// stamped when the ramp began. A change smaller than [`BRIGHTNESS_STEP`]
/// points (sensor noise) earns no line, and neither does a ramp still under
/// way at the end of the data.
fn brightness_rows(samples: &[Sample]) -> Vec<FeedRow> {
    let mut rows = Vec::new();
    let mut last: Option<i32> = None;
    // When the level first strayed a point from `last`.
    let mut began: Option<i64> = None;
    let mut steady = 0;
    let mut previous = f64::NAN;
    for s in samples {
        let exact = s.applied_frac() * 100.0;
        let pct = exact.round() as i32;
        steady = if (exact - previous).abs() <= SETTLED_WITHIN { steady + 1 } else { 0 };
        previous = exact;
        let Some(prev) = last else {
            rows.push(FeedRow {
                t: s.t_ms,
                category: Category::Brightness,
                error: false,
                text: format!("Brightness {pct}%"),
                readings: Some((s.ambient, s.content)),
            });
            last = Some(pct);
            continue;
        };
        if (exact - f64::from(prev)).abs() >= 1.0 {
            began.get_or_insert(s.t_ms);
        } else {
            began = None;
        }
        if steady >= SETTLED_READINGS && (pct - prev).abs() >= BRIGHTNESS_STEP {
            rows.push(FeedRow {
                t: began.unwrap_or(s.t_ms),
                category: Category::Brightness,
                error: false,
                text: format!("Brightness {prev}% → {pct}%"),
                readings: Some((s.ambient, s.content)),
            });
            last = Some(pct);
            began = None;
        }
    }
    rows
}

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
    /// A brightness line's webcam and screen content luma, drawn after the
    /// text as icons with their numbers.
    readings: Option<(u8, u8)>,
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
                readings: None,
            })
            .collect();

        if f.brightness && !f.errors_only {
            rows.extend(brightness_rows(&self.samples));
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
        // A fixed violet: no theme color is both distinct from the blue, olive and
        // yellow-olive chips and legible in light and dark themes alike.
        Category::Verbose => hsla(263.0 / 360.0, 0.34, 0.55, 1.0),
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
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(div().min_w_0().text_ellipsis().child(row.text.clone()))
                                .children(row.readings.map(|(ambient, screen)| {
                                    // "(99 <webcam>  40 <monitor>)", a fixed gap between them like the status
                                    // bar, the icons dressed like the
                                    // status bar's webcam and monitor readings.
                                    let reading = |value: u8, icon: IconName| {
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .child(value.to_string())
                                            .child(Icon::new(icon).small().text_color(theme.muted_foreground))
                                    };
                                    div()
                                        .flex()
                                        .items_center()
                                        .text_color(theme.muted_foreground)
                                        .child("(")
                                        .child(reading(ambient, IconName::Webcam))
                                        .child(div().w_3().flex_shrink_0())
                                        .child(reading(screen, IconName::Monitor))
                                        .child(")")
                                })),
                        )
                })
                .collect()
        })
        .track_scroll(&self.logs.feed_scroll)
        .size_full()
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(i: i64, frac: f64) -> Sample {
        Sample {
            t_ms: i * 5_000,
            ambient: 100,
            content: 30,
            target_pm: 0,
            applied: (frac * 10_000.0).round() as u32,
            max: 10_000,
            cfg_min_pm: 500,
            cfg_max_pm: 1000,
            cfg_bias_pm: 900,
            cfg_curve: [33, 33, 67, 67],
        }
    }

    #[::core::prelude::v1::test]
    fn a_ramp_is_one_line_stamped_when_it_began() {
        // 80% for a while, a ramp down to 60%, then steady.
        let levels = [80.0, 80.0, 80.0, 80.0, 74.0, 68.0, 64.0, 62.0, 61.0, 60.4, 60.2, 60.1, 60.1, 60.1, 60.1];
        let samples: Vec<_> = levels.iter().enumerate().map(|(i, l)| sample(i as i64, l / 100.0)).collect();
        let rows = brightness_rows(&samples);
        let texts: Vec<_> = rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["Brightness 80%", "Brightness 80% → 60%"]);
        assert_eq!(rows[1].t, 4 * 5_000);
    }

    #[::core::prelude::v1::test]
    fn wobble_under_the_step_earns_no_line() {
        let levels = [80.0, 80.4, 79.6, 80.3, 79.9, 80.2, 80.0, 79.8];
        let samples: Vec<_> = levels.iter().enumerate().map(|(i, l)| sample(i as i64, l / 100.0)).collect();
        assert_eq!(brightness_rows(&samples).len(), 1);
    }
}
