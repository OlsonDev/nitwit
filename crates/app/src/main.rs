//! Settings window + tray icon, merged into one process.
//!
//! The tray (its own thread, via `ksni`) and the gpui-kit window (the main
//! thread's event loop) used to be two separate binaries, with the tray
//! spawning the window as a child process on "Open Nitwit". Now the tray
//! just pushes onto `show_tx`; a small polling task on the gpui side reads
//! that channel and opens/raises the window in-process — see `tray.rs` and
//! `settings_view.rs`.

mod curve_view;
mod devices_view;
mod fonts;
mod history_view;
mod logs_view;
mod modifiers;
mod settings_view;
mod theme_prefs;
mod tray;

use std::cell::{Cell, RefCell};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use gpui_kit::component::Root;
use gpui_kit::*;

use settings_view::SettingsView;

/// Single-instance mechanism: the first instance binds this socket and
/// listens on it; any later instance that finds it already bound (e.g. a
/// second "Open Nitwit" click from the tray while this window is still up,
/// or launching the binary again from a desktop entry) just writes a byte to
/// it, asking the running instance to open/raise its window, and exits
/// immediately without starting a second tray or window.
fn show_socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    dir.join("nitwit-app-window.sock")
}

/// `Some(listener)` if this process should become the running instance; `None`
/// if another instance is already running and has been asked to show its
/// window instead.
fn claim_single_instance() -> Option<UnixListener> {
    let path = show_socket_path();
    match UnixListener::bind(&path) {
        Ok(listener) => Some(listener),
        Err(_) => match UnixStream::connect(&path) {
            Ok(mut stream) => {
                let _ = stream.write_all(b"show");
                None
            }
            // The socket file is stale (left over from a process that
            // didn't exit cleanly) — nothing is actually listening, so
            // claim it ourselves.
            Err(_) => {
                let _ = std::fs::remove_file(&path);
                UnixListener::bind(&path).ok()
            }
        },
    }
}

/// Accepts "show" requests on `listener` for as long as the process lives,
/// forwarding each one onto `show_tx` — the same channel the in-process tray
/// click uses (see `tray.rs`).
fn spawn_show_listener(listener: UnixListener, show_tx: Sender<()>) {
    std::thread::Builder::new()
        .name("nitwit-app-show-listener".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = [0u8; 4];
                let _ = stream.read(&mut buf);
                let _ = show_tx.send(());
            }
        })
        .expect("spawning show-request listener thread");
}

/// Opens the window if it isn't already, or raises it to the front if it is.
///
/// `theme_follows_system` is `SettingsView`'s own flag for whether its theme
/// picker's "System" entry is in effect — see that field's doc comment for
/// why it lives here, outside the view, rather than just on it: this window
/// closes and reopens freely (its view is rebuilt from scratch each time,
/// below), and the picker's System/manual choice needs to survive that.
fn show_or_open_window(
    cx: &mut App,
    handle_cell: &Rc<RefCell<Option<AnyWindowHandle>>>,
    theme_follows_system: &Rc<Cell<bool>>,
) {
    cx.activate(true);

    let existing = *handle_cell.borrow();
    if let Some(handle) = existing {
        if handle.update(cx, |_, window, _| window.activate_window()).is_ok() {
            return;
        }
        // Stale handle (window was already closed) — fall through and open
        // a fresh one.
        *handle_cell.borrow_mut() = None;
    }

    let cell = Rc::clone(handle_cell);
    let theme_follows_system = Rc::clone(theme_follows_system);
    let task = gpui_kit::open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                settings_view::window_size(),
                cx,
            ))),
            app_id: Some("nitwit".into()),
            is_resizable: false,
            titlebar: Some(TitlebarOptions {
                title: Some("Nitwit".into()),
                ..Default::default()
            }),
            ..Default::default()
        },
        cx,
        move |window, cx| {
            // Wrapped in `Root` (rather than bare `SettingsView`) so the
            // window has somewhere for `gpui_kit::component`'s overlay
            // plugins to mount — the Theme button opens the picker in a
            // `Sheet`, which needs this to exist at all, or
            // `WindowExt::open_sheet` panics looking for it (`Root::read`'s
            // `.expect("window must have a Base Root")`).
            let view = cx.new(|cx| SettingsView::new(window, cx, theme_follows_system));
            cx.new(|cx| Root::new(view, window, cx))
        },
    );
    cx.spawn(async move |_cx| {
        if let Ok((any_handle, _view)) = task.await {
            *cell.borrow_mut() = Some(any_handle);
        }
    })
    .detach();
}

fn spawn_show_channel_pump(
    cx: &mut App,
    show_rx: Receiver<()>,
    handle_cell: Rc<RefCell<Option<AnyWindowHandle>>>,
    theme_follows_system: Rc<Cell<bool>>,
) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let mut show_requested = false;
            while show_rx.try_recv().is_ok() {
                show_requested = true;
            }
            if show_requested {
                cx.update(|cx| show_or_open_window(cx, &handle_cell, &theme_follows_system));
            }
        }
    })
    .detach();
}

fn main() {
    let Some(listener) = claim_single_instance() else {
        eprintln!("nitwit-app: already running — asked it to show its window");
        return;
    };

    // A window that was killed (as a restart does) leaves its requests behind,
    // and the daemon would go on making thumbnails for it. No window is open
    // yet.
    if let Ok(shm) = nitwit_common::captured_brightness_shm::CapturedBrightnessShm::open() {
        shm.request_thumbnails(0, false);
        shm.request_previews([false; 2], (0, 0));
    }

    let (show_tx, show_rx) = std::sync::mpsc::channel::<()>();

    spawn_show_listener(listener, show_tx.clone());

    let config = nitwit_common::Config::load().unwrap_or_default();
    let tray_service = ksni::TrayService::new(tray::NitwitTray {
        config,
        show_tx: show_tx.clone(),
        scroll_remainder: 0,
        held: Default::default(),
    });
    let tray_handle = tray_service.handle();
    let held_handle = tray_service.handle();
    tray_service.spawn();

    // The tray isn't told when the pointer is over its icon, so the tooltip
    // follows the modifiers all the time.
    modifiers::watch(move |held| {
        held_handle.update(|tray: &mut tray::NitwitTray| tray.held = held);
    });

    // React to external config changes (e.g. a config edit from somewhere
    // else that also runs `Config::watch`) by refreshing the tray's own
    // copy and icon/tooltip. The open window currently only reads `Config`
    // at its own creation and on its own slider commits — it does not yet
    // live-refresh from an external edit while open; that bidirectional
    // sync is deferred (see crate docs / migration notes).
    let _watcher = nitwit_common::Config::watch(move |new_cfg| {
        tray_handle.update(|tray: &mut tray::NitwitTray| tray.config = new_cfg);
    });

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            // TEMPORARY — see the doc comment on `load_bundled_themes` itself.
            settings_view::load_bundled_themes(cx);
            // GPUI's default on Linux is `QuitMode::LastWindowClosed` — closing
            // the settings window would otherwise end the whole process, tray
            // and all. `Explicit` means only `cx.quit()`/the tray's own Exit
            // item (a direct `std::process::exit`, bypassing GPUI entirely)
            // end it.
            cx.set_quit_mode(QuitMode::Explicit);

            let handle_cell: Rc<RefCell<Option<AnyWindowHandle>>> = Rc::new(RefCell::new(None));

            cx.on_window_closed({
                let handle_cell = Rc::clone(&handle_cell);
                move |_cx, _window_id| {
                    *handle_cell.borrow_mut() = None;
                }
            })
            .detach();

            // Unlike the old standalone app-window, a fresh launch does
            // *not* open the window — this process is meant to sit quietly
            // in the tray once it's autostarted at login. The window only
            // opens in response to a tray click/menu item or a later launch
            // pinging the single-instance socket, both via `show_rx`.
            // Starts following the desktop's own preference — see
            // `SettingsView::theme_follows_system`.
            let prefs = theme_prefs::init(cx);
            let theme_follows_system =
                Rc::new(Cell::new(settings_view::apply_saved_theme(&prefs, cx)));
            fonts::init(cx);
            spawn_show_channel_pump(cx, show_rx, handle_cell, theme_follows_system);
        });
}
