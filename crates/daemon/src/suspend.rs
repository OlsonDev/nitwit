//! Watches systemd-logind's `PrepareForSleep` signal (system bus) so the
//! caller can react specifically to the machine *resuming* from suspend.
//!
//! This matters because a lid-close/suspend-resume cycle is known to break
//! the portal `ScreenCast` session and its PipeWire stream outright (unlike
//! a mere screen lock without suspend, which the stream survives fine, just
//! going quiet while the screen is static) — see `capture.rs`'s reconnect
//! loop, which this feeds. There is no portal/PipeWire signal that reliably
//! fires when *that* specific breakage happens, so the robust fix is to
//! notice the resume itself and proactively reconnect, rather than trying to
//! infer breakage from the stream's own state.

use anyhow::{Context, Result};

/// Spawns a background thread that blocks on logind's `PrepareForSleep`
/// signal for the process's lifetime, calling `on_resume` each time the
/// system finishes resuming (the signal's `false` edge — `true` fires just
/// before suspending, which nothing here needs).
pub fn watch_resume(on_resume: impl Fn() + Send + 'static) -> Result<()> {
    std::thread::Builder::new()
        .name("nitwit-resume-watch".into())
        .spawn(move || {
            if let Err(e) = run(on_resume) {
                nitwit_common::log::error("power", format!("suspend/resume watcher exited: {e:#}"));
            }
        })
        .context("spawning suspend/resume watcher thread")?;
    Ok(())
}

fn run(on_resume: impl Fn()) -> Result<()> {
    let conn = zbus::blocking::Connection::system().context("connecting to the system bus")?;
    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .context("creating logind Manager proxy")?;
    let signals = proxy
        .receive_signal("PrepareForSleep")
        .context("subscribing to PrepareForSleep")?;
    for msg in signals {
        let going_to_sleep: bool = match msg.body().deserialize() {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !going_to_sleep {
            on_resume();
        }
    }
    Ok(())
}
