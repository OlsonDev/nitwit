//! The settings window content — gpui-kit port of the old egui sliders.
//!
//! A Brightness/Battery/History/Logs/Devices tab bar; the History tab lives in
//! `history_view`, the Logs tab in `logs_view` and Devices in `devices_view`.
//!
//! The theme picker, with its Theme and Fonts tabs, opens in a sheet from a
//! button beside the Enabled switch.
//!
//! A status bar along the bottom, on every tab, shows the daemon's state and
//! live brightness figures.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use image::Frame;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{SelectEvent, SelectState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::assets::IconName;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme, Icon, Sizable, Theme, ThemeColor, ThemeConfig, ThemeMode, ThemeRegistry, WindowExt,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use crate::curve_view::{
    HEADER_HEIGHT as CURVE_HEADER_HEIGHT, INSET as CURVE_INSET, PLOT_HEIGHT as CURVE_PLOT_HEIGHT,
    ROW_GAP as CURVE_ROW_GAP,
};
use crate::history_view::Series;
use crate::theme_prefs::FontSource;
use gpui_kit::base::{Disableable, SliderIndicator, SliderThumb, SliderTrack};

use nitwit_common::captured_brightness_shm::{CapturedBrightnessShm, MAX_THUMBS};
use nitwit_common::live_samples::LiveRing;
use nitwit_common::{target_fraction, Config, ConfigWatcher, Source, Thumb};

/// The diameter of the library slider's thumb.
const BIAS_THUMB_SIZE: Pixels = px(16.0);

/// Space kept around the enlarged thumbnail.
const PREVIEW_MARGIN: Pixels = px(16.0);
/// What the two "Read webcam every" sliders step through, in seconds.
const READ_INTERVALS: [u64; 9] = [1, 2, 5, 10, 20, 30, 45, 60, 120];
/// One width for the Connect and Disconnect labels.
const CONNECT_WIDTH: Pixels = px(104.0);

const POLL_INTERVAL: Duration = Duration::from_millis(150);
/// How often to look for a new frame of the captured brightness.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// A fixed window size that fits the Brightness tab exactly, with the same
/// margin under the thumbnails as beside them (gpui-kit's layout is flex-based
/// rather than measured frame by frame, so the window doesn't size itself to
/// its content). The content area also scrolls (see `render`), as a safety net
/// should the figure be wrong.
///
/// The height adds [`TAB_BAR_HEIGHT`] and [`STATUS_BAR_HEIGHT`] on top of the
/// content's; the width leaves room for the status bar's cells.
pub fn window_size() -> Size<Pixels> {
    size(px(700.0), [px(689.0), TAB_BAR_HEIGHT, STATUS_BAR_HEIGHT].into_iter().sum())
}

fn connected_state_path() -> std::path::PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    dir.join("nitwit-app-window.connected")
}

fn load_connected_state() -> bool {
    std::fs::read_to_string(connected_state_path()).is_ok_and(|s| s.trim() == "1")
}

fn save_connected_state(connected: bool) {
    if connected {
        let _ = std::fs::write(connected_state_path(), "1");
    } else {
        let _ = std::fs::remove_file(connected_state_path());
    }
}

pub struct SettingsView {
    pub(crate) config: Config,

    shm: Option<CapturedBrightnessShm>,
    connected: bool,
    webcam_images: Vec<Arc<RenderImage>>,
    screen_images: Vec<Arc<RenderImage>>,
    /// The bitmaps behind those images, for enlarging a hovered one.
    webcam_thumbs: Vec<Thumb>,
    screen_thumbs: Vec<Thumb>,
    /// The thumbnail under the pointer: whose row, and where in it.
    hovered_thumbnail: Option<(Source, usize)>,
    /// The clicked thumbnail, shown enlarged while no other is under the
    /// pointer.
    locked_thumbnail: Option<(Source, Place)>,
    /// The enlarged hovered thumbnail, with its size in device pixels and the
    /// bytes it was made from.
    preview: Option<(Arc<RenderImage>, (u32, u32), Vec<u8>)>,
    /// The room for it above the thumbnails, in device pixels.
    preview_room: (u32, u32),
    /// Whether the pointer is anywhere over the thumbnail rows, gaps included.
    over_thumbnails: bool,
    hint: Option<Hint>,
    /// Shows a tile's tooltip once due; dropping it calls that off.
    hint_due: Option<Task<()>>,
    /// Whether the last frame drawn was of the Settings tab.
    was_on_settings: bool,
    /// The last snapshot read, to skip reading it again.
    snapshot_sequence: u64,
    /// Where the "Captured brightness" heading was last painted.
    captured_top: Rc<Cell<Pixels>>,
    /// Thumbnails per row, as many as fit the window.
    thumbnail_count: usize,
    /// Whether the first thumbnail of each row is shown in color.
    color_thumbnails: bool,
    /// How many consecutive polls each row's most detailed level has come
    /// back byte-identical to the one before — see `STALE_AFTER_POLLS` and
    /// `spawn_poll`. There's no daemon-reported "still waiting on the
    /// portal" state to read directly (the daemon's own reconnect handshake
    /// doesn't publish one), so this is a heuristic standing in for it: real
    /// sensor noise makes an unchanged *webcam* run effectively impossible,
    /// so in practice this only ever fires for the screen row, exactly when
    /// it's frozen on a stale frame (e.g. the lock screen, while KWin
    /// re-prompts for screen-share permission after an unlock).
    webcam_unchanged_polls: u32,
    screen_unchanged_polls: u32,
    /// The charge, while on battery.
    battery: Option<f64>,
    last_webcam_level0: Option<Vec<u8>>,
    last_screen_level0: Option<Vec<u8>>,

    brightness_range: Entity<SliderState>,
    pub(crate) bias: Entity<SliderState>,
    smoothing: Entity<SliderState>,
    battery_throttle: Entity<SliderState>,
    battery_sleep: Entity<SliderState>,
    /// Both hold a place in [`READ_INTERVALS`].
    read_every: Entity<SliderState>,
    read_every_low: Entity<SliderState>,

    /// One focus handle per slider, owned by us — see `focusable_slider`
    /// for why: the component library's own `Slider` creates its own
    /// internal handle with no way to hand it one of ours.
    /// `brightness_range` is the one range-valued slider, and gets a
    /// second handle for its low-end thumb — see `range_slider`.
    brightness_range_focus: FocusHandle,
    brightness_range_start_focus: FocusHandle,
    bias_focus: FocusHandle,
    smoothing_focus: FocusHandle,
    battery_throttle_focus: FocusHandle,
    battery_sleep_focus: FocusHandle,
    read_every_focus: FocusHandle,
    read_every_low_focus: FocusHandle,
    keep_connected_focus: FocusHandle,

    /// Button implements `InteractiveElement` directly, so (unlike the
    /// sliders) it can just take one of ours as-is.
    connect_focus: FocusHandle,
    color_focus: FocusHandle,

    /// Same situation as the sliders — `Switch` has no hook to take an
    /// external handle and has no keyboard support of its own at all (no
    /// Enter/Space activation like `Button` gets for free), so the wrapping
    /// div in `render` owns focus and reimplements Enter/Space toggling.
    enabled_focus: FocusHandle,

    /// Backs the theme picker sheet (see `open_theme_sheet`).
    /// `theme_scroll` has to live here rather than inside `theme_picker_panel`
    /// itself: a `ScrollHandle` tracks state (offset, child bounds) across
    /// frames, so a fresh one each render would forget it immediately.
    theme_picker_focus: FocusHandle,
    theme_scroll: ScrollHandle,
    /// The picker's Fonts tab: whether it is showing, and, for the Custom
    /// source, which of the two families its list is picking, the list's
    /// search box and its scroll position.
    picker_on_fonts: bool,
    picking_mono: bool,
    font_search: Entity<InputState>,
    font_scroll: ScrollHandle,
    /// Whether the picker's "System" entry is in effect: the active theme
    /// tracks the desktop's own light/dark preference live (see `new`'s
    /// `window.observe_window_appearance` subscription) rather than staying
    /// on whatever was last picked by hand. Shared (not just a field) because
    /// it has to survive the window itself closing and reopening — this
    /// view is rebuilt from scratch each time (see `main.rs`'s
    /// `show_or_open_window`), but the picker's System/Light/Dark/manual
    /// choice should not reset to System on every reopen.
    theme_follows_system: Rc<Cell<bool>>,
    /// Whether the main content's background should come from KDE's own
    /// titlebar color (see `detect_kde_titlebar_bg`) instead of the active
    /// theme's background token.
    use_titlebar_bg: bool,
    /// Whether every theme applies with its Switch thumb forced to white —
    /// see `apply_theme_config`. `Rc<Cell<...>>`, like
    /// `theme_follows_system`, so `new`'s `observe_window_appearance`
    /// subscription (which doesn't have `self`, only what it closed over)
    /// can read the current value whenever it re-syncs to a system
    /// appearance change, not just whatever it was at startup.
    match_switch_thumb_to_slider: Rc<Cell<bool>>,

    pub(crate) curve: crate::curve_view::CurveState,
    /// The end of the brightness range the mouse is holding, so the graph can
    /// mark that end's label.
    pub(crate) held_range_end: Option<RangeEnd>,
    /// Whether the bias slider's last first click was on its thumb.
    bias_thumb_pressed: bool,
    /// Where the curve graph gets the latest reading while "Captured
    /// brightness" is disconnected, and what it last read there.
    ring: Option<LiveRing>,
    ring_reading: Option<(f64, f64)>,
    tab: Tab,
    /// The Logs tab's data and filters.
    pub(crate) logs: crate::logs_view::LogsState,
    pub(crate) history: crate::history_view::HistoryState,
    pub(crate) devices: crate::devices_view::DevicesState,
    /// The History tab's time-span picker.
    pub(crate) span_select: Entity<SelectState<Vec<&'static str>>>,
    /// Which status-bar number the pointer is on, for the zone tooltips.
    bar_hover: Rc<Cell<Option<BarPart>>>,
    daemon_running: bool,
    /// Set when the Start button launches the daemon, until it shows up in
    /// `/proc` (or this deadline passes).
    starting_until: Option<std::time::Instant>,
    /// Latest ambient (webcam) / screen-content luma, 0–255 — only
    /// published by the daemon while "Captured brightness" is connected.
    ambient_luma: Option<f64>,
    screen_luma: Option<f64>,
    os_brightness_frac: Option<f64>,
    poll_ticks: u32,
    /// Set while the PowerDevil signal listener is running; the sysfs poll
    /// of the panel brightness is only a fallback for when it isn't.
    brightness_listener_active: std::sync::Arc<std::sync::atomic::AtomicBool>,

    _subscriptions: Vec<Subscription>,
    /// Reports settings saved by the tray (or by hand) while the window is
    /// open; `None` if the file couldn't be watched.
    _config_watcher: Option<ConfigWatcher>,
}

impl SettingsView {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        theme_follows_system: Rc<Cell<bool>>,
    ) -> Self {
        let config = Config::load().unwrap_or_default();

        let shm = match CapturedBrightnessShm::open() {
            Ok(shm) => Some(shm),
            Err(e) => {
                eprintln!(
                    "nitwit-app: captured-brightness shared memory unavailable (is the daemon running?): {e:#}"
                );
                None
            }
        };

        // `SliderState` defaults to `step(1.0)` — fine for the 0..100 percent
        // sliders below, but far too coarse for bias/smoothing's sub-1.0
        // ranges (it was rounding them to just 2-3 reachable positions).
        let brightness_range = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value((
                    (config.min_brightness_frac * 100.0) as f32,
                    (config.max_brightness_frac * 100.0) as f32,
                ))
        });
        let bias = cx.new(|_| {
            SliderState::new()
                .min(0.2)
                .max(1.8)
                .step(0.01)
                .default_value(config.bias as f32)
        });
        let smoothing = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(5.0)
                .step(0.1)
                .default_value(config.brighten_ms as f32 / 1000.0)
        });
        let battery_throttle = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(config.battery_low_pct as f32)
        });
        let battery_sleep = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(config.low_battery_sleep_pct as f32)
        });
        let interval_slider = |ms: u64, cx: &mut Context<Self>| {
            cx.new(|_| {
                SliderState::new()
                    .min(0.0)
                    .max((READ_INTERVALS.len() - 1) as f32)
                    .step(1.0)
                    .default_value(interval_place(ms))
            })
        };
        let read_every = interval_slider(config.battery_interval_normal_ms, cx);
        let read_every_low = interval_slider(config.battery_interval_low_ms, cx);

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe(&brightness_range, |this, _state, event, cx| {
            // The graph and status bar follow the drag; only letting go saves.
            let (SliderEvent::Change(v) | SliderEvent::Release(v)) = event;
            this.config.min_brightness_frac = v.start() as f64 / 100.0;
            this.config.max_brightness_frac = v.end() as f64 / 100.0;
            if matches!(event, SliderEvent::Release(_)) {
                this.save_config();
            }
            cx.notify();
        }));
        subscriptions.push(cx.subscribe(&bias, |this, _state, event, cx| {
            // The graph follows the drag; only letting go saves.
            let (SliderEvent::Change(v) | SliderEvent::Release(v)) = event;
            this.config.bias = (f64::from(v.end()) * 100.0).round() / 100.0;
            if matches!(event, SliderEvent::Release(_)) {
                this.save_config();
            }
            cx.notify();
        }));
        subscriptions.push(cx.subscribe(&smoothing, |this, _state, event, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.brighten_ms = (f64::from(v.end()) * 1000.0).round() as u64;
                this.save_config();
                cx.notify();
            }
        }));
        // Pausing can't start above where low battery does: whichever of the
        // two is let go takes the other along.
        subscriptions.push(cx.subscribe_in(&battery_throttle, window, |this, _, event, window, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.battery_low_pct = v.end() as f64;
                if this.config.low_battery_sleep_pct > this.config.battery_low_pct {
                    this.config.low_battery_sleep_pct = this.config.battery_low_pct;
                    this.battery_sleep.update(cx, |s, cx| s.set_value(v.end(), window, cx));
                }
                this.save_config();
                cx.notify();
            }
        }));
        subscriptions.push(cx.subscribe_in(&battery_sleep, window, |this, _, event, window, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.low_battery_sleep_pct = v.end() as f64;
                if this.config.battery_low_pct < this.config.low_battery_sleep_pct {
                    this.config.battery_low_pct = this.config.low_battery_sleep_pct;
                    this.battery_throttle.update(cx, |s, cx| s.set_value(v.end(), window, cx));
                }
                this.save_config();
                cx.notify();
            }
        }));
        subscriptions.push(cx.subscribe(&read_every, |this, _state, event, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.battery_interval_normal_ms = interval_secs(v.end()) * 1000;
                this.save_config();
                cx.notify();
            }
        }));
        subscriptions.push(cx.subscribe(&read_every_low, |this, _state, event, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.battery_interval_low_ms = interval_secs(v.end()) * 1000;
                this.save_config();
                cx.notify();
            }
        }));

        let span_select = cx.new(|cx| {
            SelectState::new(
                vec!["Live", "1 hour", "24 hours", "Fit day", "Fit visited"],
                Some(gpui_kit::component::IndexPath::new(0)),
                window,
                cx,
            )
        });
        subscriptions.push(cx.subscribe(&span_select, |this, _state, event: &SelectEvent<Vec<&'static str>>, cx| {
            let SelectEvent::Confirm(Some(choice)) = event else {
                return;
            };
            let span = match *choice {
                "Live" => crate::history_view::Span::Live,
                "1 hour" => crate::history_view::Span::Hour,
                "24 hours" => crate::history_view::Span::Day,
                "Fit day" => crate::history_view::Span::Fit,
                _ => crate::history_view::Span::FitVisited,
            };
            this.history.set_span(span);
            cx.notify();
        }));

        let saved_prefs = crate::theme_prefs::get(cx);
        let match_switch_thumb_to_slider =
            Rc::new(Cell::new(saved_prefs.match_switch_thumb_to_slider));

        // The window (and so this view) is rebuilt from scratch on every
        // open, not just the process's first one (see `main.rs`'s
        // `show_or_open_window`) — so re-sync to the desktop's current
        // preference each time, in case it changed while the window was
        // closed, rather than only once per process.
        if theme_follows_system.get() {
            apply_system_mode(ThemeMode::from(window.appearance()), match_switch_thumb_to_slider.get(), cx);
        }
        subscriptions.push(window.observe_window_appearance({
            let theme_follows_system = theme_follows_system.clone();
            let match_switch_thumb_to_slider = match_switch_thumb_to_slider.clone();
            move |window, cx| {
                if theme_follows_system.get() {
                    apply_system_mode(
                        ThemeMode::from(window.appearance()),
                        match_switch_thumb_to_slider.get(),
                        cx,
                    );
                }
            }
        }));

        // So a hover is dropped when the window is switched away from.
        subscriptions.push(cx.observe_window_activation(window, |_, _, cx| cx.notify()));

        let font_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search"));
        subscriptions.push(cx.subscribe(&font_search, |view: &mut Self, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                view.font_scroll.set_offset(point(px(0.0), px(0.0)));
                cx.notify();
            }
        }));

        let (brightness_rx, listener_active) = spawn_brightness_listener();
        let mut view = Self {
            config,
            shm,
            connected: false,
            webcam_images: Vec::new(),
            screen_images: Vec::new(),
            webcam_thumbs: Vec::new(),
            screen_thumbs: Vec::new(),
            hovered_thumbnail: None,
            locked_thumbnail: None,
            preview: None,
            preview_room: (0, 0),
            over_thumbnails: false,
            hint: None,
            hint_due: None,
            was_on_settings: true,
            snapshot_sequence: 0,
            captured_top: Rc::new(Cell::new(px(0.0))),
            thumbnail_count: 5,
            color_thumbnails: saved_prefs.color_thumbnails,
            webcam_unchanged_polls: 0,
            screen_unchanged_polls: 0,
            battery: read_battery(),
            last_webcam_level0: None,
            last_screen_level0: None,
            brightness_range,
            bias,
            smoothing,
            battery_throttle,
            battery_sleep,
            read_every,
            read_every_low,
            // `.tab_stop(true)` on the handles below that are the *only*
            // tab stop for their control: a `FocusHandle` defaults to *not*
            // being one (confirmed in gpui's own source — `tab_stop: false`
            // is `FocusHandle::new`'s literal default), so without it
            // `.track_focus` alone only makes an element focusable by a
            // direct click or `window.focus` call — Tab and Shift+Tab
            // silently skip right over it. That's why Tab used to jump
            // straight to the one handle a library component creates for
            // itself (those do set `tab_stop(true)` internally) regardless
            // of where keyboard focus logically was in our own layout —
            // confirmed live when a library `Slider` was temporarily
            // stacked next to ours for comparison and Tab/Shift+Tab skipped
            // both of our thumbs to land on it.
            //
            // `bias_focus`/`smoothing_focus`/the three battery ones
            // deliberately do *not* get `tab_stop(true)`: each wraps a
            // library `gpui_component::slider::Slider`, which (confirmed by
            // reading its own `render`) always creates its own internal
            // handle with `tab_stop(true)` and a matching focus ring,
            // whether or not it's given an external one to render inside.
            // Making ours a tab stop too gave each of these sliders *two*
            // of them — Tab landed on ours first (no ring, since the ring
            // is keyed to the library's own hidden handle) and a second Tab
            // was needed to reach the one that actually shows it — confirmed
            // live. Leaving ours a plain (non-tab-stop) click target makes
            // the library's own handle the slider's one real tab stop
            // again; ours still exists only to catch a direct click (so
            // keyboard input dispatches *somewhere* on it right away) and
            // still drives the same `SliderState`, just invisibly.
            brightness_range_focus: cx.focus_handle().tab_stop(true),
            brightness_range_start_focus: cx.focus_handle().tab_stop(true),
            bias_focus: cx.focus_handle(),
            smoothing_focus: cx.focus_handle(),
            battery_throttle_focus: cx.focus_handle(),
            battery_sleep_focus: cx.focus_handle(),
            read_every_focus: cx.focus_handle(),
            read_every_low_focus: cx.focus_handle(),
            keep_connected_focus: cx.focus_handle().tab_stop(true),
            color_focus: cx.focus_handle().tab_stop(true),
            connect_focus: cx.focus_handle().tab_stop(true),
            enabled_focus: cx.focus_handle().tab_stop(true),
            theme_picker_focus: cx.focus_handle().tab_stop(true),
            picker_on_fonts: false,
            picking_mono: false,
            font_search,
            font_scroll: ScrollHandle::new(),
            theme_scroll: ScrollHandle::new(),
            theme_follows_system,
            use_titlebar_bg: saved_prefs.use_titlebar_bg,
            match_switch_thumb_to_slider,
            curve: Default::default(),
            held_range_end: None,
            bias_thumb_pressed: false,
            ring: LiveRing::open().ok(),
            ring_reading: None,
            tab: Tab::Brightness,
            logs: crate::logs_view::LogsState::new(),
            history: crate::history_view::HistoryState::new(),
            devices: Default::default(),
            span_select,
            bar_hover: Rc::new(Cell::new(None)),
            daemon_running: daemon_is_running(),
            starting_until: None,
            ambient_luma: None,
            screen_luma: None,
            os_brightness_frac: read_backlight_frac(),
            poll_ticks: 0,
            brightness_listener_active: listener_active,
            _subscriptions: subscriptions,
            _config_watcher: None,
        };
        // Closing the window now actually exits the process, so a reconnect
        // on the next launch needs this to pick back up where the last one
        // left off, rather than always starting cold.
        if load_connected_state() {
            view.set_connected(true);
        }

        // A keystroke observer rather than an `on_key_down` on some element:
        // it fires for every keystroke in the window no matter what has
        // focus — including while the theme sheet (which lives outside this
        // view's element tree) is open, or when nothing is focused at all.
        let scroll = view.theme_scroll.clone();
        let search = view.font_search.clone();
        let follows_system = view.theme_follows_system.clone();
        let match_thumb = view.match_switch_thumb_to_slider.clone();
        view._subscriptions.push(cx.observe_keystrokes(move |_, event, window, cx| {
            // Typing a "+" or "-" in the font search isn't asking for a theme.
            if search.focus_handle(cx).is_focused(window) {
                return;
            }
            cycle_theme_on_key(event, &scroll, &follows_system, &match_thumb, window, cx);
        }));
        cx.spawn(async move |this, cx| {
            use futures::StreamExt;
            let mut rx = brightness_rx;
            while let Some(frac) = rx.next().await {
                if this
                    .update(cx, |view, cx| {
                        if view.os_brightness_frac != Some(frac) {
                            view.os_brightness_frac = Some(frac);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self::spawn_poll(cx);
        Self::spawn_frame_poll(cx);
        view._config_watcher = Self::follow_config(window, cx);
        // Ready before the tab is first opened.
        view.refresh_devices(true, cx);
        view
    }

    /// The newest `(ambient, screen)` luma the window knows of.
    pub(crate) fn latest_reading(&self) -> Option<(f64, f64)> {
        self.ambient_luma.zip(self.screen_luma).or(self.ring_reading)
    }

    /// Takes in the daemon's readings since the last call; true if the newest
    /// one differs from what was shown.
    fn poll_ring(&mut self) -> bool {
        let Some(s) = self.ring.as_mut().and_then(|ring| ring.poll().pop()) else {
            return false;
        };
        let reading = Some((f64::from(s.ambient), f64::from(s.content)));
        std::mem::replace(&mut self.ring_reading, reading) != reading
    }

    fn reset_bias(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.config.bias = 1.0;
        self.bias
            .update(cx, |slider, cx| slider.set_value(1.0, window, cx));
        self.save_config();
        cx.notify();
    }

    pub(crate) fn save_config(&self) {
        if let Err(e) = self.config.save() {
            eprintln!("nitwit-app: failed to save config: {e:#}");
        }
    }

    /// Keeps the window in step with the config file.
    fn follow_config(window: &mut Window, cx: &mut Context<Self>) -> Option<ConfigWatcher> {
        use futures::StreamExt;
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let watcher = Config::watch(move |config| {
            let _ = tx.unbounded_send(config);
        })
        .map_err(|e| eprintln!("nitwit-app: not following config changes: {e:#}"))
        .ok()?;
        cx.spawn_in(window, async move |this, cx| {
            while let Some(config) = rx.next().await {
                let applied = this.update_in(cx, |view, window, cx| {
                    view.apply_config(config, window, cx);
                });
                if applied.is_err() {
                    break;
                }
            }
        })
        .detach();
        Some(watcher)
    }

    /// Shows settings that were saved elsewhere, and keeps them so that this
    /// window's next save doesn't write the old ones back.
    fn apply_config(&mut self, config: Config, window: &mut Window, cx: &mut Context<Self>) {
        if config == self.config {
            return; // our own save coming back
        }
        let range = (
            (config.min_brightness_frac * 100.0) as f32,
            (config.max_brightness_frac * 100.0) as f32,
        );
        self.brightness_range
            .update(cx, |slider, cx| slider.set_value(range, window, cx));
        for (slider, value) in [
            (&self.bias, config.bias),
            (&self.smoothing, config.brighten_ms as f64 / 1000.0),
            (&self.battery_throttle, config.battery_low_pct),
            (&self.battery_sleep, config.low_battery_sleep_pct),
            (&self.read_every, f64::from(interval_place(config.battery_interval_normal_ms))),
            (&self.read_every_low, f64::from(interval_place(config.battery_interval_low_ms))),
        ] {
            slider.update(cx, |slider, cx| slider.set_value(value as f32, window, cx));
        }
        self.config = config;
        cx.notify();
    }

    /// Tells the daemon what the thumbnail rows want: how many, and the first
    /// of each in color if the Color switch is on.
    fn request_thumbnails(&self) {
        if let Some(shm) = &self.shm {
            let count = if self.connected { self.thumbnail_count } else { 0 };
            shm.request_thumbnails(count, self.color_thumbnails);
        }
    }

    /// Asks the daemon for the large previews that could be shown: both while
    /// the pointer is over the thumbnails, so they're ready whichever it lands
    /// on, otherwise only a locked first thumbnail's.
    fn request_preview(&self) {
        let Some(shm) = &self.shm else {
            return;
        };
        let sources = match self.locked_thumbnail {
            _ if !self.connected || self.tab != Tab::Brightness => [false; 2],
            _ if self.over_thumbnails => [true; 2],
            Some((source, Place::First)) => [source == Source::Webcam, source == Source::Screen],
            _ => [false; 2],
        };
        shm.request_previews(sources, self.preview_room);
    }

    /// The pointer moving over something with a locking tooltip, which follows
    /// it. Over the tiles it waits once, then stays for as long as the pointer
    /// is in the rows; over the preview it's immediate.
    fn move_hint(&mut self, on: HintOn, at: Point<Pixels>, cx: &mut Context<Self>) {
        let preview = on == HintOn::Preview;
        if let Some(hint) = self.hint.as_mut().filter(|hint| (hint.on == HintOn::Preview) == preview)
        {
            hint.on = on;
            hint.at = at;
            if hint.shown {
                cx.notify();
            }
            return;
        }
        self.hint = Some(Hint { on, at, shown: preview });
        self.hint_due = (!preview).then(|| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(HINT_DELAY).await;
                let _ = this.update(cx, |view, cx| {
                    if let Some(hint) = &mut view.hint {
                        hint.shown = true;
                        cx.notify();
                    }
                });
            })
        });
        cx.notify();
    }

    /// The pointer moving in the gaps, where the tooltip keeps following but
    /// still speaks of the last tile.
    fn move_hint_between_tiles(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(Hint { on: on @ HintOn::Tile(..), .. }) = self.hint {
            self.move_hint(on, at, cx);
        }
    }

    fn leave_hint(&mut self, on: HintOn, cx: &mut Context<Self>) {
        if self.hint.is_some_and(|hint| hint.on == on) {
            self.hint = None;
            self.hint_due = None;
            cx.notify();
        }
    }

    /// A click on a tile: the tooltip stays, or shows at once, to say what the
    /// next one will do.
    fn click_tile(&mut self, source: Source, index: usize, at: Point<Pixels>, cx: &mut Context<Self>) {
        let on = HintOn::Tile(source, index);
        self.hint = Some(Hint { on, at, shown: true });
        self.hint_due = None;
        self.toggle_lock(source, index, cx);
    }

    /// How many thumbnails a row has: as many as were asked for, unless the
    /// source has fewer mip levels than that.
    fn row_len(&self, source: Source) -> usize {
        let thumbs = match source {
            Source::Webcam => &self.webcam_thumbs,
            Source::Screen => &self.screen_thumbs,
        };
        match thumbs.len() {
            0 => self.thumbnail_count.min(USUAL_ROW_LEN),
            len => len,
        }
    }

    /// Locks the preview to a thumbnail, or lets it go if it's locked there.
    fn toggle_lock(&mut self, source: Source, index: usize, cx: &mut Context<Self>) {
        if !self.connected {
            return;
        }
        let count = self.row_len(source);
        let was = self.locked_thumbnail;
        let same = was.is_some_and(|(from, place)| from == source && place.index(count) == index);
        self.locked_thumbnail = (!same).then(|| (source, Place::of(index, count)));
        self.request_preview();
        self.refresh_preview(cx);
        cx.notify();
    }

    /// The pointer arriving on a thumbnail. It stays the one shown until
    /// another is reached or the pointer leaves the rows altogether.
    fn hover_thumbnail(&mut self, source: Source, index: usize, cx: &mut Context<Self>) {
        self.hovered_thumbnail = Some((source, index));
        // In case the rows' own hover was dropped while the pointer stayed.
        self.over_thumbnails = true;
        self.request_preview();
        self.refresh_preview(cx);
        cx.notify();
    }

    fn set_over_thumbnails(&mut self, over: bool, cx: &mut Context<Self>) {
        self.over_thumbnails = over;
        if !over {
            self.hovered_thumbnail = None;
            if self.hint.is_some_and(|hint| hint.on != HintOn::Preview) {
                self.hint = None;
                self.hint_due = None;
            }
        }
        self.request_preview();
        self.refresh_preview(cx);
        cx.notify();
    }

    /// Rebuilds the enlarged thumbnail if what it shows has changed. The first
    /// of a row comes large from the daemon; the others, and the first until
    /// that arrives, are the thumbnail itself with its pixels kept square-edged.
    fn refresh_preview(&mut self, cx: &mut App) {
        let hovered = self.hovered_thumbnail.map(|(source, index)| (source, Ok(index)));
        let locked = self.locked_thumbnail.map(|(source, place)| (source, Err(place)));
        let shown = hovered.or(locked).filter(|_| self.tab == Tab::Brightness);
        let shown = shown.and_then(|(source, at)| {
            let thumbs = match source {
                Source::Webcam => &self.webcam_thumbs,
                Source::Screen => &self.screen_thumbs,
            };
            // The first thumbnail has the source's shape.
            let first = thumbs.first()?;
            let index = at.unwrap_or_else(|place| place.index(thumbs.len()));
            let (room_w, room_h) = self.preview_room;
            let scale = (f64::from(room_w) / f64::from(first.width))
                .min(f64::from(room_h) / f64::from(first.height));
            let side = |s: u32| (f64::from(s) * scale).round() as u32;
            let size = (side(first.width), side(first.height));
            let large = self
                .shm
                .as_ref()
                .filter(|_| index == 0)
                .and_then(|shm| shm.read_preview(source));
            let thumb = large.or_else(|| thumbs.get(index).cloned())?;
            (size.0 > 0 && size.1 > 0).then_some((thumb, size))
        });
        let unchanged = match (&shown, &self.preview) {
            (Some((thumb, size)), Some((_, was_size, was))) => size == was_size && thumb.pixels == *was,
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return;
        }
        let next = shown.map(|(thumb, size)| (preview_image(&thumb, size), size, thumb.pixels));
        if let Some((old, ..)) = std::mem::replace(&mut self.preview, next) {
            cx.drop_image(old, None);
        }
    }

    fn set_color_thumbnails(&mut self, color: bool, cx: &mut Context<Self>) {
        self.color_thumbnails = color;
        crate::theme_prefs::update(cx, |prefs| prefs.color_thumbnails = color);
        self.request_thumbnails();
        cx.notify();
    }

    fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
        save_connected_state(connected);
        self.request_thumbnails();
        if !connected {
            self.webcam_images.clear();
            self.screen_images.clear();
            self.webcam_thumbs.clear();
            self.screen_thumbs.clear();
            self.webcam_unchanged_polls = 0;
            self.screen_unchanged_polls = 0;
            self.last_webcam_level0 = None;
            self.last_screen_level0 = None;
            self.snapshot_sequence = 0;
            self.locked_thumbnail = None;
        }
    }

    /// Whether a row has stopped changing when it shouldn't have. On battery
    /// the webcam is meant to, and a still screen then changes nothing else.
    fn stale(&self, source: Source) -> bool {
        let unchanged = match source {
            Source::Webcam => self.webcam_unchanged_polls,
            Source::Screen => self.screen_unchanged_polls,
        };
        self.connected && self.battery.is_none() && unchanged >= STALE_AFTER_POLLS
    }

    /// Whether the battery is low enough for the daemon to have stopped.
    fn paused(&self) -> bool {
        let below = self.config.low_battery_sleep_pct;
        below > 0.0 && self.battery.is_some_and(|percent| percent <= below)
    }

    /// Whether the battery is at or below where "Low battery" starts.
    fn low_battery(&self) -> bool {
        let below = self.config.battery_low_pct;
        below > 0.0 && self.battery.is_some_and(|percent| percent <= below)
    }

    /// While disabled or on battery: what the daemon has cut back to.
    fn throttle_note(&self) -> Option<String> {
        if !self.config.enabled {
            return Some(DISABLED_NOTE.into());
        }
        let percent = self.battery?;
        let config = &self.config;
        if self.paused() {
            return Some(format!(
                "Paused below {:.0}% battery, until on AC power",
                config.low_battery_sleep_pct
            ));
        }
        let (when, interval) = if self.low_battery() {
            (format!("Low battery ({percent:.0}%)"), config.battery_interval_low_ms)
        } else {
            ("On battery".into(), config.battery_interval_normal_ms)
        };
        Some(format!("{when}, the webcam is read every {}s", interval / 1000))
    }

    /// Tracks a row's own `*_unchanged_polls`/`last_*_level0` pair — see
    /// their doc comment — given this poll's most detailed level, `None` if
    /// this row captured no levels at all this tick.
    fn track_staleness(unchanged_polls: &mut u32, last_level0: &mut Option<Vec<u8>>, thumbs: &[Thumb]) {
        let Some(level0) = thumbs.first().map(|t| &t.pixels) else {
            return;
        };
        if last_level0.as_deref() == Some(level0.as_slice()) {
            *unchanged_polls += 1;
        } else {
            *unchanged_polls = 0;
            *last_level0 = Some(level0.clone());
        }
    }

    /// Takes up whatever the daemon has published since last time.
    fn read_frames(&mut self, cx: &mut Context<Self>) {
        let Some(shm) = self.shm.as_ref().filter(|_| self.connected) else {
            return;
        };
        let sequence = shm.sequence();
        if sequence == self.snapshot_sequence {
            return;
        }
        self.snapshot_sequence = sequence;
        let (webcam_luma, webcam_thumbs, screen_luma, screen_thumbs) = shm.read_snapshot();
        let webcam = webcam_thumbs.iter().map(thumb_to_image).collect();
        let screen = screen_thumbs.iter().map(thumb_to_image).collect();
        // Each frame's textures replace the last's, which would otherwise
        // stay on the GPU.
        for old in std::mem::replace(&mut self.webcam_images, webcam)
            .into_iter()
            .chain(std::mem::replace(&mut self.screen_images, screen))
        {
            cx.drop_image(old, None);
        }
        self.webcam_thumbs = webcam_thumbs;
        self.screen_thumbs = screen_thumbs;
        self.ambient_luma = Some(webcam_luma);
        self.screen_luma = Some(screen_luma);
        self.refresh_preview(cx);
        cx.notify();
    }

    /// Reads the daemon's frames as often as it publishes them.
    fn spawn_frame_poll(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(FRAME_INTERVAL).await;
            if this.update(cx, |view, cx| view.read_frames(cx)).is_err() {
                break;
            }
        })
        .detach();
    }

    fn spawn_poll(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let alive = this
                    .update(cx, |view, cx| {
                        let mut changed = false;
                        view.poll_ticks = view.poll_ticks.wrapping_add(1);
                        if view.poll_ticks % DAEMON_CHECK_EVERY == 0 {
                            let running = daemon_is_running();
                            changed |= running != view.daemon_running;
                            view.daemon_running = running;
                            let battery = read_battery();
                            changed |= battery != view.battery;
                            view.battery = battery;
                        }
                        if view.tab == Tab::Brightness {
                            changed |= view.poll_ring();
                        }
                        if view.tab == Tab::Devices && view.poll_ticks % DAEMON_CHECK_EVERY == 0 {
                            view.refresh_devices(false, cx);
                        }
                        if view.tab == Tab::Logs && view.poll_ticks % LOG_REFRESH_EVERY == 0 {
                            changed |= view.logs.refresh();
                        }
                        if view.tab == Tab::History && view.history.blinking() {
                            changed = true;
                        }
                        if view.tab == Tab::History && view.poll_ticks % LOG_REFRESH_EVERY == 0 {
                            changed |= view.history.refresh();
                        }
                        if view.starting_until.is_some_and(|t| {
                            view.daemon_running || std::time::Instant::now() > t
                        }) {
                            view.starting_until = None;
                            changed = true;
                        }
                        if !view
                            .brightness_listener_active
                            .load(std::sync::atomic::Ordering::SeqCst)
                        {
                            let os = read_backlight_frac();
                            changed |= os != view.os_brightness_frac;
                            view.os_brightness_frac = os;
                        }

                        if view.connected {
                            Self::track_staleness(
                                &mut view.webcam_unchanged_polls,
                                &mut view.last_webcam_level0,
                                &view.webcam_thumbs,
                            );
                            Self::track_staleness(
                                &mut view.screen_unchanged_polls,
                                &mut view.last_screen_level0,
                                &view.screen_thumbs,
                            );
                            changed = true;
                        } else {
                            changed |= view.ambient_luma.is_some() || view.screen_luma.is_some();
                            view.ambient_luma = None;
                            view.screen_luma = None;
                        }
                        if changed {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }
}

impl Drop for SettingsView {
    fn drop(&mut self) {
        // The window closing no longer exits the process (the tray keeps
        // running) — unlike the old standalone egui app, so this only
        // clears the shared-memory "please capture extra data" flag, not
        // any process-wide cleanup.
        if let Some(shm) = &self.shm {
            shm.request_thumbnails(0, false);
            shm.request_previews([false; 2], (0, 0));
        }
    }
}

/// The smallest a texture we upload is allowed to be on its longer side.
/// `gpui_renderer_wgpu` hard-codes bilinear sampling (no per-image override
/// is exposed) and packs images into a shared texture atlas; stretching a
/// source as tiny as the deepest mip levels (down to a few pixels) up to a
/// tile's on-screen size lets that sampling pick up neighboring, unrelated
/// atlas content right at the edges, worse the smaller the source — and
/// since a fresh texture uploads every poll tick, which bit of neighbor
/// bleeds in shifts each time, seen as flicker at the edges and, for the
/// tiniest levels, a gradient across the whole tile instead of one solid
/// color. Upscaling first ourselves, with no interpolation, doesn't remove
/// the bleed, but shrinks it to a sliver of a much bigger source instead of
/// most of a tiny one.
///
/// What this needs to clear is the tile's size in *device* pixels, not
/// logical ones — gpui scales logical pixels up by the display's own scale
/// factor before this ever reaches the renderer (confirmed live on this
/// machine's 1.6x-scaled display: `THUMBNAIL_WIDTH` at its old 82px already
/// became ~131 device px, just over the floor that used to be here, which
/// is why growing it to 120px, ~192 device px, made the bleed/flicker
/// markedly more visible rather than introducing it from nothing). 256
/// keeps real headroom over that for this and any reasonably larger
/// thumbnail size or display scale.
const MIN_TEXTURE_SIZE: u32 = 256;

/// Converts a `Thumb`'s bitmap into a GPUI texture, which wants BGRA: a color
/// one already is, and a gray one is replicated across the three channels.
/// It is nearest-neighbor-upscaled to at least [`MIN_TEXTURE_SIZE`] on its
/// longer side (see its docs for why) — a no-op for any level already that
/// large.
fn thumb_to_image(thumb: &Thumb) -> Arc<RenderImage> {
    let longer_side = thumb.width.max(thumb.height).max(1);
    let scale = (MIN_TEXTURE_SIZE / longer_side).max(1);
    let out_w = thumb.width * scale;
    let out_h = thumb.height * scale;
    let step = Thumb::bytes_per_pixel(thumb.color);

    let mut bgra = Vec::with_capacity((out_w * out_h * 4) as usize);
    for y in 0..out_h {
        let src_y = y / scale;
        for x in 0..out_w {
            let at = (src_y * thumb.width + x / scale) as usize * step;
            if thumb.color {
                bgra.extend_from_slice(&[thumb.pixels[at], thumb.pixels[at + 1], thumb.pixels[at + 2], 255]);
            } else {
                let p = thumb.pixels[at];
                bgra.extend_from_slice(&[p, p, p, 255]);
            }
        }
    }
    let buffer = image::RgbaImage::from_raw(out_w, out_h, bgra)
        .expect("upscaled buffer's dimensions should match its pixel data length");
    Arc::new(RenderImage::new(vec![Frame::new(buffer)]))
}

/// `thumb` stretched to `size`, each source pixel kept as a sharp-edged block.
fn preview_image(thumb: &Thumb, size: (u32, u32)) -> Arc<RenderImage> {
    let step = Thumb::bytes_per_pixel(thumb.color);
    let (width, height) = (size.0 as usize, size.1 as usize);
    let columns: Vec<usize> = (0..width)
        .map(|x| x * thumb.width as usize / width * step)
        .collect();
    let mut bgra = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let row = y * thumb.height as usize / height * thumb.width as usize * step;
        for &column in &columns {
            let at = row + column;
            if thumb.color {
                // Screen frames leave their fourth byte empty.
                bgra.extend_from_slice(&thumb.pixels[at..at + 3]);
                bgra.push(255);
            } else {
                let p = thumb.pixels[at];
                bgra.extend_from_slice(&[p, p, p, 255]);
            }
        }
    }
    let buffer = image::RgbaImage::from_raw(size.0, size.1, bgra)
        .expect("the preview's dimensions should match its pixel data length");
    Arc::new(RenderImage::new(vec![Frame::new(buffer)]))
}

/// Fixed geometry of one [`thumbnail_cell`] — a literal pixel size, not
/// `flex_1`: with `flex_1` (`flex-basis: 0`, confirmed in gpui's own
/// `Styled::flex_1`), a cell's own width is already content-independent, but
/// it's still a *fraction of the row's available width*, which the row's
/// own vertical scrollbar appearing or disappearing — e.g. because
/// disconnecting changes the window's total content height across the
/// scrollbar-visibility threshold — can itself change from one state to the
/// other. A fixed width sidesteps that entirely: it can't be a fraction of
/// something that moves if it was never a fraction of anything.
const THUMBNAIL_WIDTH: Pixels = px(120.0);

/// The height of a source's tiles: the shape of its first thumbnail, which is
/// the source's, or a usual one before any has arrived.
fn thumbnail_height(thumbs: &[Thumb], source: Source) -> Pixels {
    let (width, height) = match (thumbs.first(), source) {
        (Some(first), _) => (first.width, first.height),
        (None, Source::Webcam) => (16, 9),
        (None, Source::Screen) => (16, 10),
    };
    px((f32::from(THUMBNAIL_WIDTH) * height as f32 / width.max(1) as f32).round())
}

/// A placeholder tile's background when it has no image yet — faint rather
/// than a flat mid-gray, and on the *opposite* side of the active theme's
/// own lightness from its content, so it still reads as "empty" in both a
/// light and a dark theme instead of looking right only in whichever one
/// `0x3a3a3a` happened to suit.
fn thumbnail_placeholder_bg(dark_theme: bool) -> Hsla {
    if dark_theme { hsla(0., 0., 1., 0.1) } else { hsla(0., 0., 0., 0.1) }
}

/// One thumbnail cell, showing the real captured bitmap stretched to fill
/// its source's shape (the coarse stages' grids, down to 1x1, aren't quite it), or a faint placeholder when nothing has been captured yet
/// (e.g. right after Connect, before the first poll). `overflow_hidden`
/// matters here: without it, the image can paint past this element's edges
/// into its neighbors.
fn thumbnail_cell(
    image: Option<&Arc<RenderImage>>,
    height: Pixels,
    placeholder_bg: Hsla,
    outline: Option<Hsla>,
) -> impl IntoElement {
    let tile = div()
        .flex_shrink_0()
        .w(THUMBNAIL_WIDTH)
        .h(height)
        .relative()
        .overflow_hidden()
        .bg(placeholder_bg);
    match image {
        Some(image) => tile.child(img(image.clone()).size_full().object_fit(ObjectFit::Fill)),
        None => tile,
    }
    // Over the image, so marking a tile doesn't shrink what it shows.
    .children(outline.map(|color| {
        div().absolute().top_0().left_0().size_full().border_2().border_color(color)
    }))
}

/// The width of a full row of 5 [`thumbnail_cell`]s — applied as a
/// `min_w` on a row (or on [`capture_rows`]'s combined placeholder) so
/// switching to a narrower placeholder can never shrink it, which on this
/// window — whose actual on-screen size tracks its content's own natural
/// size more closely than its nominally-fixed `window_size()` would
/// suggest — would otherwise shrink the whole window.
fn row_min_width() -> Pixels {
    THUMBNAIL_WIDTH * 5
}

/// Stands in for a row of [`thumbnail_cell`]s while that row looks stale —
/// see `SettingsView::webcam_unchanged_polls`/`screen_unchanged_polls` — so
/// a frozen frame (e.g. the lock screen, during a screen-share re-prompt)
/// isn't shown as if it were current. `height` is the real row(s) it
/// stands in for, so the message centers where those would be: one row's
/// worth from [`thumbnail_row`], or both rows' combined height from
/// [`capture_rows`] when neither has fresh data.
fn stale_row_placeholder(height: Pixels, message: &'static str) -> impl IntoElement {
    div()
        .min_w(row_min_width())
        .h(height)
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .text_color(rgb(0x888888))
        .child(message)
}

const WAITING_NOTE: &str = "Waiting for a fresh capture…";
const DISABLED_NOTE: &str = "Disabled, so neither the webcam nor the screen is captured";

/// Consecutive unchanged polls (at `POLL_INTERVAL` each) before a row counts
/// as stale — about 3 seconds. Long enough that sensor noise never trips a
/// live webcam and a screen legitimately sitting still for a moment or two
/// doesn't either, short enough to show up quickly during an actual stall.
const STALE_AFTER_POLLS: u32 = 20;

/// What the locking tooltip is about.
#[derive(Clone, Copy, PartialEq)]
enum HintOn {
    Tile(Source, usize),
    Preview,
}

/// The locking tooltip. The library's close on a click and stay where they
/// appeared, so this one is drawn by the view.
#[derive(Clone, Copy)]
struct Hint {
    on: HintOn,
    at: Point<Pixels>,
    shown: bool,
}

/// How long the pointer rests on a tile before its tooltip, as for others.
const HINT_DELAY: Duration = Duration::from_millis(500);

/// Where in a row a locked thumbnail is, so that it stays put as resizing the
/// window changes how many there are. The two at each end are kept by their
/// place from that end; the rest by how far along the row they are.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    First,
    Second,
    SecondToLast,
    Last,
    /// From 0 at the first to 1 at the last.
    Along(f32),
}

impl Place {
    fn of(index: usize, count: usize) -> Self {
        match index {
            0 => Self::First,
            1 => Self::Second,
            i if i + 1 >= count => Self::Last,
            i if i + 2 == count => Self::SecondToLast,
            i => Self::Along(i as f32 / (count - 1) as f32),
        }
    }

    /// The thumbnail this is in a row of `count`. One kept by distance never
    /// becomes the first or last, which show something else altogether.
    fn index(self, count: usize) -> usize {
        let last = count.saturating_sub(1);
        match self {
            Self::First => 0,
            Self::Second => 1.min(last),
            Self::SecondToLast => last.saturating_sub(1),
            Self::Last => last,
            Self::Along(along) => ((along * last as f32).round() as usize)
                .max(1)
                .min(last.saturating_sub(1)),
        }
    }
}

/// The least space between two thumbnails in a row.
const THUMBNAIL_GAP: Pixels = px(8.0);

/// A full row for a 1080p camera or a screen of this size: the first
/// thumbnail, five mip levels and the 1×1 one.
const USUAL_ROW_LEN: usize = 7;

/// How many thumbnails fit across a window this wide, never fewer than five.
fn thumbnails_across(window_width: Pixels) -> usize {
    // The settings column is padded by 16px on each side.
    let room = window_width - px(32.0) + THUMBNAIL_GAP;
    ((room / (THUMBNAIL_WIDTH + THUMBNAIL_GAP)) as usize).clamp(5, MAX_THUMBS)
}

/// A row's thumbnails, or `count` placeholders before any have arrived.
fn thumbnail_cells(
    images: &[Arc<RenderImage>],
    height: Pixels,
    count: usize,
    placeholder_bg: Hsla,
    source: Source,
    view: &Entity<SettingsView>,
    (locked, outline): (Option<usize>, Hsla),
) -> Vec<AnyElement> {
    let name = match source {
        Source::Webcam => "webcam-thumbnail",
        Source::Screen => "screen-thumbnail",
    };
    let shown = match images.len() {
        0 => count.min(USUAL_ROW_LEN),
        len => len,
    };
    (0..shown)
        .map(|i| {
            let view = view.clone();
            let clicked = view.clone();
            let moved = view.clone();
            div()
                .id((name, i))
                .flex_shrink_0()
                .cursor_pointer()
                .on_click(move |event, _, cx| {
                    clicked.update(cx, |view, cx| view.click_tile(source, i, event.position(), cx));
                })
                .on_mouse_move(move |event, _, cx| {
                    moved.update(cx, |view, cx| {
                        view.move_hint(HintOn::Tile(source, i), event.position, cx)
                    });
                })
                .on_hover(move |hovered, _, cx| {
                    if *hovered {
                        view.update(cx, |view, cx| view.hover_thumbnail(source, i, cx));
                    }
                })
                .child(thumbnail_cell(
                    images.get(i),
                    height,
                    placeholder_bg,
                    (locked == Some(i)).then_some(outline),
                ))
                .into_any_element()
        })
        .collect()
}

/// Either a row of [`thumbnail_cell`]s, or — while `stale` —
/// `stale_row_placeholder` in their place.
fn thumbnail_row(
    images: &[Arc<RenderImage>],
    height: Pixels,
    count: usize,
    stale: bool,
    placeholder_bg: Hsla,
    source: Source,
    view: &Entity<SettingsView>,
    lock: (Option<usize>, Hsla),
) -> AnyElement {
    if stale {
        return stale_row_placeholder(height, WAITING_NOTE).into_any_element();
    }
    div()
        .min_w(row_min_width())
        .flex()
        .justify_between()
        .children(thumbnail_cells(images, height, count, placeholder_bg, source, view, lock))
        .into_any_element()
}

/// The gap between the webcam and screen rows — its own explicit value,
/// not `#settings-scroll`'s generic `gap_4` between unrelated sections,
/// so [`capture_rows`]'s combined-placeholder height has an exact number
/// to add up to.
const CAPTURE_ROWS_GAP: Pixels = px(16.0);

/// The webcam and screen capture rows together: normally each is
/// [`thumbnail_row`] on its own, but when *neither* has fresh data, two
/// side-by-side "Waiting for a fresh capture…" messages would just say
/// the same thing twice — so this collapses them into one, spanning both
/// rows' combined height. While disabled that one message takes their place
/// at once.
fn capture_rows(
    disabled: bool,
    webcam_images: &[Arc<RenderImage>],
    webcam_stale: bool,
    screen_images: &[Arc<RenderImage>],
    screen_stale: bool,
    [webcam_height, screen_height]: [Pixels; 2],
    (locked, outline): ([Option<usize>; 2], Hsla),
    placeholder_bg: Hsla,
    count: usize,
    view: &Entity<SettingsView>,
    // Laid over the webcam row, which it is about.
    note: Option<Div>,
) -> impl IntoElement {
    let over = view.clone();
    let moved = view.clone();
    let wrapper = div()
        .id("capture-rows")
        .on_mouse_move(move |event, _, cx| {
            moved.update(cx, |view, cx| view.move_hint_between_tiles(event.position, cx));
        })
        .on_hover(move |hovered, _, cx| {
            over.update(cx, |view, cx| view.set_over_thumbnails(*hovered, cx));
        })
        .min_w(row_min_width())
        .flex()
        .flex_col()
        .gap(CAPTURE_ROWS_GAP);
    if disabled || (webcam_stale && screen_stale) {
        let message = if disabled { DISABLED_NOTE } else { WAITING_NOTE };
        let combined_height: Pixels =
            [webcam_height, screen_height, CAPTURE_ROWS_GAP].into_iter().sum();
        wrapper.child(stale_row_placeholder(combined_height, message))
    } else {
        wrapper
            .child(
                div()
                    .relative()
                    .child(thumbnail_row(webcam_images, webcam_height, count, webcam_stale, placeholder_bg, Source::Webcam, view, (locked[0], outline)))
                    .children(note.map(|note| {
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(note)
                    })),
            )
            .child(thumbnail_row(screen_images, screen_height, count, screen_stale, placeholder_bg, Source::Screen, view, (locked[1], outline)))
    }
}

/// How far a key moves a slider's value: an arrow `step`, Page Up/Down ten
/// of them, Home/End the whole range — mirrors the mapping
/// `gpui_base::slider::SliderState`'s own (private) key handling uses,
/// minus the axis/RTL cases our always-horizontal sliders don't hit.
fn slider_key_delta(key: &str, step: f32, min: f32, max: f32) -> Option<f32> {
    match key {
        "left" | "down" => Some(-step),
        "right" | "up" => Some(step),
        "pagedown" => Some(-step * 10.0),
        "pageup" => Some(step * 10.0),
        "home" => Some(-(max - min)),
        "end" => Some(max - min),
        _ => None,
    }
}

/// Wraps a single-value slider in a focus handle we fully own, so a click or
/// drag can retain keyboard focus on it and the arrow/Page/Home/End keys can
/// then adjust it — without this, the mouse can change a slider's value but
/// the keyboard keeps acting on whatever was focused before (or nothing),
/// same bug the old egui window had. The one range-valued slider
/// (`brightness_range`) doesn't use this — see `range_slider`.
///
/// The component-level `Slider` (`gpui_kit::component::slider::Slider`,
/// what `slider` is here) creates its *own* internal focus handle on first
/// render, keyed by its position in the element tree at that moment — which
/// differs from this function's own position, so reconstructing that key
/// from out here to focus the "same" handle doesn't actually land on it (two
/// different handles end up with the same key-tuple but different
/// tree-position prefixes, so they're not the same handle at all; confirmed
/// live — focusing the reconstructed one didn't make arrow keys do
/// anything). There's no public way to hand the component's `Slider` one of
/// our own handles instead, so this sidesteps it rather than the value: it
/// owns focus and keyboard input itself, driving the *same* `SliderState`
/// directly via its public (if `#[doc(hidden)]`) `step_thumb`, which is
/// exactly what the component's hidden handle would have called internally.
fn focusable_slider(
    focus: &FocusHandle,
    state: Entity<SliderState>,
    slider: Slider,
) -> impl IntoElement {
    let click_focus = focus.clone();
    let key_state = state;
    div()
        .track_focus(focus)
        .flex_1()
        .capture_any_mouse_down(move |_, window, cx| window.focus(&click_focus, cx))
        .on_key_down(move |event, window, cx| {
            if event.keystroke.modifiers.modified() {
                return;
            }
            let (step, min, max) = {
                let s = key_state.read(cx);
                (s.step_value(), s.min_value(), s.max_value())
            };
            if let Some(delta) = slider_key_delta(&event.keystroke.key, step, min, max) {
                key_state.update(cx, |s, cx| s.step_thumb(false, delta, window, cx));
            }
        })
        .child(slider)
}

/// Diameter of each thumb in [`range_slider`], and the ring that grows
/// around a focused one — matching `gpui_component::slider::Slider`'s own
/// thumb (`size_4`, a 1rem circle at the default 16px rem) and ring
/// (`THUMB_RING_WIDTH`), so this slider doesn't look out of place next to
/// the library-rendered ones above it.
const RANGE_THUMB_SIZE: Pixels = px(16.0);
const RANGE_TRACK_HEIGHT: Pixels = px(6.0);
const RANGE_RING_WIDTH: Pixels = px(3.0);
/// Height of the row the track and thumbs sit in — taller than the track
/// itself so there's room for the thumbs and a comfortable click target,
/// matching `Slider`'s own `h_6`.
const RANGE_ROW_HEIGHT: Pixels = px(24.0);
/// Opacity of [`range_thumb`]'s focus ring — matching
/// `gpui_component::slider::Slider`'s own `THUMB_RING_OPACITY`: a fully
/// opaque ring border reads as a hard, bright seam with the unstyled gap
/// between it and the thumb showing the track's own color at full strength
/// right next to it (confirmed live: looked like a stray white gap next to
/// the thumb); theirs blends into a soft halo instead.
const RANGE_RING_OPACITY: f32 = 0.5;

/// The themed colors [`range_thumb`] and [`range_slider`] paint with.
#[derive(Clone, Copy)]
struct RangeColors {
    bar: Hsla,
    thumb: Hsla,
    ring: Hsla,
}

/// One thumb of [`range_slider`] — a real `SliderThumb` (drag already
/// wired up by `gpui_base`), given a focus handle of our own and our own
/// keyboard handling, since `gpui_component::slider::Slider` (used for
/// every single-value slider above) has only one shared, internally-owned
/// focus handle for its *end* thumb alone — there is no way to get a
/// second, independently focusable thumb out of it. Building this one
/// directly from `gpui_base`'s lower-level pieces is what makes the low end
/// a real tab stop and a real click target, rather than the Shift+Arrow
/// modifier this replaced.
fn range_thumb(
    state: &Entity<SliderState>,
    start: bool,
    position: f32,
    focus: &FocusHandle,
    focused: bool,
    colors: &RangeColors,
    view: Entity<SettingsView>,
) -> impl IntoElement {
    let RangeColors {
        bar: bar_color,
        thumb: thumb_bg,
        ring: ring_color,
    } = *colors;
    let click_focus = focus.clone();
    let key_state = state.clone();
    SliderThumb::new(state)
        .start(start)
        .track_focus(focus)
        .absolute()
        .top(px((f32::from(RANGE_ROW_HEIGHT) - f32::from(RANGE_THUMB_SIZE)) / 2.0))
        .left(relative(position))
        .ml(px(-f32::from(RANGE_THUMB_SIZE) / 2.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(bar_color.opacity(0.5))
        .w(RANGE_THUMB_SIZE)
        .h(RANGE_THUMB_SIZE)
        .p(px(1.0))
        .capture_any_mouse_down(move |_, window, cx| window.focus(&click_focus, cx))
        // At either end of the track half the thumb hangs past it, where the
        // track doesn't see the press.
        .capture_any_mouse_down(move |event, _, cx| {
            if event.button == MouseButton::Left {
                let end = if start { RangeEnd::Min } else { RangeEnd::Max };
                view.update(cx, |view, cx| {
                    view.held_range_end = Some(end);
                    cx.notify();
                });
            }
        })
        .on_key_down(move |event, window, cx| {
            if event.keystroke.modifiers.modified() {
                return;
            }
            let (step, min, max) = {
                let s = key_state.read(cx);
                (s.step_value(), s.min_value(), s.max_value())
            };
            if let Some(delta) = slider_key_delta(&event.keystroke.key, step, min, max) {
                key_state.update(cx, |s, cx| s.step_thumb(start, delta, window, cx));
            }
        })
        .when(focused, |this| {
            this.child(
                div()
                    .absolute()
                    .top(-RANGE_RING_WIDTH)
                    .left(-RANGE_RING_WIDTH)
                    .right(-RANGE_RING_WIDTH)
                    .bottom(-RANGE_RING_WIDTH)
                    .rounded_full()
                    .border(RANGE_RING_WIDTH)
                    .border_color(ring_color.opacity(RANGE_RING_OPACITY)),
            )
        })
        .child(div().flex_shrink_0().size_full().rounded_full().bg(thumb_bg))
}

/// A range slider with each thumb independently focusable (by Tab or by
/// clicking it directly) and independently steppable with the keyboard —
/// unlike `focusable_slider`, which (like the component library's own
/// `Slider`) can only ever move one end with the keyboard. Built from
/// `gpui_base`'s lower-level `SliderTrack`/`SliderThumb` rather than
/// `gpui_component::slider::Slider`, since that only exposes one focus
/// handle, shared, for the end thumb alone.
/// Whether a click at `position` on [`range_slider`]'s track landed nearer
/// its start thumb than its end one — the same test `SliderTrack`'s own
/// (private) `is_nearer_start` makes, reimplemented here since it isn't
/// public: unlike that one, this doesn't *move* a thumb, only decides which
/// of our two external handles a click should focus (see `range_slider`'s
/// own extra `on_mouse_down`), so the ring shows up for a drag started
/// anywhere on the track, not just one started exactly on a thumb.
/// An end of the brightness range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RangeEnd {
    Min,
    Max,
}

fn range_track_nearer_start(
    bounds: Bounds<Pixels>,
    start_pct: f32,
    end_pct: f32,
    position: Point<Pixels>,
) -> bool {
    let total = bounds.size.width;
    if total <= px(0.) {
        return false;
    }
    let offset = position.x - bounds.left();
    let frac = offset.clamp(px(0.), total) / total;
    let center = (end_pct - start_pct) / 2.0 + start_pct;
    frac < center
}

fn range_slider(
    state: &Entity<SliderState>,
    start_focus: &FocusHandle,
    end_focus: &FocusHandle,
    window: &Window,
    cx: &mut Context<SettingsView>,
) -> impl IntoElement {
    let percentage = state.read(cx).percentage();
    let colors = RangeColors {
        bar: cx.theme().tokens.slider_bar.into(),
        thumb: cx.theme().tokens.slider_thumb.into(),
        ring: cx.theme().ring,
    };
    let start_focused = start_focus.is_focused(window);
    let end_focused = end_focus.is_focused(window);

    let release = window.listener_for(&cx.entity(), |view, _: &MouseUpEvent, _, cx| {
        view.held_range_end = None;
        cx.notify();
    });
    let release = Rc::new(release);
    let release_outside = Rc::clone(&release);

    SliderTrack::new(state)
        .axis(Axis::Horizontal)
        .flex_1()
        .relative()
        .h(RANGE_ROW_HEIGHT)
        // `gpui_component::slider::Slider` wires these same two itself —
        // `SliderTrack`/`SliderThumb` don't on their own. Without them
        // `SliderState::dragging` never clears and `SliderEvent::Release`
        // never fires for a mouse drag, which is the *only* event
        // `SettingsView`'s subscription saves on — so a mouse-dragged value
        // visibly moved but silently never reached disk (a keyboard step
        // always emits `Release` too, via a different path, and so was
        // never affected).
        .on_mouse_up(
            MouseButton::Left,
            window.listener_for(state, |state, _, _, cx| state.handle_release(cx)),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            window.listener_for(state, |state, _, _, cx| state.handle_release(cx)),
        )
        .on_mouse_up(MouseButton::Left, move |e, window, cx| release(e, window, cx))
        .on_mouse_up_out(MouseButton::Left, move |e, window, cx| release_outside(e, window, cx))
        // On the way down, as a thumb stops the press from coming back up.
        .capture_any_mouse_down({
            let state = state.clone();
            let view = cx.entity();
            move |event, _, cx| {
                if event.button != MouseButton::Left {
                    return;
                }
                let s = state.read(cx);
                let (bounds, percentage) = (s.bounds(), s.percentage());
                let nearer_start =
                    range_track_nearer_start(bounds, percentage.start, percentage.end, event.position);
                view.update(cx, |view, cx| {
                    view.held_range_end = Some(if nearer_start { RangeEnd::Min } else { RangeEnd::Max });
                    cx.notify();
                });
            }
        })
        // In *addition* to `SliderTrack`'s own built-in mouse-down (which
        // jumps the nearer thumb to the click) — multiple `on_mouse_down`
        // handlers on one element all fire, they don't replace each other
        // (confirmed in gpui's own source: it's a `Vec`, not a single
        // slot) — so this doesn't disturb that; it only focuses whichever
        // of our two external handles is nearer, so a drag started
        // anywhere on the track (not just exactly on a thumb) shows that
        // thumb's ring too.
        .on_mouse_down(MouseButton::Left, {
            let start_focus = start_focus.clone();
            let end_focus = end_focus.clone();
            let state = state.clone();
            move |event, window, cx| {
                let (bounds, percentage) = {
                    let s = state.read(cx);
                    (s.bounds(), s.percentage())
                };
                let nearer_start =
                    range_track_nearer_start(bounds, percentage.start, percentage.end, event.position);
                window.focus(if nearer_start { &start_focus } else { &end_focus }, cx);
            }
        })
        .child(
            // `SliderIndicator`, not a plain `div()`: its `on_prepaint` is
            // the *only* thing that ever calls `SliderState::set_bounds` —
            // without it `state.bounds` stays `Bounds::default()` (all
            // zero) forever, and `update_value_by_position`'s percentage
            // math divides by that zero width, producing NaN; `f32::min`/
            // `max` both return the *other*, non-NaN argument, so every
            // click or drag silently resolved to `max` — confirmed live:
            // mousing down the start thumb snapped the whole range to
            // 100%-100% and nothing could move it off that again. Giving it
            // the same geometry and styling as the old plain `div()` fixes
            // both the visual (unchanged) and the bug (bounds now track the
            // real, laid-out track).
            SliderIndicator::new(state)
                .absolute()
                .top(px((f32::from(RANGE_ROW_HEIGHT) - f32::from(RANGE_TRACK_HEIGHT)) / 2.0))
                .w_full()
                .h(RANGE_TRACK_HEIGHT)
                .rounded_full()
                .bg(colors.bar.opacity(0.2))
                .child(
                    div()
                        .absolute()
                        .h_full()
                        .left(relative(percentage.start))
                        .right(relative(1.0 - percentage.end))
                        .rounded_full()
                        .bg(colors.bar),
                ),
        )
        .child(range_thumb(
            state,
            true,
            percentage.start,
            start_focus,
            start_focused,
            &colors,
            cx.entity(),
        ))
        .child(range_thumb(
            state,
            false,
            percentage.end,
            end_focus,
            end_focused,
            &colors,
            cx.entity(),
        ))
}

/// TEMPORARY — the preset theme JSON files gpui-kit's own demo site picks
/// from (github.com/longbridge/gpui-kit, `themes/`), which the `gpui-kit`
/// and `gpui-component` crates we depend on don't bundle — only their two
/// defaults (`Default Light`/`Default Dark`) ship on crates.io. Loaded into
/// the registry once at startup by `load_bundled_themes` (called from
/// `main.rs`) so `theme_picker_panel` has more than two entries to list.
/// Repo is Apache-2.0 (`LICENSE-APACHE`); these are redistributed under that
/// license, credit: GPUI Kit (longbridge).
///
/// Remove this, `load_bundled_themes`, the `assets/themes/` directory,
/// `theme_picker_panel`, the `theme_picker_focus` field, and the panel's one
/// call site in `render`, all together, once a theme's settled on for good.
const BUNDLED_THEME_JSON: &[&str] = &[
    include_str!("../assets/themes/adventure.json"),
    include_str!("../assets/themes/alduin.json"),
    include_str!("../assets/themes/asciinema.json"),
    include_str!("../assets/themes/aurora.json"),
    include_str!("../assets/themes/ayu.json"),
    include_str!("../assets/themes/catppuccin.json"),
    include_str!("../assets/themes/everforest.json"),
    include_str!("../assets/themes/fahrenheit.json"),
    include_str!("../assets/themes/flexoki.json"),
    include_str!("../assets/themes/gruvbox.json"),
    include_str!("../assets/themes/harper.json"),
    include_str!("../assets/themes/hybrid.json"),
    include_str!("../assets/themes/jellybeans.json"),
    include_str!("../assets/themes/kibble.json"),
    include_str!("../assets/themes/macos-classic.json"),
    include_str!("../assets/themes/mellifluous.json"),
    include_str!("../assets/themes/molokai.json"),
    include_str!("../assets/themes/solarized.json"),
    include_str!("../assets/themes/spaceduck.json"),
    include_str!("../assets/themes/tokyonight.json"),
    include_str!("../assets/themes/twilight.json"),
];

/// Registers every preset in [`BUNDLED_THEME_JSON`] so the (temporary)
/// theme picker has them to list, in addition to the two defaults
/// `gpui_component::theme::init` (called by `gpui_kit::init`) already
/// registered. Call once at startup, after that init.
pub(crate) fn load_bundled_themes(cx: &mut App) {
    for json in BUNDLED_THEME_JSON {
        if let Err(e) = ThemeRegistry::global_mut(cx).load_themes_from_str(json) {
            eprintln!("nitwit-app: failed to load a bundled theme preset: {e:#}");
        }
    }
}

/// Applies `config` as the active theme (its own mode's slot, light or
/// dark) and switches to that mode, the way `Theme::change` switches mode
/// alone — `Theme::apply_config` (the half of this `Theme` does expose
/// publicly) only does the first part.
fn apply_named_theme(config: &Rc<ThemeConfig>, cx: &mut App) {
    let mode = config.mode;
    Theme::update(cx, |theme| {
        theme.apply_config(config);
        theme.mode = mode;
    });
}

/// Applies `config`, like [`apply_named_theme`], except when
/// `match_switch_thumb_to_slider` is set: then, right after, the Switch
/// thumb color is copied from whatever the Slider thumb actually resolved
/// to for this theme.
///
/// A lot of the bundled presets set `slider.thumb.background` but never
/// touch `switch.thumb.background` at all — Fahrenheit, for instance,
/// gives its slider thumb a pale yellow but leaves the Switch's own
/// circle at its (unrelated) default — so the two controls end up
/// visibly inconsistent even though the preset clearly intended a
/// colored thumb throughout. This reads the *resolved* `tokens.slider_thumb`
/// rather than the raw, possibly-absent `colors.slider_thumb` config
/// field, so it still works for a preset that only gets its slider-thumb
/// color through `gpui_component`'s own fallback chain rather than an
/// explicit override.
///
/// This mutates `Theme::tokens` directly, *after* a normal
/// `apply_named_theme`, rather than cloning `config` and overriding its
/// `colors` before applying it: `Theme::apply_config` stores the exact
/// `Rc<ThemeConfig>` it's given as the new `dark_theme`/`light_theme`, so
/// applying a mutated clone would permanently replace the real preset
/// with the overridden one there — meaning turning this override back
/// off would just re-apply that same baked-in override forever, with no
/// way back short of picking a different theme and back again (this was
/// a real, reported bug with the clone-and-override version of this
/// function). Mutating `tokens` afterward never touches
/// `dark_theme`/`light_theme`, so the pristine original config is always
/// what a later re-application — including turning this override back
/// off — starts from.
fn apply_theme_config(config: &Rc<ThemeConfig>, match_switch_thumb_to_slider: bool, cx: &mut App) {
    apply_named_theme(config, cx);
    if match_switch_thumb_to_slider {
        Theme::update(cx, |theme| {
            theme.tokens.switch_thumb = theme.tokens.slider_thumb;
        });
    }
}

/// The registry's own neutral default for `mode` — "Default Light" or
/// "Default Dark" by name. The picker's System/Light/Dark entries resolve to
/// this rather than whatever named preset [`apply_named_theme`] last left
/// sitting in `Theme`'s light/dark slot (`apply_config` overwrites that slot
/// in place, named theme and all), so picking "Dark" always means the same
/// thing regardless of what was picked before.
fn default_theme_config(mode: ThemeMode, cx: &App) -> Option<Rc<ThemeConfig>> {
    let name = if mode.is_dark() { "Default Dark" } else { "Default Light" };
    ThemeRegistry::global(cx).themes().get(name).cloned()
}

/// Applies the registry's own neutral default for `mode` — see
/// `default_theme_config` and `apply_theme_config`. Falls back to a plain
/// mode flip (which is what `Theme::change` already does, and all it does)
/// on the unlikely chance the registry's own bundled default is somehow
/// missing.
fn apply_system_mode(mode: ThemeMode, match_switch_thumb_to_slider: bool, cx: &mut App) {
    match default_theme_config(mode, cx) {
        Some(config) => apply_theme_config(&config, match_switch_thumb_to_slider, cx),
        None => Theme::change(mode, None, cx),
    }
}

/// Applies the saved theme choice at startup. Returns whether the picker
/// should be following the system: true for a saved "System" choice, and
/// also if the saved theme's name is no longer in the registry.
pub fn apply_saved_theme(prefs: &crate::theme_prefs::ThemePrefs, cx: &mut App) -> bool {
    let Some(name) = prefs.theme.as_deref() else {
        return true;
    };
    let config = ThemeRegistry::global(cx).themes().get(name).cloned();
    match config {
        Some(config) => {
            apply_theme_config(&config, prefs.match_switch_thumb_to_slider, cx);
            false
        }
        None => true,
    }
}

/// Whether `name` is one of the registry's own two bundled defaults — the
/// picker's Light/Dark shortcuts already cover these, so its scrollable list
/// of everything else leaves them out rather than listing them twice.
fn is_default_theme_name(name: &str) -> bool {
    matches!(name, "Default Light" | "Default Dark")
}

/// Whether a theme's name is exactly `expected` — a plain `&str` parameter
/// so a `&SharedString` argument deref-coerces at the call site, rather than
/// requiring `SharedString: PartialEq<str>` directly at every comparison.
fn theme_name_is(name: &str, expected: &str) -> bool {
    name == expected
}

/// A theme's approximate background darkness, 0 (black) to 1 (white), from
/// its own declared `background` color — read directly from the preset's
/// raw hex rather than gpui-component's resolved token, since computing the
/// latter without actually switching the live theme to it isn't exposed
/// publicly. Themes that don't declare one (most presets only style one
/// mode's half) fall back to a value typical of their `mode`, so they still
/// land on the correct end of the list.
fn theme_darkness(config: &ThemeConfig) -> f32 {
    config
        .colors
        .background
        .as_deref()
        .and_then(parse_hex_luminance)
        .unwrap_or(if config.mode.is_dark() { 0.1 } else { 0.9 })
}

/// Parses a `#rgb` or `#rrggbb` hex color into 0..1 relative luminance.
fn parse_hex_luminance(hex: &str) -> Option<f32> {
    let hex = hex.trim().strip_prefix('#')?;
    let expand = |c: char| u8::from_str_radix(&c.to_string().repeat(2), 16).ok();
    let (r, g, b) = match hex.len() {
        6 => (
            u8::from_str_radix(&hex[0..2], 16).ok()?,
            u8::from_str_radix(&hex[2..4], 16).ok()?,
            u8::from_str_radix(&hex[4..6], 16).ok()?,
        ),
        3 => {
            let mut chars = hex.chars();
            (
                expand(chars.next()?)?,
                expand(chars.next()?)?,
                expand(chars.next()?)?,
            )
        }
        _ => return None,
    };
    Some((0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0)
}

/// Every registered theme, darkest background first — the order the
/// (temporary) theme picker lists and cycles through them in.
fn themes_by_darkness(cx: &App) -> Vec<Rc<ThemeConfig>> {
    let mut themes: Vec<Rc<ThemeConfig>> = ThemeRegistry::global(cx)
        .sorted_themes()
        .into_iter()
        .cloned()
        .collect();
    themes.sort_by(|a, b| {
        theme_darkness(a)
            .partial_cmp(&theme_darkness(b))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    themes
}

/// Every registered theme *besides* the two bundled defaults (see
/// `is_default_theme_name`), darkest background first and grouped by mode —
/// every dark-mode theme, then every light-mode one — what the picker's
/// scrollable list shows below its System/Light/Dark shortcuts, under a
/// "Dark"/"Light" header apiece (see `theme_picker_panel`). Each bucket
/// keeps `themes_by_darkness`'s own relative order (a `filter` is stable),
/// so it's still darkest-first within the group.
fn named_themes_grouped(cx: &App) -> (Vec<Rc<ThemeConfig>>, Vec<Rc<ThemeConfig>>) {
    let mut dark = Vec::new();
    let mut light = Vec::new();
    for config in themes_by_darkness(cx) {
        if is_default_theme_name(&config.name) {
            continue;
        }
        if config.mode.is_dark() {
            dark.push(config);
        } else {
            light.push(config);
        }
    }
    (dark, light)
}

/// TEMPORARY — the background KWin (KDE's compositor) actually paints this
/// window's titlebar with, read directly from the user's own color scheme
/// rather than through any theme GPUI knows about: on Wayland the titlebar
/// is server-side-decorated (KWin draws it, outside the app's own
/// rendering — confirmed from `gpui_platform_linux`'s use of the standard
/// `xdg_decoration` protocol), so there's no GPUI API that reports its
/// color.
///
/// `[Colors:Window] BackgroundAlternate` in `kdeglobals`, not the
/// legacy-looking `[WM] activeBackground` this used to read: the two
/// usually look close but aren't the same value, confirmed by color-picking
/// a real screenshot's titlebar pixels (41,44,48) against both —
/// `BackgroundAlternate` matched exactly, `[WM] activeBackground` (39,44,49)
/// didn't. Breeze's window decoration apparently takes its titlebar color
/// from the general `Colors:Window` color set (the same one used for e.g. a
/// list's alternating-row background) rather than the older `[WM]` group,
/// which newer KDE versions appear to keep around mostly for apps that
/// don't use the newer color-scheme system. KDE-specific either way (no
/// equivalent generic freedesktop portal key exists for this, only for
/// light/dark preference and accent color), and read fresh each call rather
/// than cached, since it's a small file and this isn't a hot path.
fn detect_kde_titlebar_bg() -> Option<Rgba> {
    let path = std::env::var_os("HOME").map(std::path::PathBuf::from)?.join(".config/kdeglobals");
    let content = std::fs::read_to_string(path).ok()?;
    let mut in_section = false;
    for line in content.lines() {
        let line = line.trim();
        if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_section = section == "Colors:Window";
            continue;
        }
        if !in_section {
            continue;
        }
        let Some(value) = line.strip_prefix("BackgroundAlternate=") else {
            continue;
        };
        let mut parts = value.split(',').map(|p| p.trim().parse::<u32>());
        let (Some(Ok(r)), Some(Ok(g)), Some(Ok(b))) = (parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        return Some(rgb((r << 16) | (g << 8) | b));
    }
    None
}

/// One entry of the (temporary) theme picker: the three fixed shortcuts
/// above its divider, or a named preset below it. "Anything besides System
/// is a manual override" — only `System` turns live tracking back on; even
/// `Light`/`Dark`, despite each naming a mode the desktop might currently
/// prefer anyway, pin to that mode by hand (see `PickerEntry::apply`).
enum PickerEntry {
    /// Follows the desktop's own light/dark preference live — see
    /// `SettingsView::theme_follows_system`.
    System,
    /// The registry's bundled "Default Light", regardless of the desktop's
    /// current preference.
    Light,
    /// The registry's bundled "Default Dark", regardless of the desktop's
    /// current preference.
    Dark,
    /// A named preset from the registry (anything but the two defaults —
    /// see `is_default_theme_name`).
    Named(Rc<ThemeConfig>),
}

impl PickerEntry {
    /// The fixed shortcut at `index` (0, 1 or 2) — see `picker_entries`.
    fn shortcut(index: usize) -> Self {
        match index {
            0 => PickerEntry::System,
            1 => PickerEntry::Light,
            2 => PickerEntry::Dark,
            _ => unreachable!("only 3 fixed shortcuts"),
        }
    }

    fn label(&self) -> SharedString {
        match self {
            PickerEntry::System => "System".into(),
            PickerEntry::Light => "Light".into(),
            PickerEntry::Dark => "Dark".into(),
            PickerEntry::Named(config) => config.name.clone(),
        }
    }

    /// Whether this entry is the one currently in effect, given whether the
    /// picker currently follows the system and the active theme's own mode
    /// and name.
    fn is_active(&self, follows_system: bool, mode: ThemeMode, name: &SharedString) -> bool {
        match self {
            PickerEntry::System => follows_system,
            // Not just "the active mode is Light/Dark": that was also true
            // for e.g. Everforest Light, lighting up this shortcut instead
            // of its own row below — these match only the registry's own
            // neutral default for that mode, the specific theme this
            // shortcut itself applies (see `PickerEntry::apply`).
            PickerEntry::Light => {
                !follows_system && !mode.is_dark() && theme_name_is(name, "Default Light")
            }
            PickerEntry::Dark => {
                !follows_system && mode.is_dark() && theme_name_is(name, "Default Dark")
            }
            PickerEntry::Named(config) => {
                !follows_system && config.mode == mode && &config.name == name
            }
        }
    }

    /// Applies this entry as the active theme, and sets `follows_system`
    /// accordingly.
    fn apply(
        &self,
        follows_system: &Rc<Cell<bool>>,
        match_switch_thumb_to_slider: bool,
        window: &Window,
        cx: &mut App,
    ) {
        match self {
            PickerEntry::System => {
                follows_system.set(true);
                apply_system_mode(ThemeMode::from(window.appearance()), match_switch_thumb_to_slider, cx);
            }
            PickerEntry::Light => {
                follows_system.set(false);
                apply_system_mode(ThemeMode::Light, match_switch_thumb_to_slider, cx);
            }
            PickerEntry::Dark => {
                follows_system.set(false);
                apply_system_mode(ThemeMode::Dark, match_switch_thumb_to_slider, cx);
            }
            PickerEntry::Named(config) => {
                follows_system.set(false);
                apply_theme_config(config, match_switch_thumb_to_slider, cx);
            }
        }
        let saved_name = match self {
            PickerEntry::System => None,
            PickerEntry::Light => Some("Default Light".to_string()),
            PickerEntry::Dark => Some("Default Dark".to_string()),
            PickerEntry::Named(config) => Some(config.name.to_string()),
        };
        crate::theme_prefs::update(cx, |p| p.theme = saved_name);
    }
}

/// Every entry the (temporary) theme picker lists and cycles through, in
/// order: the three fixed shortcuts, then every other registered theme,
/// darkest background first.
fn picker_entries(cx: &App) -> Vec<PickerEntry> {
    let mut entries: Vec<PickerEntry> = (0..3).map(PickerEntry::shortcut).collect();
    let (dark, light) = named_themes_grouped(cx);
    entries.extend(dark.into_iter().map(PickerEntry::Named));
    entries.extend(light.into_iter().map(PickerEntry::Named));
    entries
}

/// A "Dark"/"Light" label above its group of named presets in the picker's
/// scrollable list. `extra_margin` (only on "Light") adds visible breathing
/// room above it — without it the Dark/Light divide was hard to spot while
/// scrolling past, just one more faint row among many.
fn theme_group_header(label: &'static str, extra_margin: bool) -> impl IntoElement {
    div()
        .when(extra_margin, |d| d.mt_2())
        .pt_1()
        .px_2()
        .text_xs()
        .text_color(rgb(0x888888))
        .child(label)
}

/// How many named presets are in each of `named_themes_grouped`'s two
/// buckets — used both to decide which header(s) the picker's scrollable
/// list needs and, in `picker_list_child_slot`, to keep `ScrollHandle`'s
/// item indices (which count every child, headers included) lined up with
/// `PickerEntry`'s own flat, header-free indices.
fn picker_group_counts(cx: &App) -> (usize, usize) {
    let (dark, light) = named_themes_grouped(cx);
    (dark.len(), light.len())
}

/// Maps a named entry's position among `picker_entries`'s named entries
/// alone (`rel_index`, i.e. its index there minus the 3 fixed shortcuts) to
/// its actual child slot in the picker's rendered scrollable list, which
/// also contains a "Dark" and/or "Light" header row interspersed — see
/// `theme_picker_panel`.
fn picker_list_child_slot(rel_index: usize, dark_count: usize, light_count: usize) -> usize {
    if dark_count == 0 {
        return rel_index + 1; // the list opens with "Light"'s own header
    }
    if rel_index < dark_count || light_count == 0 {
        return rel_index + 1; // past only the "Dark" header
    }
    rel_index + 2 // past both headers
}

/// The picker's own colors — a fixed System-style (OS light/dark) palette,
/// deliberately *not* drawn from `cx.theme()`: its job is choosing a theme
/// for the rest of the app, so it neither restyles itself as choices scroll
/// past nor reacts to the "Use titlebar background color" / "Theme Switches like
/// Sliders" overrides that sit inside it.
struct PickerPalette {
    bg: Hsla,
    fg: Hsla,
    muted: Hsla,
    border: Hsla,
    selected_bg: Hsla,
    selected_fg: Hsla,
}

impl PickerPalette {
    /// The registry's own neutral Default Dark / Default Light colors.
    fn for_system(dark: bool) -> Self {
        let c = if dark { ThemeColor::dark() } else { ThemeColor::light() };
        Self {
            bg: c.background,
            fg: c.foreground,
            muted: c.muted_foreground,
            border: c.border,
            selected_bg: c.primary,
            selected_fg: c.primary_foreground,
        }
    }
}

/// NumPad -/+ steps the active theme through the picker's
/// entries, wherever keyboard focus happens to be.
fn cycle_theme_on_key(
    event: &KeystrokeEvent,
    scroll: &ScrollHandle,
    theme_follows_system: &Rc<Cell<bool>>,
    match_switch_thumb_to_slider: &Rc<Cell<bool>>,
    window: &mut Window,
    cx: &mut App,
) {
    if event.keystroke.modifiers.modified() {
        return;
    }
    // "add"/"subtract" are gpui's names for the NumPad +/- keys (it strips
    // XKB's "kp_" prefix from "kp_add"/"kp_subtract").
    let Some(step) = (match event.keystroke.key.as_str() {
        "subtract" => Some(-1isize),
        "add" => Some(1isize),
        _ => None,
    }) else {
        return;
    };
    let entries = picker_entries(cx);
    if entries.is_empty() {
        return;
    }
    let theme = cx.theme();
    let mode = theme.mode;
    let name = if mode.is_dark() {
        theme.dark_theme.name.clone()
    } else {
        theme.light_theme.name.clone()
    };
    let follows_system = theme_follows_system.get();
    let current_index = entries
        .iter()
        .position(|e| e.is_active(follows_system, mode, &name))
        .unwrap_or(0);
    let len = entries.len() as isize;
    let next_index = (current_index as isize + step).rem_euclid(len) as usize;
    entries[next_index].apply(theme_follows_system, match_switch_thumb_to_slider.get(), window, cx);
    if next_index >= 3 {
        let (dark_count, light_count) = picker_group_counts(cx);
        scroll.scroll_to_item(picker_list_child_slot(next_index - 3, dark_count, light_count));
    }
    // The theme changed under every view; repaint them all.
    window.refresh();
}

/// A switch drawn from the picker's own fixed System palette — the library
/// `Switch` takes its colors from the active theme, which is exactly what
/// the picker is meant to stand apart from.
fn picker_switch(
    id: &'static str,
    label: &'static str,
    checked: bool,
    enabled: bool,
    p: &PickerPalette,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let (track_w, track_h, thumb) = (px(32.0), px(18.0), px(14.0));
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .py_1()
        .when(!enabled, |d| d.opacity(0.5))
        .when(enabled, |d| d.cursor_pointer().on_click(on_toggle))
        .child(
            div()
                .w(track_w)
                .h(track_h)
                .flex_shrink_0()
                .rounded_full()
                .flex()
                .items_center()
                .px(px(2.0))
                .bg(if checked { p.selected_bg } else { p.border })
                .when(checked, |d| d.justify_end())
                .child(div().size(thumb).rounded_full().bg(if checked { p.selected_fg } else { p.fg })),
        )
        .child(div().text_sm().text_color(p.fg).child(label))
}

impl SettingsView {
    /// Opens the sheet on whichever tab it was left on, with what's in use in view.
    fn open_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        open_theme_sheet(window, cx);
        if self.picker_on_fonts {
            self.reveal_font(window, cx);
        } else {
            self.reveal_theme(window, cx);
        }
    }

    /// Centers the theme in use in the list, unless it is one of the shortcuts.
    fn reveal_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let theme = cx.theme();
        let mode = theme.mode;
        let name = if mode.is_dark() {
            theme.dark_theme.name.clone()
        } else {
            theme.light_theme.name.clone()
        };
        let follows_system = self.theme_follows_system.get();
        let active = picker_entries(cx)
            .iter()
            .position(|e| e.is_active(follows_system, mode, &name));
        if let Some(named) = active.and_then(|index| index.checked_sub(3)) {
            let (dark_count, light_count) = picker_group_counts(cx);
            let row = picker_list_child_slot(named, dark_count, light_count);
            center_row(self.theme_scroll.clone(), row, 1, window);
        }
        cx.notify();
    }

    /// Clears the font search and centers the family in use in the list.
    fn reveal_font(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.font_search.update(cx, |search, cx| search.set_value("", window, cx));
        let custom = crate::fonts::families(FontSource::Custom, cx);
        let (families, current) = if self.picking_mono {
            (crate::fonts::monospace(cx), custom.mono)
        } else {
            (crate::fonts::installed(cx), custom.ui)
        };
        if let Some(row) = families.iter().position(|f| Some(f) == current.as_ref()) {
            center_row(self.font_scroll.clone(), row, 1, window);
        }
        cx.notify();
    }
}

/// Scrolls `row` to the middle of the list, or as near as its ends allow.
/// Rows can only be measured once drawn, so this lets `frames` go by first.
fn center_row(scroll: ScrollHandle, row: usize, frames: u8, window: &mut Window) {
    window.on_next_frame(move |window, _| {
        if frames > 0 {
            center_row(scroll, row, frames - 1, window);
        } else if let Some(item) = scroll.bounds_for_item(row) {
            let y = scroll.bounds().center().y - item.center().y;
            scroll.set_offset(point(px(0.0), y.clamp(-scroll.max_offset().y, px(0.0))));
            window.refresh();
        }
    });
}

/// The picker's two tabs, underlined like the window's own.
fn picker_tabs(on_fonts: bool, p: &PickerPalette, cx: &mut Context<SettingsView>) -> impl IntoElement {
    let tab = |fonts: bool, id: &'static str, label: &'static str, cx: &mut Context<SettingsView>| {
        let active = fonts == on_fonts;
        div()
            .id(id)
            .px_3()
            .py_1()
            .text_sm()
            .cursor_pointer()
            .border_b_2()
            .border_color(if active { p.selected_bg } else { gpui_kit::transparent_black() })
            .text_color(if active { p.fg } else { p.muted })
            .on_click(cx.listener(move |view, _, window, cx| {
                view.picker_on_fonts = fonts;
                if fonts {
                    view.reveal_font(window, cx);
                } else {
                    view.reveal_theme(window, cx);
                }
            }))
            .child(label)
    };
    div()
        .flex()
        .border_b_1()
        .border_color(p.border)
        .child(tab(false, "picker-tab-theme", "Theme", cx))
        .child(tab(true, "picker-tab-fonts", "Fonts", cx))
}

/// The picker's Fonts tab: the three sources, each showing what it would
/// give, and under Custom one searchable list for either family.
fn fonts_tab(view: &SettingsView, p: &PickerPalette, cx: &mut Context<SettingsView>) -> Vec<AnyElement> {
    let chosen = crate::theme_prefs::get(cx).font_source;
    let source_row = |source: FontSource, id: &'static str, label: &'static str, cx: &mut Context<SettingsView>| {
        let checked = source == chosen;
        let families = crate::fonts::families(source, cx);
        let names = [families.ui, families.mono].into_iter().flatten().collect::<Vec<_>>().join(" · ");
        div()
            .id(id)
            .flex()
            .items_start()
            .gap_2()
            .py_0p5()
            .cursor_pointer()
            .on_click(cx.listener(move |view, _, window, cx| {
                crate::theme_prefs::update(cx, |p| p.font_source = source);
                crate::fonts::apply(cx);
                if source == FontSource::Custom {
                    view.reveal_font(window, cx);
                }
            }))
            .child(
                div()
                    .mt(px(3.0))
                    .size(px(14.0))
                    .flex_shrink_0()
                    .rounded_full()
                    .border_1()
                    .border_color(if checked { p.selected_bg } else { p.muted })
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(checked, |d| d.child(div().size(px(8.0)).rounded_full().bg(p.selected_bg))),
            )
            .child(
                div()
                    .min_w(px(0.0))
                    .child(div().text_sm().text_color(p.fg).child(label))
                    // Custom shows its own below.
                    .when(source != FontSource::Custom, |d| {
                        d.child(div().text_xs().text_color(p.muted).child(names))
                    }),
            )
            .into_any_element()
    };
    let mut parts = vec![
        source_row(FontSource::Desktop, "font-desktop", "Desktop", cx),
        source_row(FontSource::Fontconfig, "font-fontconfig", "Fontconfig", cx),
        source_row(FontSource::Custom, "font-custom", "Custom", cx),
    ];
    if chosen != FontSource::Custom {
        return parts;
    }

    let custom = crate::fonts::families(FontSource::Custom, cx);
    let picking_mono = view.picking_mono;
    let current = if picking_mono { custom.mono.clone() } else { custom.ui.clone() };
    // Which of the two the list below picks.
    let which = |mono: bool, id: &'static str, label: &'static str, name: Option<SharedString>, cx: &mut Context<SettingsView>| {
        let active = mono == picking_mono;
        div()
            .id(id)
            .flex_1()
            .min_w(px(0.0))
            .px_2()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(if active { p.selected_bg } else { p.border })
            .cursor_pointer()
            .on_click(cx.listener(move |view, _, window, cx| {
                view.picking_mono = mono;
                view.reveal_font(window, cx);
            }))
            .child(div().text_xs().text_color(p.muted).child(label))
            .child(div().text_xs().truncate().text_color(p.fg).children(name))
    };
    parts.push(
        div()
            .flex()
            .gap_1()
            .child(which(false, "font-pick-ui", "Interface", custom.ui, cx))
            .child(which(true, "font-pick-mono", "Monospace", custom.mono, cx))
            .into_any_element(),
    );
    parts.push(
        div()
            .border_1()
            .border_color(p.border)
            .rounded_md()
            .text_color(p.fg)
            .child(Input::new(&view.font_search).appearance(false))
            .into_any_element(),
    );

    let query = view.font_search.read(cx).value().to_lowercase();
    let families = if picking_mono { crate::fonts::monospace(cx) } else { crate::fonts::installed(cx) };
    let hover_bg = p.fg.opacity(0.12);
    let (selected_bg, selected_fg) = (p.selected_bg, p.selected_fg);
    let rows = families
        .into_iter()
        .filter(|family| family.to_lowercase().contains(&query))
        .enumerate()
        .map(|(index, family)| {
            let is_current = Some(&family) == current.as_ref();
            let picked = family.to_string();
            div()
                .id(("font-row", index))
                .flex_shrink_0()
                .text_xs()
                .px_2()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .when(is_current, |row| row.bg(selected_bg).text_color(selected_fg))
                .when(!is_current, |row| row.hover(|h| h.bg(hover_bg)))
                .on_click(move |_, _, cx| {
                    let picked = Some(picked.clone());
                    crate::theme_prefs::update(cx, |p| match picking_mono {
                        true => p.font_mono = picked,
                        false => p.font_ui = picked,
                    });
                    crate::fonts::apply(cx);
                })
                .child(family)
        });
    parts.push(
        div()
            .id("font-list")
            .track_scroll(&view.font_scroll)
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .children(rows)
            .into_any_element(),
    );
    parts
}

/// Approximate height of the sheet's title row, in logical pixels.
const SHEET_TITLE_ROW: f32 = 44.0;

/// Opens the theme picker in a full-window-height sheet (the sheet's own
/// default leaves a title-bar-sized gap above it, zeroed here).
fn open_theme_sheet(window: &mut Window, cx: &mut Context<SettingsView>) {
    Theme::update(cx, |theme| theme.sheet.margin_top = px(0.));
    let entity = cx.weak_entity();
    window.open_sheet(cx, move |sheet, window, cx| {
        let Some(entity) = entity.upgrade() else {
            return sheet;
        };
        let dark = ThemeMode::from(window.appearance()).is_dark();
        // The sheet's body scrolls as a whole and gives its content no
        // bounded height to fill, so pin the panel's height from the
        // viewport instead (minus roughly the sheet's title row — a little
        // short is harmless, it just leaves blank space under the list).
        let panel_height = window.viewport_size().height - px(SHEET_TITLE_ROW);
        let p = PickerPalette::for_system(dark);
        let (bg, fg, border) = (p.bg, p.fg, p.border);
        entity.update(cx, |view, cx| {
            let fonts = view
                .picker_on_fonts
                .then(|| fonts_tab(view, &p, cx));
            sheet.title("Appearance").bg(bg).text_color(fg).border_color(border).px_0().child(theme_picker_panel(
                &view.theme_picker_focus,
                &view.theme_scroll,
                fonts,
                view.use_titlebar_bg,
                &view.theme_follows_system,
                &view.match_switch_thumb_to_slider,
                p,
                panel_height,
                cx,
            ))
        })
    });
}

/// The theme picker, as the sheet's content. Top to bottom: the scrollable
/// grouped list of named themes (takes all the spare height), then pinned
/// below it — the hint, the System / Light / Dark shortcuts, and the two
/// override switches.
fn theme_picker_panel(
    focus: &FocusHandle,
    scroll: &ScrollHandle,
    fonts: Option<Vec<AnyElement>>,
    use_titlebar_bg: bool,
    theme_follows_system: &Rc<Cell<bool>>,
    match_switch_thumb_to_slider: &Rc<Cell<bool>>,
    p: PickerPalette,
    height: Pixels,
    cx: &mut Context<SettingsView>,
) -> impl IntoElement {
    let tabs = picker_tabs(fonts.is_some(), &p, cx);
    let entries = picker_entries(cx);
    let theme = cx.theme();
    let active_mode = theme.mode;
    let active_name = if active_mode.is_dark() {
        theme.dark_theme.name.clone()
    } else {
        theme.light_theme.name.clone()
    };
    let follows_system = theme_follows_system.get();
    let active_index = entries
        .iter()
        .position(|e| e.is_active(follows_system, active_mode, &active_name));
    let click_focus = focus.clone();
    let (selected_bg, selected_fg) = (p.selected_bg, p.selected_fg);
    let hover_bg = p.fg.opacity(0.12);

    let shortcut_cell = |index: usize| {
        let entry = PickerEntry::shortcut(index);
        let is_active = Some(index) == active_index;
        let click_focus = focus.clone();
        let click_follows_system = theme_follows_system.clone();
        let click_match_thumb = match_switch_thumb_to_slider.clone();
        div()
            .id(("theme-picker-shortcut", index))
            .flex_1()
            .text_xs()
            .text_center()
            .px_2()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(p.border)
            .cursor_pointer()
            .when(is_active, |row| row.bg(selected_bg).text_color(selected_fg))
            .when(!is_active, |row| row.hover(|h| h.bg(hover_bg)))
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                window.focus(&click_focus, cx);
                entry.apply(&click_follows_system, click_match_thumb.get(), window, cx);
            })
            .child(PickerEntry::shortcut(index).label())
    };

    let (dark_count, light_count) = picker_group_counts(cx);
    let mut rows: Vec<AnyElement> = Vec::new();
    for (rel_index, entry) in entries.into_iter().skip(3).enumerate() {
        if rel_index == 0 {
            let label = if dark_count > 0 { "Dark" } else { "Light" };
            rows.push(theme_group_header(label, false).into_any_element());
        }
        if rel_index == dark_count && dark_count > 0 && light_count > 0 {
            rows.push(theme_group_header("Light", true).into_any_element());
        }
        let index = rel_index + 3;
        let is_active = Some(index) == active_index;
        let PickerEntry::Named(config) = &entry else {
            unreachable!("entries past the first three are all named presets")
        };
        let label = config.name.clone();
        let row_focus = focus.clone();
        let row_follows_system = theme_follows_system.clone();
        let row_match_thumb = match_switch_thumb_to_slider.clone();
        rows.push(
            div()
                .id(("theme-picker-row", index))
                .text_xs()
                .px_2()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .when(is_active, |row| row.bg(selected_bg).text_color(selected_fg))
                .when(!is_active, |row| row.hover(|h| h.bg(hover_bg)))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    window.focus(&row_focus, cx);
                    entry.apply(&row_follows_system, row_match_thumb.get(), window, cx);
                })
                .child(label)
                .into_any_element(),
        );
    }

    div()
        .id("theme-picker")
        .track_focus(focus)
        .w_full()
        .h(height)
        .flex()
        .flex_col()
        .gap_2()
        .px_3()
        .pb_3()
        .capture_any_mouse_down(move |_, window, cx| window.focus(&click_focus, cx))
        .child(tabs)
        .map(|panel| match fonts {
            Some(fonts) => panel.children(fonts),
            None => panel
        .child(div().flex().gap_1().children((0..3).map(shortcut_cell)))
        .child(picker_switch(
            "use-titlebar-bg",
            "Use titlebar background color",
            use_titlebar_bg,
            detect_kde_titlebar_bg().is_some(),
            &p,
            cx.listener(|this, _, _, cx| {
                this.use_titlebar_bg = !this.use_titlebar_bg;
                let value = this.use_titlebar_bg;
                crate::theme_prefs::update(cx, |p| p.use_titlebar_bg = value);
                cx.notify();
            }),
        ))
        .child(picker_switch(
            "match-switch-thumb-to-slider",
            "Theme switches like sliders",
            match_switch_thumb_to_slider.get(),
            true,
            &p,
            cx.listener(|this, _, _, cx| {
                let checked = !this.match_switch_thumb_to_slider.get();
                this.match_switch_thumb_to_slider.set(checked);
                crate::theme_prefs::update(cx, |p| p.match_switch_thumb_to_slider = checked);
                // Re-applies the theme already active, just with the
                // override's new state — so flipping this switch takes
                // effect immediately.
                let active_config = {
                    let theme = cx.theme();
                    if theme.mode.is_dark() {
                        theme.dark_theme.clone()
                    } else {
                        theme.light_theme.clone()
                    }
                };
                apply_theme_config(&active_config, checked, cx);
                cx.notify();
            }),
        ))
        .child(div().h(px(1.0)).bg(p.border))
        .child(
            div()
                .text_xs()
                .text_color(p.muted)
                .child("NumPad +/- to cycle"),
        )
        .child(
            div()
                .id("theme-picker-list")
                .track_scroll(scroll)
                .flex_1()
                .min_h(px(0.))
                .flex()
                .flex_col()
                .gap_1()
                .overflow_y_scroll()
                .children(rows),
        ),
        })
}

/// How close (as a 0..1 fraction, i.e. 1.5 percentage points) the panel's
/// brightness must be to the target for the target to read as "reached".
const TARGET_SETTLED_TOLERANCE: f64 = 0.015;

/// Height of [`SettingsView::status_bar`].
const STATUS_BAR_HEIGHT: Pixels = px(36.0);
/// Height of [`SettingsView::tab_bar`].
const TAB_BAR_HEIGHT: Pixels = px(44.0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Brightness,
    Battery,
    History,
    Logs,
    Devices,
}

/// How many `POLL_INTERVAL`s between "is the daemon process alive" scans of
/// `/proc` (about once a second).
const DAEMON_CHECK_EVERY: u32 = 7;

/// How many `POLL_INTERVAL`s between reads of the log files while the Logs
/// tab is open (about once a second).
const LOG_REFRESH_EVERY: u32 = 7;

/// Starts a daemon in its own systemd scope, `app-nitwit\x2ddaemon-<n>.scope`.
///
/// The screen-share portal decides which application is asking from the
/// requester's cgroup, so a daemon that inherits its parent's scope (VS Code's,
/// say, when the app was launched from its terminal) is shown to the user as
/// that program, and its saved permission and restore token are filed under it.
/// A scope of its own makes the daemon "nitwit-daemon" no matter who started
/// it. Falls back to a plain spawn if `systemd-run` isn't available.
fn spawn_daemon() -> std::io::Result<std::process::Child> {
    use std::process::{Command, Stdio};
    let unit = format!(
        "app-nitwit\\x2ddaemon-{}.scope",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let scoped = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect", "--slice=app.slice"])
        .arg(format!("--unit={unit}"))
        .args(["--", "nitwit-daemon"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match scoped {
        Ok(child) => Ok(child),
        Err(_) => Command::new("nitwit-daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn(),
    }
}

/// Stops every `nitwit-daemon` (continuing it first — a SIGSTOPped process
/// never acts on SIGTERM), then starts exactly one fresh one. Blocks for up
/// to a few seconds, so call it off the UI thread.
fn restart_daemon() {
    static RESTARTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    // A second click mid-restart would otherwise race the first into two daemons.
    if RESTARTING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let signal = |sig: &str| {
        let _ = std::process::Command::new("pkill")
            .args([sig, "-x", "nitwit-daemon"])
            .status();
    };
    let wait_gone = |timeout: Duration| {
        let deadline = std::time::Instant::now() + timeout;
        while daemon_is_running() {
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        true
    };
    if daemon_is_running() {
        signal("-CONT");
        signal("-TERM");
        if !wait_gone(Duration::from_secs(3)) {
            signal("-KILL");
            wait_gone(Duration::from_secs(2));
        }
    }
    match spawn_daemon() {
        // Reap it when it eventually exits, rather than leaving a zombie.
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => eprintln!("nitwit-app: failed to start nitwit-daemon: {e}"),
    }
    RESTARTING.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// Listens for PowerDevil's `brightnessChanged` D-Bus signal on a background
/// thread, sending the new panel brightness as a 0..1 fraction. Sends the
/// current value first. Returns the receiver and a flag that's set once the
/// listener is up (so the caller can stop polling sysfs); if the bus or
/// PowerDevil isn't there, the thread just exits and the flag stays false.
fn spawn_brightness_listener() -> (
    futures::channel::mpsc::UnboundedReceiver<f64>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;
    let (tx, rx) = futures::channel::mpsc::unbounded();
    let active = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = active.clone();
    std::thread::spawn(move || {
        let run = || -> zbus::Result<()> {
            let conn = zbus::blocking::Connection::session()?;
            let proxy = zbus::blocking::Proxy::new(
                &conn,
                "org.kde.Solid.PowerManagement",
                "/org/kde/Solid/PowerManagement/Actions/BrightnessControl",
                "org.kde.Solid.PowerManagement.Actions.BrightnessControl",
            )?;
            let max: i32 = proxy.call("brightnessMax", &())?;
            if max <= 0 {
                return Ok(());
            }
            let signals = proxy.receive_signal("brightnessChanged")?;
            let current: i32 = proxy.call("brightness", &())?;
            flag.store(true, Ordering::SeqCst);
            let frac = |v: i32| (f64::from(v) / f64::from(max)).clamp(0.0, 1.0);
            if tx.unbounded_send(frac(current)).is_err() {
                return Ok(());
            }
            for msg in signals {
                if let Ok(v) = msg.body().deserialize::<i32>() {
                    if tx.unbounded_send(frac(v)).is_err() {
                        break;
                    }
                }
            }
            Ok(())
        };
        if let Err(e) = run() {
            eprintln!("nitwit-app: brightness listener stopped: {e}");
        }
        flag.store(false, Ordering::SeqCst);
    });
    (rx, active)
}

/// Whether a `nitwit-daemon` process exists. There's no daemon-published
/// liveness signal, so this scans `/proc/*/comm`.
fn daemon_is_running() -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return false;
    };
    dir.flatten().any(|entry| {
        entry.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit())
            && std::fs::read_to_string(entry.path().join("comm"))
                .is_ok_and(|comm| comm.trim() == "nitwit-daemon")
    })
}

/// The charge percentage if the laptop is running on its battery.
fn read_battery() -> Option<f64> {
    std::fs::read_dir("/sys/class/power_supply").ok()?.flatten().find_map(|entry| {
        let read = |name: &str| {
            std::fs::read_to_string(entry.path().join(name)).map(|s| s.trim().to_string()).ok()
        };
        // Not a mouse's or a headset's.
        let system = read("type")? == "Battery" && read("scope").as_deref() != Some("Device");
        (system && read("status")? == "Discharging").then(|| read("capacity")?.parse().ok())?
    })
}

/// The panel's current brightness as a 0..1 fraction, from the first
/// `/sys/class/backlight/*` device (alphabetically — `intel_backlight`
/// sorts ahead of `nvidia_0` on this machine's hybrid-graphics laptop).
fn read_backlight_frac() -> Option<f64> {
    let mut dirs: Vec<_> = std::fs::read_dir("/sys/class/backlight").ok()?.flatten().collect();
    dirs.sort_by_key(|d| d.file_name());
    let dir = dirs.first()?.path();
    let read = |name: &str| -> Option<f64> {
        std::fs::read_to_string(dir.join(name)).ok()?.trim().parse().ok()
    };
    let max = read("max_brightness")?;
    if max <= 0.0 {
        return None;
    }
    Some((read("brightness")? / max).clamp(0.0, 1.0))
}

/// A status-bar cell's glyph: an icon, a solid swatch, or a swatch split
/// along its top-left → bottom-right diagonal (the first color in the
/// top-left half, the second in the bottom-right).
#[derive(Clone, Copy)]
enum Lead {
    Icon(IconName, Hsla),
    Swatch(Hsla),
    /// Two colors split on the diagonal; with `Some((first, second))`, the
    /// outer edges are drawn in those colors (the History graph's line colors).
    Split(Hsla, Hsla, Option<(Hsla, Hsla)>),
}

/// WCAG relative luminance of a color.
fn relative_luminance(color: Hsla) -> f32 {
    let c: Rgba = color.into();
    let lin = |v: f32| if v <= 0.03928 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
    0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
}

/// WCAG contrast ratio between two colors (1 = identical).
fn contrast_ratio(a: Hsla, b: Hsla) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Below this contrast against its background, a swatch gets a hairline
/// outline so it still reads as "a square is here".
const SWATCH_MIN_CONTRAST: f32 = 1.6;

impl Lead {
    /// `bg` is whatever the glyph sits on, so a swatch that would nearly
    /// vanish into it (black on a black bar, white on a white one) gets a
    /// faint outline — and one with plenty of contrast gets none.
    fn element(self, bg: Hsla) -> AnyElement {
        let blends_in = |c: Hsla| contrast_ratio(c, bg) < SWATCH_MIN_CONTRAST;
        let outline = hsla(0.0, 0.0, 0.5, 0.5);
        match self {
            Lead::Icon(icon, color) => Icon::new(icon).small().text_color(color).into_any_element(),
            Lead::Swatch(color) => div()
                .size_4()
                .flex_shrink_0()
                .bg(color)
                .when(blends_in(color), |d| d.border_1().border_color(outline))
                .into_any_element(),
            // The outline goes only along the pole half's two outer edges
            // (and only if that pole blends in); the grey half and the
            // diagonal stay clean, so the swatch doesn't look heavier on
            // one side.
            Lead::Split(first, second, edges) => {
                let outline_first = edges.is_some() || blends_in(first);
                let outline_second = edges.is_some() || blends_in(second);
                let (color_first, color_second) = edges.unwrap_or((outline, outline));
                let edge_width = if edges.is_some() { px(2.0) } else { px(1.0) };
                div()
                    .size_4()
                    .flex_shrink_0()
                    .bg(second)
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, _, window, _| {
                                let mut tri = PathBuilder::fill();
                                tri.move_to(bounds.origin);
                                tri.line_to(bounds.top_right());
                                tri.line_to(bounds.bottom_left());
                                tri.close();
                                if let Ok(path) = tri.build() {
                                    window.paint_path(path, first);
                                }
                                let edge = |window: &mut Window,
                                            pts: [Point<Pixels>; 3],
                                            color: Hsla| {
                                    let mut line = PathBuilder::stroke(edge_width);
                                    line.move_to(pts[0]);
                                    line.line_to(pts[1]);
                                    line.line_to(pts[2]);
                                    if let Ok(path) = line.build() {
                                        window.paint_path(path, color);
                                    }
                                };
                                let inset = px(0.5);
                                let o = bounds.origin + point(inset, inset);
                                if outline_first {
                                    // top edge + left edge
                                    edge(
                                        window,
                                        [
                                            point(bounds.right(), o.y),
                                            o,
                                            point(o.x, bounds.bottom()),
                                        ],
                                        color_first,
                                    );
                                }
                                if outline_second {
                                    // right edge + bottom edge
                                    let r = bounds.right() - inset;
                                    let b = bounds.bottom() - inset;
                                    edge(
                                        window,
                                        [point(r, bounds.origin.y), point(r, b), point(bounds.origin.x, b)],
                                        color_second,
                                    );
                                }
                            },
                        )
                        .size_full(),
                    )
                    .into_any_element()
            }
        }
    }
}

/// A status-bar cell: the value text (right-aligned) followed by its
/// glyph/swatch, in the glyph's color so the pair reads as one unit.
/// `widest` is the longest text this cell can ever show; it's laid out
/// invisibly to size the cell from the real font's metrics, with the actual
/// text right-aligned over it, so cells never reflow as values change.
fn status_cell(
    text: String,
    widest: &'static str,
    lead: Lead,
    text_color: Hsla,
    bg: Hsla,
) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap_1()
        .child(
            div()
                .relative()
                .text_xs()
                .text_color(text_color)
                .child(div().invisible().child(widest))
                .child(div().absolute().top_0().right_0().child(text)),
        )
        .child(lead.element(bg))
}

fn pct(frac: f64) -> i32 {
    (frac * 100.0).round() as i32
}

/// The sun glyph for a panel brightness fraction: dim (≤50%), medium (≤80%), full.
fn brightness_icon(frac: f64) -> IconName {
    if frac <= 0.5 {
        IconName::SunDim
    } else if frac <= 0.8 {
        IconName::SunMedium
    } else {
        IconName::Sun
    }
}

/// One line of a status-bar hover legend: a glyph and its label.
#[derive(Clone)]
struct LegendRow(Lead, SharedString);

/// A hover legend: an optional heading line, then the given rows.
fn legend_tooltip(
    heading: Option<SharedString>,
    rows: Vec<LegendRow>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |window, cx| {
        let heading = heading.clone();
        let rows = rows.clone();
        Tooltip::element(move |_, cx| {
            let bg = cx.theme().popover;
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(heading.clone().map(|h| div().text_xs().child(h)))
                .children(rows.iter().map(|LegendRow(lead, label)| {
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(lead.element(bg))
                        .child(div().text_xs().child(label.clone()))
                }))
        })
        .build(window, cx)
    }
}

/// A number or swatch in the status bar's range and readings zones that the
/// pointer can be over. The zone's tooltip stays open as the pointer moves
/// between these, and its content follows the one under the pointer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BarPart {
    /// What an all-white screen would get, and an all-black one.
    White,
    Black,
    RangeSwatch,
    Ambient,
    Screen,
    Current,
    Target,
}

impl BarPart {
    /// Whether the part belongs to the range's zone (else the readings').
    fn in_range(self) -> bool {
        matches!(self, BarPart::White | BarPart::Black | BarPart::RangeSwatch)
    }

    /// The History graph line a number stands for.
    fn series(self) -> Option<Series> {
        Some(match self {
            BarPart::White => Series::White,
            BarPart::Ambient => Series::Ambient,
            BarPart::Screen => Series::Screen,
            BarPart::Current => Series::Current,
            BarPart::Target => Series::Target,
            // The all-black figure is the top of the range, drawn as the band.
            BarPart::Black | BarPart::RangeSwatch => return None,
        })
    }
}

/// Everything a status-bar zone's tooltip needs to draw itself.
#[derive(Clone)]
struct BarTip {
    center: bool,
    /// `Some(dark)` on the History tab: line colors and the toggle footer.
    hist: Option<bool>,
    hover: Rc<Cell<Option<BarPart>>>,
    /// The range's zone, outside History: the percentages shown beside the rows
    /// (all-white, then all-black).
    values: [i32; 2],
    current_icon: IconName,
    /// The readings' zone, outside History: the icon colors.
    muted: Hsla,
    foreground: Hsla,
    target_color: Hsla,
}

fn bar_tooltip(tip: BarTip) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |window, cx| {
        let tip = tip.clone();
        // gpui pins a tooltip where the pointer was when it appeared, so this
        // view shifts itself by how far the pointer has moved since.
        let anchor = window.mouse_position().x;
        cx.new(|_| BarTipView { tip, anchor }).into()
    }
}

/// The popup around a [`BarTip`]: styled like `Tooltip`, but with no side
/// padding (the footer's rule spans the whole width) and following the pointer.
struct BarTipView {
    tip: BarTip,
    anchor: Pixels,
}

impl Render for BarTipView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The pointer is over the zone's tooltip but not over any part of it
        // (it just left, and gpui hides a tooltip a frame late): draw nothing
        // rather than a tooltip with no row marked.
        if self.tip.hover.get().is_none() {
            return div().into_any_element();
        }
        let theme = cx.theme();
        let (bg, fg, border, radius, font) =
            (theme.popover, theme.popover_foreground, theme.border, theme.radius, theme.font_family.clone());
        let shift = window.mouse_position().x - self.anchor;
        // Stay inside the window.
        // Rough widths (the tooltip's own size isn't known here).
        let width = px(match (self.tip.center, self.tip.hist.is_some()) {
            (true, true) => 200.0,
            (true, false) => 220.0,
            (false, _) => 280.0,
        });
        // Centered on the pointer; gpui puts the tooltip's origin just past
        // where the pointer was when it opened.
        let far = window.viewport_size().width - self.anchor - width - px(5.0);
        let left = (shift - width / 2.0 - px(1.0)).max(px(4.0) - self.anchor - px(1.0)).min(far);
        div().child(
            div()
                .flex()
                .font_family(font)
                .ml(left)
                .mt_3()
                .mb_3()
                .bg(bg)
                .text_color(fg)
                .border_1()
                .border_color(border)
                .shadow_md()
                .rounded(radius)
                .py_0p5()
                .text_sm()
                .child(self.tip.content(cx)),
        )
        .into_any_element()
    }
}

impl BarTip {
    /// Rebuilt on every frame the tooltip is up, so it follows `hover`.
    fn content(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let (dim, bg, border, foreground) = (theme.muted_foreground, theme.popover, theme.border, theme.foreground);
        let hovered = self.hover.get();
        let focus = |part: BarPart| hovered == Some(part);
        let color_of = |part: BarPart| match (self.hist, part.series()) {
            (Some(dark), Some(series)) => series.color(dark),
            _ => foreground,
        };
        // A fixed slot, so the chevron appearing never moves the text.
        let marker = |part: BarPart| {
            div().w_3().flex_shrink_0().flex().items_center().children(
                focus(part).then(|| Icon::new(IconName::ChevronRight).small().text_color(color_of(part))),
            )
        };
        // The hovered line is bold (where the font has a bold face) and in
        // the foreground color; the others are muted. Nothing hovered: all normal.
        let styled = |relevant: bool, bold: bool, d: Div| {
            d.text_xs()
                .whitespace_nowrap()
                .when(bold, |d| d.font_weight(FontWeight::BOLD))
                .when(hovered.is_some() && !relevant, |d| d.text_color(dim))
        };

        let mut content = div().px_2().flex().flex_col().gap_1();
        if self.center {
            let hist = self.hist;
            let mut group = div().flex().flex_col().gap_1().child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(marker(BarPart::RangeSwatch))
                    .child(Lead::Split(white(), black(), None).element(bg))
                    .child(
                        styled(true, focus(BarPart::RangeSwatch), div())
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("In this light"),
                    ),
            );
            let rows = [
                (BarPart::White, white(), self.values[0], "All-white screen"),
                (BarPart::Black, black(), self.values[1], "All-black screen"),
            ];
            for (part, plain, value, label) in rows {
                let relevant = matches!(hovered, None | Some(BarPart::RangeSwatch)) || focus(part);
                let swatch = Lead::Swatch(match (hist, part.series()) {
                    (Some(dark), Some(series)) => series.color(dark),
                    _ => plain,
                });
                group = group.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .ml_5()
                        .child(marker(part))
                        .child(swatch.element(bg))
                        .when(hist.is_none(), |d| {
                            d.child(
                                styled(relevant, focus(part), div().relative())
                                    .child(div().invisible().child("000%"))
                                    .child(div().absolute().top_0().right_0().child(format!("{value}%"))),
                            )
                        })
                        .child(styled(relevant, focus(part), div()).child(label)),
                );
            }
            content = content.child(group);
        } else {
            // A grid of fixed-height cells (see `legend_tooltip` for why not CSS grid).
            let cell = || div().h_5().flex().items_center();
            let icon_color = |part: BarPart| match (self.hist, part) {
                (Some(_), _) => color_of(part),
                (None, BarPart::Current) => self.foreground,
                (None, BarPart::Target) => self.target_color,
                _ => self.muted,
            };
            let rows: [(BarPart, IconName, &str, &str); 4] = [
                (BarPart::Ambient, IconName::Webcam, "Ambient light from webcam", "0–255"),
                (BarPart::Screen, IconName::Monitor, "Screen content luma", "0–255"),
                (BarPart::Current, self.current_icon, "Current screen brightness", "0–100%"),
                (BarPart::Target, IconName::Target, "Target screen brightness", "0–100%"),
            ];
            let (mut markers, mut icons, mut labels, mut ranges) = (
                div().flex().flex_col().gap_1(),
                div().flex().flex_col().gap_1(),
                div().flex().flex_col().gap_1(),
                div().flex().flex_col().gap_1(),
            );
            for (part, icon, label, range) in rows {
                let on = hovered.is_none() || focus(part);
                markers = markers.child(cell().child(marker(part)));
                icons = icons.child(cell().child(Lead::Icon(icon, icon_color(part)).element(bg)));
                labels = labels.child(cell().child(styled(on, focus(part), div()).child(label)));
                ranges = ranges.child(cell().text_xs().whitespace_nowrap().text_color(dim).child(range));
            }
            content = content.child(div().flex().gap_x_2().child(markers).child(icons).child(labels).child(ranges));
        }

        // What clicking would do, or for the figure with no line of its own
        // to toggle, where the graph shows it.
        let toggle = self.hist.map(|dark| {
            let row = div().px_2().flex().items_center().gap_2().text_xs().text_color(dim);
            let series = hovered.and_then(BarPart::series);
            let row = if self.center && series.is_none() {
                row.child("Shown in shaded area")
                    .child(area_sketch(dim.opacity(0.35), Series::White.color(dark)))
            } else {
                let color = series.map_or(dim, |s| s.color(dark));
                row.child(Icon::new(gpui_kit::assets::IconName::MouseLeft).small())
                    .child("Toggle")
                    .child(line_sketch(color))
            };
            div()
                .flex()
                .flex_col()
                .gap_1()
                // Full width: the tooltip itself has no side padding.
                .child(div().h(px(1.0)).w_full().bg(border))
                .child(row)
        });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .when(self.center && self.hist.is_some(), |d| d.w(RANGE_TIP_WIDTH))
            .child(content)
            .children(toggle)
    }
}

/// Inside the range's tooltip on the History tab.
const RANGE_TIP_WIDTH: Pixels = px(198.0);

/// A small stand-in for the graph's darker shade: stepped along the top, as the
/// range is when it is changed, and along the bottom the all-white line.
fn area_sketch(shade: Hsla, edge: Hsla) -> impl IntoElement {
    // (x, y) in a 40 × 12 box, both left to right.
    const TOP: [(f32, f32); 8] = [
        (0.0, 3.0), (11.0, 3.0), (11.0, 0.0), (23.0, 0.0), (23.0, 3.5), (31.0, 3.5), (31.0, 1.0), (40.0, 1.0),
    ];
    const BOTTOM: [(f32, f32); 11] = [
        (0.0, 9.0), (4.0, 7.5), (8.0, 11.0), (12.0, 8.0), (16.0, 10.5), (21.0, 8.5), (25.0, 11.5),
        (29.0, 7.5), (33.0, 9.5), (36.5, 8.0), (40.0, 10.0),
    ];
    div().w(px(40.0)).h(px(12.0)).flex_shrink_0().child(
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let at = |&(x, y): &(f32, f32)| point(bounds.origin.x + px(x), bounds.origin.y + px(y));
                let mut area = PathBuilder::fill();
                area.move_to(at(&TOP[0]));
                for p in TOP.iter().skip(1).chain(BOTTOM.iter().rev()) {
                    area.line_to(at(p));
                }
                area.close();
                if let Ok(path) = area.build() {
                    window.paint_path(path, shade);
                }
                let mut line = PathBuilder::stroke(px(1.5));
                line.move_to(at(&BOTTOM[0]));
                for p in BOTTOM.iter().skip(1) {
                    line.line_to(at(p));
                }
                if let Ok(path) = line.build() {
                    window.paint_path(path, edge);
                }
            },
        )
        .size_full(),
    )
}

/// A short hand-drawn sample of a graph line, wobbly like a noisy reading.
fn line_sketch(color: Hsla) -> impl IntoElement {
    // (x, y) in a 40 × 12 box.
    const POINTS: [(f32, f32); 14] = [
        (0.0, 6.0), (3.0, 4.0), (6.0, 7.5), (9.0, 3.5), (12.0, 6.5), (16.0, 5.0), (19.0, 8.0),
        (22.0, 4.0), (26.0, 6.0), (29.0, 3.0), (32.0, 5.5), (35.0, 7.0), (37.5, 4.5), (40.0, 6.0),
    ];
    div().w(px(40.0)).h(px(12.0)).flex_shrink_0().child(
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let at = |&(x, y): &(f32, f32)| point(bounds.origin.x + px(x), bounds.origin.y + px(y));
                let mut line = PathBuilder::stroke(px(1.5));
                for (i, p) in POINTS.iter().enumerate() {
                    if i == 0 {
                        line.move_to(at(p));
                    } else {
                        line.line_to(at(p));
                    }
                }
                if let Ok(path) = line.build() {
                    window.paint_path(path, color);
                }
            },
        )
        .size_full(),
    )
}

impl SettingsView {
    /// Background for the tab bar / status bar: KDE's titlebar color when
    /// "Use titlebar background color" is on (and detectable), else `fallback`.
    fn chrome_bg(&self, fallback: Hsla, _cx: &App) -> Background {
        Background::from(self.chrome_color(fallback))
    }

    fn chrome_color(&self, fallback: Hsla) -> Hsla {
        if self.use_titlebar_bg {
            if let Some(c) = detect_kde_titlebar_bg() {
                return c.into();
            }
        }
        fallback
    }

    /// Settings | Logs.
    fn tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab_button = |id: &'static str, label: &'static str, tab: Tab, cx: &mut Context<Self>| {
            let active = self.tab == tab;
            div()
                .id(id)
                .px_4()
                .h_full()
                .flex()
                .items_center()
                .text_sm()
                .cursor_pointer()
                .border_b_2()
                .border_color(if active {
                    cx.theme().primary
                } else {
                    gpui_kit::transparent_black()
                })
                .when(!active, |d| d.text_color(cx.theme().muted_foreground))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tab = tab;
                    if tab == Tab::Logs {
                        this.open_logs_tab();
                    }
                    if tab == Tab::History {
                        this.open_history_tab();
                    }
                    if tab == Tab::Devices {
                        this.open_devices_tab(cx);
                    }
                    cx.notify();
                }))
                .child(label)
        };
        let bar_bg = self.chrome_bg(cx.theme().tab_bar, cx);
        div()
            .flex_shrink_0()
            .w_full()
            .h(TAB_BAR_HEIGHT)
            .flex()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(bar_bg)
            .child(tab_button("tab-brightness", "Brightness", Tab::Brightness, cx))
            .child(tab_button("tab-battery", "Battery", Tab::Battery, cx))
            .child(tab_button("tab-history", "History", Tab::History, cx))
            .child(tab_button("tab-logs", "Logs", Tab::Logs, cx))
            .child(tab_button("tab-devices", "Devices", Tab::Devices, cx))
            .child(
                div()
                    .ml_auto()
                    .pr_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .track_focus(&self.enabled_focus)
                            .capture_any_mouse_down({
                                let handle = self.enabled_focus.clone();
                                move |_, window, cx| window.focus(&handle, cx)
                            })
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                    this.config.enabled = !this.config.enabled;
                                    this.save_config();
                                    cx.notify();
                                }
                            }))
                            .child(
                                Switch::new("enabled")
                                    .checked(self.config.enabled)
                                    .label("Enabled")
                                    .on_change(cx.listener(|this, checked, _window, cx| {
                                        this.config.enabled = *checked;
                                        this.save_config();
                                        cx.notify();
                                    })),
                            ),
                    )
                    // Opens the theme sheet. Palette for now; swap for
                    // `IconName::PanelRight` if the sheet grows other content.
                    .child(
                        Button::new("open-theme-sheet")
                            .icon(IconName::Palette)
                            .ghost()
                            .tooltip("Appearance")
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.open_appearance(window, cx);
                            })),
                    ),
            )
    }

    /// The persistent bottom bar, on every tab. Left: daemon state and its
    /// start/restart button. Right: the range of brightness the current
    /// ambient light allows, from all-white to all-black screen content; then
    /// ambient, screen luma, the panel's current brightness, and the target.
    /// Icons only; hovering a zone explains it. The two zones on the right only exist while the daemon is publishing data
    /// (Captured brightness connected) — otherwise there's nothing real to
    /// show, and the thumbnails and daemon state already say why.
    /// A hover target in one of the status bar's zones: tells the
    /// zone's tooltip which part the pointer is on. (The zone clears it on leaving.)
    fn bar_part(&self, part: BarPart, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id(("bar-part", part as usize))
            // Parts sit edge to edge and as tall as the zone (see `range_cell`
            // and `value_cell`), so every point of a zone belongs to one.
            .h_full()
            .flex()
            .items_center()
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered && this.bar_hover.get() != Some(part) {
                    this.bar_hover.set(Some(part));
                    cx.notify();
                }
            }))
    }

    /// Makes a bar part a toggle for its graph line (History tab only).
    fn bar_toggle(&self, el: Stateful<Div>, part: BarPart, cx: &mut Context<Self>) -> Stateful<Div> {
        match (self.tab == Tab::History, part.series()) {
            (true, Some(series)) => el
                .cursor_pointer()
                .opacity(if self.history.shown[series.index()] { 1.0 } else { 0.35 })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.history.toggle(series);
                    cx.notify();
                })),
            _ => el,
        }
    }

    /// Color of a bar part's number: its line's color on the History tab.
    fn bar_color(&self, part: BarPart, dark: bool, fallback: Hsla) -> Hsla {
        match (self.tab == Tab::History, part.series()) {
            (true, Some(series)) => series.color(dark),
            _ => fallback,
        }
    }

    /// The range's cell: what an all-white and an all-black screen would get in
    /// this light, each its own hover (and, for all-white on the History tab,
    /// toggle) target, then the swatch. Together the three fill the cell,
    /// padding included, with no gaps between them, so the pointer is always
    /// over one.
    fn range_cell(
        &self,
        (white_at, black_at): (f64, f64),
        dark: bool,
        text: Hsla,
        bar_color: Hsla,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // The widest text sets each number's width; the number sits against
        // the dash and the blank belongs to the same part.
        let number = |value: String, widest: &'static str, align_right: bool| {
            let shown = div().absolute().top_0().when(align_right, |d| d.right_0()).when(!align_right, |d| d.left_0());
            div()
                .relative()
                .child(div().invisible().child(widest))
                .child(shown.child(value))
        };
        let first = self
            .bar_toggle(self.bar_part(BarPart::White, cx), BarPart::White, cx)
            .text_xs()
            .text_color(self.bar_color(BarPart::White, dark, text))
            .pl(px(14.0))
            .child(number(pct(white_at).to_string(), "000", true))
            .child(div().text_color(hsla(0.0, 0.0, 0.5, 1.0)).child("–"));
        let second = self
            .bar_part(BarPart::Black, cx)
            .text_xs()
            .text_color(text)
            .child(number(format!("{}%", pct(black_at)), "000%", false));
        let swatch = Lead::Split(white(), black(), None).element(bar_color);
        div()
            .flex_shrink_0()
            .h_full()
            .flex()
            .items_center()
            .child(first)
            .child(second)
            .child(self.bar_part(BarPart::RangeSwatch, cx).pl_1().pr(px(6.0)).child(swatch))
    }

    /// A right-zone cell: a number and its glyph as one hover (and, on the
    /// History tab, toggle) target, padded so neighbors touch (see `range_cell`).
    #[allow(clippy::too_many_arguments)]
    fn value_cell(
        &self,
        part: BarPart,
        text: String,
        widest: &'static str,
        icon: IconName,
        dark: bool,
        fallback: Hsla,
        bar_color: Hsla,
        edges: (bool, bool),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let color = self.bar_color(part, dark, fallback);
        let (left, right) = (if edges.0 { 14.0 } else { 6.0 }, if edges.1 { 14.0 } else { 6.0 });
        self.bar_toggle(self.bar_part(part, cx), part, cx)
            .pl(px(left))
            .pr(px(right))
            .child(status_cell(text, widest, Lead::Icon(icon, color), color, bar_color))
    }

    fn status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, accent) = (theme.muted_foreground, theme.primary);
        let bar_bg = self.chrome_bg(theme.muted, cx);
        let bar_color = self.chrome_color(theme.muted);
        // Fixed Tailwind-based status colors (not the theme's own, which
        // range from olive to blue to near-invisible depending on theme):
        // the 500 shades on dark bars, the deeper 600 shades on light ones.
        let (ok, warn, bad) = if relative_luminance(bar_color) < 0.3 {
            (rgb(0x22c55e), rgb(0xf59e0b), rgb(0xef4444))
        } else {
            (rgb(0x16a34a), rgb(0xd97706), rgb(0xdc2626))
        };
        let (ok, warn, bad): (Hsla, Hsla, Hsla) = (ok.into(), warn.into(), bad.into());
        let border = theme.border;
        let foreground = theme.foreground;

        // Live data from the daemon doubles as proof it's alive: a webcam
        // that's still changing means the daemon is running, even if the
        // `/proc` scan hasn't caught up.
        let disabled = !self.config.enabled;
        let throttled = self.daemon_running && (disabled || self.battery.is_some());
        let fresh_data = self.connected
            && !disabled
            && self.battery.is_none()
            && !self.webcam_images.is_empty()
            && self.webcam_unchanged_polls < STALE_AFTER_POLLS;
        // Alive per `/proc` but connected with the webcam frozen on one
        // frame: the process exists, it just isn't producing.
        let frozen =
            !fresh_data && !disabled && self.daemon_running && self.stale(Source::Webcam);
        let running = (self.daemon_running || fresh_data) && !frozen;
        let starting = !running && self.starting_until.is_some();
        let (status_color, status_text) = if throttled {
            let text = match () {
                _ if disabled => "Disabled",
                _ if self.paused() => "Paused",
                _ if self.low_battery() => "Low battery",
                _ => "On battery",
            };
            (warn, text)
        } else if running {
            (ok, "Running")
        } else if frozen {
            (warn, "Frozen")
        } else if starting {
            (accent, "Starting…")
        } else {
            (bad, "Not running")
        };

        let left = div()
            .id("status-left")
            .flex()
            .items_center()
            .gap_2()
            .child({
                // Start when nothing's alive; Restart when something is
                // (including frozen) — both go through `restart_daemon`,
                // which never leaves more than one daemon running.
                let alive = running || frozen;
                let button = Button::new("daemon-action")
                    .icon(if alive { IconName::RotateCw } else { IconName::Play })
                    .small()
                    .disabled(starting)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.starting_until =
                            Some(std::time::Instant::now() + Duration::from_secs(10));
                        std::thread::spawn(restart_daemon);
                        cx.notify();
                    }));
                if alive { button.ghost() } else { button.primary() }
            })
            .child(div().size_2().rounded_full().bg(status_color))
            .child(div().text_xs().child(status_text))
            .tooltip(legend_tooltip(
                Some(match self.throttle_note().filter(|_| throttled) {
                    Some(note) => note.into(),
                    None if running => "Daemon running".into(),
                    None if frozen => "Daemon running, but its captured data has stopped changing".into(),
                    None => "Daemon not running — settings won't take effect".into(),
                }),
                vec![LegendRow(
                    Lead::Icon(if running || frozen { IconName::RotateCw } else { IconName::Play }, muted),
                    if running || frozen {
                        "Restart the daemon"
                    } else {
                        "Start the daemon"
                    }
                    .into(),
                )],
            ));

        // Data zones: only when the daemon is publishing real numbers. On
        // the History tab they double as that graph's legend: tinted with
        // its line colors, clickable to show or hide a line, and showing
        // the readings under the graph cursor while it is hovered (or the
        // latest reading when the daemon isn't publishing).
        let hist = self.tab == Tab::History;
        let dark_bar = relative_luminance(bar_color) < 0.5;
        let live = self.ambient_luma.zip(self.screen_luma).filter(|_| !frozen);
        let sample = if hist {
            self.history.hovered_sample().or_else(|| {
                if live.is_none() { self.history.last_sample() } else { None }
            })
        } else {
            None
        };
        let data = sample
            .map(|s| (f64::from(s.ambient), f64::from(s.content)))
            .or(live);
        let (range, right) = match data {
            None => (None, None),
            Some((ambient, screen)) => {
                let (white_at, black_at, target, os) =
                    match &sample {
                        Some(s) => {
                            let (white, black) = s.range();
                            (white, black, s.target_frac(), Some(s.applied_frac()))
                        }
                        None => {
                            // The daemon's own formula, with content pinned
                            // at white (255) and black (0).
                            let at = |content| target_fraction(ambient, content, &self.config);
                            (at(255.0), at(0.0), at(screen), self.os_brightness_frac)
                        }
                    };
                let current_icon = brightness_icon(os.unwrap_or(1.0));
                // The target is the accent color while the panel is still
                // heading toward it, and plain foreground (like the current
                // brightness beside it) once it's within
                // `TARGET_SETTLED_TOLERANCE` — the daemon's smoothing
                // takes a long time to close the last sliver.
                let target_color = match os {
                    Some(os) if (os - target).abs() <= TARGET_SETTLED_TOLERANCE => foreground,
                    _ => accent,
                };
                let tip = |center: bool| BarTip {
                    center,
                    hist: hist.then_some(dark_bar),
                    hover: self.bar_hover.clone(),
                    values: [pct(white_at), pct(black_at)],
                    current_icon,
                    muted,
                    foreground,
                    target_color,
                };
                let range = div()
                    .id("status-range")
                    .flex()
                    .items_center()
                    .child(self.range_cell((white_at, black_at), dark_bar, foreground, bar_color, cx))
                    .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, _, cx| {
                        // The open tooltip follows the pointer.
                        if this.bar_hover.get().is_some() {
                            cx.notify();
                        }
                    }))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        // Leaving a zone forgets which part was under the pointer,
                        // unless the pointer already moved on to a part of the
                        // other zone (their hover events arrive in either order).
                        if !*hovered && this.bar_hover.get().is_some_and(|part| part.in_range() == true) {
                            this.bar_hover.set(None);
                            cx.notify();
                        }
                    }))
                    .tooltip(bar_tooltip(tip(true)));
                let mut right = div()
                    .id("status-right")
                    .flex()
                    .items_center()
                    .child(self.value_cell(
                        BarPart::Ambient,
                        if hist { format!("{:.0}%", ambient / 255.0 * 100.0) } else { format!("{ambient:.0}") },
                        if hist { "000%" } else { "000" },
                        IconName::Webcam,
                        dark_bar,
                        muted,
                        bar_color,
                        (false, false),
                        cx,
                    ))
                    .child(self.value_cell(
                        BarPart::Screen,
                        if hist { format!("{:.0}%", screen / 255.0 * 100.0) } else { format!("{screen:.0}") },
                        if hist { "000%" } else { "000" },
                        IconName::Monitor,
                        dark_bar,
                        muted,
                        bar_color,
                        (false, false),
                        cx,
                    ));
                if let Some(os) = os {
                    right = right.child(self.value_cell(
                        BarPart::Current,
                        format!("{}%", pct(os)),
                        "000%",
                        brightness_icon(os),
                        dark_bar,
                        foreground,
                        bar_color,
                        (false, false),
                        cx,
                    ));
                }
                let right = right
                    .child(self.value_cell(
                        BarPart::Target,
                        format!("{}%", pct(target)),
                        "000%",
                        IconName::Target,
                        dark_bar,
                        target_color,
                        bar_color,
                        (false, true),
                        cx,
                    ))
                    .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, _, cx| {
                        // The open tooltip follows the pointer.
                        if this.bar_hover.get().is_some() {
                            cx.notify();
                        }
                    }))
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        // Leaving a zone forgets which part was under the pointer,
                        // unless the pointer already moved on to a part of the
                        // other zone (their hover events arrive in either order).
                        if !*hovered && this.bar_hover.get().is_some_and(|part| part.in_range() == false) {
                            this.bar_hover.set(None);
                            cx.notify();
                        }
                    }))
                    .tooltip(bar_tooltip(tip(false)));
                (Some(range.into_any_element()), Some(right.into_any_element()))
            }
        };

        div()
            .id("status-bar")
            .flex_shrink_0()
            .w_full()
            .h(STATUS_BAR_HEIGHT)
            .flex()
            // The bar itself pads only 2px; the zones fill what's left and pad
            // themselves, so their whole padded area triggers their tooltips.
            .items_stretch()
            .p_0p5()
            .border_t_1()
            .border_color(border)
            .bg(bar_bg)
            .text_color(foreground)
            .child(div().flex_1().flex().items_center().justify_start().px_2().child(left))
            // Two zones side by side, each with its own tooltip.
            .child(div().flex_1().flex().items_stretch().justify_end().children(range).children(right))
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let connect_label = if self.connected {
            "Disconnect"
        } else {
            "Connect"
        };
        let shm_available = self.shm.is_some();
        let connected = self.connected;
        let across = thumbnails_across(window.viewport_size().width);
        if across != self.thumbnail_count {
            self.thumbnail_count = across;
            self.request_thumbnails();
        }
        let placeholder_bg = thumbnail_placeholder_bg(cx.theme().mode.is_dark());

        // Everything above the thumbnails, which is blanked while a preview
        // could be there.
        let room_top = PREVIEW_MARGIN;
        let room = size(
            (window.viewport_size().width - PREVIEW_MARGIN * 2.0).max(px(0.0)),
            (self.captured_top.get() - PREVIEW_MARGIN - room_top).max(px(0.0)),
        );
        let device = window.scale_factor();
        let room_pixels = (
            (f32::from(room.width) * device) as u32,
            (f32::from(room.height) * device) as u32,
        );
        let on_settings = self.tab == Tab::Brightness;
        if room_pixels != self.preview_room || on_settings != self.was_on_settings {
            self.preview_room = room_pixels;
            self.was_on_settings = on_settings;
            self.request_preview();
            self.refresh_preview(cx);
        }
        // No hover-off arrives when the window is switched away from or the
        // tab changes.
        let left = (self.over_thumbnails || self.hovered_thumbnail.is_some())
            && (!window.is_window_hovered() || self.tab != Tab::Brightness || !self.connected);
        if left {
            self.set_over_thumbnails(false, cx);
        }
        // Nor when a message takes a thumbnail's place.
        let disabled = !self.config.enabled;
        let gone = self.hovered_thumbnail.is_some_and(|(source, _)| disabled || self.stale(source))
            || (disabled && self.locked_thumbnail.is_some());
        if gone {
            self.hovered_thumbnail = None;
            if disabled {
                self.locked_thumbnail = None;
            }
            self.refresh_preview(cx);
        }
        let locked = self.locked_thumbnail.is_some();
        let preview = self.preview.as_ref().map(|(image, (width, height), _)| {
            div()
                .absolute()
                .left(PREVIEW_MARGIN)
                .top(room_top)
                .w(room.width)
                .h(room.height)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .id("thumbnail-preview")
                        .shadow_lg()
                        // Only reachable once the pointer has left the rows,
                        // when it's the locked one that shows.
                        .when(locked, |preview| {
                            preview
                                .cursor_pointer()
                                .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                                    this.move_hint(HintOn::Preview, event.position, cx);
                                }))
                                .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                    if !hovered {
                                        this.leave_hint(HintOn::Preview, cx);
                                    }
                                }))
                                .on_click(cx.listener(|this, _, _, cx| {
                                this.leave_hint(HintOn::Preview, cx);
                                this.locked_thumbnail = None;
                                this.request_preview();
                                this.refresh_preview(cx);
                                cx.notify();
                            }))
                        })
                        .child(
                            img(image.clone())
                                .w(px(*width as f32 / device))
                                .h(px(*height as f32 / device))
                                .object_fit(ObjectFit::Fill),
                        ),
                )
        });

        // Nothing says the pointer left if the window or tab did.
        if !window.is_window_hovered() || !on_settings {
            self.hint = None;
            self.hint_due = None;
        }
        let hint = self.hint.filter(|hint| hint.shown && self.connected).and_then(|hint| {
            let locked = self.locked_thumbnail.map(|(source, place)| {
                HintOn::Tile(source, place.index(self.row_len(source)))
            });
            let text = match hint.on {
                HintOn::Preview => locked.map(|_| "Unlock preview")?,
                on if locked == Some(on) => "Unlock preview",
                _ => "Lock preview",
            };
            let tooltip = click_hint(1, text)(window, cx);
            Some(deferred(anchored().position(hint.at).snap_to_window().child(tooltip)))
        });

        // The outer div fills whatever the window's actual current size is
        // (not the fixed `window_size()` constant) so the background always
        // covers the whole window, including if it's resized larger than
        // that constant — `is_resizable: false` is meant to prevent that in
        // the first place, but this doesn't depend on that holding. The tab bar and status bar keep their own fixed heights
        // and the content between them scrolls, so a window shorter than
        // `window_size()` scrolls the settings rather than clipping a bar.
        // Per-row minimum sizes (`row_min_width`, `thumbnail_height`) keep
        // sparse content — a stale row's one-line message — from shrinking
        // the window itself.

        // Pulled from the active theme (not a hard-coded dark palette ported
        // from the old egui window) so picking a theme in the picker actually
        // reskins the app, not just the picker itself — or, with the "Use
        // titlebar background color" switch on, from KDE's own titlebar color
        // instead (see `detect_kde_titlebar_bg`), falling back to the theme's
        // background if that switch is on but detection fails.
        let background = if self.use_titlebar_bg {
            detect_kde_titlebar_bg()
                .map(Background::from)
                .unwrap_or_else(|| Background::from(cx.theme().background))
        } else {
            Background::from(cx.theme().background)
        };
        // Painted over rather than hidden piece by piece, which also keeps
        // clicks off the controls that can't be seen.
        let blank = (on_settings
            && self.connected
            && (self.over_thumbnails || self.locked_thumbnail.is_some()))
        .then(|| {
            div()
                .absolute()
                .top_0()
                .left_0()
                .w_full()
                .h(self.captured_top.get())
                .bg(background)
                .occlude()
        });

        div()
        .size_full()
        .relative()
        .flex()
        .flex_col()
        .child(self.tab_bar(cx))
        .child(
        div()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .bg(background)
            .text_color(cx.theme().foreground)
            .when(self.tab == Tab::Brightness, |content| content.child(
            div()
            .id("settings-scroll")
            .flex()
            .flex_col()
            .size_full()
            .gap_4()
            .p_4()
            .overflow_y_scroll()
            .child({
                let value = format!("{:.1}s", self.smoothing.read(cx).value().end());
                let slider = focusable_slider(
                    &self.smoothing_focus,
                    self.smoothing.clone(),
                    Slider::new(&self.smoothing),
                );
                labeled_row("Brighten over", None, slider, value)
            })
            .child({
                let v = self.brightness_range.read(cx).value();
                let stacked = div().flex_1().child(range_slider(
                    &self.brightness_range,
                    &self.brightness_range_start_focus,
                    &self.brightness_range_focus,
                    window,
                    cx,
                ));
                labeled_row(
                    "Brightness range",
                    None,
                    stacked,
                    format!("{}–{}", pct_text(v.start()), pct_text(v.end())),
                )
            })
            .child({
                let value = decimal_text(self.bias.read(cx).value().end());
                let slider = focusable_slider(
                    &self.bias_focus,
                    self.bias.clone(),
                    Slider::new(&self.bias)
                        .vertical()
                        .h(CURVE_PLOT_HEIGHT - CURVE_INSET * 2.0),
                );
                // The track spans the plotted square, and the value sits level
                // with the labels under the graph, clear of the thumb. As
                // narrow as its label, which then ends where the range
                // slider's value does.
                let column = div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .w(px(28.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .h(CURVE_HEADER_HEIGHT)
                            .flex()
                            .items_center()
                            .text_sm()
                            .child("Bias"),
                    )
                    .child(
                        div()
                            .mt(CURVE_ROW_GAP + CURVE_INSET)
                            .h(CURVE_PLOT_HEIGHT - CURVE_INSET * 2.0)
                            .relative()
                            .flex()
                            .flex_col()
                            // Every first press starts over; only one on the
                            // thumb (below) can begin a double-click.
                            .capture_any_mouse_down(cx.listener(|this, e: &MouseDownEvent, _, _| {
                                if e.click_count == 1 {
                                    this.bias_thumb_pressed = false;
                                }
                            }))
                            .child(slider)
                            // Over the library's thumb, which has no hook for
                            // clicks. A first click on the track brings the
                            // thumb under the pointer, so the second lands
                            // here too and mustn't count.
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom(relative(self.bias.read(cx).percentage().end))
                                    .mb(BIAS_THUMB_SIZE * -0.5)
                                    .flex()
                                    .justify_center()
                                    .child(
                                        div()
                                            .id("bias-thumb")
                                            .size(BIAS_THUMB_SIZE)
                                            .tooltip(click_hint(2, "Reset to 1.00"))
                                            .capture_any_mouse_down(cx.listener(
                                                |this, e: &MouseDownEvent, window, cx| {
                                                    if e.button != MouseButton::Left {
                                                        return;
                                                    }
                                                    if e.click_count == 1 {
                                                        this.bias_thumb_pressed = true;
                                                    } else if e.click_count == 2
                                                        && this.bias_thumb_pressed
                                                    {
                                                        this.reset_bias(window, cx);
                                                        cx.stop_propagation();
                                                    }
                                                },
                                            )),
                                    ),
                            ),
                    )
                    .child(div().mt(CURVE_INSET + CURVE_ROW_GAP).text_xs().child(value));
                div()
                    .flex()
                    .gap_4()
                    .child(self.curve_graph(cx))
                    .child(column)
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .relative()
                    .child({
                        let top = Rc::clone(&self.captured_top);
                        canvas(move |bounds, _, _| top.set(bounds.top()), |_, _, _, _| {})
                            .absolute()
                            .size_full()
                    })
                    .child(section_heading("Captured brightness"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .when(connected, |row| {
                                row.child(
                                    div()
                                        .track_focus(&self.color_focus)
                                        .capture_any_mouse_down({
                                            let handle = self.color_focus.clone();
                                            move |_, window, cx| window.focus(&handle, cx)
                                        })
                                        .on_key_down(cx.listener(
                                            |this, event: &KeyDownEvent, _, cx| {
                                                if matches!(
                                                    event.keystroke.key.as_str(),
                                                    "enter" | "space"
                                                ) {
                                                    let color = !this.color_thumbnails;
                                                    this.set_color_thumbnails(color, cx);
                                                }
                                            },
                                        ))
                                        .child(
                                            Switch::new("color-thumbnails")
                                                .checked(self.color_thumbnails)
                                                .label("Color")
                                                .on_change(cx.listener(|this, checked, _, cx| {
                                                    this.set_color_thumbnails(*checked, cx);
                                                })),
                                        ),
                                )
                            })
                            .child(
                                Button::new("connect")
                                    .label(connect_label)
                                    .w(CONNECT_WIDTH)
                                    .disabled(!shm_available)
                                    .with_variant(if connected {
                                        ButtonVariant::Ghost
                                    } else {
                                        ButtonVariant::Default
                                    })
                                    .track_focus(&self.connect_focus)
                                    .on_click(cx.listener(move |this, _event, window, cx| {
                                        this.set_connected(!connected);
                                        window.focus(&this.connect_focus, cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(capture_rows(
                !self.config.enabled,
                &self.webcam_images,
                self.stale(Source::Webcam),
                &self.screen_images,
                self.stale(Source::Screen),
                [
                    thumbnail_height(&self.webcam_thumbs, Source::Webcam),
                    thumbnail_height(&self.screen_thumbs, Source::Screen),
                ],
                (
                    [Source::Webcam, Source::Screen].map(|row| {
                        self.locked_thumbnail
                            .filter(|(source, _)| *source == row)
                            .map(|(_, place)| place.index(self.row_len(row)))
                    }),
                    cx.theme().primary,
                ),
                placeholder_bg,
                self.thumbnail_count,
                &cx.entity(),
                self.throttle_note().filter(|_| self.connected).map(|note| {
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().popover)
                        .text_color(cx.theme().popover_foreground)
                        .text_xs()
                        .child(note)
                }),
            ))),
            )
            .when(self.tab == Tab::Battery, |content| {
                content.child(
                    div()
                        .id("battery-scroll")
                        .flex()
                        .flex_col()
                        .size_full()
                        .gap_4()
                        .p_4()
                        .overflow_y_scroll()
                        .child(section_heading("Webcam on battery"))
                        .child(self.keep_connected_switch(cx))
                        .child(self.interval_row(&self.read_every_focus, &self.read_every, cx))
                        .child(section_heading("Low battery"))
                        .child(labeled_row(
                            "Starts below",
                            None,
                            focusable_slider(
                                &self.battery_throttle_focus,
                                self.battery_throttle.clone(),
                                Slider::new(&self.battery_throttle),
                            ),
                            threshold_text(self.battery_throttle.read(cx).value().end()),
                        ))
                        .child(self.interval_row(&self.read_every_low_focus, &self.read_every_low, cx))
                        .child(section_heading("Pause"))
                        .child(labeled_row(
                            "Pause below",
                            None,
                            focusable_slider(
                                &self.battery_sleep_focus,
                                self.battery_sleep.clone(),
                                Slider::new(&self.battery_sleep),
                            ),
                            threshold_text(self.battery_sleep.read(cx).value().end()),
                        )),
                )
            })
            .when(self.tab == Tab::History, |content| {
                content.child(self.history_tab(window, cx))
            })
            .when(self.tab == Tab::Logs, |content| {
                content.child(self.logs_tab(cx))
            })
            .when(self.tab == Tab::Devices, |content| {
                content.child(self.devices_tab(cx))
            }),
        )
        .child(self.status_bar(cx))
        .children(blank)
        .children(preview)
        .children(hint)
    }
}

impl SettingsView {
    fn keep_connected_switch(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let set = |this: &mut Self, on: bool, cx: &mut Context<Self>| {
            this.config.webcam_keep_connected = on;
            this.save_config();
            cx.notify();
        };
        div()
            .id("keep-connected")
            .flex()
            .track_focus(&self.keep_connected_focus)
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    set(this, !this.config.webcam_keep_connected, cx);
                }
            }))
            .tooltip(|window, cx| {
                Tooltip::new("On: the camera light stays lit. Off: it blinks at each reading")
                    .build(window, cx)
            })
            .child(
                Switch::new("keep-connected-switch")
                    .checked(self.config.webcam_keep_connected)
                    .label("Keep camera connected")
                    .on_change(cx.listener(move |this, checked, _window, cx| {
                        set(this, *checked, cx);
                    })),
            )
    }

    fn interval_row(
        &self,
        focus: &FocusHandle,
        state: &Entity<SliderState>,
        cx: &App,
    ) -> impl IntoElement {
        labeled_row(
            "Read webcam every",
            None,
            focusable_slider(focus, state.clone(), Slider::new(state)),
            format!("{}s", interval_secs(state.read(cx).value().end())),
        )
    }
}

/// The place in [`READ_INTERVALS`] closest to `ms`.
fn interval_place(ms: u64) -> f32 {
    let place = (0..READ_INTERVALS.len()).min_by_key(|&i| ms.abs_diff(READ_INTERVALS[i] * 1000));
    place.unwrap_or(0) as f32
}

fn interval_secs(place: f32) -> u64 {
    READ_INTERVALS[(place.round().max(0.0) as usize).min(READ_INTERVALS.len() - 1)]
}

fn threshold_text(value: f32) -> String {
    if value.round() <= 0.0 {
        "Never".into()
    } else {
        pct_text(value)
    }
}

/// A tooltip saying what `clicks` of the left button do.
fn click_hint(
    clicks: usize,
    text: &'static str,
) -> impl Fn(&mut Window, &mut App) -> gpui_kit::AnyView + 'static {
    move |window, cx| {
        Tooltip::element(move |_, _| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .children((0..clicks).map(|_| Icon::new(IconName::MouseLeft).small()))
                .child(text)
        })
        .build(window, cx)
    }
}

fn section_heading(text: &'static str) -> impl IntoElement {
    div().text_lg().child(text)
}

/// A slider with its label above and its current value in a fixed-width
/// column to the right — standing in for the old egui `DragValue` next to
/// each slider, so there's still a definite number to check a drag against.
fn labeled_row(
    label: &'static str,
    hint: Option<&'static str>,
    slider: impl IntoElement,
    value_text: String,
) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_baseline()
                .gap_2()
                .child(div().text_sm().child(label))
                .when_some(hint, |row, hint| {
                    row.child(div().text_xs().text_color(rgb(0x888888)).child(hint))
                }),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(slider)
                .child(
                    div()
                        .w(px(90.0))
                        .flex_shrink_0()
                        .text_sm()
                        .text_right()
                        .whitespace_nowrap()
                        .child(value_text),
                ),
        )
}

fn pct_text(value: f32) -> String {
    format!("{}%", value.round() as i32)
}

fn decimal_text(value: f32) -> String {
    format!("{value:.2}")
}

#[cfg(test)]
mod tests {
    use super::Place;

    #[test]
    fn a_locked_thumbnail_keeps_its_place_as_the_row_changes() {
        // The 4th of 10 moves in as the row narrows, and back out again.
        let place = Place::of(3, 10);
        assert_eq!([10, 7, 5, 7, 10].map(|n| place.index(n)), [3, 2, 1, 2, 3]);
        // The two at each end stay there.
        for (index, at_20) in [(0, 0), (1, 1), (8, 18), (9, 19)] {
            assert_eq!(Place::of(index, 10).index(20), at_20);
        }
        // One in the middle never turns into an end.
        assert_eq!(Place::of(2, 32).index(5), 1);
        assert_eq!(Place::of(29, 32).index(5), 3);
    }
}
