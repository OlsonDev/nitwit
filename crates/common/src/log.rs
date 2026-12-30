//! Structured logging shared by the daemon (writer) and the app window
//! (reader).
//!
//! Two stores live side by side in `~/.local/state/nitwit/`:
//!
//! - **`events.jsonl`** — one JSON object per line for everything that is
//!   rare and worth reading as text: setting changes, daemon and capture state
//!   changes, errors. Rotated at [`EVENTS_ROTATE_BYTES`], keeping one previous
//!   file (`events.1.jsonl`). See [`Entry`] / [`EventData`].
//! - **`brightness-YYYY-MM-DD.bin`** — the per-cycle brightness readings, as a
//!   compact binary time series (see [`Sample`] and the block format below).
//!   One reading arrives every few seconds, which as JSON would be roughly
//!   2 MB a day; here it is tens of KB. Files older than
//!   [`BRIGHTNESS_KEEP_DAYS`] are deleted when the logger opens.
//!
//! # Brightness block format
//!
//! A file is the 4-byte magic `NWB2` followed by blocks. Each block is a
//! little-endian `u32` byte length, then that many bytes of zlib-compressed
//! payload. Blocks are appended (the daemon flushes about once a minute and on
//! shutdown), so a crash or partial write can only damage the final block,
//! which readers ignore. A payload is column-oriented, because columns of
//! small deltas compress far better than interleaved rows:
//!
//! ```text
//! varint max_brightness, varint min_pm, varint max_pm, varint bias_pm,
//! varint n, varint t0_ms,
//! n-1 × zigzag varint timestamp delta-of-delta,
//! n   × zigzag varint ambient delta,
//! n   × zigzag varint content delta,
//! n   × zigzag varint target delta,
//! n   × zigzag varint applied delta,
//! 4 × varint curve control point percents (absent in older blocks,
//!     meaning a straight line)
//! ```
//!
//! The four values before `n` are the panel maximum and the settings that shape
//! the brightness curve (minimum, maximum and bias before it in thousandths,
//! the curve at the end) in effect for the whole block; the writer starts a new block whenever any
//! of them changes. The History tab's range lines are derived from these and
//! each reading's ambient value, so past days show the settings they were
//! recorded under, not today's.
//!
//! Timestamps use delta-of-delta (the sample interval is a constant 5 s on
//! AC, so nearly every entry is 0); the other columns use plain deltas from
//! the previous sample (starting at 0).

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};

/// Roll `events.jsonl` once it grows past this.
pub const EVENTS_ROTATE_BYTES: u64 = 1_000_000;
/// Brightness files older than this many days are deleted at startup.
pub const BRIGHTNESS_KEEP_DAYS: i64 = 30;
/// How often buffered brightness samples are written out. Also the worst-case
/// lag before the app window sees a new reading, and the most a crash loses.
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(60);

const MAGIC: &[u8; 4] = b"NWB2";
const EVENTS_FILE: &str = "events.jsonl";
const EVENTS_OLD_FILE: &str = "events.1.jsonl";

/// `~/.local/state/nitwit`.
pub fn log_dir() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|d| d.join("nitwit"))
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Info,
    Error,
}

/// What the app window's filter chips group entries by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    Brightness,
    Settings,
    AppState,
    Verbose,
}

/// The payload of one event, tagged by `"ev"` in the JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum EventData {
    /// A config value changed (from the app window, the tray, or an edit of
    /// `nitwitrc`). `key` is the config-file key; values are its text form.
    SettingChanged { key: String, old: String, new: String },
    DaemonStarted { max_brightness: i32 },
    DaemonStopping,
    /// Switched between AC and battery.
    PowerSource { on_battery: bool, percent: f64 },
    /// Battery fell to the sleep threshold; dimming is paused.
    BatterySleep { percent: f64, sleep_below: f64, resume_at: f64 },
    BatteryResume { percent: f64, on_battery: bool },
    SystemResumed,
    CaptureReady { node_id: u32 },
    /// The screen-capture session ended and is being re-established.
    CaptureReconnecting { reason: String },
    /// Waiting on the screen-share picker dialog.
    PickerWaiting,
    ScreenFormatUnhandled { format: String },
    /// Something failed. `source` names the subsystem ("webcam", "capture",
    /// "power", ...).
    Error { source: String, message: String },
}

impl EventData {
    pub fn category(&self) -> Category {
        use EventData::*;
        match self {
            SettingChanged { .. } => Category::Settings,
            DaemonStarted { .. }
            | DaemonStopping
            | PowerSource { .. }
            | BatterySleep { .. }
            | BatteryResume { .. }
            | SystemResumed
            | CaptureReady { .. }
            | CaptureReconnecting { .. } => Category::AppState,
            PickerWaiting | ScreenFormatUnhandled { .. } => Category::Verbose,
            // Errors have no natural home; they surface under "Errors only"
            // and in App state.
            Error { .. } => Category::AppState,
        }
    }

    /// One human-readable line, used by the app window's feed and echoed to
    /// the daemon's stderr.
    pub fn describe(&self) -> String {
        use EventData::*;
        match self {
            // A switch reads better as the state it moved to.
            SettingChanged { key, new, .. } if key == "enabled" => {
                if new == "true" { "Enabled" } else { "Disabled" }.into()
            }
            SettingChanged { key, old, new } => format!(
                "{} {} → {}",
                setting_label(key),
                format_setting_value(key, old),
                format_setting_value(key, new)
            ),
            DaemonStarted { max_brightness } => {
                format!("Daemon started (panel maximum {max_brightness})")
            }
            DaemonStopping => "Daemon stopping".into(),
            PowerSource { on_battery, percent } => {
                if *on_battery {
                    format!("Running on battery ({percent:.0}%)")
                } else {
                    format!("Running on AC power ({percent:.0}%)")
                }
            }
            BatterySleep { percent, sleep_below, resume_at } => format!(
                "Battery at {percent:.0}% (below {sleep_below:.0}%): dimming paused until {resume_at:.0}% or AC"
            ),
            BatteryResume { percent, on_battery } => {
                if *on_battery {
                    format!("Dimming resumed at {percent:.0}% battery")
                } else {
                    format!("Dimming resumed on AC power ({percent:.0}%)")
                }
            }
            SystemResumed => "System resumed from suspend".into(),
            CaptureReady { node_id } => {
                format!("Screen capture ready (PipeWire node {node_id})")
            }
            CaptureReconnecting { reason } => format!("Screen capture reconnecting: {reason}"),
            PickerWaiting => "Waiting on the screen-share picker dialog".into(),
            ScreenFormatUnhandled { format } => {
                format!("Unhandled screen format {format}")
            }
            Error { source, message } => format!("{}: {message}", capitalized(source)),
        }
    }
}

/// `power` as `Power`, `app link` as `App link`.
fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

/// One line of `events.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Unix time in milliseconds.
    pub t: i64,
    pub lvl: Level,
    #[serde(flatten)]
    pub data: EventData,
}

/// Display name of a config-file key.
pub fn setting_label(key: &str) -> &str {
    match key {
        "enabled" => "Enabled",
        "min_brightness_frac" => "Minimum brightness",
        "max_brightness_frac" => "Maximum brightness",
        "bias" => "Bias",
        "bright_handle" => "Bright handle",
        "dark_handle" => "Dark handle",
        // As logged before each handle was one entry.
        "curve_x1" => "Bright handle X",
        "curve_y1" => "Bright handle Y",
        "curve_x2" => "Dark handle X",
        "curve_y2" => "Dark handle Y",
        "ema_alpha" => "Smoothing",
        "ac_interval_ms" => "AC check interval",
        "battery_interval_normal_ms" => "Battery check interval",
        "battery_interval_low_ms" => "Low-battery check interval",
        "battery_low_pct" => "Throttle below",
        "low_battery_sleep_pct" => "Sleep below",
        "resume_pct" => "Resume at",
        other => other,
    }
}

/// A config value formatted the way the settings window shows it.
pub fn format_setting_value(key: &str, raw: &str) -> String {
    let Ok(v) = raw.parse::<f64>() else {
        return match raw {
            "true" => "on".into(),
            "false" => "off".into(),
            other => other.into(),
        };
    };
    match key {
        "min_brightness_frac" | "max_brightness_frac" => format!("{:.0}%", v * 100.0),
        "battery_low_pct" | "low_battery_sleep_pct" | "resume_pct" => format!("{v:.0}%"),
        "bias" | "ema_alpha" | "curve_x1" | "curve_y1" | "curve_x2" | "curve_y2" => {
            format!("{v:.2}")
        }
        "ac_interval_ms" | "battery_interval_normal_ms" | "battery_interval_low_ms" => {
            if v % 1000.0 == 0.0 {
                format!("{:.0}s", v / 1000.0)
            } else {
                format!("{v:.0}ms")
            }
        }
        _ => raw.into(),
    }
}

// ---------------------------------------------------------------------------
// Brightness samples
// ---------------------------------------------------------------------------

/// One daemon cycle's reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Unix time in milliseconds.
    pub t_ms: i64,
    /// Webcam ambient luma, 0..=255.
    pub ambient: u8,
    /// Screen content luma, 0..=255.
    pub content: u8,
    /// Target brightness in thousandths (0..=1000).
    pub target_pm: u16,
    /// The raw value written to the panel.
    pub applied: u32,
    /// The panel's maximum raw value, so `applied / max` is a fraction.
    pub max: u32,
    /// The configured minimum, maximum and bias in effect (thousandths).
    pub cfg_min_pm: u16,
    pub cfg_max_pm: u16,
    pub cfg_bias_pm: u16,
    /// The drawn curve in effect (see [`crate::Curve::percents`]).
    pub cfg_curve: [u8; 4],
}

impl Sample {
    /// What an all-white and an all-black screen would have got at this
    /// reading's ambient light, under the settings it was recorded with
    /// (fractions, 0..=1). The status bar's centre cell.
    pub fn range(&self) -> (f64, f64) {
        let cfg = crate::Config {
            min_brightness_frac: f64::from(self.cfg_min_pm) / 1000.0,
            max_brightness_frac: f64::from(self.cfg_max_pm) / 1000.0,
            bias: f64::from(self.cfg_bias_pm) / 1000.0,
            curve: crate::Curve::from_percents(self.cfg_curve),
            ..crate::Config::default()
        };
        let at = |content| crate::target_fraction(f64::from(self.ambient), content, &cfg);
        (at(255.0), at(0.0))
    }

    /// The brightness range in settings then, lower end first.
    pub fn limits(&self) -> (f64, f64) {
        let (a, b) = (f64::from(self.cfg_min_pm) / 1000.0, f64::from(self.cfg_max_pm) / 1000.0);
        (a.min(b), a.max(b))
    }

    pub fn target_frac(&self) -> f64 {
        f64::from(self.target_pm) / 1000.0
    }

    /// The smoothed brightness that was applied, as a fraction of the panel
    /// maximum.
    pub fn applied_frac(&self) -> f64 {
        if self.max == 0 {
            0.0
        } else {
            f64::from(self.applied) / f64::from(self.max)
        }
    }
}

fn put_varint(out: &mut Vec<u8>, mut n: u64) {
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn zigzag(n: i64) -> u64 {
    ((n << 1) ^ (n >> 63)) as u64
}

fn unzigzag(n: u64) -> i64 {
    ((n >> 1) as i64) ^ -((n & 1) as i64)
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn varint(&mut self) -> Option<u64> {
        let mut n = 0u64;
        let mut shift = 0;
        loop {
            let b = *self.buf.get(self.pos)?;
            self.pos += 1;
            n |= u64::from(b & 0x7f).checked_shl(shift)?;
            if b & 0x80 == 0 {
                return Some(n);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
    }

    fn signed(&mut self) -> Option<i64> {
        self.varint().map(unzigzag)
    }
}

/// Encodes one block's payload (uncompressed). `samples` must be non-empty,
/// in time order, and share one `max`.
fn encode_payload(samples: &[Sample]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 4 + 16);
    put_varint(&mut out, u64::from(samples[0].max));
    put_varint(&mut out, u64::from(samples[0].cfg_min_pm));
    put_varint(&mut out, u64::from(samples[0].cfg_max_pm));
    put_varint(&mut out, u64::from(samples[0].cfg_bias_pm));
    put_varint(&mut out, samples.len() as u64);
    put_varint(&mut out, samples[0].t_ms.max(0) as u64);
    let (mut prev_t, mut prev_d) = (samples[0].t_ms, 0i64);
    for s in &samples[1..] {
        let d = s.t_ms - prev_t;
        put_varint(&mut out, zigzag(d - prev_d));
        prev_d = d;
        prev_t = s.t_ms;
    }
    let columns: [fn(&Sample) -> i64; 4] = [
        |s| i64::from(s.ambient),
        |s| i64::from(s.content),
        |s| i64::from(s.target_pm),
        |s| i64::from(s.applied),
    ];
    for col in columns {
        let mut prev = 0i64;
        for s in samples {
            let v = col(s);
            put_varint(&mut out, zigzag(v - prev));
            prev = v;
        }
    }
    for percent in samples[0].cfg_curve {
        put_varint(&mut out, u64::from(percent));
    }
    out
}

fn decode_payload(payload: &[u8]) -> Option<Vec<Sample>> {
    let mut c = Cursor { buf: payload, pos: 0 };
    let max = u32::try_from(c.varint()?).ok()?;
    let cfg_min_pm = u16::try_from(c.varint()?).ok()?;
    let cfg_max_pm = u16::try_from(c.varint()?).ok()?;
    let cfg_bias_pm = u16::try_from(c.varint()?).ok()?;
    let n = usize::try_from(c.varint()?).ok()?;
    // A block holds at most a few hundred samples; reject absurd counts from
    // a corrupt payload rather than allocating for them.
    if n == 0 || n > 1_000_000 {
        return None;
    }
    let t0 = i64::try_from(c.varint()?).ok()?;
    let mut ts = Vec::with_capacity(n);
    ts.push(t0);
    let (mut prev_t, mut prev_d) = (t0, 0i64);
    for _ in 1..n {
        let d = prev_d + c.signed()?;
        prev_t += d;
        prev_d = d;
        ts.push(prev_t);
    }
    let mut cols = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for col in &mut cols {
        let mut prev = 0i64;
        for _ in 0..n {
            prev += c.signed()?;
            col.push(prev);
        }
    }
    // Blocks from before the curve could be drawn have fewer values here.
    let trailing: Vec<u64> = std::iter::from_fn(|| c.varint()).collect();
    let cfg_curve = match trailing[..] {
        [a, b, c, d] => [a, b, c, d].map(|v| v.min(100) as u8),
        _ => crate::Curve::STRAIGHT.percents(),
    };
    (0..n)
        .map(|i| {
            Some(Sample {
                t_ms: ts[i],
                ambient: u8::try_from(cols[0][i]).ok()?,
                content: u8::try_from(cols[1][i]).ok()?,
                target_pm: u16::try_from(cols[2][i]).ok()?,
                applied: u32::try_from(cols[3][i]).ok()?,
                max,
                cfg_min_pm,
                cfg_max_pm,
                cfg_bias_pm,
                cfg_curve,
            })
        })
        .collect()
}

fn encode_block(samples: &[Sample]) -> Result<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::best());
    enc.write_all(&encode_payload(samples))?;
    let compressed = enc.finish()?;
    let mut block = Vec::with_capacity(compressed.len() + 4);
    block.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    block.extend_from_slice(&compressed);
    Ok(block)
}

fn decode_compressed(compressed: &[u8]) -> Option<Vec<Sample>> {
    let mut payload = Vec::new();
    ZlibDecoder::new(compressed).read_to_end(&mut payload).ok()?;
    decode_payload(&payload)
}

// ---------------------------------------------------------------------------
// Dates
// ---------------------------------------------------------------------------

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// UTC calendar date of a Unix-millisecond timestamp (Howard Hinnant's
/// `civil_from_days`).
fn civil_date(t_ms: i64) -> (i64, u32, u32) {
    let days = t_ms.div_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn brightness_file_name(t_ms: i64) -> String {
    let (y, m, d) = civil_date(t_ms);
    format!("brightness-{y:04}-{m:02}-{d:02}.bin")
}

fn local_tm(t_ms: i64) -> libc::tm {
    let secs = t_ms.div_euclid(1000) as libc::time_t;
    // SAFETY: `tm` is plain data that `localtime_r` fully initializes on
    // success; on failure it is left zeroed.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    }
}

/// Local midnight at the start of the day `days` days after the local day
/// containing `t_ms` (negative for earlier days), as Unix milliseconds.
pub fn local_day_start(t_ms: i64, days: i32) -> i64 {
    let mut tm = local_tm(t_ms);
    tm.tm_hour = 0;
    tm.tm_min = 0;
    tm.tm_sec = 0;
    tm.tm_mday += days;
    tm.tm_isdst = -1; // let the C library work out daylight saving
    // SAFETY: `mktime` only reads and normalizes the struct we own.
    let secs = unsafe { libc::mktime(&mut tm) };
    secs as i64 * 1000
}

/// The start of the local clock hour containing `t_ms` (the minutes and
/// seconds on the local clock subtracted, so zones with half-hour offsets
/// still land on their own top of the hour).
pub fn local_hour_start(t_ms: i64) -> i64 {
    let tm = local_tm(t_ms);
    t_ms - t_ms.rem_euclid(1000) - (i64::from(tm.tm_min) * 60 + i64::from(tm.tm_sec)) * 1000
}

/// `"Sun Dec 21, 2026"` in the local time zone.
pub fn format_local_date(t_ms: i64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let tm = local_tm(t_ms);
    format!(
        "{} {} {}, {}",
        DAYS[tm.tm_wday.clamp(0, 6) as usize],
        MONTHS[tm.tm_mon.clamp(0, 11) as usize],
        tm.tm_mday,
        1900 + tm.tm_year
    )
}

/// `"16:02"` in the local time zone.
pub fn format_local_hm(t_ms: i64) -> String {
    let tm = local_tm(t_ms);
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

/// `"Dec 21 · 16:02:06"` in the local time zone.
pub fn format_local(t_ms: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = t_ms.div_euclid(1000) as libc::time_t;
    // SAFETY: `tm` is plain data that `localtime_r` fully initializes on
    // success; on failure it is left zeroed and we fall back to UTC fields.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&secs, &mut tm);
        tm
    };
    format!(
        "{} {:02} · {:02}:{:02}:{:02}",
        MONTHS[(tm.tm_mon.clamp(0, 11)) as usize],
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// The writing half; the daemon owns exactly one (see [`init`]).
pub struct Logger {
    dir: PathBuf,
    events: Option<File>,
    events_len: u64,
    buf: Vec<Sample>,
    last_flush: Instant,
    /// Readings are also published here for the app window to read live.
    live: Option<crate::live_samples::LiveRing>,
}

impl Logger {
    /// Opens (creating if needed) the log directory and prunes brightness
    /// files older than [`BRIGHTNESS_KEEP_DAYS`].
    pub fn open(dir: PathBuf) -> Result<Self> {
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let cutoff = brightness_file_name(now_ms() - BRIGHTNESS_KEEP_DAYS * 86_400_000);
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("brightness-") && name.ends_with(".bin") && name < cutoff {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        let mut logger = Self {
            dir,
            events: None,
            events_len: 0,
            buf: Vec::new(),
            last_flush: Instant::now(),
            live: None,
        };
        logger.open_events()?;
        Ok(logger)
    }

    fn open_events(&mut self) -> Result<()> {
        let path = self.dir.join(EVENTS_FILE);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        self.events_len = file.metadata()?.len();
        self.events = Some(file);
        Ok(())
    }

    pub fn event(&mut self, level: Level, data: EventData) {
        let entry = Entry { t: now_ms(), lvl: level, data };
        let Ok(mut line) = serde_json::to_string(&entry) else {
            return;
        };
        line.push('\n');
        if self.events_len + line.len() as u64 > EVENTS_ROTATE_BYTES {
            self.events = None;
            let _ = fs::rename(self.dir.join(EVENTS_FILE), self.dir.join(EVENTS_OLD_FILE));
            if self.open_events().is_err() {
                return;
            }
        }
        if let Some(f) = &mut self.events {
            if f.write_all(line.as_bytes()).is_ok() {
                self.events_len += line.len() as u64;
            }
        }
    }

    /// Buffers a reading and publishes it to the live ring; writes the buffer
    /// out once [`FLUSH_INTERVAL`] has passed since the last write, or when
    /// the panel maximum or a range setting changes (a block holds one of
    /// each).
    pub fn sample(&mut self, s: Sample) {
        if let Some(ring) = &self.live {
            ring.push(&s);
        }
        let same_block = |a: &Sample| {
            (a.max, a.cfg_min_pm, a.cfg_max_pm, a.cfg_bias_pm, a.cfg_curve)
                == (s.max, s.cfg_min_pm, s.cfg_max_pm, s.cfg_bias_pm, s.cfg_curve)
        };
        if self.buf.last().is_some_and(|last| !same_block(last)) {
            self.flush();
        }
        self.buf.push(s);
        if self.last_flush.elapsed() >= FLUSH_INTERVAL {
            self.flush();
        }
    }

    /// Writes any buffered readings as one block. Call before exiting.
    pub fn flush(&mut self) {
        self.last_flush = Instant::now();
        if self.buf.is_empty() {
            return;
        }
        let samples = std::mem::take(&mut self.buf);
        let Ok(block) = encode_block(&samples) else {
            return;
        };
        let path = self.dir.join(brightness_file_name(samples[0].t_ms));
        // A file from an older format would hide every block appended to it
        // (readers skip files with a magic they don't know), so start over.
        let stale = fs::File::open(&path).is_ok_and(|mut f| {
            let mut magic = [0u8; 4];
            f.read_exact(&mut magic).map_or(true, |()| &magic != MAGIC)
        });
        let is_new = stale || !path.exists();
        let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .truncate(false)
            .open(&path)
        else {
            return;
        };
        if stale {
            let _ = f.set_len(0);
        }
        if is_new {
            let _ = f.write_all(MAGIC);
        }
        let _ = f.write_all(&block);
    }
}

static LOGGER: Mutex<Option<Logger>> = Mutex::new(None);

/// Opens the process-wide logger in [`log_dir`]. Logging before this (or if
/// it fails) still echoes events to stderr.
pub fn init() -> Result<()> {
    let dir = log_dir().context("no state directory (HOME unset)")?;
    let mut logger = Logger::open(dir)?;
    logger.live = crate::live_samples::LiveRing::open().ok();
    *LOGGER.lock().unwrap() = Some(logger);
    Ok(())
}

/// Records an event and echoes it to stderr.
pub fn event(level: Level, data: EventData) {
    eprintln!("nitwit: {}", data.describe());
    if let Some(l) = LOGGER.lock().unwrap().as_mut() {
        l.event(level, data);
    }
}

pub fn info(data: EventData) {
    event(Level::Info, data);
}

/// Records an error. The same error repeating (say a webcam that stays
/// unavailable, retried every cycle) is logged once per minute rather than
/// every time.
pub fn error(source: &str, message: impl std::fmt::Display) {
    static LAST: Mutex<Option<(String, Instant)>> = Mutex::new(None);
    let message = message.to_string();
    let key = format!("{source}\0{message}");
    {
        let mut last = LAST.lock().unwrap();
        if let Some((k, at)) = last.as_ref() {
            if *k == key && at.elapsed() < Duration::from_secs(60) {
                return;
            }
        }
        *last = Some((key, Instant::now()));
    }
    event(
        Level::Error,
        EventData::Error { source: source.into(), message },
    );
}

pub fn sample(s: Sample) {
    if let Some(l) = LOGGER.lock().unwrap().as_mut() {
        l.sample(s);
    }
}

/// Writes buffered brightness readings to disk.
pub fn flush() {
    if let Some(l) = LOGGER.lock().unwrap().as_mut() {
        l.flush();
    }
}

// ---------------------------------------------------------------------------
// Readers
// ---------------------------------------------------------------------------

/// Incrementally reads `events.jsonl`. The first [`poll`](Self::poll) returns
/// the whole history (including the rotated-out file); later ones return only
/// what was appended since.
pub struct EventTail {
    dir: PathBuf,
    offset: u64,
    primed: bool,
}

impl EventTail {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, offset: 0, primed: false }
    }

    pub fn poll(&mut self) -> Vec<Entry> {
        let mut out = Vec::new();
        if !self.primed {
            self.primed = true;
            if let Ok(text) = fs::read_to_string(self.dir.join(EVENTS_OLD_FILE)) {
                parse_lines(&text, &mut out);
            }
        }
        let path = self.dir.join(EVENTS_FILE);
        let Ok(mut f) = File::open(&path) else {
            return out;
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.offset {
            // Rotated underneath us.
            self.offset = 0;
        }
        if len == self.offset || f.seek(SeekFrom::Start(self.offset)).is_err() {
            return out;
        }
        let mut bytes = Vec::new();
        if f.read_to_end(&mut bytes).is_err() {
            return out;
        }
        // Only consume complete lines; a half-written one is picked up next time.
        let Some(end) = bytes.iter().rposition(|&b| b == b'\n') else {
            return out;
        };
        self.offset += end as u64 + 1;
        parse_lines(&String::from_utf8_lossy(&bytes[..=end]), &mut out);
        out
    }
}

fn parse_lines(text: &str, out: &mut Vec<Entry>) {
    out.extend(text.lines().filter_map(|l| serde_json::from_str(l).ok()));
}

/// Incrementally reads the `brightness-*.bin` files.
pub struct BrightnessTail {
    dir: PathBuf,
    offsets: HashMap<String, u64>,
}

impl BrightnessTail {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, offsets: HashMap::new() }
    }

    /// Returns readings appended since the last poll, oldest first. On the
    /// first poll, only files from the UTC day of `since_ms` onward are read,
    /// and older readings are dropped.
    pub fn poll(&mut self, since_ms: i64) -> Vec<Sample> {
        let first_file = brightness_file_name(since_ms);
        let mut names: Vec<String> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("brightness-") && n.ends_with(".bin") && *n >= first_file)
            .collect();
        names.sort();
        let mut out = Vec::new();
        for name in names {
            let offset = self.offsets.get(&name).copied().unwrap_or(0);
            let new_offset = read_blocks(&self.dir.join(&name), offset, &mut out);
            self.offsets.insert(name, new_offset);
        }
        out.retain(|s| s.t_ms >= since_ms);
        out.sort_by_key(|s| s.t_ms);
        out
    }
}

/// Every reading with `start_ms <= t < end_ms`, oldest first, read straight
/// from the files (not incremental; for browsing past days).
pub fn read_range(dir: &Path, start_ms: i64, end_ms: i64) -> Vec<Sample> {
    // A block is filed under the date of its first reading, so one that
    // straddles UTC midnight also holds readings of the next day: look one
    // file back.
    let (first, last) = (
        brightness_file_name(start_ms - 86_400_000),
        brightness_file_name(end_ms),
    );
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("brightness-") && n.ends_with(".bin"))
        .filter(|n| *n >= first && *n <= last)
        .collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        read_blocks(&dir.join(name), 0, &mut out);
    }
    out.retain(|s| s.t_ms >= start_ms && s.t_ms < end_ms);
    out.sort_by_key(|s| s.t_ms);
    out.dedup_by_key(|s| s.t_ms);
    out
}

/// Reads whole blocks from `offset`, returning the offset after the last
/// complete one.
fn read_blocks(path: &Path, mut offset: u64, out: &mut Vec<Sample>) -> u64 {
    let Ok(mut file) = File::open(path) else {
        return offset;
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if offset == 0 {
        let mut magic = [0u8; 4];
        if len < MAGIC.len() as u64 || file.read_exact(&mut magic).is_err() {
            return 0;
        }
        if &magic != MAGIC {
            // Not ours (or a future version): skip the file entirely.
            return len;
        }
        offset = MAGIC.len() as u64;
    }
    // Only the bytes appended since last time.
    if offset >= len || file.seek(SeekFrom::Start(offset)).is_err() {
        return offset;
    }
    let mut bytes = Vec::with_capacity((len - offset) as usize);
    if file.read_to_end(&mut bytes).is_err() {
        return offset;
    }
    let base = offset;
    let mut pos = 0usize;
    while pos + 4 <= bytes.len() {
        let len = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let end = pos + 4 + len;
        if end > bytes.len() {
            break; // half-written block; try again next poll
        }
        if let Some(samples) = decode_compressed(&bytes[pos + 4..end]) {
            out.extend(samples);
        }
        pos = end;
    }
    base + pos as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(i: i64) -> Sample {
        Sample {
            t_ms: 1_766_300_000_000 + i * 5_000 + if i == 7 { 3_000 } else { 0 },
            ambient: (100 + (i % 5) as i32 - 2) as u8,
            content: if i < 10 { 60 } else { 200 },
            target_pm: (500 + i as i32 * 3) as u16,
            applied: 5_000 + (i as u32) * 7,
            max: 10_000,
            cfg_min_pm: 500,
            cfg_max_pm: 1000,
            cfg_bias_pm: 900,
            cfg_curve: [33, 33, 67, 67],
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nitwit-log-test-{tag}-{}", now_ms()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn zigzag_round_trips() {
        for n in [0, 1, -1, 63, -64, i64::MAX, i64::MIN, 123_456_789, -987_654_321] {
            assert_eq!(unzigzag(zigzag(n)), n);
        }
    }

    #[test]
    fn payload_round_trips_with_irregular_timestamps_and_big_jumps() {
        let mut samples: Vec<_> = (0..40).map(sample).collect();
        samples[20].ambient = 0;
        samples[21].ambient = 255; // largest possible delta
        samples[22].target_pm = 1000;
        samples[23].target_pm = 0;
        let decoded = decode_payload(&encode_payload(&samples)).unwrap();
        assert_eq!(decoded, samples);
    }

    #[test]
    fn single_sample_block_round_trips() {
        let s = vec![sample(3)];
        assert_eq!(decode_compressed(&encode_block(&s).unwrap()[4..]).unwrap(), s);
    }

    #[test]
    fn corrupt_payloads_are_rejected_not_panicked_on() {
        assert!(decode_payload(&[]).is_none());
        assert!(decode_payload(&[0xff; 12]).is_none());
        let good = encode_payload(&(0..10).map(sample).collect::<Vec<_>>());
        // The curve values at the end are optional, so cut past them.
        assert!(decode_payload(&good[..good.len() - 7]).is_none());
    }

    #[test]
    fn a_day_of_samples_is_tiny() {
        // One minute per block, as the daemon flushes.
        let total: usize = (0..1440)
            .map(|m| {
                let block: Vec<_> = (0..12).map(|i| sample(m * 12 + i)).collect();
                encode_block(&block).unwrap().len()
            })
            .sum();
        assert!(total < 150_000, "a day took {total} bytes");
    }

    #[test]
    fn writer_and_tail_round_trip_across_flushes_and_partial_blocks() {
        let dir = temp_dir("tail");
        let mut logger = Logger::open(dir.clone()).unwrap();
        let base = now_ms();
        let mk = |i: i64| Sample { t_ms: base + i * 5_000, ..sample(i) };
        for i in 0..6 {
            logger.sample(mk(i));
        }
        logger.flush();
        let mut tail = BrightnessTail::new(dir.clone());
        let first = tail.poll(base - 1);
        assert_eq!(first, (0..6).map(mk).collect::<Vec<_>>());
        assert!(tail.poll(base - 1).is_empty());

        for i in 6..9 {
            logger.sample(mk(i));
        }
        logger.flush();
        // A torn trailing block is ignored and picked up once complete.
        let path = dir.join(brightness_file_name(base));
        let full = fs::read(&path).unwrap();
        fs::write(&path, &full[..full.len() - 2]).unwrap();
        assert!(tail.poll(base - 1).is_empty());
        fs::write(&path, &full).unwrap();
        assert_eq!(tail.poll(base - 1), (6..9).map(mk).collect::<Vec<_>>());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn events_round_trip_through_json_lines_and_describe() {
        let dir = temp_dir("events");
        let mut logger = Logger::open(dir.clone()).unwrap();
        let events = vec![
            EventData::SettingChanged {
                key: "min_brightness_frac".into(),
                old: "0.4".into(),
                new: "0.5".into(),
            },
            EventData::DaemonStarted { max_brightness: 10_000 },
            EventData::Error { source: "webcam".into(), message: "device busy".into() },
        ];
        for e in &events {
            logger.event(Level::Info, e.clone());
        }
        let mut tail = EventTail::new(dir.clone());
        let got = tail.poll();
        assert_eq!(got.iter().map(|e| e.data.clone()).collect::<Vec<_>>(), events);
        assert!(tail.poll().is_empty());
        assert_eq!(got[0].data.describe(), "Minimum brightness 40% → 50%");
        let enabled = |new: &str| EventData::SettingChanged {
            key: "enabled".into(),
            old: "x".into(),
            new: new.into(),
        };
        let error = |source: &str| EventData::Error { source: source.into(), message: "boom".into() };
        assert_eq!(error("power").describe(), "Power: boom");
        assert_eq!(error("app link").describe(), "App link: boom");
        assert_eq!(enabled("true").describe(), "Enabled");
        assert_eq!(enabled("false").describe(), "Disabled");
        assert_eq!(got[0].data.category(), Category::Settings);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn events_rotate_and_the_tail_recovers() {
        let dir = temp_dir("rotate");
        let mut logger = Logger::open(dir.clone()).unwrap();
        let mut tail = EventTail::new(dir.clone());
        let msg = "x".repeat(900);
        for _ in 0..1_300 {
            logger.event(Level::Error, EventData::Error { source: "t".into(), message: msg.clone() });
            let _ = tail.poll();
        }
        assert!(dir.join(EVENTS_OLD_FILE).exists());
        assert!(fs::metadata(dir.join(EVENTS_FILE)).unwrap().len() <= EVENTS_ROTATE_BYTES);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_range_matches_the_status_bar_figures() {
        // Ambient 98, range 50–100%, bias 0.9, straight curve: all-black content
        // stays at the maximum, and the bias pulls all-white a little below the
        // straight line.
        let s = Sample { ambient: 98, ..sample(0) };
        let (white, black) = s.range();
        assert_eq!((black * 100.0).round(), 100.0);
        assert_eq!((white * 100.0).round(), 68.0);
        assert_eq!(s.limits(), (0.5, 1.0));
    }

    #[test]
    fn settings_changes_start_a_new_block_and_range_reads_cover_a_day() {
        let dir = temp_dir("range");
        let mut logger = Logger::open(dir.clone()).unwrap();
        let base = now_ms();
        let mk = |i: i64, bias: u16| Sample {
            t_ms: base + i * 5_000,
            cfg_bias_pm: bias,
            ..sample(i)
        };
        logger.sample(mk(0, 900));
        logger.sample(mk(1, 900));
        logger.sample(mk(2, 800)); // bias changed: flushes the first two
        assert!(dir.join(brightness_file_name(base)).exists());
        logger.flush();
        let got = read_range(&dir, base - 1, base + 60_000);
        assert_eq!(got, vec![mk(0, 900), mk(1, 900), mk(2, 800)]);
        assert!(read_range(&dir, base + 5_000, base + 10_000).len() == 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_in_an_older_format_is_replaced_not_appended_to() {
        let dir = temp_dir("stale");
        let base = now_ms();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(brightness_file_name(base)), b"NWB1\x03\0\0\0abc").unwrap();
        let mut logger = Logger::open(dir.clone()).unwrap();
        logger.sample(Sample { t_ms: base, ..sample(0) });
        logger.flush();
        assert_eq!(read_range(&dir, base - 1, base + 1), vec![Sample { t_ms: base, ..sample(0) }]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn local_days_are_contiguous() {
        let now = now_ms();
        let today = local_day_start(now, 0);
        let tomorrow = local_day_start(now, 1);
        assert!(today <= now && now < tomorrow);
        assert!((23 * 3_600_000..=25 * 3_600_000).contains(&(tomorrow - today)));
        assert_eq!(local_day_start(tomorrow, -1), today);
    }

    #[test]
    fn local_hours_start_on_the_local_hour() {
        let now = now_ms();
        let h = local_hour_start(now);
        assert!(h <= now && now < h + 3_600_000);
        let tm = local_tm(h);
        assert_eq!((tm.tm_min, tm.tm_sec), (0, 0));
        assert_eq!(local_hour_start(h), h);
    }

    #[test]
    fn civil_dates_and_file_names() {
        assert_eq!(brightness_file_name(0), "brightness-1970-01-01.bin");
        assert_eq!(brightness_file_name(1_766_300_000_000), "brightness-2025-12-21.bin");
        assert_eq!(brightness_file_name(951_782_400_000), "brightness-2000-02-29.bin");
    }

    #[test]
    fn setting_values_format_like_the_window() {
        assert_eq!(format_setting_value("bias", "0.8999999761581421"), "0.90");
        assert_eq!(format_setting_value("ac_interval_ms", "5000"), "5s");
        assert_eq!(format_setting_value("enabled", "false"), "off");
        assert_eq!(format_setting_value("resume_pct", "30"), "30%");
    }
}
