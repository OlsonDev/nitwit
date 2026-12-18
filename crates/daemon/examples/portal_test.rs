//! Exercises just the portal negotiation (`portal::start_session`) in
//! isolation, without touching PipeWire at all yet. Prints what it got back.
//!
//! Run with `cargo run -p nitwit-daemon --example portal_test`.
//! **This will show a real screen-picker dialog — pick a screen and confirm.**

fn main() -> anyhow::Result<()> {
    let session = nitwit_daemon::portal::start_session()?;
    println!("session_handle: {}", session.session_handle);
    println!("node_id: {}", session.node_id);
    println!("pipewire_fd: {:?}", session.pipewire_fd);
    Ok(())
}
