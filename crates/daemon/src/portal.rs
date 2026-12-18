//! `xdg-desktop-portal` ScreenCast session negotiation.
//!
//! This is the one-time-interactive, continuous-stream replacement for the
//! one-shot KWin `ScreenShot2` call in `screen.rs`: instead of polling "give
//! me the current frame" every few seconds, this asks the portal for a live
//! PipeWire stream of every frame the compositor actually presents. The
//! trade: the *first* call ever made shows the user a real picker dialog
//! (pick a screen, confirm), which this code cannot click through itself —
//! see `start_session`'s docs.
//!
//! Reference: <https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html>

use std::collections::HashMap;
use std::os::fd::OwnedFd;

use anyhow::{bail, Context, Result};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const BUS_NAME: &str = "org.freedesktop.portal.Desktop";
const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";

/// A negotiated screen-capture session: a PipeWire node to stream from, and
/// the file descriptor identifying *which* PipeWire instance that node id is
/// valid on (the portal's own, not necessarily the default system one).
pub struct ScreenCastSession {
    pub session_handle: OwnedObjectPath,
    pub node_id: u32,
    pub pipewire_fd: OwnedFd,
    /// Kept alive deliberately: the portal ties the ScreenCast session's
    /// (and its PipeWire source's) lifetime to *this* D-Bus connection.
    /// Drop it and the portal tears the session down — even though the
    /// separate PipeWire socket (`pipewire_fd`) stays open and looks fine,
    /// so the stream just negotiates forever and never completes. Confirmed
    /// by comparing against a reference implementation that keeps its own
    /// D-Bus connection alive for the process's lifetime.
    _conn: Connection,
}

fn unique_token(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("{prefix}_{pid}_{n}")
}

/// The portal's `Request` object paths are predictable:
/// `/org/freedesktop/portal/desktop/request/{sender}/{token}`, where `sender`
/// is our own unique bus name with the leading `:` stripped and `.` replaced
/// by `_`, and `token` is a `handle_token` *we* chose and passed in the
/// method's options. That's only true if we actually pass `handle_token`
/// ourselves — leave it out, and the portal picks its own token, which we
/// then have no way to predict (this is exactly the bug that bit the first
/// version of this code: `CreateSession` was missing it).
///
/// Predictability matters because these calls aren't synchronous — the real
/// result arrives later as a `Response` signal on that object path. A live
/// D-Bus trace showed the portal firing `Response` well under a millisecond
/// after the method reply for the non-interactive calls (`CreateSession`,
/// `SelectSources`) — far too fast to subscribe *after* calling and reliably
/// catch it. So every call here predicts the path and subscribes to it
/// first, then issues the method call, then waits.
fn predicted_request_path(conn: &Connection, token: &str) -> Result<OwnedObjectPath> {
    let unique_name = conn
        .unique_name()
        .context("connection has no unique name yet")?;
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    OwnedObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{token}"
    ))
    .context("building predicted request path")
}

/// Subscribes to a predicted `Request`'s `Response` *before* calling `method`
/// (see [`predicted_request_path`] for why that order matters), then blocks
/// until the signal arrives.
fn call_and_wait(
    conn: &Connection,
    proxy: &Proxy,
    method: &str,
    handle_token: &str,
    body: &(impl serde::Serialize + zbus::zvariant::DynamicType),
) -> Result<HashMap<String, OwnedValue>> {
    let predicted_path = predicted_request_path(conn, handle_token)?;
    let request = Proxy::new(
        conn,
        BUS_NAME,
        predicted_path.as_str(),
        "org.freedesktop.portal.Request",
    )?;
    let mut responses = request.receive_signal("Response")?;

    let actual_path: OwnedObjectPath = proxy
        .call(method, body)
        .with_context(|| format!("calling portal method {method}"))?;
    debug_assert_eq!(
        actual_path, predicted_path,
        "predicted request path didn't match the one the portal actually used"
    );

    let msg = responses
        .next()
        .with_context(|| format!("{method}'s Request closed with no Response"))?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize()?;
    if code != 0 {
        bail!("portal {method} failed or was cancelled (response code {code})");
    }
    Ok(results)
}

/// Runs the full negotiation: create a session, pick a monitor source, start
/// capturing, and get a PipeWire node id + fd for it.
///
/// **This will show the user a real, interactive screen-picker dialog** the
/// first time it runs (from `Start`) — there is no way to script past it;
/// that's the portal's entire point. The portal supports a `persist_mode` so
/// a later run can skip the dialog by reusing a saved token, which is a
/// follow-up, not implemented here yet.
pub fn start_session() -> Result<ScreenCastSession> {
    let conn = Connection::session().context("connecting to session bus")?;
    let desktop = Proxy::new(
        &conn,
        BUS_NAME,
        OBJECT_PATH,
        "org.freedesktop.portal.ScreenCast",
    )?;

    // --- CreateSession ---
    let create_token = unique_token("nitwit_create");
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::new(create_token.clone()));
    opts.insert(
        "session_handle_token",
        Value::new(unique_token("nitwit_session")),
    );
    let body = (opts,);
    let mut results = call_and_wait(&conn, &desktop, "CreateSession", &create_token, &body)?;
    // The portal returns this as a plain string ("s"), not an object-path
    // ("o") value, despite looking exactly like one — confirmed via a live
    // D-Bus trace, not assumed.
    let session_handle_str: String = results
        .remove("session_handle")
        .context("no session_handle in CreateSession response")?
        .try_into()
        .context("session_handle wasn't a string")?;
    let session_handle: OwnedObjectPath = ObjectPath::try_from(session_handle_str)
        .context("session_handle wasn't a valid object path")?
        .into();

    // --- SelectSources (1 = MONITOR; 1 = hide cursor) ---
    let select_token = unique_token("nitwit_select");
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::new(select_token.clone()));
    opts.insert("types", Value::new(1u32));
    opts.insert("multiple", Value::new(false));
    opts.insert("cursor_mode", Value::new(1u32));
    let session_path = ObjectPath::try_from(session_handle.as_str())?;
    let body = (&session_path, opts);
    call_and_wait(&conn, &desktop, "SelectSources", &select_token, &body)?;

    // --- Start: shows the picker dialog, waits for the user ---
    eprintln!("nitwit: waiting on the screen-share picker dialog — pick a screen and confirm");
    let start_token = unique_token("nitwit_start");
    let mut opts: HashMap<&str, Value> = HashMap::new();
    opts.insert("handle_token", Value::new(start_token.clone()));
    let body = (&session_path, "", opts);
    let mut results = call_and_wait(&conn, &desktop, "Start", &start_token, &body)?;
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = results
        .remove("streams")
        .context("no streams in Start response")?
        .try_into()
        .context("streams wasn't the expected (node_id, properties) array")?;
    let (node_id, _props) = streams
        .into_iter()
        .next()
        .context("Start returned zero streams")?;
    eprintln!("nitwit: got PipeWire node id {node_id}");

    // --- OpenPipeWireRemote: a plain synchronous call, not a Request ---
    let opts: HashMap<&str, Value> = HashMap::new();
    let fd: zbus::zvariant::OwnedFd = desktop
        .call("OpenPipeWireRemote", &(&session_path, opts))
        .context("calling OpenPipeWireRemote")?;

    Ok(ScreenCastSession {
        session_handle,
        node_id,
        pipewire_fd: fd.into(),
        _conn: conn,
    })
}
