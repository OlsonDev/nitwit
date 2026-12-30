//! The History tab: one local day (midnight to midnight) of the daemon's
//! brightness readings, as a graph with a toggle per line or as a table.
//!
//! Past days are read from the daemon's files (`nitwit_common::log::read_range`).
//! Today also follows the daemon's live ring (`nitwit_common::live_samples`),
//! so new readings appear as they are taken rather than a minute later when
//! the daemon flushes a block.
//!
//! Each reading carries the settings it was taken under, so the "All-white
//! screen" line (the lower figure of the status bar's range) and the shading
//! behind the lines are as they were at the time, not as today's settings
//! would have them.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::Instant;
use std::rc::Rc;

use gpui_kit::component::button::{Toggle, ToggleGroup, ToggleVariants};
use gpui_kit::component::select::Select;
use gpui_kit::component::IndexPath;
use gpui_kit::base::Disableable;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use nitwit_common::live_samples::LiveRing;
use nitwit_common::log::{self, Sample};

use crate::logs_view::{ROW_HEIGHT, TIME_WIDTH};
use crate::settings_view::SettingsView;

const MAX_SAMPLES: usize = 40_000;
/// A silence longer than this (daemon stopped, laptop asleep) breaks a line
/// instead of drawing a misleading slope across it.
const GAP_MS: i64 = 3 * 60_000;
const AXIS_WIDTH: Pixels = px(40.0);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Graph,
    Table,
}

/// How much time the graph's x axis covers.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Span {
    /// The last [`LIVE_MS`], sliding with the clock; nothing to step through.
    Live,
    /// One clock hour (7 to 8 PM), stepped an hour at a time.
    Hour,
    /// Midnight to midnight.
    Day,
    /// Just the data recorded that day.
    Fit,
    /// The widest start and end seen across the days visited since entering.
    FitVisited,
}

const HOUR_MS: i64 = 3_600_000;
/// How long the label of an expanded edge blinks (three blinks).
const BLINK_MS: u128 = 1_200;
const LIVE_MS: i64 = 15 * 60_000;
/// An hour or day only counts as having data once its readings span this much.
const MIN_COVERAGE_MS: i64 = 60_000;
/// How far back the "has data" index reaches (the log's retention).
const INDEX_DAYS: i64 = 31;
/// A window whose end is this close to now counts as "now".
const LIVE_SLACK_MS: i64 = 5_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Series {
    Current,
    Target,
    /// What an all-white screen would have got: the lowest the content could
    /// take the brightness in that light.
    White,
    Ambient,
    Screen,
}

/// Back to front: Screen luma jumps between the extremes, so it goes under
/// everything; Target is drawn before Current so Current covers it except
/// where Current lags behind.
const DRAW_ORDER: [Series; 5] =
    [Series::Screen, Series::Ambient, Series::White, Series::Target, Series::Current];

pub(crate) const ALL: [Series; 5] =
    [Series::Current, Series::Target, Series::White, Series::Ambient, Series::Screen];

impl Series {
    /// 0..=1 for this series at a reading.
    fn value(self, s: &Sample) -> f64 {
        match self {
            Series::Current => s.applied_frac(),
            Series::Target => s.target_frac(),
            Series::White => s.range().0,
            Series::Ambient => f64::from(s.ambient) / 255.0,
            Series::Screen => f64::from(s.content) / 255.0,
        }
    }

    /// Fixed colors that stay distinguishable on dark and light themes.
    pub(crate) fn color(self, dark: bool) -> Hsla {
        let (h, s, l) = match self {
            Series::Current => (0.50, 0.60, 0.72),
            Series::Target => (0.58, 0.85, 0.60),
            Series::White => (0.08, 0.90, 0.58),
            Series::Ambient => (0.38, 0.70, 0.50),
            Series::Screen => (0.78, 0.60, 0.68),
        };
        // Deeper shades on light backgrounds, where the pale ones wash out.
        hsla(h, s, if dark { l } else { l - 0.22 }, 1.0)
    }

    pub(crate) fn index(self) -> usize {
        ALL.iter().position(|&x| x == self).unwrap_or(0)
    }
}

pub struct HistoryState {
    /// 0 = today, -1 = yesterday, …
    pub day: i32,
    pub view: View,
    pub(crate) shown: [bool; 5],
    span: Span,
    /// Start of the graph window (`Span::Live` and `Span::Hour`).
    win_start: i64,
    /// Per clock hour (keyed by its start): the first and last reading
    /// seen, from which "does this hour have data" is answered.
    hours: BTreeMap<i64, (i64, i64)>,
    /// Fit day: the earliest first reading and latest last reading seen so
    /// far across the days visited, as offsets from local midnight. They
    /// only widen while you navigate, so the axis stops jumping around.
    fit_lo: Option<i64>,
    fit_hi: Option<i64>,
    /// When an edge last widened, so its axis label can blink.
    blink_left: Option<Instant>,
    blink_right: Option<Instant>,
    /// Whether the loaded range reaches the present, so the ring feeds it.
    live: bool,
    /// The day's readings, oldest first.
    samples: Rc<Vec<Sample>>,
    /// Newest first, for the table.
    table: Rc<Vec<Sample>>,
    day_start: i64,
    day_end: i64,
    ring: Option<LiveRing>,
    /// Where the graph was last painted, in window coordinates, for hover.
    plot: Rc<Cell<Bounds<Pixels>>>,
    hover_ms: Option<i64>,
    table_scroll: UniformListScrollHandle,
}

impl HistoryState {
    pub fn new() -> Self {
        Self {
            day: 0,
            view: View::Graph,
            shown: [true; 5],
            span: Span::Live,
            win_start: 0,
            hours: BTreeMap::new(),
            fit_lo: None,
            fit_hi: None,
            blink_left: None,
            blink_right: None,
            live: false,
            samples: Rc::new(Vec::new()),
            table: Rc::new(Vec::new()),
            day_start: 0,
            day_end: 0,
            ring: None,
            plot: Rc::new(Cell::new(Bounds::default())),
            hover_ms: None,
            table_scroll: UniformListScrollHandle::new(),
        }
    }

    /// Builds the "which hours have data" index from the files.
    pub fn build_index(&mut self) {
        self.hours.clear();
        let now = log::now_ms();
        if let Some(dir) = log::log_dir() {
            let all = log::read_range(&dir, now - INDEX_DAYS * 86_400_000, now + 86_400_000);
            self.add_to_index(&all);
        }
    }

    fn add_to_index(&mut self, samples: &[Sample]) {
        for s in samples {
            let e = self.hours.entry(log::local_hour_start(s.t_ms)).or_insert((s.t_ms, s.t_ms));
            e.0 = e.0.min(s.t_ms);
            e.1 = e.1.max(s.t_ms);
        }
    }

    fn valid(entry: (&i64, &(i64, i64))) -> bool {
        entry.1 .1 - entry.1 .0 >= MIN_COVERAGE_MS
    }

    /// The day (0 = today, -1 = yesterday, …) containing `t_ms`.
    fn day_of(t_ms: i64) -> i32 {
        let now = log::now_ms();
        let mut day = 0;
        while log::local_day_start(now, day) > t_ms {
            day -= 1;
        }
        day
    }

    /// The graph's span; the table is always a whole day.
    fn effective_span(&self) -> Span {
        if self.view == View::Graph { self.span } else { Span::Day }
    }

    fn window_len(&self) -> i64 {
        if self.effective_span() == Span::Live { LIVE_MS } else { HOUR_MS }
    }

    /// (Re)reads what the current window, hour or day covers from disk, then
    /// catches up from the ring.
    pub fn load(&mut self) {
        let now = log::now_ms();
        let span = self.effective_span();
        match span {
            Span::Live => {
                self.win_start = now - LIVE_MS;
                self.day = 0;
            }
            Span::Hour => self.day = Self::day_of(self.win_start),
            Span::Day | Span::Fit | Span::FitVisited => {}
        }
        self.day_start = log::local_day_start(now, self.day);
        self.day_end = log::local_day_start(now, self.day + 1);
        let (lo, hi) = match span {
            Span::Live | Span::Hour => (self.win_start, self.win_start + self.window_len()),
            Span::Day | Span::Fit | Span::FitVisited => (self.day_start, self.day_end),
        };
        self.live = hi > now - LIVE_SLACK_MS;
        let mut all = log::log_dir()
            .map(|dir| log::read_range(&dir, lo, hi))
            .unwrap_or_default();
        if self.live {
            // A fresh reader, so the poll below returns everything still in
            // the ring: a reader kept from an earlier visit has already
            // consumed those readings, and the files lag by up to a minute.
            self.ring = LiveRing::open().ok();
            if let Some(ring) = &mut self.ring {
                let last = all.last().map_or(lo - 1, |s| s.t_ms);
                let fresh: Vec<Sample> = ring.poll().into_iter().filter(|s| s.t_ms > last).collect();
                self.add_to_index(&fresh);
                all.extend(fresh);
            }
        } else {
            self.ring = None;
        }
        let excess = all.len().saturating_sub(MAX_SAMPLES);
        all.drain(..excess);
        if span == Span::FitVisited {
            self.widen_fit(&all, true);
        }
        self.set(all);
        self.hover_ms = None;
    }

    /// Widens the Fit day range to take in `samples` (one day's readings),
    /// blinking the edge labels that moved if asked to.
    fn widen_fit(&mut self, samples: &[Sample], blink: bool) {
        let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
            return;
        };
        let (lo, hi) = (first.t_ms - self.day_start, last.t_ms - self.day_start);
        let (Some(cur_lo), Some(cur_hi)) = (self.fit_lo, self.fit_hi) else {
            self.fit_lo = Some(lo);
            self.fit_hi = Some(hi);
            return;
        };
        if lo < cur_lo {
            self.fit_lo = Some(lo);
            if blink {
                self.blink_left = Some(Instant::now());
            }
        }
        if hi > cur_hi {
            self.fit_hi = Some(hi);
            if blink {
                self.blink_right = Some(Instant::now());
            }
        }
    }

    /// Advances the blink timers; true while one is running (or just ended),
    /// so the window keeps redrawing.
    pub fn blinking(&mut self) -> bool {
        let mut active = false;
        for b in [&mut self.blink_left, &mut self.blink_right] {
            if let Some(t) = *b {
                active = true;
                if t.elapsed().as_millis() >= BLINK_MS {
                    *b = None;
                }
            }
        }
        active
    }

    /// Whether an edge label is in the "off" half of its blink.
    fn blink_off(since: Option<Instant>) -> bool {
        since.is_some_and(|t| {
            let ms = t.elapsed().as_millis();
            ms < BLINK_MS && (ms / 200) % 2 == 1
        })
    }

    fn set(&mut self, all: Vec<Sample>) {
        self.table = Rc::new(all.iter().rev().copied().collect());
        self.samples = Rc::new(all);
    }

    /// Picks up readings the daemon has published since the last call; true if
    /// anything changed.
    pub fn refresh(&mut self) -> bool {
        if !self.live {
            return false;
        }
        let now = log::now_ms();
        let span = self.effective_span();
        let sliding = span == Span::Live;
        if sliding {
            self.win_start = now - LIVE_MS;
        } else {
            let end = if span == Span::Hour { self.win_start + HOUR_MS } else { self.day_end };
            if now >= end {
                self.load(); // the hour or day ended while the tab was open
                return true;
            }
        }
        let Some(ring) = &mut self.ring else {
            self.ring = LiveRing::open().ok();
            return sliding;
        };
        let last = self.samples.last().map_or(i64::MIN, |s| s.t_ms);
        let new: Vec<Sample> = ring.poll().into_iter().filter(|s| s.t_ms > last).collect();
        if new.is_empty() {
            return sliding;
        }
        self.add_to_index(&new);
        let mut all = (*self.samples).clone();
        all.extend(new);
        if span == Span::FitVisited {
            self.widen_fit(&all, false);
        }
        if sliding {
            // Keep a little before the window's edge for the line to start from.
            let keep = all.partition_point(|s| s.t_ms < self.win_start - 60_000);
            all.drain(..keep);
        }
        let excess = all.len().saturating_sub(MAX_SAMPLES);
        all.drain(..excess);
        self.set(all);
        true
    }

    /// Switches the graph's span, keeping roughly the same place in time.
    pub(crate) fn set_span(&mut self, span: Span) {
        if span == self.span {
            return;
        }
        if span == Span::Hour {
            let now = log::now_ms();
            self.win_start = if self.day == 0 {
                log::local_hour_start(now)
            } else {
                // The latest hour of that day with data (else its last hour).
                let (a, b) = (log::local_day_start(now, self.day), log::local_day_start(now, self.day + 1));
                self.hours
                    .range(a..b)
                    .rev()
                    .find(|e| Self::valid(*e))
                    .map_or(b - HOUR_MS, |(&k, _)| k)
            };
        }
        self.span = span;
        self.fit_lo = None;
        self.fit_hi = None;
        self.load();
    }

    pub(crate) fn set_view(&mut self, view: View) {
        if view != self.view {
            self.view = view;
            self.load();
        }
    }

    /// The hour that ‹ (-1) or › (+1) would go to: the nearest one with
    /// data, however far away. In the day modes, an hour of that day.
    fn step_target(&self, delta: i32) -> Option<i64> {
        let (before, after) = if self.effective_span() == Span::Hour {
            (self.win_start, self.win_start + 1)
        } else {
            (self.day_start, self.day_end)
        };
        let key = if delta < 0 {
            self.hours.range(..before).rev().find(|e| Self::valid(*e))
        } else {
            self.hours.range(after..).find(|e| Self::valid(*e))
        };
        key.map(|(&k, _)| k)
    }

    pub(crate) fn can_step(&self, delta: i32) -> bool {
        self.step_target(delta).is_some()
    }

    /// The ‹ and › buttons: the previous or next hour (or day) that has data.
    pub(crate) fn step(&mut self, delta: i32) {
        if let Some(k) = self.step_target(delta) {
            if self.effective_span() == Span::Hour {
                self.win_start = k;
            } else {
                self.day = Self::day_of(k);
            }
            self.load();
        }
    }

    /// "Today" / "Now".
    pub(crate) fn go_to_present(&mut self) {
        if self.effective_span() == Span::Hour {
            self.win_start = log::local_hour_start(log::now_ms());
        } else {
            self.day = 0;
        }
        self.load();
    }

    /// Whether the view is already at the present (so Today/Now do nothing).
    fn at_present(&self) -> bool {
        match self.effective_span() {
            Span::Live => true,
            Span::Hour => self.win_start == log::local_hour_start(log::now_ms()),
            Span::Day | Span::Fit | Span::FitVisited => self.day == 0,
        }
    }

    /// The span the x axis covers.
    fn x_range(&self) -> (i64, i64) {
        match self.effective_span() {
            Span::Live | Span::Hour => (self.win_start, self.win_start + self.window_len()),
            Span::Fit => {
                if let (Some(first), Some(last)) = (self.samples.first(), self.samples.last()) {
                    if last.t_ms > first.t_ms {
                        return (first.t_ms, last.t_ms);
                    }
                }
                (self.day_start, self.day_end)
            }
            Span::FitVisited => match (self.fit_lo, self.fit_hi) {
                (Some(lo), Some(hi)) if hi > lo => (self.day_start + lo, self.day_start + hi),
                _ => (self.day_start, self.day_end),
            },
            Span::Day => (self.day_start, self.day_end),
        }
    }

    pub(crate) fn toggle(&mut self, series: Series) {
        let flag = &mut self.shown[series.index()];
        *flag = !*flag;
    }

    /// The reading under the graph cursor, if the cursor is on the graph and
    /// near one.
    pub(crate) fn hovered_sample(&self) -> Option<Sample> {
        self.hover_ms.and_then(|t| self.nearest(t)).copied()
    }

    pub(crate) fn last_sample(&self) -> Option<Sample> {
        self.samples.last().copied()
    }

    fn nearest(&self, t: i64) -> Option<&Sample> {
        let i = self.samples.partition_point(|s| s.t_ms < t);
        let before = i.checked_sub(1).and_then(|j| self.samples.get(j));
        let after = self.samples.get(i);
        match (before, after) {
            (Some(b), Some(a)) => Some(if t - b.t_ms <= a.t_ms - t { b } else { a }),
            (b, a) => b.or(a),
        }
        .filter(|s| (s.t_ms - t).abs() <= GAP_MS)
    }
}

impl SettingsView {
    pub(crate) fn open_history_tab(&mut self) {
        self.history.build_index();
        self.history.fit_lo = None;
        self.history.fit_hi = None;
        self.history.load();
    }

    pub(crate) fn history_tab(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let h = &self.history;
        let view = h.view;
        let span = h.effective_span();
        let at_present = h.at_present();
        let (can_prev, can_next) = (h.can_step(-1), h.can_step(1));
        let hover_time = h
            .hover_ms
            .filter(|&t| h.nearest(t).is_some())
            .map(|t| log::format_local(t).rsplit(' ').next().unwrap_or("").to_string())
            .unwrap_or_default();
        let now = log::now_ms();
        // "Mon Dec 21", with the year only when it isn't the current one.
        let this_year = log::format_local_date(now).rsplit(", ").next().unwrap_or("").to_string();
        let date = {
            let full = log::format_local_date(h.day_start);
            match full.rsplit_once(", ") {
                Some((short, year)) if year == this_year => short.to_string(),
                _ => full,
            }
        };
        let day_label = match h.day {
            0 => format!("Today · {date}"),
            -1 => format!("Yesterday · {date}"),
            _ => date,
        };

        // Segmented groups save width over separate buttons. Single groups
        // report the new check state of every item; clicking the checked item
        // clears it, which we ignore (a choice always stays selected).
        let entity = cx.entity();
        let steps = ToggleGroup::new("history-steps")
            .segmented()
            .outline()
            .small()
            .child(
                Toggle::new("day-prev")
                    .label("‹")
                    .opacity(if can_prev { 1.0 } else { 0.4 })
                    .disabled(!can_prev),
            )
            // Disabled toggles don't dim themselves, so do it by hand.
            .child(
                Toggle::new("day-next")
                    .label("›")
                    .opacity(if can_next { 1.0 } else { 0.4 })
                    .disabled(!can_next),
            )
            // Fixed width, so "Today" and "Now" take the same room.
            .child(
                Toggle::new("day-present")
                    .label(if span == Span::Hour { "Now" } else { "Today" })
                    .w(px(58.0))
                    .opacity(if at_present { 0.4 } else { 1.0 })
                    .disabled(at_present),
            )
            .on_click({
                let entity = entity.clone();
                move |states, _, cx| {
                    if let Some(i) = states.iter().position(|&on| on) {
                        entity.update(cx, |this, cx| {
                            match i {
                                0 => this.history.step(-1),
                                1 => this.history.step(1),
                                _ => this.history.go_to_present(),
                            }
                            cx.notify();
                        });
                    }
                }
            });
        // Room for every span as a button: the whole nav at its widest (steps,
        // date and hover time on the left, this group and Graph | Table on the
        // right). Narrower windows get the Select instead.
        const WIDE_NAV: f32 = 830.0;
        let wide = window.viewport_size().width >= px(WIDE_NAV);
        let span_control = if wide {
            let select = self.span_select.clone();
            let entity = entity.clone();
            ToggleGroup::new("history-span")
                .segmented()
                .single()
                .outline()
                .small()
                .child(Toggle::new("span-live").label("Live").px_3().checked(span == Span::Live))
                .child(Toggle::new("span-hour").label("1h").px_3().checked(span == Span::Hour))
                .child(Toggle::new("span-day").label("24h").px_3().checked(span == Span::Day))
                .child(Toggle::new("span-fit").label("Fit day").px_3().checked(span == Span::Fit))
                .child(Toggle::new("span-visited").label("Fit visited").px_3().checked(span == Span::FitVisited))
                .on_click(move |states, window, cx| {
                    let Some(i) = states.iter().position(|&on| on) else {
                        return;
                    };
                    let target = [Span::Live, Span::Hour, Span::Day, Span::Fit, Span::FitVisited][i];
                    // Keep the Select (shown when the window is narrower) in step.
                    select.update(cx, |state, cx| {
                        state.set_selected_index(Some(IndexPath::new(i)), window, cx);
                    });
                    entity.update(cx, |this, cx| {
                        this.history.set_span(target);
                        cx.notify();
                    });
                })
                .into_any_element()
        } else {
            Select::new(&self.span_select).small().w(px(116.0)).into_any_element()
        };
        let view_group = ToggleGroup::new("history-view")
            .segmented()
            .single()
            .outline()
            .small()
            .child(Toggle::new("view-graph").label("Graph").px_3().checked(view == View::Graph))
            .child(Toggle::new("view-table").label("Table").px_3().checked(view == View::Table))
            .on_click(move |states, _, cx| {
                let target = match states.iter().position(|&on| on) {
                    Some(0) => View::Graph,
                    Some(1) => View::Table,
                    _ => return,
                };
                entity.update(cx, |this, cx| {
                    this.history.set_view(target);
                    cx.notify();
                });
            });

        let nav = div()
            .flex_shrink_0()
            .w_full()
            .flex()
            .items_center()
            .gap_1()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            // Nothing to step through (or date to show) while live.
            .when(span != Span::Live, |d| {
                d.child(steps).child(div().ml_2().text_sm().child(day_label))
            })
            .child(
                // A fixed slot so the nav never shifts as the cursor comes
                // and goes; empty when nothing is hovered.
                div()
                    .w(px(72.0))
                    .text_sm()
                    .whitespace_nowrap()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(hover_time),
            )
            .child(
                div()
                    .ml_auto()
                    .flex()
                    .gap_1()
                    .when(view == View::Graph, |d| d.child(span_control))
                    .child(view_group),
            );

        let body = if h.samples.is_empty() {
            self.empty_message(
                cx,
                if span == Span::Live {
                    "No readings in the last 15 minutes. Is the daemon running?"
                } else if span == Span::Hour {
                    "No readings in this hour."
                } else if h.day == 0 {
                    "No readings yet today. The daemon records one every few seconds while it is running."
                } else {
                    "No readings recorded for this day."
                },
            )
        } else {
            match view {
                View::Graph => self.history_graph(cx).into_any_element(),
                View::Table => self.history_table(cx).into_any_element(),
            }
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(nav)
            .child(div().flex_1().min_h_0().child(body))
    }

    fn history_graph(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let h = &self.history;
        let theme = cx.theme().clone();
        let samples = Rc::clone(&h.samples);
        let plot = Rc::clone(&h.plot);
        let shown = h.shown;
        let (start, end) = h.x_range();
        let hover = h.hover_ms;
        let dark = theme.mode.is_dark();
        let grid = theme.border;
        let cursor = theme.muted_foreground;

        let canvas_el = canvas(
            {
                let plot = Rc::clone(&plot);
                move |bounds, _, _| plot.set(bounds)
            },
            move |bounds, _, window, _| {
                // Only what falls inside the axis (the hour view keeps more).
                let visible = (
                    samples.partition_point(|s| s.t_ms < start),
                    samples.partition_point(|s| s.t_ms <= end),
                );
                let span = (end - start).max(1) as f32;
                let w = bounds.size.width;
                let height = bounds.size.height;
                let x_of = |t: i64| bounds.origin.x + w * ((t - start) as f32 / span);
                let y_of = |v: f64| bounds.origin.y + height * (1.0 - v.clamp(0.0, 1.0) as f32);

                // Gridlines every 25 % and every 6 hours.
                for i in 0..=4 {
                    let y = bounds.origin.y + height * (i as f32 / 4.0);
                    let mut line = PathBuilder::stroke(px(1.0));
                    line.move_to(point(bounds.origin.x, y));
                    line.line_to(point(bounds.right(), y));
                    if let Ok(p) = line.build() {
                        window.paint_path(p, grid);
                    }
                }
                for i in 0..=4 {
                    let x = bounds.origin.x + w * (i as f32 / 4.0);
                    let mut line = PathBuilder::stroke(px(1.0));
                    line.move_to(point(x, bounds.origin.y));
                    line.line_to(point(x, bounds.bottom()));
                    if let Ok(p) = line.build() {
                        window.paint_path(p, grid.opacity(0.5));
                    }
                }

                // Behind the lines, two shades: faint over the brightness
                // range set at the time, and a second coat over what the light
                // then allowed, from an all-white screen to an all-black one.
                let now = log::now_ms().min(end);
                let shade = cursor.opacity(0.09);
                for i in visible.0..visible.1 {
                    let s = &samples[i];
                    // Held until the next reading, or until now, if the
                    // daemon wasn't quiet in between.
                    let next = samples.get(i + 1).map_or(now, |next| next.t_ms);
                    if next - s.t_ms > GAP_MS {
                        continue;
                    }
                    // Whole pixels, so that neighbors neither overlap nor
                    // leave a seam.
                    let (from, to) = (x_of(s.t_ms).floor(), x_of(next).floor());
                    if to <= from {
                        continue;
                    }
                    for (low, high) in [s.limits(), s.range()] {
                        window.paint_quad(fill(
                            Bounds::from_corners(point(from, y_of(high)), point(to, y_of(low))),
                            shade,
                        ));
                    }
                }

                for series in DRAW_ORDER {
                    if !shown[series.index()] {
                        continue;
                    }
                    let mut line = PathBuilder::stroke(px(1.5));
                    let mut prev: Option<(i64, f32)> = None;
                    let mut any = false;
                    for s in &samples[visible.0..visible.1] {
                        let x = f32::from(x_of(s.t_ms));
                        // One point per pixel column is plenty.
                        if prev.is_some_and(|(_, px_)| (x - px_).abs() < 1.0) {
                            continue;
                        }
                        let p = point(px(x), y_of(series.value(s)));
                        match prev {
                            Some((pt, _)) if s.t_ms - pt <= GAP_MS => line.line_to(p),
                            _ => line.move_to(p),
                        }
                        prev = Some((s.t_ms, x));
                        any = true;
                    }
                    if any {
                        if let Ok(p) = line.build() {
                            window.paint_path(p, series.color(dark));
                        }
                    }
                }

                if let Some(t) = hover {
                    let x = x_of(t);
                    let mut line = PathBuilder::stroke(px(1.0));
                    line.move_to(point(x, bounds.origin.y));
                    line.line_to(point(x, bounds.bottom()));
                    if let Ok(p) = line.build() {
                        window.paint_path(p, cursor);
                    }
                }
            },
        )
        .size_full();

        let y_labels = div()
            .w(AXIS_WIDTH)
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .justify_between()
            .items_end()
            .pr_1p5()
            .text_xs()
            .text_color(theme.muted_foreground)
            .children(["100%", "75%", "50%", "25%", "0%"]);
        let x_ticks: Vec<String> = if h.effective_span() != Span::Day {
            (0..=4)
                .map(|i| log::format_local_hm(start + (end - start) * i / 4))
                .collect()
        } else {
            ["00:00", "06:00", "12:00", "18:00", "24:00"].map(String::from).into()
        };
        let x_labels = div()
            .pl(AXIS_WIDTH)
            .flex()
            .justify_between()
            .text_xs()
            .text_color(theme.muted_foreground)
            .children(x_ticks.into_iter().enumerate().map(|(i, tick)| {
                let off = (i == 0 && HistoryState::blink_off(h.blink_left))
                    || (i == 4 && HistoryState::blink_off(h.blink_right));
                div().when(off, |d| d.opacity(0.0)).child(tick)
            }));

        let plot_for_move = Rc::clone(&plot);
        let graph = div()
            .id("history-plot")
            .flex_1()
            .h_full()
            .border_1()
            .border_color(theme.border)
            .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, _, cx| {
                let b = plot_for_move.get();
                if b.size.width > px(0.0) {
                    let f = ((e.position.x - b.origin.x) / b.size.width).clamp(0.0, 1.0);
                    let (start, end) = this.history.x_range();
                    let t = start + ((end - start) as f32 * f) as i64;
                    this.history.hover_ms = Some(t);
                    cx.notify();
                }
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered {
                    this.history.hover_ms = None;
                    cx.notify();
                }
            }))
            .child(canvas_el);

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .child(div().flex_1().min_h(px(120.0)).flex().child(y_labels).child(graph))
            .child(x_labels)
    }

    fn history_table(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = Rc::clone(&self.history.table);
        let theme = cx.theme().clone();
        let mono = theme.mono_font_family.clone();
        let widths = [TIME_WIDTH, px(120.0), px(120.0), px(80.0), px(80.0)];
        // Time is monospaced so the column lines up; the rest are numbers
        // right-aligned under their headings.
        let cell = {
            let mono = mono.clone();
            move |i: usize, text: String| {
                let c = div().w(widths[i]).flex_shrink_0().whitespace_nowrap().child(text);
                if i == 0 { c.font_family(mono.clone()) } else { c.text_right() }
            }
        };
        let headers: [(&str, &str); 5] = [
            ("Time", "When the daemon took the reading"),
            ("Ambient", "Room light from the webcam, 0 (dark) to 255 (bright)"),
            ("Screen", "How bright the screen content is, 0 (black) to 255 (white)"),
            ("Target", "The brightness the daemon is aiming for, from ambient, screen and your settings"),
            ("Applied", "The brightness it actually set, after smoothing, as a share of the panel's maximum"),
        ];
        let header = div()
            .flex_shrink_0()
            .h(ROW_HEIGHT)
            .w_full()
            .px_4()
            .flex()
            .items_center()
            .gap_3()
            .text_sm()
            .bg(theme.table_head)
            .text_color(theme.table_head_foreground)
            .border_b_1()
            .border_color(theme.border)
            .children(headers.into_iter().enumerate().map(|(i, (name, hint))| {
                let c = div().id(("history-col", i)).w(widths[i]).flex_shrink_0().child(name);
                let c = if i == 0 { c } else { c.text_right() };
                c.tooltip(move |window, cx| Tooltip::new(hint).build(window, cx))
            }));
        let list = uniform_list("history-table", rows.len(), move |range, _window, _cx| {
            range
                .map(|i| {
                    let s = &rows[i];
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
                        .child(cell(0, log::format_local(s.t_ms)))
                        .child(cell(1, s.ambient.to_string()))
                        .child(cell(2, s.content.to_string()))
                        .child(cell(3, format!("{:.0}%", s.target_frac() * 100.0)))
                        .child(cell(4, format!("{:.0}%", s.applied_frac() * 100.0)))
                })
                .collect()
        })
        .track_scroll(&self.history.table_scroll)
        .flex_1()
        .min_h_0();
        div().size_full().flex().flex_col().child(header).child(list)
    }
}
