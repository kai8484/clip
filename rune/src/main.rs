#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod clips_view;
mod cloudflare_view;
mod media;
mod modals;
mod player_view;
mod settings_view;
mod shell;
mod trimmer_view;
use shell::ShellView;
mod icons;
mod share;
mod theme;
mod tray;
mod widgets;
use clip::app::clips::{prune_thumb_cache, ClipUploadStateEvent, ThumbStore, UploadTracker};
use clip::app::instance;
use clip::app::runtime::{AppCore, AppSink, Cached, Hotkeys, SharedApp};
use clip::app::state::{make_notify, FrontendConfig, RecorderState, UpdateManagerState};
use clip::app::{autostart, install, update};
use clip::config::{self, Config};
use clip::log::{app_dir, log};
use clip::record::recorder::Recorder;
use clip::share::ShareStore;
use rune::{App, AppHandle, AppSpec, WindowOptions};
use std::{
    sync::{mpsc, Arc},
    time::Duration,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};

const TITLE: &str = if cfg!(feature = "dev") {
    "clip [DEV]"
} else {
    "clip"
};
struct RuneSink(AppHandle<ShellView>);
impl AppSink for RuneSink {
    fn emit_state(&self, state: RecorderState) {
        self.0.update(move |s, _| s.accept_state(state))
    }
    fn emit_config_and_state(&self, cfg: FrontendConfig, state: RecorderState) {
        self.0.update(move |s, _| {
            if s.config
                .as_ref()
                .is_some_and(|old| old.output_dir != cfg.output_dir)
            {
                s.refresh();
            }
            s.config = Some(cfg);
            s.accept_state(state)
        })
    }
    fn emit_clips_changed(&self) {
        self.0.update(|s, _| s.refresh())
    }
    fn emit_clip_upload_state(&self, ev: ClipUploadStateEvent) {
        self.0.update(move |s, _| {
            if s.clips.upload(ev) {
                s.refresh_cloud(false)
            }
        })
    }
    fn emit_update_status(&self, status: update::UpdateStatus) {
        self.0.update(move |s, _| s.update = Some(status))
    }
    fn emit_error(&self, message: String) {
        self.0.update(move |s, _| s.error = Some(message))
    }
    fn sync_tray(&self, state: &RecorderState, cfg: &Config) {
        let (tip, menu) = tray::presentation(state, cfg);
        self.0.update(move |s, _| {
            if let Some(t) = &s.tray {
                t.set_tooltip(tip);
                t.set_menu(menu)
            }
        })
    }
    fn update_in_background(&self) -> Option<bool> {
        Some(!self.0.is_visible())
    }
    fn request_exit(&self) {
        self.0.quit()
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

    let mut spec = AppSpec::new(
        TITLE,
        (theme::WINDOW_WIDTH, theme::WINDOW_HEIGHT),
        ShellView::headless,
        ShellView::view,
    );
    theme::register_fonts(&mut spec);
    spec.on_key = Some(ShellView::key);
    spec.min_size = Some((theme::WINDOW_WIDTH, theme::WINDOW_MIN_HEIGHT));
    let app = App::new(spec)
        // Keep Rune's CPU painter for this 2D UI. An idle DX12 device can spin
        // an AMD driver worker even when the window receives no redraws.
        .cpu_first(rune::CpuFirst::Only)
        .on_close(|s, _| {
            s.cancel_capture();
            s.close_media();
            if let Some(builder) = &s.scrub_builder {
                builder.set_modal_active(false, None);
                builder.note_hidden();
            }
            s.max_height.take();
            if let Some(core) = &s.core {
                core.release_idle_gpu();
            }
        })
        .window_options(WindowOptions::default().borderless(true).resizable(false));
    // Tooling must never acquire the instance mutex, relocate the binary or start recording.
    if std::env::args().skip(1).any(|a| {
        matches!(
            a.split('=').next(),
            Some("--tree" | "--script" | "--snap" | "--desktop" | "--plan")
        )
    }) {
        app.run();
        return;
    }
    let app = app.args([]);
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
                        log(&format!("rune: auto-install handoff failed: {e}"));
                    } else {
                        // Exit immediately so Windows releases the instance mutex and image lock
                        // on `current_exe`, allowing the relocated copy to take over and delete it.
                        return;
                    }
                }
                Ok(_) => {}
                Err(e) => log(&format!("rune: auto-install failed: {e}")),
            }
        }
    }

    let instance_mutex = instance_mutex.0 as usize;

    // Create the show event as early as possible: a second instance launched while this one is
    // still starting up signals it, and the wait thread started later must not miss that wake-up.
    let show_event = match unsafe { CreateEventW(None, false, false, instance::SHOW_EVENT) } {
        Ok(ev) => Some(ev),
        Err(e) => {
            log(&format!("rune: cannot create the show event: {e}"));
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
                // Retry until the previous process releases its image lock.
                for _ in 0..10 {
                    if update::cleanup_backup_exe(&current_exe) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        });
    }

    let (cfg, config_warning) = config::load();
    let background = std::env::args().any(|a| a == "--background");

    let (ev_tx, ev_rx) = mpsc::channel();

    let handle = app.handle();

    let core = SharedApp::new(AppCore {
        cfg: cfg.clone(),
        running: true,
        rec: None,
        error: None,
        game: None,
        encoder: None,
        // Counted after the first frame: the gallery scan (or the tray-only count thread)
        // refreshes this cached value without walking the folder before the window exists.
        cached: Cached {
            clips_count: 0,
            autostart: autostart::enabled(),
        },
        thumbs: ThumbStore::default(),
        shares: ShareStore::load(app_dir().join("shares.json")),
        uploads: UploadTracker::default(),
        hotkeys: Hotkeys::Off,
        capture_cancel: None,
        ev_tx,
        setup_pending: false,
        instance_mutex: Some(instance_mutex),
        updates: UpdateManagerState::new(),
        exiting: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        sink: Arc::new(RuneSink(handle.clone())),
    });

    let state = core.state_snapshot();
    let visible = handle.clone();
    let scrub_builder = Arc::new(clip::scrub_cache::ScrubBuilder::new(Arc::new(move || {
        visible.is_visible()
    })));
    let tray = tray::create(core.clone(), handle.clone(), &state, &cfg, scrub_builder.clone())
        .map_err(|e| log(&format!("tray icon error: {e}")))
        .ok();
    let app = if tray.is_some() {
        let app = app.keep_running();
        if background {
            app.windowless()
        } else {
            app
        }
    } else {
        app
    };
    let mut shell = ShellView::new(core.clone(), handle.clone(), state, tray, scrub_builder.clone());
    shell.error = config_warning;
    shell.refresh();
    // Fetch R2 stats once at startup when configured; headless tooling shells are skipped.
    shell.refresh_cloud(true);
    let app = app.with_state(shell);
    if let Some(ev) = show_event {
        let ev = ev.0 as usize;
        let exiting = core.exiting();
        std::thread::spawn(move || {
            let ev = HANDLE(ev as *mut _);
            while unsafe { WaitForSingleObject(ev, INFINITE) }
                == windows::Win32::Foundation::WAIT_OBJECT_0
            {
                if exiting.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                handle.open();
                scrub_builder.wake();
            }
        });
    }
    core.spawn_event_thread(ev_rx);
    autostart::repair();
    core.spawn_hotkey_thread();
    if cfg.enabled {
        let notify_tx = core.lock().ev_tx.clone();
        let rec = Recorder::start(cfg.clone(), make_notify(notify_tx));
        core.lock().rec = Some(rec);
    }
    std::thread::spawn(|| {
        prune_thumb_cache();
        clip::scrub_cache::prune_scrub_cache();
    });
    core.spawn_update_checker();

    app.run();
    if !core.exiting().load(std::sync::atomic::Ordering::Relaxed) {
        core.shutdown_core();
    }
}
