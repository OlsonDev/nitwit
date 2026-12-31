//! The Brightness tab's response-curve graph: maximum brightness at the top left
//! down to minimum at the bottom right, against how uncomfortable the screen is
//! (white content in a dark room). The two control points are dragged to draw
//! the curve; when the bias bends it, the drawn one stays visible behind the
//! one in effect. The target icon marks where the
//! latest reading falls.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants};
use gpui_kit::assets::IconName;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Icon};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use nitwit_common::{dimming, dimming_curve, discomfort, Curve};

use crate::settings_view::{RangeEnd, SettingsView};

pub(crate) const PLOT_HEIGHT: Pixels = px(240.0);
/// The title row above the plot, and the space under it.
pub(crate) const HEADER_HEIGHT: Pixels = px(32.0);
pub(crate) const ROW_GAP: Pixels = px(4.0);
/// What the default window leaves beside the bias slider; a wider one would
/// squash the curve flat.
const GRAPH_WIDTH: Pixels = px(624.0);
/// Room around the plotted square so the dots at its corners aren't cut off.
pub(crate) const INSET: Pixels = px(7.0);
const HANDLE_RADIUS: f32 = 6.0;
/// How close to a handle a press has to be to take hold of it.
const GRAB_RADIUS: Pixels = px(24.0);
const AXIS_WIDTH: Pixels = px(36.0);
const TARGET_SIZE: Pixels = px(14.0);
/// Line segments the curve is drawn with.
const SEGMENTS: u32 = 64;

/// What the graph remembers between frames.
#[derive(Default)]
pub(crate) struct CurveState {
    /// Where the graph was last painted, in window coordinates.
    plot: Rc<Cell<Bounds<Pixels>>>,
    /// The control point being dragged, 0 or 1.
    drag: Option<usize>,
}

/// The square the curve runs corner to corner across.
fn inner(bounds: Bounds<Pixels>) -> Bounds<Pixels> {
    Bounds::new(
        point(bounds.origin.x + INSET, bounds.origin.y + INSET),
        size(bounds.size.width - INSET * 2.0, bounds.size.height - INSET * 2.0),
    )
}

/// The window position of a point at `x` discomfort and `y` of the way from the
/// maximum down to the minimum.
fn place(area: Bounds<Pixels>, x: f64, y: f64) -> Point<Pixels> {
    point(
        area.origin.x + area.size.width * x as f32,
        area.origin.y + area.size.height * y as f32,
    )
}

fn dot(center: Point<Pixels>, radius: f32, color: Hsla) -> PaintQuad {
    let r = px(radius);
    fill(
        Bounds::new(point(center.x - r, center.y - r), size(r * 2.0, r * 2.0)),
        color,
    )
    .corner_radii(r)
}

fn stroke(window: &mut Window, points: impl IntoIterator<Item = Point<Pixels>>, width: f32, color: Hsla) {
    let mut line = PathBuilder::stroke(px(width));
    for (i, p) in points.into_iter().enumerate() {
        if i == 0 {
            line.move_to(p);
        } else {
            line.line_to(p);
        }
    }
    if let Ok(path) = line.build() {
        window.paint_path(path, color);
    }
}

/// The two control points, in the order their ends of the curve come.
fn control_points(curve: Curve) -> [(f64, f64); 2] {
    [(curve.x1, curve.y1), (curve.x2, curve.y2)]
}

impl SettingsView {
    /// Takes hold of the control point under the pointer, if there is one.
    fn grab_curve(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let area = inner(self.curve.plot.get());
        let distance = |(x, y): (f64, f64)| {
            let at = place(area, x, y);
            let (dx, dy) = (f32::from(at.x - position.x), f32::from(at.y - position.y));
            dx.hypot(dy)
        };
        self.curve.drag = control_points(self.config.curve)
            .map(distance)
            .into_iter()
            .enumerate()
            .filter(|&(_, d)| d <= f32::from(GRAB_RADIUS))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i);
        cx.notify();
    }

    /// Moves the held control point to the pointer, keeping it on the graph.
    fn drag_curve(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(point) = self.curve.drag else {
            return;
        };
        let area = inner(self.curve.plot.get());
        if area.size.width <= px(0.0) || area.size.height <= px(0.0) {
            return;
        }
        let hundredths = |v: f32| (f64::from(v).clamp(0.0, 1.0) * 100.0).round() / 100.0;
        let x = hundredths((position.x - area.origin.x) / area.size.width);
        let y = hundredths((position.y - area.origin.y) / area.size.height);
        let curve = &mut self.config.curve;
        if point == 0 {
            (curve.x1, curve.y1) = (x, y);
        } else {
            (curve.x2, curve.y2) = (x, y);
        }
        cx.notify();
    }

    fn end_curve_drag(&mut self, cx: &mut Context<Self>) {
        if self.curve.drag.take().is_some() {
            self.save_config();
            cx.notify();
        }
    }

    pub(crate) fn curve_graph(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (grid, muted) = (theme.border, theme.muted_foreground);
        let (foreground, background) = (theme.foreground, theme.background);
        let line: Hsla = theme.tokens.slider_bar.into();
        let thumb: Hsla = theme.tokens.slider_thumb.into();
        let ring = theme.ring;
        let (bias, drawn) = (self.config.bias, self.config.curve);
        let (min, max) = (self.config.min_brightness_frac, self.config.max_brightness_frac);
        let (low, high) = (min.min(max), min.max(max));
        let now = self
            .latest_reading()
            .map(|(ambient, content)| discomfort(ambient, content));
        let dragging = self.curve.drag;
        let plot = Rc::clone(&self.curve.plot);
        let view = cx.entity();

        let canvas_el = canvas(
            move |bounds, _, _| plot.set(bounds),
            move |bounds, _, window, _| {
                let area = inner(bounds);
                for i in 0..=4 {
                    let t = f64::from(i) / 4.0;
                    stroke(window, [place(area, 0.0, t), place(area, 1.0, t)], 1.0, grid.opacity(0.6));
                    stroke(window, [place(area, t, 0.0), place(area, t, 1.0)], 1.0, grid.opacity(0.6));
                }
                // The straight line, for comparison.
                stroke(window, [place(area, 0.0, 0.0), place(area, 1.0, 1.0)], 1.0, muted.opacity(0.4));

                let samples = |f: &dyn Fn(f64) -> f64| {
                    (0..=SEGMENTS)
                        .map(|i| {
                            let x = f64::from(i) / f64::from(SEGMENTS);
                            place(area, x, f(x))
                        })
                        .collect::<Vec<_>>()
                };
                if bias != 1.0 {
                    stroke(window, samples(&|x| dimming_curve(x, drawn)), 1.5, line.opacity(0.4));
                }
                stroke(window, samples(&|x| dimming(x, drawn, bias)), 2.0, line);

                for (i, (x, y)) in control_points(drawn).into_iter().enumerate() {
                    let corner = i as f64;
                    let handle = place(area, x, y);
                    stroke(window, [place(area, corner, corner), handle], 1.0, muted);
                    window.paint_quad(dot(place(area, corner, corner), 3.0, muted));
                    if dragging == Some(i) {
                        window.paint_quad(dot(handle, HANDLE_RADIUS + 3.0, ring));
                    }
                    window.paint_quad(dot(handle, HANDLE_RADIUS, line));
                    window.paint_quad(dot(handle, HANDLE_RADIUS - 2.0, thumb));
                }

                // Followed on the whole window, so a drag keeps going past the
                // graph's edges and ends wherever the button is let go.
                if dragging.is_some() {
                    let moving = view.clone();
                    window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble {
                            moving.update(cx, |view, cx| {
                                if e.pressed_button == Some(MouseButton::Left) {
                                    view.drag_curve(e.position, cx);
                                } else {
                                    view.end_curve_drag(cx);
                                }
                            });
                        }
                    });
                    let releasing = view.clone();
                    window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble {
                            releasing.update(cx, |view, cx| view.end_curve_drag(cx));
                        }
                    });
                }
            },
        )
        .size_full();

        let percent = |v: f64| format!("{:.0}%", v * 100.0);
        let target = now.map(|d| high - dimming(d, drawn, bias) * (high - low));
        // The end being adjusted stands out, tying the axis to its thumb.
        let marked = if theme.mode.is_dark() { white() } else { black() };
        let held = self.held_range_end;
        let axis_label = |text: String, end: RangeEnd| {
            div()
                .when(held == Some(end), |label| label.text_color(marked))
                .child(text)
        };
        let y_labels = div()
            .w(AXIS_WIDTH)
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .justify_between()
            .items_end()
            .pr_1()
            .text_xs()
            // A wide font spills into the margin rather than wrapping.
            .whitespace_nowrap()
            .text_color(muted)
            .child(axis_label(percent(high), RangeEnd::Max))
            .child(axis_label(percent(low), RangeEnd::Min));
        // Laid over the canvas, inset like the plotted square, so fractions of
        // it are graph coordinates.
        let marker = now.zip(target).map(|(d, target)| {
            let text: SharedString = percent(target).into();
            div()
                .absolute()
                .top(INSET)
                .left(INSET)
                .right(INSET)
                .bottom(INSET)
                .child(
                    div()
                        .id("curve-target")
                        .absolute()
                        .left(relative(d as f32))
                        .top(relative(dimming(d, drawn, bias) as f32))
                        .ml(TARGET_SIZE * -0.5)
                        .mt(TARGET_SIZE * -0.5)
                        .size(TARGET_SIZE)
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(background)
                        .child(Icon::new(IconName::Target).size(TARGET_SIZE).text_color(foreground))
                        .tooltip(move |window, cx| {
                            let text = text.clone();
                            Tooltip::element(move |_, _| {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .child(text.clone())
                                    .child(Icon::new(IconName::Target).size(TARGET_SIZE))
                                    .child("Target screen brightness")
                            })
                            .build(window, cx)
                        }),
                )
        });
        // A hand over what can be taken hold of, closed while holding it.
        let dragging = self.curve.drag.is_some();
        let handles = [("bright-handle", "Bright handle"), ("dark-handle", "Dark handle")];
        let grips = control_points(drawn).into_iter().zip(handles).map(|((x, y), (id, name))| {
            div()
                .id(id)
                .tooltip(move |window, cx| Tooltip::new(name).build(window, cx))
                .absolute()
                .left(relative(x as f32))
                .top(relative(y as f32))
                .ml(GRAB_RADIUS * -1.0)
                .mt(GRAB_RADIUS * -1.0)
                .size(GRAB_RADIUS * 2.0)
                .rounded_full()
                .cursor(if dragging { CursorStyle::ClosedHand } else { CursorStyle::OpenHand })
        });
        let grips = div()
            .absolute()
            .top(INSET)
            .left(INSET)
            .right(INSET)
            .bottom(INSET)
            .children(grips);
        let graph = div()
            .relative()
            .flex_1()
            .h_full()
            .when(dragging, |d| d.cursor(CursorStyle::ClosedHand))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, cx| this.grab_curve(e.position, cx)),
            )
            .child(canvas_el)
            .child(grips)
            .children(marker);

        // The two ends of the curve, named as their handles are, with what
        // puts you there in the tooltip.
        let end = |id: &'static str, name: &'static str, meaning: &'static str| {
            div()
                .id(id)
                .tooltip(move |window, cx| Tooltip::new(meaning).build(window, cx))
                .child(name)
        };

        div()
            .flex()
            .flex_col()
            .gap(ROW_GAP)
            .w_full()
            .max_w(GRAPH_WIDTH)
            .child(
                div()
                    .h(HEADER_HEIGHT)
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().child("Response curve"))
                    .child(
                        Button::new("reset-curve")
                            .label("Straight")
                            .with_variant(ButtonVariant::Ghost)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.config.curve = Curve::STRAIGHT;
                                this.save_config();
                                cx.notify();
                            })),
                    ),
            )
            .child(div().h(PLOT_HEIGHT).flex().child(y_labels).child(graph))
            .child(
                div()
                    .pl(AXIS_WIDTH)
                    .flex()
                    .justify_between()
                    .text_xs()
                    .text_color(muted)
                    .child(end("curve-bright-end", "Bright", "When in brightness or viewing all-black content"))
                    .child(end("curve-dark-end", "Dark", "When in darkness viewing all-white content")),
            )
    }
}
