//! The settings window content — gpui-kit port of the old egui sliders.
//!
//! A Settings/Logs tab bar (the Logs tab is a placeholder: it depends on
//! structured daemon logging that doesn't exist yet and is deliberately
//! deferred).

use std::sync::Arc;
use std::time::Duration;

use image::Frame;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::ActiveTheme;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use gpui_kit::base::{Disableable, SliderIndicator, SliderThumb, SliderTrack};

use nitwit_common::captured_brightness_shm::CapturedBrightnessShm;
use nitwit_common::{Config, GrayThumb};

const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// A fixed window size, generous enough to fit all of today's content without
/// scrolling (unlike the old egui window, which measured its own panels'
/// rendered height every frame and resized to match exactly — gpui-kit's
/// layout is flex-based rather than frame-by-frame-measured, so this port
/// doesn't auto-fit). The content area also scrolls (see `render`) as a
/// safety net against this estimate being wrong, rather than something to
/// rely on day to day.
///
/// The height adds [`TAB_BAR_HEIGHT`] on top of the 820px content estimate, so
/// the tab bar doesn't eat into room that estimate already accounted for.
pub fn window_size() -> Size<Pixels> {
    size(px(680.0), [px(820.0), TAB_BAR_HEIGHT].into_iter().sum())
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
    config: Config,

    shm: Option<CapturedBrightnessShm>,
    connected: bool,
    webcam_images: Vec<Arc<RenderImage>>,
    screen_images: Vec<Arc<RenderImage>>,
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
    last_webcam_level0: Option<Vec<u8>>,
    last_screen_level0: Option<Vec<u8>>,

    brightness_range: Entity<SliderState>,
    bias: Entity<SliderState>,
    smoothing: Entity<SliderState>,
    battery_throttle: Entity<SliderState>,
    battery_sleep: Entity<SliderState>,
    battery_resume: Entity<SliderState>,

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
    battery_resume_focus: FocusHandle,

    /// Button implements `InteractiveElement` directly, so (unlike the
    /// sliders) it can just take one of ours as-is.
    connect_focus: FocusHandle,

    /// Same situation as the sliders — `Switch` has no hook to take an
    /// external handle and has no keyboard support of its own at all (no
    /// Enter/Space activation like `Button` gets for free), so the wrapping
    /// div in `render` owns focus and reimplements Enter/Space toggling.
    enabled_focus: FocusHandle,

    tab: Tab,

    _subscriptions: Vec<Subscription>,
}

impl SettingsView {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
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
                .max(1.5)
                .step(0.01)
                .default_value(config.bias as f32)
        });
        let smoothing = cx.new(|_| {
            SliderState::new()
                .min(0.05)
                .max(1.0)
                .step(0.01)
                .default_value(config.ema_alpha as f32)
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
        let battery_resume = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(100.0)
                .step(1.0)
                .default_value(config.resume_pct as f32)
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe(&brightness_range, |this, _state, event, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.min_brightness_frac = v.start() as f64 / 100.0;
                this.config.max_brightness_frac = v.end() as f64 / 100.0;
                this.save_config();
                cx.notify();
            }
        }));
        subscriptions.push(cx.subscribe(&bias, |this, _state, event, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.bias = v.end() as f64;
                this.save_config();
                cx.notify();
            }
        }));
        subscriptions.push(cx.subscribe(&smoothing, |this, _state, event, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.ema_alpha = v.end() as f64;
                this.save_config();
                cx.notify();
            }
        }));
        subscriptions.push(cx.subscribe(&battery_throttle, |this, _state, event, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.battery_low_pct = v.end() as f64;
                this.save_config();
                cx.notify();
            }
        }));
        subscriptions.push(cx.subscribe(&battery_sleep, |this, _state, event, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.low_battery_sleep_pct = v.end() as f64;
                this.save_config();
                cx.notify();
            }
        }));
        subscriptions.push(cx.subscribe(&battery_resume, |this, _state, event, cx| {
            if let SliderEvent::Release(v) = event {
                this.config.resume_pct = v.end() as f64;
                this.save_config();
                cx.notify();
            }
        }));

        let mut view = Self {
            config,
            shm,
            connected: false,
            webcam_images: Vec::new(),
            screen_images: Vec::new(),
            webcam_unchanged_polls: 0,
            screen_unchanged_polls: 0,
            last_webcam_level0: None,
            last_screen_level0: None,
            brightness_range,
            bias,
            smoothing,
            battery_throttle,
            battery_sleep,
            battery_resume,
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
            battery_resume_focus: cx.focus_handle(),
            connect_focus: cx.focus_handle().tab_stop(true),
            enabled_focus: cx.focus_handle().tab_stop(true),
            tab: Tab::Settings,
            _subscriptions: subscriptions,
        };
        // Closing the window now actually exits the process, so a reconnect
        // on the next launch needs this to pick back up where the last one
        // left off, rather than always starting cold.
        if load_connected_state() {
            view.set_connected(true);
        }

        let _ = window;
        Self::spawn_poll(cx);
        view
    }

    fn save_config(&self) {
        if let Err(e) = self.config.save() {
            eprintln!("nitwit-app: failed to save config: {e:#}");
        }
    }

    fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
        save_connected_state(connected);
        if let Some(shm) = &self.shm {
            shm.set_captured_brightness_requested(connected);
        }
        if !connected {
            self.webcam_images.clear();
            self.screen_images.clear();
            self.webcam_unchanged_polls = 0;
            self.screen_unchanged_polls = 0;
            self.last_webcam_level0 = None;
            self.last_screen_level0 = None;
        }
    }

    /// Tracks a row's own `*_unchanged_polls`/`last_*_level0` pair — see
    /// their doc comment — given this poll's most detailed level, `None` if
    /// this row captured no levels at all this tick.
    fn track_staleness(unchanged_polls: &mut u32, last_level0: &mut Option<Vec<u8>>, thumbs: &[GrayThumb]) {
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

    fn spawn_poll(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let alive = this
                    .update(cx, |view, cx| {
                        if view.connected {
                            if let Some(shm) = &view.shm {
                                let (_, webcam_thumbs, _, screen_thumbs) = shm.read_snapshot();
                                Self::track_staleness(
                                    &mut view.webcam_unchanged_polls,
                                    &mut view.last_webcam_level0,
                                    &webcam_thumbs,
                                );
                                Self::track_staleness(
                                    &mut view.screen_unchanged_polls,
                                    &mut view.last_screen_level0,
                                    &screen_thumbs,
                                );
                                view.webcam_images =
                                    webcam_thumbs.iter().map(thumb_to_image).collect();
                                view.screen_images =
                                    screen_thumbs.iter().map(thumb_to_image).collect();
                            }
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
            shm.set_captured_brightness_requested(false);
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

/// Converts a `GrayThumb`'s raw single-channel bitmap into a GPUI texture,
/// replicated across R/G/B with full alpha (gpui's own image loader swaps
/// the R and B bytes to get the BGRA order its renderer expects, but R and B
/// are already equal here, so that swap is a no-op and can be skipped), and
/// nearest-neighbor-upscaled to at least [`MIN_TEXTURE_SIZE`] on its longer
/// side (see its docs for why) — a no-op for any level already that large.
fn thumb_to_image(thumb: &GrayThumb) -> Arc<RenderImage> {
    let longer_side = thumb.width.max(thumb.height).max(1);
    let scale = (MIN_TEXTURE_SIZE / longer_side).max(1);
    let out_w = thumb.width * scale;
    let out_h = thumb.height * scale;

    let mut rgba = Vec::with_capacity((out_w * out_h * 4) as usize);
    for y in 0..out_h {
        let src_y = y / scale;
        for x in 0..out_w {
            let src_x = x / scale;
            let p = thumb.pixels[(src_y * thumb.width + src_x) as usize];
            rgba.extend_from_slice(&[p, p, p, 255]);
        }
    }
    let buffer = image::RgbaImage::from_raw(out_w, out_h, rgba)
        .expect("upscaled buffer's dimensions should match its pixel data length");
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
const THUMBNAIL_HEIGHT: Pixels = px(90.0);

/// A placeholder tile's background when it has no image yet — faint rather
/// than a flat mid-gray, and on the *opposite* side of the active theme's
/// own lightness from its content, so it still reads as "empty" in both a
/// light and a dark theme instead of looking right only in whichever one
/// `0x3a3a3a` happened to suit.
fn thumbnail_placeholder_bg(dark_theme: bool) -> Hsla {
    if dark_theme { hsla(0., 0., 1., 0.1) } else { hsla(0., 0., 0., 0.1) }
}

/// One thumbnail cell, showing the real captured bitmap stretched to fill
/// regardless of its source aspect ratio (the last, 1x1 pyramid stage
/// shouldn't be stretched into a square the way preserving aspect ratio
/// would do), or a faint placeholder when nothing has been captured yet
/// (e.g. right after Connect, before the first poll). `overflow_hidden`
/// matters here: without it, the image can paint past this element's edges
/// into its neighbors.
fn thumbnail_cell(image: Option<&Arc<RenderImage>>, placeholder_bg: Hsla) -> impl IntoElement {
    let tile = div()
        .flex_shrink_0()
        .w(THUMBNAIL_WIDTH)
        .h(THUMBNAIL_HEIGHT)
        .overflow_hidden()
        .bg(placeholder_bg);
    match image {
        Some(image) => tile.child(img(image.clone()).size_full().object_fit(ObjectFit::Fill)),
        None => tile,
    }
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
fn stale_row_placeholder(height: Pixels) -> impl IntoElement {
    div()
        .min_w(row_min_width())
        .h(height)
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .text_color(rgb(0x888888))
        .child("Waiting for a fresh capture…")
}

/// Consecutive unchanged polls (at `POLL_INTERVAL` each) before a row counts
/// as stale — about 3 seconds. Long enough that sensor noise never trips a
/// live webcam and a screen legitimately sitting still for a moment or two
/// doesn't either, short enough to show up quickly during an actual stall.
const STALE_AFTER_POLLS: u32 = 20;

/// Either a row of 5 [`thumbnail_cell`]s, or — while `stale` —
/// `stale_row_placeholder` in their place.
fn thumbnail_row(images: &[Arc<RenderImage>], stale: bool, placeholder_bg: Hsla) -> AnyElement {
    if stale {
        return stale_row_placeholder(THUMBNAIL_HEIGHT).into_any_element();
    }
    div()
        .min_w(row_min_width())
        .flex()
        .justify_between()
        .children((0..5).map(|i| thumbnail_cell(images.get(i), placeholder_bg)))
        .into_any_element()
}

/// The gap between the webcam and screen rows — its own explicit value,
/// not `#settings-scroll`'s generic `gap_4` between unrelated sections,
/// so [`capture_rows`]'s combined-placeholder height has an exact number
/// to add up to.
const CAPTURE_ROWS_GAP: Pixels = px(8.0);

/// The webcam and screen capture rows together: normally each is
/// [`thumbnail_row`] on its own, but when *neither* has fresh data, two
/// side-by-side "Waiting for a fresh capture…" messages would just say
/// the same thing twice — so this collapses them into one, spanning both
/// rows' combined height.
fn capture_rows(
    webcam_images: &[Arc<RenderImage>],
    webcam_stale: bool,
    screen_images: &[Arc<RenderImage>],
    screen_stale: bool,
    placeholder_bg: Hsla,
) -> impl IntoElement {
    let wrapper = div().min_w(row_min_width()).flex().flex_col().gap(CAPTURE_ROWS_GAP);
    if webcam_stale && screen_stale {
        let combined_height: Pixels =
            [THUMBNAIL_HEIGHT, THUMBNAIL_HEIGHT, CAPTURE_ROWS_GAP].into_iter().sum();
        wrapper.child(stale_row_placeholder(combined_height))
    } else {
        wrapper
            .child(thumbnail_row(webcam_images, webcam_stale, placeholder_bg))
            .child(thumbnail_row(screen_images, screen_stale, placeholder_bg))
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
        ))
        .child(range_thumb(
            state,
            false,
            percentage.end,
            end_focus,
            end_focused,
            &colors,
        ))
}

/// Height of [`SettingsView::tab_bar`].
const TAB_BAR_HEIGHT: Pixels = px(44.0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Settings,
    Logs,
}

impl SettingsView {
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
                    cx.notify();
                }))
                .child(label)
        };
        let bar_bg = Background::from(cx.theme().tab_bar);
        div()
            .flex_shrink_0()
            .w_full()
            .h(TAB_BAR_HEIGHT)
            .flex()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(bar_bg)
            .child(tab_button("tab-settings", "Settings", Tab::Settings, cx))
            .child(tab_button("tab-logs", "Logs", Tab::Logs, cx))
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
                    ),
            )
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
        let placeholder_bg = thumbnail_placeholder_bg(cx.theme().mode.is_dark());

        // The outer div fills whatever the window's actual current size is
        // (not the fixed `window_size()` constant) so the background always
        // covers the whole window, including if it's resized larger than
        // that constant — `is_resizable: false` is meant to prevent that in
        // the first place, but this doesn't depend on that holding. The tab bar keeps its own fixed height
        // and the content between them scrolls, so a window shorter than
        // `window_size()` scrolls the settings rather than clipping a bar.
        // Per-row minimum sizes (`row_min_width`, `THUMBNAIL_HEIGHT`) keep
        // sparse content — a stale row's one-line message — from shrinking
        // the window itself.
        div()
        .size_full()
        .flex()
        .flex_col()
        .child(self.tab_bar(cx))
        .child(
        div()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .bg(Background::from(cx.theme().background))
            .text_color(cx.theme().foreground)
            .when(self.tab == Tab::Settings, |content| content.child(
            div()
            .id("settings-scroll")
            .flex()
            .flex_col()
            .size_full()
            .gap_4()
            .p_4()
            .overflow_y_scroll()
            .child(
                section_heading("Brightness"),
            )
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
                    Slider::new(&self.bias),
                );
                labeled_row("Bias (Dim ↔ Bright)", None, slider, value)
            })
            .child(section_heading("Responsiveness"))
            .child({
                let value = decimal_text(self.smoothing.read(cx).value().end());
                let slider = focusable_slider(
                    &self.smoothing_focus,
                    self.smoothing.clone(),
                    Slider::new(&self.smoothing),
                );
                labeled_row("Smoothing", None, slider, value)
            })
            .child(section_heading("Battery behavior"))
            .child({
                let value = pct_text(self.battery_throttle.read(cx).value().end());
                let slider = focusable_slider(
                    &self.battery_throttle_focus,
                    self.battery_throttle.clone(),
                    Slider::new(&self.battery_throttle),
                );
                labeled_row("Throttle below", None, slider, value)
            })
            .child({
                let value = pct_text(self.battery_sleep.read(cx).value().end());
                let slider = focusable_slider(
                    &self.battery_sleep_focus,
                    self.battery_sleep.clone(),
                    Slider::new(&self.battery_sleep),
                );
                labeled_row("Sleep below", None, slider, value)
            })
            .child({
                let value = pct_text(self.battery_resume.read(cx).value().end());
                let slider = focusable_slider(
                    &self.battery_resume_focus,
                    self.battery_resume.clone(),
                    Slider::new(&self.battery_resume),
                );
                labeled_row("Resume at", None, slider, value)
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_heading("Captured brightness"))
                    .child(
                        Button::new("connect")
                            .label(connect_label)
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
            )
            .child(capture_rows(
                &self.webcam_images,
                self.connected && self.webcam_unchanged_polls >= STALE_AFTER_POLLS,
                &self.screen_images,
                self.connected && self.screen_unchanged_polls >= STALE_AFTER_POLLS,
                placeholder_bg,
            ))),
            )
            .when(self.tab == Tab::Logs, |content| {
                content.child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child("TODO: Implement this."),
                )
            }),
        )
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
