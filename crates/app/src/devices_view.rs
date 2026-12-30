//! The Devices tab: what the screen, webcam, daemon and battery are and are
//! doing. The window reads the hardware for itself, when it opens and then
//! about once a second while the tab is showing; only what the daemon alone
//! knows is asked of it, over D-Bus (see `nitwit_common::stats`).

use std::collections::BTreeSet;
use std::time::Instant;

use gpui_kit::component::button::Button;
use gpui_kit::component::{ActiveTheme, Disableable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use v4l::video::Capture;

use nitwit_common::stats::{Figures, BUS_NAME, OBJECT_PATH};

use crate::settings_view::SettingsView;

const LABEL_WIDTH: Pixels = px(230.0);
/// Widths of the modes table's columns: the resolution's width, "×" and
/// height, then the rate and a column for each format.
const MODE_WIDTHS: [Pixels; 3] = [px(44.0), px(20.0), px(44.0)];
const RATE_WIDTH: Pixels = px(44.0);
const FORMAT_WIDTH: Pixels = px(90.0);
/// Between the numbers and the formats.
const FORMAT_GAP: Pixels = px(24.0);
const IN_USE: &str = "In use";
const FORMATS: [&str; 2] = ["MJPG", "YUYV"];
/// Screens and their settings are asked of `kscreen-doctor`, a whole process,
/// so less often than the rest.
const SCREEN_EVERY: u32 = 5;

type Rows = Vec<(String, String)>;

#[derive(Clone, Default)]
struct Camera {
    name: String,
    usb: String,
    /// Width, height, frames per second, and place in [`FORMATS`].
    modes: BTreeSet<(u32, u32, u32, usize)>,
}

/// One round of reading. `None` for what wasn't read this time.
#[derive(Default)]
struct Reading {
    screens: Option<Vec<Rows>>,
    camera: Option<Camera>,
    controls: Rows,
    battery: Rows,
    /// Nothing while the daemon doesn't answer.
    figures: Option<(Instant, Figures)>,
}

#[derive(Default)]
pub struct DevicesState {
    screens: Vec<Rows>,
    camera: Camera,
    controls: Rows,
    battery: Rows,
    figures: Option<(Instant, Figures)>,
    /// Screen frames and webcam reads per second, and percent of one core.
    rates: Option<(f64, f64, f64)>,
    reading: bool,
    rounds: u32,
}

fn read(path: impl AsRef<std::path::Path>) -> Option<String> {
    Some(std::fs::read_to_string(path).ok()?.trim().to_string())
}

/// The names a screen gives itself in its EDID.
fn screen_model(output: &str) -> Option<String> {
    let suffix = format!("-{output}");
    let dir = std::fs::read_dir("/sys/class/drm").ok()?.flatten().find(|d| {
        d.file_name().to_string_lossy().ends_with(&suffix)
            && read(d.path().join("status")).as_deref() == Some("connected")
    })?;
    let edid = std::fs::read(dir.path().join("edid")).ok()?;
    let names: Vec<String> = (54..126)
        .step_by(18)
        .filter_map(|at| edid.get(at..at + 18))
        // Text descriptors: a product name or a free-form string.
        .filter(|d| d[..3] == [0, 0, 0] && matches!(d[3], 0xfc | 0xfe))
        .map(|d| String::from_utf8_lossy(&d[5..]).split('\n').next().unwrap_or("").trim().to_string())
        .filter(|name| name.chars().any(|c| c.is_ascii_alphanumeric()))
        .collect();
    (!names.is_empty()).then(|| names.join(" "))
}

/// Each enabled screen as KWin reports it.
fn screens() -> Option<Vec<Rows>> {
    let run = std::process::Command::new("kscreen-doctor").arg("-j").output().ok()?;
    let json: serde_json::Value = serde_json::from_slice(&run.stdout).ok()?;
    let mut panels: Vec<_> =
        std::fs::read_dir("/sys/class/backlight").into_iter().flatten().flatten().collect();
    panels.sort_by_key(|p| p.file_name());
    let steps = panels.first().and_then(|p| read(p.path().join("max_brightness")));
    let outputs = json["outputs"].as_array()?.iter().filter(|o| o["enabled"].as_bool() == Some(true));
    let screens = outputs.filter_map(|o| {
        let name = o["name"].as_str()?;
        let current = o["currentModeId"].as_str()?;
        let mode = o["modes"].as_array()?.iter().find(|m| m["id"].as_str() == Some(current))?;
        let size = (mode["size"]["width"].as_u64()?, mode["size"]["height"].as_u64()?);
        let model = screen_model(name).unwrap_or_else(|| "Unknown".into());
        let mut rows: Rows = vec![
            ("Model".into(), format!("{model} ({name})")),
            ("Resolution".into(), format!("{}×{}", size.0, size.1)),
            ("Refresh rate".into(), format!("{:.0}Hz", mode["refreshRate"].as_f64()?)),
            ("Scale".into(), format!("{:.0}%", o["scale"].as_f64()? * 100.0)),
        ];
        // The backlight is the built-in panel's.
        if name.starts_with("eDP") {
            rows.extend(steps.clone().map(|s| ("Brightness steps".into(), s)));
        }
        Some(rows)
    });
    Some(screens.collect())
}

/// The maker's name for a USB vendor, from the system's list.
fn usb_vendor(id: &str) -> Option<String> {
    let list = std::fs::read_to_string("/usr/share/hwdata/usb.ids").ok()?;
    list.lines().find_map(|line| Some(line.strip_prefix(id)?.strip_prefix("  ")?.to_string()))
}

/// The webcam's names and every mode it offers.
fn camera() -> Camera {
    let sys = std::path::Path::new("/sys/class/video4linux/video0");
    // The USB device is the parent of the interface the video node belongs to.
    let usb = sys.join("device/..");
    let ids = read(usb.join("idVendor")).zip(read(usb.join("idProduct")));
    // The video node's own name is cut off at 31 characters.
    let name = read(usb.join("product")).or_else(|| read(sys.join("name"))).unwrap_or_else(|| "—".into());
    let usb = ids.map_or_else(String::new, |(vendor, product)| {
        let maker = usb_vendor(&vendor).map(|m| format!(" ({m})")).unwrap_or_default();
        format!("{vendor}:{product}{maker}")
    });

    let mut modes = BTreeSet::new();
    if let Ok(dev) = v4l::Device::new(0) {
        for (column, fourcc) in FORMATS.iter().enumerate() {
            let fourcc = v4l::FourCC::new(fourcc.as_bytes().try_into().expect("four letters"));
            let sizes = dev.enum_framesizes(fourcc).into_iter().flatten();
            for size in sizes.flat_map(|frame| frame.size.to_discrete()) {
                for i in dev.enum_frameintervals(fourcc, size.width, size.height).into_iter().flatten() {
                    if let v4l::frameinterval::FrameIntervalEnum::Discrete(f) = i.interval {
                        let fps = (f.denominator + f.numerator / 2) / f.numerator.max(1);
                        modes.insert((size.width, size.height, fps, column));
                    }
                }
            }
        }
    }
    Camera { name, usb, modes }
}

/// The top of one control's range. `Device::query_controls` would say, but it
/// panics on a kind of control it doesn't know, which some cameras have.
fn control_max(dev: &v4l::Device, id: u32) -> Option<i32> {
    // SAFETY: an all-zero `v4l2_queryctrl` is valid, and the ioctl fills the
    // one passed, which outlives the call.
    unsafe {
        let mut query: v4l::v4l_sys::v4l2_queryctrl = std::mem::zeroed();
        query.id = id;
        v4l::v4l2::ioctl(
            dev.handle().fd(),
            v4l::v4l2::vidioc::VIDIOC_QUERYCTRL,
            std::ptr::from_mut(&mut query).cast(),
        )
        .ok()?;
        Some(query.maximum)
    }
}

/// The exposure and white balance settings the camera has, as they stand.
fn controls() -> Rows {
    use v4l::control::Value;
    let Ok(dev) = v4l::Device::new(0) else {
        return Vec::new();
    };
    let get = |id: u32| match dev.control(id).ok()?.value {
        Value::Integer(v) => Some(v),
        Value::Boolean(v) => Some(i64::from(v)),
        _ => None,
    };
    let on = |v: i64| if v == 0 { "Off" } else { "On" }.to_string();
    // V4L2_CID_EXPOSURE_AUTO: 1 is manual, anything else automatic.
    let automatic = get(0x009a_0901).map(|v| v != 1);
    let backlight_max = control_max(&dev, 0x0098_091c);
    [
        ("Auto exposure", automatic.map(|v| on(v.into()))),
        (
            "Exposure time",
            // While automatic, the camera doesn't say what it is using.
            match automatic {
                Some(true) => Some("Chosen by the camera, not reported".into()),
                _ => get(0x009a_0902).map(|v| format!("{:.1}ms", v as f64 / 10.0)),
            },
        ),
        ("Lower frame rate in low light", get(0x009a_0903).map(on)),
        ("Auto white balance", get(0x0098_090c).map(on)),
        (
            "Backlight compensation",
            get(0x0098_091c).zip(backlight_max).map(|(v, max)| format!("{v} (from 0 to {max})")),
        ),
        ("Gain", get(0x0098_0913).map(|v| v.to_string())),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_string(), value?)))
    .collect()
}

/// KDE's own smoothed estimate, so that the two agree.
fn minutes_left() -> Option<u64> {
    let bus = zbus::blocking::Connection::session().ok()?;
    let power = zbus::blocking::Proxy::new(
        &bus,
        "org.kde.Solid.PowerManagement",
        "/org/kde/Solid/PowerManagement",
        "org.kde.Solid.PowerManagement",
    )
    .ok()?;
    let ms: u64 = power.call("smoothedBatteryRemainingTime", &()).ok()?;
    (ms > 0).then_some((ms + 30_000) / 60_000)
}

fn battery() -> Rows {
    let Some(dir) = std::fs::read_dir("/sys/class/power_supply").ok().and_then(|entries| {
        entries.flatten().map(|e| e.path()).find(|p| {
            read(p.join("type")).as_deref() == Some("Battery")
                && read(p.join("scope")).as_deref() != Some("Device")
        })
    }) else {
        return vec![("Battery".into(), "None".into())];
    };
    // Millionths of a watt and of a watt-hour.
    let number = |name: &str| read(dir.join(name))?.parse::<f64>().ok().map(|v| v / 1e6);
    let status = read(dir.join("status")).unwrap_or_default();
    let mut rows = vec![("State".to_string(), status.clone())];
    if let Some(capacity) = read(dir.join("capacity")) {
        rows.push(("Charge".into(), format!("{capacity}%")));
    }
    if let Some(power) = number("power_now") {
        let label = if status == "Charging" { "Charging at" } else { "Power draw" };
        rows.push((label.into(), format!("{power:.1}W")));
    }
    if let (true, Some(minutes)) = (status == "Discharging", minutes_left()) {
        rows.push(("Time left".into(), duration_text(minutes)));
    }
    if let (Some(full), Some(design)) = (number("energy_full"), number("energy_full_design")) {
        rows.push((
            "Health".into(),
            format!("{:.0}% ({full:.1} of {design:.1}Wh)", full / design * 100.0),
        ));
    }
    rows
}

fn figures() -> Option<(Instant, Figures)> {
    let bus = zbus::blocking::Connection::session().ok()?;
    let daemon = zbus::blocking::Proxy::new(&bus, BUS_NAME, OBJECT_PATH, BUS_NAME).ok()?;
    let figures = daemon.call("Figures", &()).ok()?;
    Some((Instant::now(), figures))
}

fn measure() {
    std::thread::spawn(|| {
        let asked = zbus::blocking::Connection::session().and_then(|bus| {
            zbus::blocking::Proxy::new(&bus, BUS_NAME, OBJECT_PATH, BUS_NAME)?
                .call::<_, _, ()>("Measure", &())
        });
        if let Err(e) = asked {
            eprintln!("nitwit-app: couldn't ask the daemon to measure: {e:#}");
        }
    });
}

fn duration_text(minutes: u64) -> String {
    match minutes / 60 {
        0 => format!("{minutes}m"),
        hours => format!("{hours}h {}m", minutes % 60),
    }
}

fn time_text(us: f64) -> String {
    if us >= 1000.0 {
        format!("{:.1}ms", us / 1000.0)
    } else {
        format!("{us:.0}µs")
    }
}

impl DevicesState {
    fn take(&mut self, reading: Reading) {
        if let Some(screens) = reading.screens {
            self.screens = screens;
        }
        if let Some(camera) = reading.camera {
            self.camera = camera;
        }
        self.controls = reading.controls;
        self.battery = reading.battery;
        match (&self.figures, &reading.figures) {
            (Some((then, last)), Some((now, new))) => {
                let secs = now.duration_since(*then).as_secs_f64();
                // Too short a span says nothing, and too long a one is old news.
                if secs < 0.3 {
                    return;
                }
                let per_sec = |new: u64, last: u64| new.saturating_sub(last) as f64 / secs;
                self.rates = (secs < 3.0).then(|| {
                    (
                        per_sec(new.screen_frames, last.screen_frames),
                        per_sec(new.webcam_reads, last.webcam_reads),
                        // Hundredths of a second per second are percent.
                        per_sec(new.cpu_ticks, last.cpu_ticks),
                    )
                });
            }
            _ => self.rates = None,
        }
        self.figures = reading.figures;
    }

    fn figures(&self) -> Option<&Figures> {
        self.figures.as_ref().map(|(_, f)| f)
    }

    fn rate(&self, pick: fn((f64, f64, f64)) -> f64) -> String {
        self.rates.map_or_else(|| "—".into(), |r| format!("{:.1}", pick(r)))
    }

    fn screen_rows(&self) -> Rows {
        let mut rows: Rows = self.screens.iter().flatten().cloned().collect();
        let measured = self.figures().filter(|f| f.measured_finish_ms > 0).map_or_else(
            || "Not measured".into(),
            |f| format!("Starts in {}ms, done in {}ms", f.measured_start_ms, f.measured_finish_ms),
        );
        rows.push(("Brightness response".into(), measured));
        rows
    }

    fn webcam_rows(&self) -> Rows {
        let figures = self.figures();
        let state = match figures {
            Some(f) if f.streaming => format!("On, delivering {} frames per second", f.camera.fps),
            Some(_) => "Off".into(),
            None => "—".into(),
        };
        let mut rows: Rows = vec![("Name".into(), self.camera.name.clone())];
        if !self.camera.usb.is_empty() {
            rows.push(("USB ID".into(), self.camera.usb.clone()));
        }
        rows.extend([
            ("Camera".into(), state),
            ("Frames read per second".into(), self.rate(|r| r.1)),
            (
                "Time per frame".into(),
                figures
                    .filter(|f| f.webcam_reads > 0)
                    .map_or_else(|| "—".into(), |f| time_text(f.webcam_read_us)),
            ),
        ]);
        rows.extend(self.controls.clone());
        rows
    }

    /// The modes table: resolution, rate, and a cell for each format saying
    /// whether it is offered or in use. Largest and fastest first.
    fn modes(&self) -> Vec<Mode> {
        let sizes: BTreeSet<(u64, u32, u32, u32)> = self
            .camera
            .modes
            .iter()
            .map(|&(w, h, fps, _)| (u64::from(w) * u64::from(h), w, h, fps))
            .collect();
        sizes
            .into_iter()
            .rev()
            .map(|(_, w, h, fps)| {
                let cell = |column: usize| {
                    let used = self.figures().filter(|f| {
                        let m = &f.camera;
                        (m.width, m.height, m.fps) == (w, h, fps) && m.format == FORMATS[column]
                    });
                    match used {
                        Some(f) if f.streaming => IN_USE,
                        Some(_) => "Last used",
                        None if self.camera.modes.contains(&(w, h, fps, column)) => "✓",
                        None => "",
                    }
                    .to_string()
                };
                Mode { width: w, height: h, fps, formats: [cell(0), cell(1)] }
            })
            .collect()
    }

    fn performance_rows(&self) -> Rows {
        let figures = self.figures();
        vec![
            ("GPU".into(), figures.map_or_else(|| "—".into(), |f| f.gpu.clone())),
            ("Screen frames per second".into(), self.rate(|r| r.0)),
            (
                "Time per screen frame".into(),
                figures
                    .filter(|f| f.screen_frames > 0)
                    .map_or_else(|| "—".into(), |f| time_text(f.screen_frame_us)),
            ),
            (
                "Daemon CPU use".into(),
                self.rates.map_or_else(|| "—".into(), |r| format!("{:.1}% of one core", r.2)),
            ),
        ]
    }

    fn sections(&self) -> [(&'static str, Rows); 4] {
        [
            ("Screen", self.screen_rows()),
            ("Webcam", self.webcam_rows()),
            ("Performance", self.performance_rows()),
            ("Battery", self.battery.clone()),
        ]
    }

    /// The whole tab as plain text, for pasting elsewhere.
    fn text(&self) -> String {
        let sections = self.sections();
        // Every value starts in the same column, past the longest label.
        let labels = sections.iter().flat_map(|(_, rows)| rows);
        let width = labels.map(|(label, _)| label.chars().count()).max().unwrap_or(0) + 1;
        let mut text = String::new();
        for (title, rows) in sections {
            text.push_str(&format!("{title}\n"));
            for (label, value) in rows {
                let label = format!("{label}:");
                text.push_str(&format!("  {label:<width$} {value}\n"));
            }
            if title == "Webcam" {
                text.push_str(&format!(
                    "\n  {:<11}  {:>3}  {:<9}  {}\n",
                    "Resolution", "Hz", FORMATS[0], FORMATS[1]
                ));
                for Mode { width, height, fps, formats: [a, b] } in self.modes() {
                    let line = format!("  {width:>4} × {height:>4}  {fps:>3}  {a:<9}  {b}");
                    text.push_str(line.trim_end());
                    text.push('\n');
                }
            }
        }
        text
    }
}

/// One resolution at one rate, and what each of [`FORMATS`] says about it.
struct Mode {
    width: u32,
    height: u32,
    fps: u32,
    formats: [String; 2],
}

fn number_cell(text: String, width: Pixels, mono: &SharedString) -> Div {
    div().w(width).flex_shrink_0().text_right().font_family(mono.clone()).child(text)
}

fn format_cell(text: String) -> Div {
    let used = text == IN_USE;
    div()
        .w(FORMAT_WIDTH)
        .flex_shrink_0()
        .when(used, |d| d.font_weight(FontWeight::BOLD))
        .child(text)
}

fn modes_header() -> Div {
    let resolution = MODE_WIDTHS.into_iter().fold(px(0.0), |sum, width| sum + width);
    div()
        .flex()
        .text_sm()
        .child(div().w(resolution).flex_shrink_0().text_center().child("Resolution"))
        .child(div().w(RATE_WIDTH).flex_shrink_0().text_right().child("Hz"))
        .child(div().w(FORMAT_GAP).flex_shrink_0())
        .children(FORMATS.map(|name| format_cell(name.into())))
}

/// The row in use is bold all the way across.
fn mode_line(mode: Mode, mono: &SharedString) -> Div {
    let used = mode.formats.iter().any(|f| f == IN_USE);
    let [w, times, h] = MODE_WIDTHS;
    div()
        .flex()
        .text_sm()
        .when(used, |d| d.font_weight(FontWeight::BOLD))
        .child(number_cell(mode.width.to_string(), w, mono))
        .child(div().w(times).flex_shrink_0().text_center().child("×"))
        .child(number_cell(mode.height.to_string(), h, mono))
        .child(number_cell(mode.fps.to_string(), RATE_WIDTH, mono))
        .child(div().w(FORMAT_GAP).flex_shrink_0())
        .children(mode.formats.map(format_cell))
}

impl SettingsView {
    /// Reads everything afresh off the window's thread; `all` includes what
    /// seldom or never changes.
    pub(crate) fn refresh_devices(&mut self, all: bool, cx: &mut Context<Self>) {
        let devices = &mut self.devices;
        if devices.reading {
            return;
        }
        devices.reading = true;
        devices.rounds = devices.rounds.wrapping_add(1);
        let want_screens = all || devices.rounds % SCREEN_EVERY == 0;
        let want_camera = all || devices.camera.modes.is_empty();
        cx.spawn(async move |this, cx| {
            let reading = cx
                .background_executor()
                .spawn(async move {
                    Reading {
                        figures: figures(),
                        screens: want_screens.then(screens).flatten(),
                        camera: want_camera.then(camera),
                        controls: controls(),
                        battery: battery(),
                    }
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.devices.reading = false;
                view.devices.take(reading);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn devices_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mono = cx.theme().mono_font_family.clone();
        let answering = self.devices.figures().is_some();
        let mut list = div()
            .id("devices-scroll")
            .flex()
            .flex_col()
            .size_full()
            .gap_4()
            .p_4()
            .overflow_y_scroll();
        for (place, (title, values)) in self.devices.sections().into_iter().enumerate() {
            // The first heading shares its line with the button for the lot.
            let heading = div()
                .flex()
                .justify_between()
                .items_center()
                .child(div().text_lg().child(title))
                .when(place == 0, |line| {
                    line.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .when(!answering, |d| {
                                d.child(div().text_xs().text_color(muted).child(
                                    "The daemon isn't answering, so some figures are missing.",
                                ))
                            })
                            .child(Button::new("copy-devices").label("Copy all").small().on_click(
                                cx.listener(|this, _, _, cx| {
                                    let text = this.devices.text();
                                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                                }),
                            )),
                    )
                });
            let mut rows = div().flex().flex_col().gap_1();
            for (label, value) in values {
                let response = label == "Brightness response";
                rows = rows.child(
                    div()
                        .flex()
                        .items_start()
                        .gap_3()
                        .text_sm()
                        .child(div().w(LABEL_WIDTH).flex_shrink_0().text_color(muted).child(label))
                        .child(div().flex_1().min_w_0().child(value))
                        .when(response, |row| {
                            row.child(
                                Button::new("measure")
                                    .label("Measure")
                                    .small()
                                    .disabled(!answering)
                                    .tooltip("Dims or brightens the screen for a moment to time it")
                                    .on_click(|_, _, _| measure()),
                            )
                        }),
                );
            }
            if title == "Webcam" {
                rows = rows.child(
                    div()
                        .mt_2()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(modes_header().text_color(muted))
                        .children(self.devices.modes().into_iter().map(|m| mode_line(m, &mono))),
                );
            }
            list = list.child(div().flex().flex_col().gap_2().child(heading).child(rows));
        }
        list
    }

    pub(crate) fn open_devices_tab(&mut self, cx: &mut Context<Self>) {
        self.refresh_devices(true, cx);
    }
}
