use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use nitwit_common::Config;
use nitwit_daemon::capture::LiveScreenCapture;
use nitwit_daemon::power::{Power, PowerDevil};
use nitwit_daemon::webcam;

fn main() -> Result<()> {
    let power_devil = PowerDevil::connect()?;
    let power = Power::connect()?;
    eprintln!("nitwit: starting live screen capture — pick a screen and confirm if prompted");
    let capture = Arc::new(LiveScreenCapture::start()?);
    let ambient = Arc::new(webcam::AmbientFeed::new());
    nitwit_daemon::captured_brightness_publish::spawn(Arc::clone(&capture), Arc::clone(&ambient));
    let max_brightness = power_devil.max_brightness()?;

    let config = Arc::new(Mutex::new(Config::load()?));
    let watch_config = Arc::clone(&config);
    let _watcher = Config::watch(move |new_cfg| {
        eprintln!("nitwit: config reloaded: {new_cfg:?}");
        *watch_config.lock().unwrap() = new_cfg;
    })?;

    eprintln!("nitwit: max_brightness={max_brightness}");

    let mut smoothed_frac = 1.0_f64;

    loop {
        let cfg = config.lock().unwrap().clone();
        let status = power.status()?;

        if !cfg.enabled {
            std::thread::sleep(Duration::from_millis(cfg.ac_interval_ms));
            continue;
        }

        if status.on_battery && status.percentage <= cfg.low_battery_sleep_pct {
            eprintln!(
                "nitwit: battery at {:.0}% <= {:.0}%, sleeping until >= {:.0}% or AC",
                status.percentage, cfg.low_battery_sleep_pct, cfg.resume_pct
            );
            loop {
                std::thread::sleep(Duration::from_secs(30));
                let s = power.status()?;
                if !s.on_battery || s.percentage >= cfg.resume_pct {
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
                    Err(e) => eprintln!("nitwit: webcam sample failed: {e:#}"),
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
                    eprintln!("nitwit: failed to open webcam persistently: {e:#}");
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
        eprintln!("nitwit: setting brightness failed: {e:#}");
        return;
    }
    eprintln!(
        "nitwit: ambient={ambient_luma:.0} content={content_luma:.0} target={target:.2} smoothed={:.2} -> {value}/{max_brightness}",
        *smoothed_frac
    );
}

/// Dark room + bright/white content => dim, biased and clamped per config.
/// Bright room, or dark content, stays near full brightness.
fn target_fraction(ambient_luma: f64, content_luma: f64, cfg: &Config) -> f64 {
    // `f64::clamp` panics if min > max — and the config's min/max sliders
    // can be dragged independently, so a user can (and, while testing this,
    // did) set min above max. Sort them here rather than trust the config.
    let (min_frac, max_frac) = if cfg.min_brightness_frac <= cfg.max_brightness_frac {
        (cfg.min_brightness_frac, cfg.max_brightness_frac)
    } else {
        (cfg.max_brightness_frac, cfg.min_brightness_frac)
    };
    let ambient_norm = (ambient_luma / 255.0).clamp(0.0, 1.0);
    let content_norm = (content_luma / 255.0).clamp(0.0, 1.0);
    let discomfort = content_norm * (1.0 - ambient_norm);
    let base = max_frac - discomfort * (max_frac - min_frac);
    (base * cfg.bias).clamp(min_frac, max_frac)
}
