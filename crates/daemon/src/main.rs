use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nitwit_common::log::{self, EventData};
use nitwit_common::{emission, room_luma, target_fraction, Config, Glide};
use nitwit_daemon::capture::LiveScreenCapture;
use nitwit_daemon::power::{Power, PowerDevil};
use nitwit_daemon::service::{self, Measurement};
use nitwit_daemon::{webcam, Signal};

/// Flushes the log and exits cleanly on SIGTERM/SIGINT, so a restart from the
/// app window (or a logout) doesn't lose the last minute of brightness
/// readings. The signals are blocked in every thread, then waited on here;
/// this must run before any other thread is spawned so they all inherit the
/// mask.
fn exit_cleanly_on_signals() {
    // SAFETY: plain libc signal-mask calls on a locally owned `sigset_t`.
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };
    let spawned = std::thread::Builder::new()
        .name("nitwit-signals".into())
        .spawn(move || {
            let mut sig = 0;
            // SAFETY: `set` is valid and the signals in it are blocked.
            unsafe { libc::sigwait(&set, &mut sig) };
            log::info(EventData::DaemonStopping);
            log::flush();
            std::process::exit(0);
        });
    if let Err(e) = spawned {
        eprintln!("nitwit: couldn't install the shutdown handler: {e}");
    }
}

/// How often the power source is checked, and the brightness set again in case
/// something else moved it, is `ac_interval_ms`. Between those, the loop wakes
/// for a change on screen, and at least this often to look at the webcam.
const IDLE_TICK: Duration = Duration::from_millis(200);
/// The step while brightening.
const GLIDE_TICK: Duration = Duration::from_millis(16);

/// The room's light, worked out as each webcam reading arrives, from what the
/// screen was putting out at the time. It then holds, however the screen
/// changes before the next one.
struct Room {
    seen: u64,
    luma: f64,
    emission: f64,
    emission_changed: Instant,
    updated: Instant,
    discarded: bool,
}

impl Room {
    /// A reading this soon after a big change on screen may show the screen as
    /// it was before: the camera's delay, and the wait to be looked at.
    const SETTLE: Duration = Duration::from_millis(350);
    /// Video can keep changing, so a reading is taken after this long anyway.
    const PATIENCE: Duration = Duration::from_secs(12);

    fn new() -> Self {
        let long_ago = Instant::now();
        Self { seen: 0, luma: 128.0, emission: 0.0, emission_changed: long_ago, updated: long_ago, discarded: false }
    }

    fn update(&mut self, readings: u64, webcam_luma: f64, emission: f64) -> f64 {
        if (emission - self.emission).abs() > 0.1 {
            self.emission_changed = Instant::now();
        }
        self.emission = emission;
        if readings != self.seen {
            let trusted = self.seen == 0
                || self.settled()
                || self.updated.elapsed() >= Self::PATIENCE;
            self.seen = readings;
            self.discarded = !trusted;
            if trusted {
                self.updated = Instant::now();
                self.luma = room_luma(webcam_luma, emission);
            }
        }
        self.luma
    }

    fn settled(&self) -> bool {
        self.emission_changed.elapsed() >= Self::SETTLE
    }

    /// Whether to take another reading in place of a discarded one; true once.
    fn wants_another(&mut self) -> bool {
        let due = self.discarded && self.settled();
        self.discarded &= !due;
        due
    }
}

/// Logs a reading when it says something the last one didn't.
#[derive(Default)]
struct Recorder {
    last: Option<log::Sample>,
}

impl Recorder {
    /// The closest together readings are logged, unless the panel dims.
    const SPACING_MS: i64 = 100;
    /// The furthest apart, so that a quiet hour still shows as one.
    const HEARTBEAT_MS: i64 = 60_000;

    fn due(&self, s: &log::Sample) -> bool {
        let Some(last) = &self.last else {
            return true;
        };
        let settings = |s: &log::Sample| {
            (s.max, s.cfg_min_pm, s.cfg_max_pm, s.cfg_bias_pm, s.cfg_curve)
        };
        let elapsed = s.t_ms - last.t_ms;
        // Half a percent of the panel, or three levels of either reading.
        let moved = s.applied.abs_diff(last.applied) >= (s.max / 200).max(1);
        let read = s.ambient.abs_diff(last.ambient) >= 3 || s.content.abs_diff(last.content) >= 3;
        settings(s) != settings(last)
            || (moved && s.applied < last.applied)
            || (elapsed >= Self::SPACING_MS && (moved || read))
            || elapsed >= Self::HEARTBEAT_MS
    }

    fn offer(&mut self, s: log::Sample) {
        if self.due(&s) {
            log::sample(s);
            self.last = Some(s);
        }
    }
}

/// Times the panel following one change of brightness, and puts it back.
fn measure(power_devil: &PowerDevil, max: i32) -> Result<(u64, u64)> {
    /// Unmoved for this long, the panel is taken to have arrived.
    const STILL: Duration = Duration::from_millis(100);
    const LIMIT: Duration = Duration::from_secs(1);

    // The first by name, which is the integrated GPU's: reading a discrete
    // one's wakes it.
    let mut panels: Vec<_> = std::fs::read_dir("/sys/class/backlight")?.flatten().collect();
    panels.sort_by_key(|p| p.file_name());
    let actual = panels.first().context("no backlight")?.path().join("actual_brightness");
    let read = || std::fs::read_to_string(&actual);

    let before = power_devil.brightness()?;
    let step = max * 3 / 20;
    let away = if before > max / 2 { before - step } else { before + step };
    let mut last = read()?;
    let asked = Instant::now();
    power_devil.set_brightness(away)?;
    let mut moved: Option<(Duration, Duration)> = None;
    while asked.elapsed() < LIMIT && moved.is_none_or(|(_, at)| asked.elapsed() - at < STILL) {
        std::thread::sleep(Duration::from_millis(1));
        let now = read()?;
        if now != last {
            let at = asked.elapsed();
            moved = Some((moved.map_or(at, |(first, _)| first), at));
            last = now;
        }
    }
    power_devil.set_brightness(before)?;
    let (start, finish) = moved.context("the panel didn't move")?;
    Ok((start.as_millis() as u64, finish.as_millis() as u64))
}

fn main() -> Result<()> {
    exit_cleanly_on_signals();
    if let Err(e) = log::init() {
        eprintln!("nitwit: logging to disk is unavailable: {e:#}");
    }
    let power_devil = PowerDevil::connect()?;
    let power = Power::connect()?;
    let wake = Arc::new(Signal::default());
    let capture = Arc::new(LiveScreenCapture::start(Arc::clone(&wake))?);
    let ambient = Arc::new(webcam::AmbientFeed::new());
    nitwit_daemon::captured_brightness_publish::spawn(Arc::clone(&capture), Arc::clone(&ambient));
    let measurement = Arc::new(Measurement::new(Arc::clone(&wake)));
    // Held for as long as the daemon runs.
    let _service = service::serve(Arc::clone(&capture), Arc::clone(&ambient), Arc::clone(&measurement))
        .map_err(|e| log::error("app link", format!("D-Bus service unavailable: {e:#}")));
    let max_brightness = power_devil.max_brightness()?;

    let config = Arc::new(Mutex::new(Config::load()?));
    let watch_config = Arc::clone(&config);
    let watch_wake = Arc::clone(&wake);
    let _watcher = Config::watch(move |new_cfg| {
        let mut current = watch_config.lock().unwrap();
        for (key, old, new) in new_cfg.changes_from(&current) {
            log::info(EventData::SettingChanged { key: key.into(), old, new });
        }
        *current = new_cfg;
        watch_wake.raise();
    })?;

    log::info(EventData::DaemonStarted { max_brightness });

    let mut status = power.status()?;
    let mut last_on_battery = None;
    let mut next_check = Instant::now();
    // The webcam: held open on AC, so a reading is never more than a frame old.
    // On battery it is opened now and then, unless set to stay connected.
    let mut drain = None;
    let mut next_sample = Instant::now();
    let mut sampling: Option<JoinHandle<()>> = None;
    let mut interval = webcam::UNWATCHED_INTERVAL;
    let mut held = true;
    let mut paused = false;
    let mut disabled = false;
    // Where the brightness is headed, from wherever it is when dimming starts.
    let mut glide: Option<Glide> = None;
    let mut stepped = Instant::now();
    let mut sent = None;
    let mut recorder = Recorder::default();
    let mut room = Room::new();

    loop {
        let cfg = config.lock().unwrap().clone();
        if measurement.take_request() {
            match measure(&power_devil, max_brightness) {
                Ok(result) => *measurement.result.lock().unwrap() = result,
                Err(e) => log::error("power", format!("measuring failed: {e:#}")),
            }
            sent = None;
        }
        if !cfg.enabled {
            if !disabled {
                disabled = true;
                capture.set_paused(true);
                // Nothing is sampled while disabled; write out what's buffered.
                log::flush();
            }
            paused = false;
            (drain, glide, sent) = (None, None, None);
            next_check = Instant::now();
            wake.wait(Duration::from_millis(cfg.ac_interval_ms));
            continue;
        }
        if disabled {
            disabled = false;
            capture.set_paused(false);
            next_sample = Instant::now();
        }

        let checking = Instant::now() >= next_check;
        if checking {
            next_check = Instant::now() + Duration::from_millis(cfg.ac_interval_ms);
            status = power.status()?;
            if last_on_battery != Some(status.on_battery) {
                last_on_battery = Some(status.on_battery);
                log::info(EventData::PowerSource {
                    on_battery: status.on_battery,
                    percent: status.percentage,
                });
                next_sample = Instant::now();
            }
        }

        let pause = status.on_battery
            && cfg.low_battery_sleep_pct > 0.0
            && status.percentage <= cfg.low_battery_sleep_pct;
        if pause != paused {
            paused = pause;
            capture.set_paused(pause);
            if pause {
                log::info(EventData::BatterySleep {
                    percent: status.percentage,
                    sleep_below: cfg.low_battery_sleep_pct,
                });
                // Nothing is sampled while paused; write out what's buffered.
                log::flush();
            } else {
                log::info(EventData::BatteryResume {
                    percent: status.percentage,
                    on_battery: status.on_battery,
                });
            }
        }
        if paused {
            (drain, glide, sent) = (None, None, None);
            // A settings change ends this early.
            wake.wait(Duration::from_millis(cfg.ac_interval_ms));
            continue;
        }

        let low = status.percentage <= cfg.battery_low_pct;
        let wanted = match (status.on_battery, low) {
            (false, _) => webcam::UNWATCHED_INTERVAL,
            (true, false) => Duration::from_millis(cfg.battery_interval_normal_ms),
            (true, true) => Duration::from_millis(cfg.battery_interval_low_ms),
        };
        if wanted != interval {
            interval = wanted;
            next_sample = next_sample.min(Instant::now() + interval);
            ambient.set_interval(interval);
        }
        let hold = !status.on_battery || cfg.webcam_keep_connected;
        let newly_held = hold && !held;
        held = hold;

        if !hold {
            if drain.take().is_some() {
                // Long enough for the camera to be let go.
                next_sample = Instant::now() + Duration::from_millis(500);
            }
            // Off this thread: opening the camera takes long enough to hold up
            // the answer to a change on screen.
            if Instant::now() >= next_sample && sampling.as_ref().is_none_or(|t| t.is_finished()) {
                next_sample = Instant::now() + interval;
                let feed = Arc::clone(&ambient);
                sampling = Some(std::thread::spawn(move || {
                    if let Err(e) = webcam::sample_luma_fresh(&feed) {
                        log::error("webcam", format!("sample failed: {e:#}"));
                    }
                }));
            }
        } else if drain.is_none()
            && (checking || newly_held)
            && sampling.as_ref().is_none_or(|t| t.is_finished())
        {
            match webcam::WebcamDrain::start(Arc::clone(&ambient)) {
                Ok(d) => drain = Some(d),
                Err(e) => log::error("webcam", format!("failed to open persistently: {e:#}")),
            }
        }

        let content_luma = capture.content_luma();
        let glide = glide.get_or_insert_with(|| {
            let now = power_devil.brightness().unwrap_or(max_brightness);
            Glide::new(f64::from(now) / f64::from(max_brightness.max(1)))
        });
        let readings = ambient.readings();
        let ambient_luma = match readings {
            0 => ambient.luma(),
            _ => room.update(readings, ambient.luma(), emission(content_luma, glide.level)),
        };
        ambient.set_room(ambient_luma);
        if room.wants_another() {
            ambient.read_again();
        }
        let target = target_fraction(ambient_luma, content_luma, &cfg);
        let elapsed = stepped.elapsed().as_secs_f64();
        stepped = Instant::now();
        glide.advance(target, elapsed, cfg.brighten_ms as f64 / 1000.0);

        let value = ((glide.level * f64::from(max_brightness)).round() as i32)
            .clamp(0, max_brightness);
        if sent != Some(value) || checking {
            match power_devil.set_brightness(value) {
                Ok(()) => sent = Some(value),
                Err(e) => log::error("power", format!("setting brightness failed: {e:#}")),
            }
        }
        recorder.offer(log::Sample {
            t_ms: log::now_ms(),
            ambient: ambient_luma.round().clamp(0.0, 255.0) as u8,
            content: content_luma.round().clamp(0.0, 255.0) as u8,
            target_pm: (target * 1000.0).round().clamp(0.0, 1000.0) as u16,
            applied: value as u32,
            max: max_brightness as u32,
            cfg_min_pm: (cfg.min_brightness_frac * 1000.0).round().clamp(0.0, 65_535.0) as u16,
            cfg_max_pm: (cfg.max_brightness_frac * 1000.0).round().clamp(0.0, 65_535.0) as u16,
            cfg_bias_pm: (cfg.bias * 1000.0).round().clamp(0.0, 65_535.0) as u16,
            cfg_curve: cfg.curve.percents(),
        });

        wake.wait(if glide.rising { GLIDE_TICK } else { IDLE_TICK });
    }
}
