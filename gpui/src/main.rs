#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! GPUI shell for clip: the same runtime as the Tauri shell (single-instance handoff, tray,
//! global hotkeys, recorder) with the webview replaced by a native GPUI window.

mod clips_view;
mod cloudflare_view;
mod icons;
mod modals;
mod player_view;
mod settings_view;
mod share;
mod shell;
mod theme;
mod tray;
mod trimmer_view;
mod widgets;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use futures::channel::mpsc::{unbounded, UnboundedSender};
use futures::StreamExt;

use gpui::{
    point, px, size, App, AppContext, Application, Bounds, Pixels, TitlebarOptions, WindowBounds,
    WindowHandle, WindowOptions,
};

use windows::Win32::Foundation::{HANDLE, LPARAM, WPARAM};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

use clip::app::clips::{prune_thumb_cache, ClipUploadStateEvent, ThumbStore, UploadTracker};
use clip::app::instance;
use clip::app::runtime::{AppCore, AppSink, Cached, Hotkeys, SharedApp};
use clip::app::state::{
    make_notify, FrontendConfig, RecorderState, UpdateManagerState, WindowGeometry,
};
use clip::app::{autostart, install, update};
use clip::config::{self, AudioChannel, Config};
use clip::log::{app_dir, log};
use clip::record::recorder::Recorder;
use clip::share::ShareStore;

use crate::shell::{ShellView, WINDOW_HEIGHT, WINDOW_MIN_HEIGHT, WINDOW_WIDTH};
use crate::tray::{TrayAction, TrayInit, TrayUi};

/// Everything the runtime asks of this shell, delivered to the window's event loop.
enum UiEvent {
    State(RecorderState),
    /// `emit_config_and_state`: the redacted config every page renders from plus recorder state.
    ConfigAndState(FrontendConfig, RecorderState),
    ClipsChanged,
    ClipUploadState(ClipUploadStateEvent),
    UpdateStatus(update::UpdateStatus),
    SyncTray(RecorderState, Config),
    ShowWindow,
    Quit,
    Tray(TrayAction),
}

/// [`AppSink`] backed by a channel: `AppCore` is shared with recorder, hotkey and event threads,
/// which may never touch the GPUI [`App`] (it is not `Send`), so every runtime event is queued
/// here and applied on the main thread.
struct GpuiSink {
    tx: UnboundedSender<UiEvent>,
}

impl GpuiSink {
    fn send(&self, event: UiEvent) {
        // A closed receiver means the app is already gone: dropping the event is correct.
        let _ = self.tx.unbounded_send(event);
    }
}

impl AppSink for GpuiSink {
    fn emit_state(&self, state: RecorderState) {
        self.send(UiEvent::State(state));
    }

    fn emit_config_and_state(&self, cfg: FrontendConfig, state: RecorderState) {
        // Forwarded rather than re-read: `AppCore` is shared with recorder and hotkey threads,
        // which may never touch the GPUI app.
        self.send(UiEvent::ConfigAndState(cfg, state));
    }

    fn emit_clips_changed(&self) {
        self.send(UiEvent::ClipsChanged);
    }

    fn emit_clip_upload_state(&self, ev: ClipUploadStateEvent) {
        self.send(UiEvent::ClipUploadState(ev));
    }

    fn emit_update_status(&self, status: update::UpdateStatus) {
        self.send(UiEvent::UpdateStatus(status));
    }

    fn sync_tray(&self, state: &RecorderState, cfg: &Config) {
        self.send(UiEvent::SyncTray(state.clone(), cfg.clone()));
    }

    fn request_exit(&self) {
        self.send(UiEvent::Quit);
    }
}

/// Main-thread shell state: the window handle (missing while closed to the tray), the tray icon
/// and the placement captured whenever the window is destroyed.
struct Ui {
    core: SharedApp,
    tray: Option<TrayUi>,
    window: Option<WindowHandle<ShellView>>,
    geo: Rc<RefCell<WindowGeometry>>,
}

impl Ui {
    /// Runs `f` against the shell view, dropping the handle if the window is gone.
    fn with_view(
        &mut self,
        app: &mut App,
        f: impl FnOnce(&mut ShellView, &mut gpui::Window, &mut gpui::Context<ShellView>),
    ) {
        let Some(handle) = self.window else { return };
        if handle
            .update(app, |view, window, cx| f(view, window, cx))
            .is_err()
        {
            log("gpui: shell view is gone; dropping its window handle");
            self.window = None;
        }
    }

    fn apply_state(&mut self, app: &mut App, state: RecorderState) {
        self.with_view(app, move |view, _, cx| {
            view.apply_state_and_notify(state, cx);
        });
    }

    fn apply_config_and_state(
        &mut self,
        app: &mut App,
        cfg: FrontendConfig,
        state: RecorderState,
    ) {
        self.with_view(app, move |view, _, cx| {
            view.apply_config_and_state(cfg, state, cx);
        });
    }

    fn apply_clips_changed(&mut self, app: &mut App) {
        self.with_view(app, |view, _, cx| view.apply_clips_changed(cx));
    }

    fn apply_clip_upload_state(&mut self, app: &mut App, event: ClipUploadStateEvent) {
        self.with_view(app, move |view, _, cx| {
            view.apply_clip_upload_state(event, cx);
        });
    }

    fn apply_update_status(&mut self, app: &mut App, status: update::UpdateStatus) {
        self.with_view(app, move |view, _, cx| {
            view.apply_update_status(status, cx);
        });
    }

    /// Reveals the window, building it when a tray-only launch never created one.
    /// Returns whether a window is on screen afterwards.
    fn show_window(&mut self, app: &mut App) -> bool {
        if let Some(handle) = self.window {
            // A gpui handle proves the view is alive, not that Windows still has the window: with
            // the HWND gone the reveal below is a no-op and this would return with nothing on
            // screen. Check the window itself, and rebuild when it is not there anymore.
            if shell::main_window_alive() {
                // Reveal first: gpui's `activate_window` only restores a minimized window and
                // never shows a hidden one, so the Win32 show is what brings it back.
                shell::show_main_window();
                let state = self.core.state_snapshot();
                if handle
                    .update(app, |view, window, cx| {
                        view.apply_state_and_notify(state, cx);
                        // The gallery was suspended while hidden: let it decode again.
                        view.resume_from_tray(window, cx);
                        window.activate_window();
                        cx.notify();
                    })
                    .is_ok()
                {
                    app.activate(true);
                    return true;
                }
                log("gpui: shell view update failed while revealing the window; rebuilding it");
            } else {
                log("gpui: shell window handle has no live HWND; rebuilding it");
            }
            self.window = None;
        }
        self.open_window(app)
    }

    /// Opens the shell window. Returns whether it was created.
    fn open_window(&mut self, app: &mut App) -> bool {
        let state = self.core.state_snapshot();
        let core = self.core.clone();
        let geo = self.geo.clone();
        let bounds = window_bounds(app, *geo.borrow());
        match app.open_window(window_options(bounds), move |window, cx| {
            // Close-to-tray: capture the placement while the window exists, hide it, and refuse
            // the close. Destroying the last window makes gpui's Windows backend quit the app,
            // which would take the tray and the recorder with it.
            let view = cx.new(|cx| ShellView::new(core, state, cx));
            // gpui has created the HWND by the time the root view is built, so the shell records
            // it here: hiding, revealing, dragging and the icons then act on the window this view
            // is in instead of a title lookup that can miss later and strand a hidden window.
            shell::record_main_window();
            let weak = view.downgrade();
            window.on_window_should_close(cx, move |window, cx| {
                *geo.borrow_mut() = geometry_of(window.bounds());
                // A key capture suspends the global hotkeys: never hide the window holding it.
                let _ = weak.update(cx, shell::ShellView::cancel_hotkey_capture);
                // Nothing behind a hidden window should keep playing or stay decoded in RAM:
                // stop trim preview audio and drop the gallery's cached cover images.
                let _ = weak.update(cx, |view, cx| view.suspend_for_tray(window, cx));
                shell::hide_main_window();
                false
            });
            view
        }) {
            Ok(handle) => {
                self.window = Some(handle);
                // The exe carries the icon resource; the window needs it pointed at explicitly.
                shell::apply_window_icons();
                app.activate(true);
                true
            }
            Err(e) => {
                log(&format!("gpui: cannot open the shell window: {e}"));
                false
            }
        }
    }

    fn capture_geo(&mut self, app: &mut App) {
        let Some(handle) = self.window else { return };
        if let Ok(bounds) = handle.update(app, |_, window, _| window.bounds()) {
            *self.geo.borrow_mut() = geometry_of(bounds);
        }
    }
}

fn window_options(bounds: WindowBounds) -> WindowOptions {
    // The window title is also how a second instance finds a running copy, so it must match
    // `Window::title` in `clip::app::mode`.
    #[cfg(feature = "dev")]
    let title = "clip [DEV]";
    #[cfg(not(feature = "dev"))]
    let title = "clip";
    WindowOptions {
        window_bounds: Some(bounds),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            appears_transparent: true,
            traffic_light_position: None,
        }),
        // Not user-resizable: the shell fits the height to the page that is up.
        is_resizable: false,
        is_minimizable: true,
        is_movable: true,
        focus: true,
        show: true,
        window_min_size: Some(size(px(WINDOW_WIDTH), px(WINDOW_MIN_HEIGHT))),
        ..Default::default()
    }
}

/// How much of the window must still show on a monitor for a saved position to be reused.
const MIN_VISIBLE_WIDTH: i32 = 80;
const MIN_VISIBLE_HEIGHT: i32 = 40;

/// Window placement in gpui's logical pixels: the geometry this shell saves comes from
/// `Window::bounds`, so it round-trips even though the Tauri shell stores physical pixels.
fn window_bounds(app: &mut App, geo: WindowGeometry) -> WindowBounds {
    let window_size = size(px(WINDOW_WIDTH), px(WINDOW_HEIGHT));
    match (geo.x, geo.y) {
        // A saved position from a display that is gone would open the window off-screen, so it
        // only survives a restart while it still overlaps a display attached right now — and it is
        // then pulled fully back inside that display, because a position that is mostly off-screen
        // is off `hide`/`show` as far as the user is concerned: the window "opens" nowhere.
        (Some(x), Some(y)) => match restored_origin(x, y, &display_bounds(app)) {
            Some((x, y)) => WindowBounds::Windowed(Bounds {
                origin: point(px(x as f32), px(y as f32)),
                size: window_size,
            }),
            None => WindowBounds::Windowed(Bounds::centered(None, window_size, app)),
        },
        _ => WindowBounds::Windowed(Bounds::centered(None, window_size, app)),
    }
}

/// Bounds of every attached display, in gpui's logical pixels: the same space `Window::bounds()`
/// reports, so a saved position compares directly. gpui 0.2.2's `PlatformDisplay` only exposes the
/// full display bounds, not a taskbar-free work area.
fn display_bounds(app: &App) -> Vec<Bounds<Pixels>> {
    app.displays()
        .iter()
        .map(|display| display.bounds())
        .collect()
}

/// Saved origin, clamped so the whole window sits inside the display it overlaps most, or `None`
/// when it does not overlap any of `displays` enough to be reachable.
///
/// The caption drag used to leave the window (and therefore `data\window.json`) at a pointer
/// position, so a saved origin can be far outside every display; restoring it verbatim reopens the
/// window where nothing can be seen or clicked.
fn restored_origin(x: i32, y: i32, displays: &[Bounds<Pixels>]) -> Option<(i32, i32)> {
    let (left, top) = (x as f32, y as f32);
    let (right, bottom) = (left + WINDOW_WIDTH, top + WINDOW_HEIGHT);
    let (min_width, min_height) = (MIN_VISIBLE_WIDTH as f32, MIN_VISIBLE_HEIGHT as f32);
    displays
        .iter()
        .filter_map(|display| {
            let (d_left, d_top) = (f32::from(display.origin.x), f32::from(display.origin.y));
            let (d_right, d_bottom) = (
                d_left + f32::from(display.size.width),
                d_top + f32::from(display.size.height),
            );
            let overlap_w = right.min(d_right) - left.max(d_left);
            let overlap_h = bottom.min(d_bottom) - top.max(d_top);
            if overlap_w < min_width || overlap_h < min_height {
                return None;
            }
            // `max`/`min` order keeps the top-left on a display smaller than the window itself.
            let x = left.max(d_left).min((d_right - WINDOW_WIDTH).max(d_left));
            let y = top.max(d_top).min((d_bottom - WINDOW_HEIGHT).max(d_top));
            Some((overlap_w * overlap_h, x.round() as i32, y.round() as i32))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, x, y)| (x, y))
}

fn geometry_of(bounds: Bounds<Pixels>) -> WindowGeometry {
    WindowGeometry {
        x: Some(f32::from(bounds.origin.x).round() as i32),
        y: Some(f32::from(bounds.origin.y).round() as i32),
        clips_height: Some(f64::from(f32::from(bounds.size.height))),
    }
}

fn handle_ui_event(app: &mut App, ui: &Rc<RefCell<Ui>>, event: UiEvent) {
    let mut ui = ui.borrow_mut();
    match event {
        UiEvent::State(state) => ui.apply_state(app, state),
        UiEvent::ConfigAndState(cfg, state) => ui.apply_config_and_state(app, cfg, state),
        UiEvent::ClipsChanged => ui.apply_clips_changed(app),
        UiEvent::ClipUploadState(event) => ui.apply_clip_upload_state(app, event),
        UiEvent::UpdateStatus(status) => ui.apply_update_status(app, status),
        UiEvent::SyncTray(state, cfg) => {
            if let Some(tray) = &ui.tray {
                tray.sync(&state, &cfg);
            }
        }
        UiEvent::ShowWindow => {
            if !ui.show_window(app) {
                log("gpui: show-window request could not open the shell window");
            }
        }
        UiEvent::Quit => {
            // Persist the placement while the window still exists, like the tray's Quit.
            ui.capture_geo(app);
            if !ui.core.setup_pending() {
                SharedApp::save_window_geo(*ui.geo.borrow());
            }
            app.quit();
        }
        UiEvent::Tray(action) => handle_tray_action(app, &mut ui, action),
    }
}

fn handle_tray_action(app: &mut App, ui: &mut Ui, action: TrayAction) {
    match action {
        TrayAction::OpenWindow => {
            if !ui.show_window(app) {
                log("gpui: tray OpenWindow could not show the shell window");
            }
        }
        TrayAction::SaveClip => ui.core.trigger_save(),
        TrayAction::OpenFolder => ui.core.open_folder(),
        TrayAction::ToggleRecording => {
            if !ui.core.setup_pending() {
                ui.core.perform_toggle_recording(false);
            }
        }
        TrayAction::ToggleMic => {
            if ui.core.setup_pending() {
                return;
            }
            let mut cfg = { ui.core.lock().cfg.clone() };
            cfg.audio_channels.toggle(AudioChannel::Mic);
            cfg.sanitize();
            let _ = config::save(&cfg);
            ui.core.apply_config(cfg, None);
        }
        TrayAction::Quit => {
            ui.core.begin_exit();
            // Save the placement while the window still exists.
            ui.capture_geo(app);
            if !ui.core.setup_pending() {
                SharedApp::save_window_geo(*ui.geo.borrow());
            }
            // Wakes the process out through `sink.request_exit` → `UiEvent::Quit`.
            ui.core.shutdown_core();
        }
    }
}

fn main() {
    #[cfg(feature = "devtools")]
    {
        let args: Vec<String> = std::env::args().collect();
        if let Some(code) = clip::devtools::run(&args) {
            std::process::exit(code);
        }
    }

    let launched_installed = std::env::args().any(|a| a == "--installed");
    let launched_updated = std::env::args().any(|a| a == "--updated");
    let cleanup_source = {
        let mut args = std::env::args_os().skip(1);
        let mut found = None;
        while let Some(arg) = args.next() {
            if arg == "--cleanup-source" {
                found = args.next().map(std::path::PathBuf::from);
                break;
            }
        }
        found
    };
    // A handoff from the installer or from an in-app update: the previous copy releases the mutex
    // a moment after spawning this one.
    let handoff = launched_installed || launched_updated;
    let Some(instance_mutex) = instance::acquire_instance_mutex_with_retry(handoff) else {
        instance::focus_running_instance();
        return;
    };

    // First run with no config yet: automatically relocate into a sibling `clip\` folder (unless
    // already inside one), create `data\config.json` and `clips\`, enable Start with Windows, and
    // create the Start Menu shortcut.
    if !config::exists() {
        if let Ok(current_exe) = std::env::current_exe() {
            match install::auto_install(&current_exe) {
                Ok(outcome) if outcome.mode == install::InstallMode::Copied => {
                    if let Err(e) = std::process::Command::new(&outcome.installed_exe)
                        .arg("--installed")
                        .arg("--cleanup-source")
                        .arg(&current_exe)
                        .current_dir(&outcome.installed_dir)
                        .spawn()
                    {
                        log(&format!("gpui: auto-install handoff failed: {e}"));
                    } else {
                        // Exit immediately so Windows releases the instance mutex and image lock
                        // on `current_exe`, allowing the relocated copy to take over and delete it.
                        return;
                    }
                }
                Ok(_) => {}
                Err(e) => log(&format!("gpui: auto-install failed: {e}")),
            }
        }
    }

    let instance_mutex = instance_mutex.0 as usize;

    // Create the show event as early as possible: a second instance launched while this one is
    // still starting up signals it, and the wait thread started later must not miss that wake-up.
    let show_event = match unsafe { CreateEventW(None, false, false, instance::SHOW_EVENT) } {
        Ok(ev) => Some(ev),
        Err(e) => {
            log(&format!("gpui: cannot create the show event: {e}"));
            None
        }
    };

    // Only this process owns clip now, so leftovers from an interrupted update or self-relocation
    // are stale. Deleting them touches the disk (and may wait on an image lock): do it off the
    // startup path.
    if let Ok(current_exe) = std::env::current_exe() {
        std::thread::spawn(move || {
            if let Some(old_exe) = cleanup_source {
                install::cleanup_source_exe(&old_exe);
            }
            update::cleanup_old_exe(&current_exe);
            if launched_updated {
                // The previous copy sleeps ~150 ms before shutting down, so retry removing its
                // renamed `clip.exe.old` once it releases the image lock.
                for _ in 0..10 {
                    if update::cleanup_backup_exe(&current_exe) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        });
    }

    let needs_setup = false;
    let cfg = config::load();
    let background = std::env::args().any(|a| a == "--background");

    let (ev_tx, ev_rx) = mpsc::channel();
    let (ui_tx, ui_rx) = unbounded::<UiEvent>();
    let sink = Arc::new(GpuiSink { tx: ui_tx.clone() });

    let core = SharedApp::new(AppCore {
        cfg: cfg.clone(),
        running: !needs_setup,
        rec: None,
        error: None,
        game: None,
        encoder: None,
        // Counted after the first frame: the gallery scan (or the tray-only count thread)
        // refreshes this cached value without walking the folder before the window exists.
        cached: Cached { clips_count: 0, autostart: autostart::enabled() },
        thumbs: ThumbStore::default(),
        shares: ShareStore::load(app_dir().join("shares.json")),
        uploads: UploadTracker::default(),
        hotkeys: Hotkeys::Off,
        capture_cancel: None,
        ev_tx,
        setup_pending: needs_setup,
        instance_mutex: Some(instance_mutex),
        updates: UpdateManagerState::new(),
        exiting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        sink: Arc::clone(&sink) as Arc<dyn AppSink>,
    });
    let geo = if needs_setup {
        WindowGeometry::default()
    } else {
        SharedApp::load_window_geo()
    };

    let show_tx = ui_tx.clone();
    let run_core = core.clone();
    let run_cfg = cfg.clone();

    Application::new().run(move |cx| {
        // Registers Google Sans (or falls back to Segoe UI) before the first frame.
        theme::register_fonts(cx);

        let tray_notify = {
            let tx = ui_tx.clone();
            move |action: TrayAction| {
                let _ = tx.unbounded_send(UiEvent::Tray(action));
            }
        };

        let ui = Rc::new(RefCell::new(Ui {
            core: run_core.clone(),
            // Built after the window so its icon/menu setup never delays the first frame.
            tray: None,
            window: None,
            geo: Rc::new(RefCell::new(geo)),
        }));

        // A second instance has no HWND to focus (a tray-only launch has no window, and the
        // window is hidden while closed to the tray), so it signals this event instead and the
        // running copy reveals or builds its window. The event itself was created right after
        // the instance mutex, so no wake-up can be lost to the startup race.
        if let Some(ev) = show_event {
            let ev = ev.0 as usize;
            let show_tx = show_tx.clone();
            let _ = std::thread::Builder::new()
                .name("clip-show".into())
                .spawn(move || {
                    let ev = HANDLE(ev as *mut std::ffi::c_void);
                    loop {
                        unsafe { WaitForSingleObject(ev, INFINITE) };
                        // Every request is served, even while an exit is in flight: an exit that
                        // does not complete leaves the process running with nothing on screen, and
                        // dropping the request there is what made a re-launch do nothing at all.
                        // The thread ends with the process, so there is nothing to break out for.
                        let _ = show_tx.unbounded_send(UiEvent::ShowWindow);
                    }
                });
        }

        // Every runtime event arrives here, on the main thread, and is applied to the shell.
        let loop_ui = ui.clone();
        cx.spawn(async move |cx| {
            let mut ui_rx = ui_rx;
            while let Some(event) = ui_rx.next().await {
                let _ = cx.update(|cx| handle_ui_event(cx, &loop_ui, event));
            }
        })
        .detach();

        // A tray-only launch builds no window at all, so nothing is painted until the tray or a
        // second instance asks for it.
        let window_opened = if needs_setup || !background {
            ui.borrow_mut().open_window(cx)
        } else {
            false
        };

        // Tray after the window: creating the icon, menu and hidden window is Win32 work that
        // used to sit in front of the first paint.
        let tray = match TrayUi::new(
            &run_cfg,
            TrayInit { running: !needs_setup, setup_pending: needs_setup },
            tray_notify,
        ) {
            Ok(tray) => Some(tray),
            Err(e) => {
                log(&format!("tray icon error: {e}"));
                None
            }
        };
        ui.borrow_mut().tray = tray;

        // No window means no gallery scan to refresh the cached count the tray renders from.
        if !window_opened && !needs_setup {
            let count_core = run_core.clone();
            std::thread::spawn(move || {
                count_core.refresh_clips_count();
                count_core.emit_state();
            });
        }

        run_core.spawn_event_thread(ev_rx);

        // Hotkeys, the recorder and maintenance cost real milliseconds that belong after the
        // window is on screen: run them once the first frame has painted (at once when a
        // tray-only launch has no frame to wait for).
        let start_core = run_core.clone();
        let start_cfg = run_cfg.clone();
        let start_after_first_frame = move || {
            if needs_setup {
                return;
            }
            let exiting = start_core.exiting();
            if exiting.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            autostart::repair();
            start_core.spawn_hotkey_thread();
            if start_cfg.enabled {
                let notify_tx = start_core.lock().ev_tx.clone();
                let rec = Recorder::start(start_cfg.clone(), make_notify(notify_tx));
                start_core.lock().rec = Some(rec);
            }
            std::thread::spawn(prune_thumb_cache);
            // First check ~15 s after launch, then every 6 hours until shutdown.
            start_core.spawn_update_checker();
        };
        let window = ui.borrow().window;
        match window {
            Some(handle) => {
                let _ = handle.update(cx, |_, window, cx| {
                    window.on_next_frame(move |_, _| start_after_first_frame());
                    // Guarantee the frame that runs the callback, even if nothing else asks
                    // for one (the window has already drawn its first frame here).
                    cx.notify();
                });
            }
            None => start_after_first_frame(),
        }
        log("clip (GPUI) started");
    });

    // Ensure recorder and hotkeys are stopped cleanly on exit.
    let (old_rec, tid) = {
        let mut st = core.lock();
        (st.rec.take(), st.hotkeys.tid())
    };
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    drop(old_rec);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A saved position Windows may reopen at: it overlaps a display enough to be reachable.
    fn fits(x: i32, y: i32, displays: &[Bounds<Pixels>]) -> bool {
        restored_origin(x, y, displays).is_some()
    }

    /// A display in gpui logical pixels, i.e. what `App::displays()` reports.
    fn display(left: i32, top: i32, right: i32, bottom: i32) -> Bounds<Pixels> {
        Bounds {
            origin: point(px(left as f32), px(top as f32)),
            size: size(px((right - left) as f32), px((bottom - top) as f32)),
        }
    }

    #[test]
    fn saved_position_needs_visible_overlap() {
        let primary = [display(0, 0, 1920, 1040)];
        assert!(fits(100, 100, &primary));
        // Saved on a second display that is still attached.
        let dual = [display(0, 0, 1920, 1040), display(1920, 0, 3840, 1040)];
        assert!(fits(2000, 100, &dual));
        // ...and the same position once that display is unplugged: not reusable.
        assert!(!fits(2000, 100, &primary));
        // The overlap threshold is inclusive on both axes.
        assert!(fits(
            1920 - MIN_VISIBLE_WIDTH,
            100,
            &primary
        ));
        assert!(!fits(
            1920 - MIN_VISIBLE_WIDTH + 1,
            100,
            &primary
        ));
        assert!(fits(
            100,
            1040 - MIN_VISIBLE_HEIGHT,
            &primary
        ));
        assert!(!fits(
            100,
            1040 - MIN_VISIBLE_HEIGHT + 1,
            &primary
        ));
        // Displays left of the primary use negative origins.
        let left_display = [display(-1920, 0, 0, 1040)];
        assert!(fits(-1800, 50, &left_display));
        // No display to be visible on.
        assert!(!fits(0, 0, &[]));
        // A 150%-scaled 2880×1620 display is 1920×1080 in gpui logical pixels, and the saved
        // position is in that same space, so the overlap is measured without any DPI scaling.
        let scaled = [display(0, 0, 1920, 1080)];
        assert!(fits(1800, 1000, &scaled));
        assert!(!fits(1800, 1079, &scaled));
    }

    #[test]
    fn saved_position_is_pulled_fully_onto_the_display() {
        let primary = [display(0, 0, 1920, 1040)];
        // A position that already fits is kept as saved.
        assert_eq!(restored_origin(100, 100, &primary), Some((100, 100)));
        // Mostly off the right edge: the visible sliver is not enough, the window is moved inside.
        assert_eq!(restored_origin(1800, 100, &primary), Some((1040, 100)));
        // Mostly below the taskbar line for the same reason.
        assert_eq!(restored_origin(100, 1000, &primary), Some((100, 420)));
        // Nowhere near a display: centered instead.
        assert_eq!(restored_origin(100, 5000, &primary), None);
        // A display stacked above the primary keeps its negative origin, and the largest overlap
        // wins when two displays answer.
        let stacked = [display(0, -1080, 1920, 0), display(0, 0, 1920, 1080)];
        assert_eq!(restored_origin(342, -872, &stacked), Some((342, -872)));
        assert_eq!(restored_origin(342, -1080, &stacked), Some((342, -1080)));
        // A display smaller than the window keeps the window's top-left on it.
        let small = [display(0, 0, 640, 400)];
        assert_eq!(restored_origin(0, 0, &small), Some((0, 0)));
    }
}
