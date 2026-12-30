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
(with a button to start or restart it), the range of brightness the
current light allows, the webcam and screen readings, and the current and target screen
brightness. Hover the daemon state for what it is and a button to restart it:

<p align="center">
  <img src="assets/screenshots/status-tooltip-daemon.png" alt="Hovering the daemon state shows Daemon running and a Restart the daemon action" width="560" />
</p>

The two zones on the right each have a single tooltip that stays open and
follows the pointer: it is centered on it, and the line under the pointer gets
a chevron and the foreground color while the rest are muted. The range is what
an all-white screen and an all-black one would get in the current light:

<p align="center">
  <img src="assets/screenshots/status-tooltip-ranges.png" alt="Hovering the brightness range lists what an all-white and an all-black screen would get" width="560" />
</p>
<p align="center">
  <img src="assets/screenshots/status-tooltip-legend.png" alt="Hovering the readings on the right explains each: ambient light from the webcam, screen content luma, current screen brightness and target screen brightness, with the hovered row marked by a chevron" width="560" />
</p>

### Logs

The daemon records what it does in `~/.local/state/nitwit`: events (settings
changes, power and battery state, screen-capture sessions, errors) as lines of
JSON, and the brightness readings in a compact binary file per day. The Logs
tab is a feed of the events, newest first, with filter chips for Settings, App
state and Verbose and an "Errors only" switch. The readings are on the History
tab.

### Devices

The Devices tab lists the screen, the webcam (its exposure settings, and a table
of the modes it offers with the one in use), what the daemon is costing (GPU,
frames per second, time per frame, CPU) and the battery (draw, time left,
health). The window reads the hardware itself and asks the daemon for the rest
over D-Bus (`dev.nitwit.Daemon`). Measure times
how long the panel takes to follow a change of brightness, and Copy all puts the
whole tab on the clipboard.

<p align="center">
  <img src="assets/screenshots/logs-feed.png" alt="The Logs tab with every chip on: brightness changes with their webcam and screen readings, a bias change, power and capture events, and errors from Power and Webcam in red" width="600" />
</p>

### History

The History tab graphs those readings, each holding until the next; where many
fall in one pixel, the line covers their whole range, so a momentary spike still
shows. There are lines for the current and target brightness, what an all-white
screen would have got, and the webcam and screen readings, over two shades: the
brightness range set at the time, and darker within it what the light then
allowed. **Live** (the default) slides along the last 15 minutes; **1 hour** and
**24 hours** show a clock hour or a calendar day, with ‹ and › stepping to the
nearest one that has data and **Now** (or **Today**) jumping back; **Fit day**
zooms to a day's first and last readings, and **Fit visited** keeps the widest
span of the days you have looked at. In a window narrower than 700 px the span
control becomes a dropdown.

<p align="center">
  <img src="assets/screenshots/history-graph.png" alt="The History tab showing a day as eight colored lines in Fit day mode, the span control as a button group, the pointer over the graph, and the status bar showing the values at that moment" width="640" />
</p>
<p align="center">
  <img src="assets/screenshots/history-narrow.png" alt="The History tab at the default width, where the span control is a dropdown, showing yesterday in 24 hours mode with gaps where the laptop was asleep" width="600" />
</p>
On this tab the status bar doubles as the graph's legend: each number with a
line is tinted in its line's color, clicking it shows or hides the line, and while the
pointer is over the graph the numbers show that moment's values. Their
tooltips name the lines and draw a short sample of each:

<p align="center">
  <img src="assets/screenshots/history-tooltip-ranges.png" alt="Hovering the range on the History tab names the all-white line, with a Toggle footer showing a sample of it" width="560" />
</p>
<p align="center">
  <img src="assets/screenshots/history-tooltip-legend.png" alt="Hovering the readings on the History tab lists the ambient, screen, current and target lines in their colors" width="560" />
</p>

### Appearance

The palette button next to Enabled opens a sheet on the right with two tabs.

**Theme** has System, Light and Dark shortcuts, two switches, then a scrolling
list of bundled themes (NumPad `+`/`-` cycles through them). **Theme switches
like sliders** draws switch thumbs the way slider thumbs are drawn, and **Use
titlebar background color** matches the tab bar and status bar to your KDE
titlebar.

**Fonts** sets where the interface and monospace families come from.
**Desktop**, the default, follows your desktop's font settings, including changes
made while Nitwit runs. **Fontconfig** takes its `sans-serif` and `monospace`.
**Custom** picks from a searchable list of the installed families. Only the
family is followed, not the size.

The choices are remembered between launches.

<p align="center">
  <img src="assets/screenshots/theme-picker.png" alt="The theme picker sheet open beside the settings window, with Hybrid Dark selected" width="600" />
</p>
<p align="center">
  <img src="assets/screenshots/app-hybrid-dark-default.png" alt="The settings window in Hybrid Dark with the picker closed and both switches off, so the Enabled switch has the theme's grey thumb" width="600" />
</p>
<p align="center">
  <img src="assets/screenshots/theme-picker-switches-like-sliders.png" alt="The theme picker with Theme switches like sliders turned on" width="600" />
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

A tray icon (part of [`nitwit-app`](crates/app)) sits alongside the other system
tray icons for quick control without opening the full window. Hover it to see
whether Nitwit is enabled, the bias, the brightness range and what scrolling
does. Left-click it to open the window, or right-click for Enabled and quick
bias jumps in either direction. An open window follows along with whatever you
change from the tray.

| Over the tray icon | Adjusts | Per wheel notch |
|---|---|---|
| Scroll | Bias | 0.01 |
| Ctrl + Scroll | Maximum brightness | 1% |
| Alt + Scroll | Minimum brightness | 1% |

While Nitwit is disabled the tooltip just says so, and scrolling changes
nothing.

The tray protocol doesn't say which keys are held, so Nitwit asks XWayland. If
Plasma's legacy X11 app support is set not to pass modifier keys on, every
scroll adjusts the bias.

<p align="center">
  <img src="assets/screenshots/tray-tooltip.png" alt="The Nitwit tooltip above its tray icon, a gradient-filled lightbulb-with-a-brain: Enabled, Bias 1.00 and Brightness range 50–100%, then in gray what Scroll, Ctrl + Scroll and Alt + Scroll adjust" width="300" />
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
- **A hybrid GPU laptop** (Intel iGPU + NVIDIA RTX 4090): the screen's frames
  are produced on the iGPU, so that is where the brightness work runs (see
  [Under the hood](#under-the-hood)).

The desktop is KDE Plasma on Wayland, which is what makes D-Bus services
like PowerDevil (brightness) and the `xdg-desktop-portal` ScreenCast
interface (screen capture) the right tools below, instead of X11-era
approaches.

## Design

Two brightness signals are combined every cycle:

1. **Ambient light**, approximated from the webcam.
2. **Content brightness**, i.e. how bright/white what's currently on screen
   is.

When the room is dark *and* the content is bright, the panel dims toward a
floor (never fully black). When the room is bright, or the content is dark,
brightness stays high. The panel **dims at once**, as soon as a brighter frame
is captured, and **brightens gradually**, over the time set by the Brighten over
slider. Changes under 1% are ignored, so sensor noise doesn't make it wander.
The webcam also sees the screen's own light on whoever is in front of it, so an
estimate of that is taken out of each reading before it counts as the room's.

The brightness range fixes both ends: a black screen or a bright room gets the
maximum, and a white screen in a dark room gets the minimum. The path between
them is a curve you draw on the Brightness tab by dragging its two control points;
**Straight** puts them back on a straight line. The target icon shows where the
latest reading falls; hover it for the brightness that asks for. Below are the
captured-brightness pyramids: the first of each row, levels of its mip chain as
they are, and the single average. A wider window shows more of those levels. The **Color**
switch shows the first of each in color. Point at any thumbnail to see it
large in place of the settings above; it stays there while the pointer
crosses the gaps. Click a thumbnail to keep it there while you do something
else; click it again, or the large image, to let it go.

**Bias** (0.2 to 1.8) bends the drawn curve without changing it: below 1 dims
sooner, above 1 stays bright longer, and 1 is the curve as drawn. Double-click the
thumb of the slider beside the graph to go back to 1.

Power state matters throughout. A change on screen is answered at once either
way; on AC the webcam is held open, while on battery it is read every 20 s, then
every 45 s below a configurable charge, opening the camera for each reading
unless it is set to stay connected. Below a lower charge, everything pauses
(screen capture too) until the laptop is on AC. The intervals and charge levels
are set on the Battery tab.

Turning **Enabled** off stops the dimming and lets go of both the camera and the
screen capture.

## Under the hood

Everything here is in service of one rule: the daemon should cost close to
nothing while it runs all day.

**Race-to-sleep.** Do the work in a fast burst, then return to idle, rather
than spreading cheaper work over a longer wall-clock window. Matters on
battery.

**Screen: zero-copy, on the GPU that already has the frame.**
- The portal's ScreenCast session (negotiated over D-Bus, with
  `persist_mode` and a saved restore token so the picker dialog appears once)
  hands the daemon a [PipeWire](https://pipewire.org/) stream of `dmabuf`
  frames. A frame is never copied through the CPU: its file descriptor is
  imported straight into Vulkan as a `VkImage` (`VK_EXT_external_memory_dma_buf`
  with `VK_EXT_image_drm_format_modifier`, so the compositor's tiling and
  modifier are honored).
- The Vulkan device is any GPU that supports dmabuf import and DRM format
  modifiers, preferring an integrated one. A frame has to be imported on the
  GPU that rendered it, which on a hybrid laptop is the iGPU (the compositor
  runs there); importing it into the RTX 4090 would force a cross-device
  copy. `NITWIT_VULKAN_DEVICE` picks a device by name instead.
- The average is a **mip chain**, not a custom reduction shader:
  `vkCmdBlitImage` halves the image level by level, using the hardware's
  texture filtering, until a 1×1 texel remains, and that texel *is* the mean
  color (the auto-exposure technique from game engines). Only that one texel
  is read back, from a host-visible image.
- It is **asynchronous and lossy on purpose**: at most one mip-chain submission
  is ever in flight, checked with a non-blocking `vkGetFenceStatus` (never
  `vkWaitForFences`), and a frame that arrives while the GPU is still busy is
  dropped. The result is published as the bits of an `f64` in an `AtomicU64`,
  so the main loop reads it lock-free, whenever it likes.
- The intermediate mip levels are only read back for the app's "Captured
  brightness" thumbnails when the app asks for them (a flag in shared memory,
  below), so with the window closed the extra blits and readbacks never run.

**Webcam: MJPEG, decoded small.**
- The camera is read through V4L2 memory-mapped buffers (`v4l`). While the
  window is watching, it runs at its largest size, as MJPEG: uncompressed video
  over USB 2 manages only about 5 frames a second at 1080p. libjpeg-turbo
  decodes straight to an eighth of the size, which is all the reading and the
  thumbnails need; only the hover preview pays for a larger decode.
- With nobody watching, only the mean is wanted, so the camera switches to its
  smallest uncompressed size, which reads the same brightness with nothing to
  decode. On AC it is held open and read every 5 s; the screen is still read on
  every frame.
- Uncompressed frames are `YUYV`, whose luma is every other byte. Its mean is computed with an AVX2 kernel (`vpsadbw` on the luma
  bytes after masking out chroma), chosen at runtime with
  `is_x86_feature_detected!`: 8.8 µs against 40.9 µs for the scalar loop on a
  640×480 frame, 4.65× faster, with the sums checked identical.
- On AC a background thread keeps one stream drained, so a reading is never
  more than one frame old however rarely it is asked for (an idle V4L2 buffer
  ring fills and stalls, and the next read would be seconds stale). On battery
  the device is opened per sample and released between them, unless set to stay
  connected.

**Shared memory instead of sockets.** The daemon and the app share two
memory-mapped regions in `$XDG_RUNTIME_DIR` (`memmap2`), with no connection or
accept loop on either side:
- *Captured brightness*: the current webcam and screen luma plus up to five
  mip-chain thumbnails per source, guarded by a **seqlock** (a sequence counter
  that is odd mid-write), since a torn read costs one glitched thumbnail and
  never a wrong brightness decision. The same region carries the app's
  "please compute thumbnails" flag back to the daemon.
- *Live samples*: a single-writer ring of 1,024 readings and an atomic count
  of how many were ever written. The writer fills a slot then bumps the count;
  a reader copies out whatever is newer than the count it last saw, and drops
  a batch if the writer lapped it (a minute and a half at ten readings a second) rather
  than return torn slots. This is what makes the History tab's Live view
  update the moment a reading is taken, instead of up to a minute later.

**Event-driven IPC, not polling.**
- **D-Bus** (`zbus`): `org.kde.Solid.PowerManagement` to set the brightness
  and, in the app, to *listen* for its `brightnessChanged` signal, so the
  status bar updates the instant the brightness does; UPower for AC and
  battery state; logind's `PrepareForSleep` to reconnect the screen capture
  after a suspend (a resume is known to break the portal session); and the
  portal's `CreateSession`, `SelectSources` and `Start` requests.
- **inotify** (`notify`) on `~/.config/nitwitrc`, so a setting changed in the app
  or the tray reaches the daemon, and one changed in the tray reaches an open
  window, without restarting anything. A save is several
  events, so the watcher waits for the burst to settle and ignores a
  half-written file.
- The app is **single-instance** over a Unix socket in `$XDG_RUNTIME_DIR`: a
  second launch sends a one-word `show` message to the first and exits. The
  tray (`ksni`, the `StatusNotifierItem` protocol, no Qt or GTK) runs on its
  own thread and hands "Open Nitwit" and click events to the window's thread
  over a channel.

**A log that is cheap to keep.** Rare events (setting changes, power and
capture state, errors) are lines of JSON in `events.jsonl`. A reading is taken
when something changes, at most every 100 ms except when the panel dims, and at
least once a minute. They go in a binary column store,
`brightness-YYYY-MM-DD.bin`:
- Each block holds the readings for a stretch with the same range settings and
  is written column by column, because a column of small deltas compresses far
  better than interleaved rows.
- **Delta-of-delta encoding** for timestamps, and plain **deltas** for ambient,
  content, target and applied brightness, all as **zigzag varints** so small
  steps stay one byte.
- Each block is then **zlib**-compressed (`flate2`) and appended with a length
  prefix: a crash or partial write can only damage the last block, which
  readers skip. Roughly 6 to 8 bytes per reading when busy, and
  up to 40 for one alone in its block.
- The settings in force (min, max, bias, curve) are stored per block, so the History
  graph's range lines show the settings each day was recorded under, not
  today's.

## Tech stack

Everything is Rust. Pieces that talk to the system:

- **[`v4l`](https://docs.rs/v4l)**: V4L2 bindings for the webcam.
- **[`turbojpeg`](https://docs.rs/turbojpeg)**: bindings to the system's
  libjpeg-turbo, needed to build and run the daemon.
- **[`zbus`](https://docs.rs/zbus)**: D-Bus client for KDE's PowerDevil,
  UPower, logind and the screen-share portal.
- **[`pipewire`](https://docs.rs/pipewire)** and **[`ash`](https://docs.rs/ash)**:
  the screen-capture stream and the Vulkan bindings for importing and
  averaging its frames.
- **[`ksni`](https://docs.rs/ksni)**: the tray icon.
- **[`notify`](https://docs.rs/notify)**, **[`memmap2`](https://docs.rs/memmap2)**,
  **[`flate2`](https://docs.rs/flate2)**, **[`serde`](https://docs.rs/serde)**:
  config watching, shared memory, the log's compression and its JSON.
- **[`gpui-kit`](https://crates.io/crates/gpui-kit)**: the GPU-rendered GUI
  toolkit (gpui and gpui-component) behind the settings window: the
  sliders, the theme picker, the status bar, the History graph (drawn as paths
  on the GPU), and live captured-brightness visualizations (the webcam's luma
  reading as a grayscale bitmap, the mipmap reduction in progress).

Settings are stored as a plain KDE-style config file (`~/.config/nitwitrc`),
the same format and location KDE apps normally use.

## Status

Working, and in daily use on the author's laptop: the daemon dims the screen
from the webcam and the screen's content, and the app configures it, graphs
and logs what it did, and shows it live.

It is built for one setup and has not been packaged or tried elsewhere. It
expects KDE Plasma on Wayland (PowerDevil for brightness, the ScreenCast
portal and PipeWire for the screen), a webcam that offers MJPEG or raw `YUYV` (nearly
every UVC webcam does), libjpeg-turbo, and a Vulkan GPU with dmabuf import; the AVX2 `YUYV` kernel
falls back to a scalar loop on CPUs without it. Only the Intel-plus-NVIDIA
laptop it was written on has been tested.
