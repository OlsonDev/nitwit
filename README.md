# <img src="assets/icon.svg" height="32" alt="" /> Nitwit

A background daemon that dims the laptop screen when the room is dark **and**
the on-screen content is bright/white — the "a white webpage just blasted my
eyes in a dark room" problem. It also handles the ordinary ambient-light-vs-
screen-brightness balance a dedicated ambient light sensor would, since this
laptop doesn't have one.

<p align="center">
  <img src="assets/screenshots/app-window.png" alt="The settings window, showing brightness and battery sliders alongside live webcam and screen-content averaging-pyramid thumbnails" width="600" />
</p>

A tray icon ([`nitwit-tray`](crates/tray)) sits alongside the usual system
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
- **[`egui`](https://www.egui.rs/)** *(via `eframe`)* — an immediate-mode GUI
  used for a small settings window: sensitivity and brightness-range
  sliders, plus live captured-brightness visualizations (the webcam's luma
  reading as a grayscale bitmap, the mipmap reduction in progress).

Settings are stored as a plain KDE-style config file (`~/.config/nitwitrc`),
the same format and location KDE apps normally use, so the daemon can watch
it and apply changes live without restarting.

## Status

Early design/prototyping. Not yet feature-complete.
