use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use nitwit_common::log::{self, EventData};
use nitwit_common::{target_fraction, Config};
use nitwit_daemon::capture::LiveScreenCapture;
use nitwit_daemon::power::{Power, PowerDevil};
use nitwit_daemon::webcam;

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

fn main() -> Result<()> {
    exit_cleanly_on_signals();
    if let Err(e) = log::init() {
        eprintln!("nitwit: logging to disk is unavailable: {e:#}");
    }
    let power_devil = PowerDevil::connect()?;
    let power = Power::connect()?;
    let capture = Arc::new(LiveScreenCapture::start()?);
    let ambient = Arc::new(webcam::AmbientFeed::new());
    nitwit_daemon::captured_brightness_publish::spawn(Arc::clone(&capture), Arc::clone(&ambient));
    let max_brightness = power_devil.max_brightness()?;

    let config = Arc::new(Mutex::new(Config::load()?));
    let watch_config = Arc::clone(&config);
    let _watcher = Config::watch(move |new_cfg| {
        let mut current = watch_config.lock().unwrap();
        for (key, old, new) in new_cfg.changes_from(&current) {
            log::info(EventData::SettingChanged { key: key.into(), old, new });
        }
        *current = new_cfg;
    })?;

    log::info(EventData::DaemonStarted { max_brightness });
    let mut last_on_battery = None;

    let mut smoothed_frac = 1.0_f64;

    loop {
        let cfg = config.lock().unwrap().clone();
        let status = power.status()?;

        if !cfg.enabled {
            std::thread::sleep(Duration::from_millis(cfg.ac_interval_ms));
            continue;
        }

        if last_on_battery != Some(status.on_battery) {
            last_on_battery = Some(status.on_battery);
            log::info(EventData::PowerSource {
                on_battery: status.on_battery,
                percent: status.percentage,
            });
        }

        if status.on_battery && status.percentage <= cfg.low_battery_sleep_pct {
            log::info(EventData::BatterySleep {
                percent: status.percentage,
                sleep_below: cfg.low_battery_sleep_pct,
                resume_at: cfg.resume_pct,
            });
            // Nothing is sampled while asleep; write out what's buffered.
            log::flush();
            loop {
                std::thread::sleep(Duration::from_secs(30));
                let s = power.status()?;
                if !s.on_battery || s.percentage >= cfg.resume_pct {
                    log::info(EventData::BatteryResume {
                        percent: s.percentage,
                        on_battery: s.on_battery,
                    });
                    break;
                }
            }
            continue;
        }

        if status.on_battery {
            let interval = if status.percentage <= cfg.battery_low_pct {
                cfg.battery_interval_low_ms
            } else {
                cfg.battery_interval_normal_ms
            };
            loop {
                let cfg = config.lock().unwrap().clone();
                if !cfg.enabled {
                    break;
                }
                let s = power.status()?;
                if !s.on_battery || s.percentage <= cfg.low_battery_sleep_pct {
                    break;
                }
                match webcam::sample_luma_fresh(&ambient) {
                    Ok(ambient) => run_cycle(
                        &power_devil,
                        &capture,
                        ambient,
                        max_brightness,
                        &cfg,
                        &mut smoothed_frac,
                    ),
                    Err(e) => log::error("webcam", format!("sample failed: {e:#}")),
                }
                std::thread::sleep(Duration::from_millis(interval));
            }
        } else {
            // Drains the webcam continuously in the background so whatever
            // AmbientFeed::luma() returns is always at most one camera
            // frame-interval old, no matter how rarely this loop asks for
            // it (see WebcamDrain's docs).
            let _drain = match webcam::WebcamDrain::start(Arc::clone(&ambient)) {
                Ok(d) => d,
                Err(e) => {
                    log::error("webcam", format!("failed to open persistently: {e:#}"));
                    std::thread::sleep(Duration::from_millis(cfg.ac_interval_ms));
                    continue;
                }
            };
            loop {
                let cfg = config.lock().unwrap().clone();
                if !cfg.enabled {
                    break;
                }
                let s = power.status()?;
                if s.on_battery {
                    break;
                }
                run_cycle(
                    &power_devil,
                    &capture,
                    ambient.luma(),
                    max_brightness,
                    &cfg,
                    &mut smoothed_frac,
                );
                std::thread::sleep(Duration::from_millis(cfg.ac_interval_ms));
            }
        }
    }
}

fn run_cycle(
    power_devil: &PowerDevil,
    capture: &LiveScreenCapture,
    ambient_luma: f64,
    max_brightness: i32,
    cfg: &Config,
    smoothed_frac: &mut f64,
) {
    let content_luma = capture.content_luma();
    let target = target_fraction(ambient_luma, content_luma, cfg);
    *smoothed_frac += cfg.ema_alpha * (target - *smoothed_frac);
    let value = (*smoothed_frac * max_brightness as f64).round() as i32;
    if let Err(e) = power_devil.set_brightness(value.clamp(0, max_brightness)) {
        log::error("power", format!("setting brightness failed: {e:#}"));
        return;
    }
    let value = value.clamp(0, max_brightness);
    log::sample(log::Sample {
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
}

