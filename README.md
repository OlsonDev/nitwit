# <img src="assets/icon.svg" height="32" alt="" /> Nitwit

A background daemon that dims the laptop screen when the room is dark **and**
the on-screen content is bright/white — the "a white webpage just blasted my
eyes in a dark room" problem. It also handles the ordinary ambient-light-vs-
screen-brightness balance a dedicated ambient light sensor would, since this
laptop doesn't have one.

<p align="center">
  <img src="assets/screenshots/app-window.png" alt="The settings window, with Settings, History and Logs tabs, an Enabled switch and theme-picker button, brightness-range, bias, smoothing and battery sliders, live webcam and screen-content averaging-pyramid thumbnails, and a status bar showing the daemon state, brightness ranges and current and target brightness" width="600" />
</p>

### The status bar

The bar along the bottom of the window shows whether the daemon is running
(with a button to start or restart it), the brightness ranges currently in
use, the webcam and screen readings, and the current and target screen
brightness. Hover the daemon state for what it is and a button to restart it:

<p align="center">
  <img src="assets/screenshots/status-tooltip-daemon.png" alt="Hovering the daemon state shows Daemon running and a Restart the daemon action" width="560" />
</p>

The two zones to the right each have a single tooltip that stays open and
follows the pointer: it is centered on it, and the line under the pointer gets
a chevron and the foreground color while the rest are muted. The ranges are the
minimum brightness (for all-white content) and maximum (for all-black content),
each before and after the bias is applied:

<p align="center">
  <img src="assets/screenshots/status-tooltip-ranges.png" alt="Hovering the brightness ranges lists the maximum brightness for all-black content and the minimum for all-white content, each before and after bias, with the hovered row marked by a chevron and the rest muted" width="560" />
</p>
<p align="center">
  <img src="assets/screenshots/status-tooltip-legend.png" alt="Hovering the readings on the right explains each: ambient light from the webcam, screen content luma, current screen brightness and target screen brightness, with the hovered row marked by a chevron" width="560" />
</p>

### Logs

The daemon records what it does in `~/.local/state/nitwit`: events (settings
changes, power and battery state, screen-capture sessions, errors) as lines of
JSON, and every brightness reading in a compact binary file per day. The Logs
tab is a feed of the events, newest first, with filter chips for Settings, App
state, Brightness and Verbose and an "Errors only" switch. A brightness line
appears each time the panel settles at a new level, with the webcam and screen
luma readings it settled on:

<p align="center">
  <img src="assets/screenshots/logs-feed.png" alt="The Logs tab with every chip on: brightness changes with their webcam and screen readings, a bias change, power and capture events, and errors from Power and Webcam in red" width="600" />
</p>

### History

The History tab graphs those readings. **Live** (the default) slides along the
last 15 minutes; **1 hour** and **24 hours** show a clock hour or a calendar
day, with ‹ and › stepping to the nearest one that has data and **Now** (or
**Today**) jumping back; **Fit day** zooms to a day's first and last readings,
and **Fit visited** keeps the widest span of the days you have looked at. The
Table view lists the same day's readings. Below 830 px the span control becomes
a dropdown.

<p align="center">
  <img src="assets/screenshots/history-graph.png" alt="The History tab showing a day as eight colored lines in Fit day mode, the span control as a button group, the pointer over the graph, and the status bar showing the values at that moment" width="640" />
</p>
<p align="center">
  <img src="assets/screenshots/history-narrow.png" alt="The History tab at the default width, where the span control is a dropdown, showing yesterday in 24 hours mode with gaps where the laptop was asleep" width="600" />
</p>
<p align="center">
  <img src="assets/screenshots/history-table.png" alt="The History tab's Table view listing a day's readings: time, ambient, screen, target and applied" width="600" />
</p>

On this tab the status bar doubles as the graph's legend: each number is
tinted in its line's color, clicking it shows or hides the line, and while the
pointer is over the graph the numbers show that moment's values. Their
tooltips name the lines and draw a short sample of each:

<p align="center">
  <img src="assets/screenshots/history-tooltip-ranges.png" alt="Hovering a range on the History tab lists the four maximum and minimum lines with graph-colored swatches, and a Toggle footer with a sample of the hovered line" width="560" />
</p>
<p align="center">
  <img src="assets/screenshots/history-tooltip-legend.png" alt="Hovering the readings on the History tab lists the ambient, screen, current and target lines in their colors" width="560" />
</p>

### Themes

The palette button next to Enabled opens a theme picker as a sheet on the
right: System, Light and Dark shortcuts, then a scrolling list of bundled
themes (NumPad `+`/`-` cycles through them). The choice is remembered between
launches. Two switches adjust how a theme is applied: **Theme Switches like
Sliders** draws switch thumbs the way slider thumbs are drawn, and **Use
titlebar background color** matches the tab bar and status bar to your KDE
titlebar.

<p align="center">
  <img src="assets/screenshots/theme-picker.png" alt="The theme picker sheet open beside the settings window, with Hybrid Dark selected" width="600" />
</p>
<p align="center">
  <img src="assets/screenshots/app-hybrid-dark-default.png" alt="The settings window in Hybrid Dark with the picker closed and both switches off, so the Enabled switch has the theme's grey thumb" width="600" />
</p>
<p align="center">
  <img src="assets/screenshots/theme-picker-switches-like-sliders.png" alt="The theme picker with Theme Switches like Sliders turned on" width="600" />
</p>
<p align="center">
  <img src="assets/screenshots/app-hybrid-dark.png" alt="The settings window in Hybrid Dark with the picker closed" width="600" />
</p>
<p align="center">
  <img src="assets/screenshots/theme-picker-titlebar-background.png" alt="The theme picker with Use titlebar background color also turned on" width="600" />
</p>
<p align="center">
  <img src="assets/screenshots/app-hybrid-dark-titlebar-background.png" alt="The settings window in Hybrid Dark with the tab bar and status bar using the titlebar color" width="600" />
</p>

### The tray

A tray icon (part of [`nitwit-app`](crates/app)) sits alongside the usual system
tray icons for quick access to Enabled and the brightness bias, without
opening the full window — hover it for the current state, or right-click for
quick brightness-bias jumps in either direction:

<p align="center">
  <img src="assets/screenshots/tray-tooltip.png" alt="Hovering the Nitwit tray icon, a gradient-filled lightbulb-with-a-brain, shows a tooltip: Nitwit, Enabled — Bias 0.90" height="120" />
</p>
<p align="center">
  <img src="assets/screenshots/tray-menu.png" alt="Right-clicking the tray icon opens a menu with Open Nitwit, the current bias, Reset to default, and Brighter/Dimmer submenus of quick jump targets — Dimmer is expanded here" width="320" />
</p>

## The problem

This machine (a Lenovo Legion) has no ambient light sensor, so nothing on
Linux adjusts brightness based on the room. Normal auto-brightness tools
assume that sensor exists. Without it, a bright screen in a dark room is
jarring, and there's no automatic correction.

## The hardware we have instead

- **No ambient light sensor.**
- **A webcam**, which can stand in as a rough ambient-light proxy.
- **A hybrid GPU laptop** (Intel iGPU + NVIDIA RTX 4090), which changes how
  zero-copy GPU work has to be wired up — compute has to happen on whichever
  GPU actually produced a given frame.

The desktop is KDE Plasma on Wayland, which is what makes D-Bus services
like PowerDevil (brightness) and KWin's screenshot/screencast interfaces
(screen capture) the right tools below, instead of X11-era approaches.

## Design

Two brightness signals are combined every frame:

1. **Ambient light**, approximated from the webcam.
2. **Content brightness**, i.e. how bright/white what's currently on screen
   is.

When the room is dark *and* the content is bright, the panel dims toward a
floor (never fully black). When the room is bright, or the content is dark,
brightness stays high. The target is smoothed over time so it doesn't flicker
or jump.

Two efficiency principles drive the implementation:

- **Race-to-sleep**: do the work in a fast burst, then return to idle,
  rather than spreading cheaper work over a longer wall-clock window. Matters
  on battery.
- **Ride existing GPU work, don't wake new hardware for it**: the screen is
  already being composited by the GPU every frame, so averaging its
  brightness there is nearly free. The webcam, by contrast, is read as raw
  `YUYV` frames (luma already sitting there, uncompressed) on the CPU — the
  GPU/hardware JPEG decode path is deliberately *not* used, since waking a
  power-gated decode block for a tiny image every frame would likely cost
  more energy than it saves.

Power state matters throughout: on AC, sampling runs continuously and often;
on battery it's throttled; below a low-battery floor, sampling stops
entirely until charge recovers.

## Tech stack

Everything is Rust. Pieces that talk to the system:

- **[`v4l`](https://docs.rs/v4l)** — V4L2 bindings, used to read the webcam
  as raw `YUYV` frames (no JPEG decode needed).
- **[`zbus`](https://docs.rs/zbus)** — D-Bus client, used to call KDE's
  `PowerDevil` (set screen brightness) and `UPower` (AC/battery state).
- **KWin's `ScreenShot2` D-Bus interface / the `xdg-desktop-portal`
  ScreenCast + [PipeWire](https://pipewire.org/)** — screen capture. The
  portal path negotiates a live, GPU-resident (`dmabuf`-backed) frame stream
  instead of polling one screenshot at a time.
- **Vulkan/EGL compute (mipmap-chain averaging)** — rather than a custom
  reduction shader, a full mipmap chain is generated down to 1×1; that final
  texel *is* the image's average color, using only standard hardware texture
  filtering. A known technique from game-engine auto-exposure.
- **[`ksni`](https://docs.rs/ksni)** — implements the Linux
  `StatusNotifierItem` D-Bus protocol, i.e. a system tray icon, without any
  Qt/GTK dependency.
- **[`gpui-kit`](https://crates.io/crates/gpui-kit)** — the GPU-rendered GUI
  toolkit (gpui and gpui-component) behind the small settings window:
  sensitivity and brightness-range sliders, a theme picker, a status bar, plus
  live captured-brightness visualizations (the webcam's luma reading as a
  grayscale bitmap, the mipmap reduction in progress).

Settings are stored as a plain KDE-style config file (`~/.config/nitwitrc`),
the same format and location KDE apps normally use, so the daemon can watch
it and apply changes live without restarting.

## Status

Early design/prototyping. Not yet feature-complete.
