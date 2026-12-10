//! GPUI shell: the frameless 880x620 window, its 40px titlebar, the 38px clips toolbar and the
//! modal host the pages plug into.
//!
//! Window behaviour (drag, close-to-tray, single-instance handoff, tray) lives in `main.rs` and
//! the Win32 helpers at the bottom of this file; this module owns only the chrome and the view
//! state the runtime pushes into it.

use std::path::Path;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Duration;

use gpui::{
    div, prelude::*, px, rgb, rgba, size, AnyElement, App, ClickEvent, Context, Entity, FontWeight,
    IntoElement, KeyDownEvent, MouseButton, Pixels, Point, Render, Subscription, Window,
};

use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, IsIconic, IsWindow, LoadImageW, PostMessageW, SendMessageW,
    SetClassLongPtrW, SetForegroundWindow, SetWindowPos, ShowWindow, GCLP_HICON, GCLP_HICONSM,
    HTCAPTION, HWND_NOTOPMOST, HWND_TOPMOST, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_SHARED,
    SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOMOVE,
    SWP_NOSIZE, WM_CLOSE, WM_NCLBUTTONDOWN, WM_SETICON,
};

use clip::app::clips::{ClipEntry, ClipUploadStateEvent};
use clip::app::mode::Window as ClipWindow;
use clip::app::runtime::SharedApp;
use clip::app::state::{FrontendConfig, RecorderState, RecorderStatus};
use clip::app::update::{UpdateState, UpdateStatus};
use clip::log::{exe_dir, log};
use clip::ui_kit::window::find_current_process_window;

use crate::clips_view::{ClipsEvent, ClipsSync, ClipsView};
use crate::cloudflare_view::{CloudflareEvent, CloudflareView, R2Action};
use crate::modals::{
    ConfirmEvent, ConfirmModal, ConfirmSpec, RenameEvent, RenameModal,
};
use crate::player_view::{PlayerEvent, PlayerView};
use crate::settings_view::{SettingsEvent, SettingsView};
use crate::theme::{
    self, BG, BORDER, CLOSE_HOVER, CONTROL_HOVER, DANGER, FS_MD, FS_SM, LIVE, MUTED, RADIUS,
    SURFACE, TEXT, TITLEBAR_HEIGHT, TOOLBAR_HEIGHT,
};
use crate::trimmer_view::{TrimmerEvent, TrimmerView};
use crate::widgets::{
    button, format_bytes, plural, segmented_control, spawn_bg, toggle_switch, ButtonSize,
    ButtonVariant, Check,
};

pub use crate::theme::{WINDOW_HEIGHT, WINDOW_MIN_HEIGHT, WINDOW_WIDTH};

const TABS: &[(&str, &str)] = &[
    ("clips", "Clips"),
    ("settings", "Settings"),
    // The page covers Cloudflare R2 sharing; the tab keeps the shorter label.
    ("cloud", "Cloud"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Clips,
    Settings,
    Cloudflare,
}

impl Tab {
    fn index(self) -> usize {
        self as usize
    }

    fn from_index(index: usize) -> Tab {
        match index {
            1 => Tab::Settings,
            2 => Tab::Cloudflare,
            _ => Tab::Clips,
        }
    }
}

/// The one open dialog, with the subscription that keeps its events flowing.
struct Dialog {
    body: DialogBody,
    _subscription: Subscription,
}

/// Which dialog is up. A confirm always carries the action it runs, so a confirm can never be
/// accepted without one, or run an action belonging to a dialog that already closed.
enum DialogBody {
    Rename { modal: Entity<RenameModal>, path: String },
    Confirm { modal: Entity<ConfirmModal>, action: ConfirmAction },
}

/// The action a confirm dialog runs when it is accepted.
enum ConfirmAction {
    DeleteClips(Vec<String>),
    Cloud(R2Action),
    Quit,
    ReplaceOriginal,
}

/// Work a page asked for that needs a `Window`, served on the next render.
enum Pending {
    RenameClip(String),
    DeleteClips(Vec<String>),
    OpenTrimmer(ClipEntry),
    OpenPlayer(ClipEntry),
    Confirm(ConfirmSpec, ConfirmAction),
    CloseTrimmer,
    ClosePlayer,
}

/// The trimmer page, with the subscription that keeps its events flowing.
struct Trimmer {
    view: Entity<TrimmerView>,
    _subscription: Subscription,
}

/// The playback overlay, with the subscription that keeps its events flowing.
struct Player {
    view: Entity<PlayerView>,
    _subscription: Subscription,
}

/// Folder-scan pipeline: one walk at a time, and every request that arrives meanwhile collapses
/// into one follow-up walk instead of piling up a full disk walk each.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scan {
    /// The first walk waits for the first painted frame so window creation stays instant.
    Deferred,
    Idle,
    /// A walk is in flight.
    Running,
    /// The list is stale: a walk is owed once the window is up, or the one in flight ends.
    Stale,
}

/// Window-height fitting state.
struct Fit {
    /// Height applied last, so an unchanged page costs no resize.
    window: Option<f32>,
    /// Page height measured last, so a new measurement asks for another frame.
    page: Option<f32>,
    /// Another frame is already requested to wait for a first measurement.
    awaiting: bool,
}

/// Root view: titlebar, active page, clips toolbar and modal host.
pub struct ShellView {
    core: SharedApp,
    tab: Tab,
    cfg: FrontendConfig,
    state: RecorderState,
    update: UpdateStatus,
    dialog: Option<Dialog>,
    pending: Option<Pending>,
    select_mode: bool,
    selected: Vec<String>,
    clips_view: Entity<ClipsView>,
    _clips_subscription: Subscription,
    settings_view: Entity<SettingsView>,
    _settings_subscription: Subscription,
    cloudflare_view: Entity<CloudflareView>,
    _cloudflare_subscription: Subscription,
    trimmer: Option<Trimmer>,
    player: Option<Player>,
    /// Gallery cache, refreshed asynchronously on `clips-changed`.
    clips: Vec<ClipEntry>,
    scan: Scan,
    clips_scan_gen: u64,
    /// `false` while the window is hidden in the tray: no folder walks for nobody to see.
    active: bool,
    /// Monotonic versions so child views only re-sync when state actually changed.
    clips_gen: u64,
    clips_synced: u64,
    pages_gen: u64,
    pages_synced: u64,
    fit: Fit,
}

impl ShellView {
    pub fn new(core: SharedApp, state: RecorderState, cx: &mut Context<Self>) -> Self {
        let update = core.get_update_status();
        let cfg = FrontendConfig::from_config(&core.lock().cfg);
        let clips_view = cx.new(|cx| ClipsView::new(core.clone(), cx));
        let clips_subscription = cx.subscribe(&clips_view, |this, _, ev: &ClipsEvent, cx| {
            this.on_clips_event(ev, cx);
        });
        let settings_view = cx.new(|_| SettingsView::new(core.clone(), cfg.clone(), state.clone()));
        let settings_subscription =
            cx.subscribe(&settings_view, |this, _, ev: &SettingsEvent, cx| {
                this.on_settings_event(ev, cx);
            });
        let cloudflare_view = cx.new(|cx| CloudflareView::new(core.clone(), cfg.clone(), cx));
        let cloudflare_subscription =
            cx.subscribe(&cloudflare_view, |this, _, ev: &CloudflareEvent, cx| {
                this.on_cloudflare_event(ev, cx);
            });
        Self {
            core,
            tab: Tab::Clips,
            cfg,
            state,
            update,
            dialog: None,
            pending: None,
            select_mode: false,
            selected: Vec::new(),
            clips_view,
            _clips_subscription: clips_subscription,
            settings_view,
            _settings_subscription: settings_subscription,
            cloudflare_view,
            _cloudflare_subscription: cloudflare_subscription,
            trimmer: None,
            player: None,
            clips: Vec::new(),
            scan: Scan::Deferred,
            clips_scan_gen: 0,
            active: true,
            clips_gen: 1,
            clips_synced: 0,
            pages_gen: 1,
            pages_synced: 0,
            fit: Fit { window: None, page: None, awaiting: false },
        }
    }

    fn share_configured(&self) -> bool {
        !self.cfg.share_url.trim().is_empty() && self.cfg.has_share_key()
    }

    /// A check or download is in flight. Read off the status, so the two can never disagree.
    fn update_busy(&self) -> bool {
        matches!(self.update.state, UpdateState::Checking | UpdateState::Downloading)
    }

    fn dialog_open(&self) -> bool {
        self.dialog.is_some()
    }

    fn installing(&self) -> bool {
        false
    }

    fn apply_state_inner(&mut self, state: RecorderState, cx: &mut Context<Self>) {
        let saved = state.clips_count > self.state.clips_count;
        let hotkey_changed = state.hotkey_label != self.state.hotkey_label;
        self.state = state;
        self.pages_gen += 1;
        if hotkey_changed {
            // The gallery's empty state renders the hotkey from the snapshot it was synced with.
            self.clips_gen += 1;
        }
        if saved {
            self.refresh_clips_async(cx);
        }
        cx.notify();
    }

    /// Runtime state arrived; a rising clip count means the recorder just saved one.
    pub fn apply_state_and_notify(&mut self, state: RecorderState, cx: &mut Context<Self>) {
        self.apply_state_inner(state, cx);
    }

    /// The runtime re-emitted its config: every page renders from this one snapshot.
    pub fn apply_config_and_state(
        &mut self,
        cfg: FrontendConfig,
        state: RecorderState,
        cx: &mut Context<Self>,
    ) {
        let share_changed =
            (!cfg.share_url.trim().is_empty() && cfg.has_share_key()) != self.share_configured();
        let dir_changed = cfg.output_dir != self.cfg.output_dir;
        self.cfg = cfg;
        if share_changed {
            self.clips_gen += 1;
        }
        if dir_changed {
            self.refresh_clips_async(cx);
        }
        self.apply_state_inner(state, cx);
    }

    /// Switches page, aborting a hotkey capture and closing the trimmer first.
    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.pages_gen += 1;
        self.settings_view.update(cx, SettingsView::cancel_capture);
        if tab != Tab::Clips {
            self.close_trimmer(cx);
            self.close_player(cx);
        }
        cx.notify();
    }

    /// Aborts a hotkey capture; `main.rs` calls this when the window is closed to the tray.
    pub fn cancel_hotkey_capture(&mut self, cx: &mut Context<Self>) {
        self.settings_view.update(cx, SettingsView::cancel_capture);
    }

    /// Window closed to the tray: stop preview playback and free the gallery's decoded covers
    /// along with the shared decode device they were rendered with.
    pub fn suspend_for_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active = false;
        if let Some(trimmer) = &self.trimmer {
            trimmer.view.update(cx, TrimmerView::suspend);
        }
        if let Some(player) = &self.player {
            player.view.update(cx, PlayerView::suspend);
        }
        self.clips_view
            .update(cx, |view, cx| view.set_active(false, window, cx));
        self.core.release_idle_gpu();
    }

    /// Window shown again: lets the gallery decode previews for what is on screen and catches up
    /// on any folder change that arrived while hidden.
    pub fn resume_from_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active = true;
        self.clips_view
            .update(cx, |view, cx| view.set_active(true, window, cx));
        if self.scan == Scan::Stale {
            self.refresh_clips_async(cx);
        }
    }

    pub fn apply_clips_changed(&mut self, cx: &mut Context<Self>) {
        self.state = self.core.state_snapshot();
        self.pages_gen += 1;
        self.refresh_clips_async(cx);
        cx.notify();
    }

    pub fn apply_clip_upload_state(&mut self, event: ClipUploadStateEvent, cx: &mut Context<Self>) {
        // Patch the in-memory entry directly so upload transitions update the card in 0 ms
        // without blocking on a full folder scan.
        if let Some(clip) = self.clips.iter_mut().find(|c| c.path == event.path) {
            clip.uploading = event.uploading;
            if event.uploaded_url.is_some() {
                clip.uploaded_url = event.uploaded_url;
            }
            self.clips_gen += 1;
        } else {
            self.refresh_clips_async(cx);
        }
        cx.notify();
    }

    /// Re-reads the clip folder off the UI thread and drops stale selection entries.
    ///
    /// A scan already in flight is not duplicated: the request is remembered and served by one
    /// follow-up scan when it finishes, so a burst of clip events costs at most two folder walks.
    fn refresh_clips_async(&mut self, cx: &mut Context<Self>) {
        if self.scan == Scan::Running {
            self.scan = Scan::Stale;
            return;
        }
        if !self.active {
            // Hidden in the tray: remember that the list is stale and scan once on the next show.
            self.scan = Scan::Stale;
            return;
        }
        self.scan = Scan::Running;
        self.clips_scan_gen += 1;
        let gen = self.clips_scan_gen;
        let core = self.core.clone();
        spawn_bg(
            cx,
            move || (core.list_clips(), core.state_snapshot()),
            move |this, (clips, state), cx| {
                if this.clips_scan_gen == gen {
                    this.clips = clips;
                    this.selected
                        .retain(|path| this.clips.iter().any(|clip| &clip.path == path));
                    this.state = state;
                    this.clips_gen += 1;
                    this.pages_gen += 1;
                }
                // Serve whatever arrived while this scan ran with one more scan.
                let owed = this.scan == Scan::Stale;
                this.scan = Scan::Idle;
                // A deleted clip must not keep its player open on a missing file. While another
                // scan is owed the list may predate a rename, so let that scan decide instead.
                if !owed {
                    this.close_player_if_missing(cx);
                }
                if owed {
                    this.refresh_clips_async(cx);
                }
                cx.notify();
            },
        );
    }

    // ---- work a page asked for -----------------------------------------------------------

    fn on_clips_event(&mut self, event: &ClipsEvent, cx: &mut Context<Self>) {
        match event {
            ClipsEvent::Selection(paths) => {
                self.selected.clone_from(paths);
                if !self.selected.is_empty() {
                    self.select_mode = true;
                }
                self.clips_gen += 1;
            }
            ClipsEvent::Rename(path) => self.pending = Some(Pending::RenameClip(path.clone())),
            ClipsEvent::Delete(paths) => self.pending = Some(Pending::DeleteClips(paths.clone())),
            ClipsEvent::OpenTrimmer(clip) => {
                self.pending = Some(Pending::OpenTrimmer(clip.clone()));
            }
            ClipsEvent::OpenPlayer(clip) => {
                self.pending = Some(Pending::OpenPlayer(clip.clone()));
            }
        }
        cx.notify();
    }

    fn on_settings_event(&mut self, event: &SettingsEvent, cx: &mut Context<Self>) {
        match event {
            SettingsEvent::Quit => {
                self.pending = Some(Pending::Confirm(quit_confirm(), ConfirmAction::Quit));
            }
            SettingsEvent::CheckUpdates => self.check_updates(cx),
            SettingsEvent::ApplyUpdate => self.start_update(cx),
        }
        cx.notify();
    }

    fn on_cloudflare_event(&mut self, event: &CloudflareEvent, cx: &mut Context<Self>) {
        match event {
            CloudflareEvent::Confirm { spec, action } => {
                self.pending = Some(Pending::Confirm(spec.clone(), ConfirmAction::Cloud(action.clone())));
            }
            CloudflareEvent::ClipsChanged => self.apply_clips_changed(cx),
        }
        cx.notify();
    }

    /// Player requested an action that belongs to the shell: trimming swaps the overlay for the
    /// trimmer, rename and delete go through their modals.
    fn on_player_event(&mut self, event: &PlayerEvent, cx: &mut Context<Self>) {
        match event {
            PlayerEvent::Close => self.pending = Some(Pending::ClosePlayer),
            PlayerEvent::Trim(clip) => {
                let clip = clip.clone();
                self.close_player(cx);
                self.open_trimmer(&clip, cx);
            }
            PlayerEvent::Rename(path) => self.pending = Some(Pending::RenameClip(path.clone())),
            PlayerEvent::Delete(path) => {
                // Release the file before the confirmation so the delete (or recycle) can win.
                self.close_player(cx);
                self.pending = Some(Pending::DeleteClips(vec![path.clone()]));
            }
        }
        cx.notify();
    }

    fn on_trimmer_event(&mut self, event: &TrimmerEvent, cx: &mut Context<Self>) {
        match event {
            TrimmerEvent::Close => self.pending = Some(Pending::CloseTrimmer),
            TrimmerEvent::ConfirmReplace => self.pending = Some(Pending::Confirm(
                replace_confirm(),
                ConfirmAction::ReplaceOriginal,
            )),
        }
        cx.notify();
    }

    /// Serves the work pages queued, now that a `Window` is at hand.
    fn flush_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.pending.take() {
            Some(Pending::RenameClip(path)) => {
                if let Some(clip) = self.clips.iter().find(|clip| clip.path == path) {
                    let clip = clip.clone();
                    self.open_rename_modal(&clip, window, cx);
                }
            }
            Some(Pending::DeleteClips(paths)) => {
                self.selected = paths;
                self.clips_gen += 1;
                self.confirm_delete_selected(window, cx);
            }
            Some(Pending::OpenTrimmer(clip)) => self.open_trimmer(&clip, cx),
            Some(Pending::OpenPlayer(clip)) => self.open_player(&clip, cx),
            Some(Pending::Confirm(spec, action)) => self.open_confirm_modal(spec, action, window, cx),
            Some(Pending::CloseTrimmer) => self.close_trimmer(cx),
            Some(Pending::ClosePlayer) => self.close_player(cx),
            None => {}
        }
    }

    // ---- trimmer -------------------------------------------------------------------------

    fn open_trimmer(&mut self, clip: &ClipEntry, cx: &mut Context<Self>) {
        self.close_trimmer(cx);
        let view = cx.new(|cx| TrimmerView::new(self.core.clone(), clip.clone(), cx));
        let subscription = cx.subscribe(&view, |this, _, event: &TrimmerEvent, cx| {
            this.on_trimmer_event(event, cx);
        });
        self.trimmer = Some(Trimmer { view, _subscription: subscription });
        cx.notify();
    }

    /// Drops the trimmer, stopping its player thread and freeing the preview/atlas bitmaps.
    fn close_trimmer(&mut self, cx: &mut Context<Self>) {
        let Some(trimmer) = self.trimmer.take() else {
            return;
        };
        let images = trimmer.view.update(cx, |view, _| view.shutdown());
        for image in images {
            cx.drop_image(image, None);
        }
        self.refresh_clips_async(cx);
        cx.notify();
    }

    // ---- playback overlay ----------------------------------------------------------------

    fn open_player(&mut self, clip: &ClipEntry, cx: &mut Context<Self>) {
        self.close_player(cx);
        let core = self.core.clone();
        let clip = clip.clone();
        let share_configured = self.share_configured();
        let view = cx.new(|cx| PlayerView::new(core, clip, share_configured, cx));
        let subscription = cx.subscribe(&view, |this, _, event: &PlayerEvent, cx| {
            this.on_player_event(event, cx);
        });
        self.player = Some(Player { view, _subscription: subscription });
        cx.notify();
    }

    /// Drops the playback overlay, stopping its player thread and freeing the displayed frame.
    fn close_player(&mut self, cx: &mut Context<Self>) {
        let Some(player) = self.player.take() else {
            return;
        };
        let images = player.view.update(cx, |view, _| view.shutdown());
        for image in images {
            cx.drop_image(image, None);
        }
        cx.notify();
    }

    /// The player's clip left the folder (deleted, moved or renamed elsewhere): close it.
    fn close_player_if_missing(&mut self, cx: &mut Context<Self>) {
        let missing = self.player.as_ref().is_some_and(|player| {
            let view = player.view.read(cx);
            view.has_file() && !self.clips.iter().any(|clip| clip.path == view.clip_path())
        });
        if missing {
            self.close_player(cx);
        }
    }

    // ---- snapshots into child views ------------------------------------------------------

    /// Hands the gallery the snapshot it renders from, only when state actually changed.
    fn sync_clips_view(&mut self, cx: &mut Context<Self>) {
        if self.clips_synced == self.clips_gen {
            return;
        }
        self.clips_synced = self.clips_gen;
        let share_configured = self.share_configured();
        let (clips, selected, select_mode) = (&self.clips, &self.selected, self.select_mode);
        let hotkey_label = &self.state.hotkey_label;
        self.clips_view.update(cx, |view, _| {
            view.sync(ClipsSync { clips, selected, select_mode, share_configured, hotkey_label });
        });
        // An upload started elsewhere moves the open player's button too, not just the card's.
        if let Some(player) = self.player.as_ref() {
            let path = player.view.read(cx).clip_path().to_string();
            if let Some(clip) = self.clips.iter().find(|clip| clip.path == path) {
                player
                    .view
                    .update(cx, |view, cx| view.sync_share(clip, share_configured, cx));
            }
        }
    }

    /// Pushes the shell's snapshot into non-gallery pages only when state actually changed.
    fn sync_pages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pages_synced == self.pages_gen {
            return;
        }
        self.pages_synced = self.pages_gen;
        let (cfg, state, update) = (&self.cfg, &self.state, &self.update);
        self.settings_view.update(cx, |view, _| view.sync(cfg, state, update));
        self.cloudflare_view.update(cx, |view, cx| view.sync(cfg, window, cx));
    }

    // ---- keyboard ------------------------------------------------------------------------

    fn clear_selection(&mut self) {
        self.selected.clear();
        self.select_mode = false;
        self.clips_gen += 1;
    }

    fn select_all(&mut self) {
        self.selected = self.clips.iter().map(|clip| clip.path.clone()).collect();
        self.clips_gen += 1;
    }

    fn on_clips_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab != Tab::Clips || self.dialog_open() {
            return;
        }
        let keystroke = &event.keystroke;
        let command = keystroke.modifiers.control || keystroke.modifiers.platform;
        match keystroke.key.as_str() {
            "escape" if self.select_mode || !self.selected.is_empty() => {
                self.clear_selection();
                cx.stop_propagation();
            }
            "delete" if !self.selected.is_empty() => {
                self.confirm_delete_selected(window, cx);
                cx.stop_propagation();
            }
            "f2" if self.selected.len() == 1 => {
                let path = &self.selected[0];
                if let Some(clip) = self.clips.iter().find(|c| &c.path == path) {
                    let clip = clip.clone();
                    self.open_rename_modal(&clip, window, cx);
                    cx.stop_propagation();
                }
            }
            "a" if command && !self.clips.is_empty() => {
                self.select_all();
                self.select_mode = true;
                cx.stop_propagation();
            }
            _ => {}
        }
        cx.notify();
    }

    fn on_trimmer_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        if self.dialog_open() {
            return false;
        }
        let Some(trimmer) = &self.trimmer else {
            return false;
        };
        trimmer.view.update(cx, |view, cx| view.on_key(event, cx))
    }

    fn on_player_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        if self.dialog_open() {
            return false;
        }
        let Some(player) = &self.player else {
            return false;
        };
        player.view.update(cx, |view, cx| view.on_key(event, cx))
    }

    pub fn apply_update_status(&mut self, status: UpdateStatus, cx: &mut Context<Self>) {
        self.update = status;
        self.pages_gen += 1;
        cx.notify();
    }

    // ---- modal host ----------------------------------------------------------------------

    fn close_dialog(&mut self, cx: &mut Context<Self>) {
        self.dialog = None;
        cx.notify();
    }

    fn mount_dialog(&mut self, body: DialogBody, sub: Subscription, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog = Some(Dialog { body, _subscription: sub });
        self.focus_dialog(window, cx);
        cx.notify();
    }

    pub fn open_rename_modal(&mut self, clip: &ClipEntry, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_open() {
            return;
        }
        // The player keeps the clip file open; release it so the rename on disk can succeed.
        if let Some(player) = &self.player {
            player.view.update(cx, |view, _| view.release_file());
        }
        let core = self.core.clone();
        let clip = clip.clone();
        let modal = cx.new(|cx| RenameModal::new(&core, &clip, cx));
        let sub = cx.subscribe(&modal, |this, _, ev: &RenameEvent, cx| {
            this.on_rename_event(ev, cx);
        });
        self.mount_dialog(
            DialogBody::Rename { modal, path: clip.path.clone() },
            sub,
            window,
            cx,
        );
    }

    fn open_confirm_modal(
        &mut self,
        spec: ConfirmSpec,
        action: ConfirmAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog_open() {
            return;
        }
        let modal = cx.new(|cx| ConfirmModal::new(spec, cx));
        let sub = cx.subscribe(&modal, |this, _, ev: &ConfirmEvent, cx| {
            this.on_confirm_event(ev, cx);
        });
        self.mount_dialog(DialogBody::Confirm { modal, action }, sub, window, cx);
    }

    /// Launches a newly installed or updated copy and lets it take over this instance.
    fn handoff_to(&mut self, exe: &Path, dir: &Path, flag: &str, err_prefix: &str) {
        match std::process::Command::new(exe)
            .arg(flag)
            .current_dir(dir)
            .spawn()
        {
            Ok(_) => {
                self.core.release_instance_mutex();
                let core = self.core.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    core.shutdown_core();
                });
            }
            Err(e) => log(&format!("{err_prefix}: {e}")),
        }
    }

    fn on_rename_event(&mut self, event: &RenameEvent, cx: &mut Context<Self>) {
        match event {
            RenameEvent::Cancelled => {
                if let Some(player) = &self.player {
                    player.view.update(cx, |view, cx| view.resume(cx));
                }
                self.close_dialog(cx);
            }
            RenameEvent::Saved(entry) => {
                // A player showing this clip follows the rename to the new path instead of
                // closing when the folder scan no longer finds the old one.
                let renamed = match self.dialog.as_ref().map(|d| &d.body) {
                    Some(DialogBody::Rename { path, .. }) => Some(path.clone()),
                    _ => None,
                };
                if let Some(old_path) = renamed {
                    if let Some(player) = self.player.as_ref() {
                        if player.view.read(cx).clip_path() == old_path {
                            let images = player
                                .view
                                .update(cx, |view, cx| view.set_clip((**entry).clone(), cx));
                            for image in images {
                                cx.drop_image(image, None);
                            }
                            player.view.update(cx, |view, cx| view.resume(cx));
                        }
                    }
                }
                self.close_dialog(cx);
                self.refresh_clips_async(cx);
            }
        }
    }

    fn on_confirm_event(&mut self, event: &ConfirmEvent, cx: &mut Context<Self>) {
        let ConfirmEvent::Confirmed { checked } = *event else {
            self.close_dialog(cx);
            return;
        };
        let Some(Dialog { body: DialogBody::Confirm { action, .. }, .. }) = self.dialog.take() else {
            return;
        };
        match action {
            ConfirmAction::Quit => {
                self.core.begin_exit();
                self.core.shutdown_core();
            }
            ConfirmAction::Cloud(r2) => {
                self.cloudflare_view.update(cx, |view, cx| view.run_action(r2, checked, cx));
                cx.notify();
            }
            ConfirmAction::ReplaceOriginal => {
                if let Some(trimmer) = &self.trimmer {
                    trimmer.view.update(cx, |view, cx| view.start_export(true, cx));
                }
                cx.notify();
            }
            ConfirmAction::DeleteClips(paths) => {
                self.clear_selection();
                cx.notify();
                let core = self.core.clone();
                spawn_bg(cx, move || core.delete_clips(paths), |this, result, cx| {
                    this.refresh_clips_async(cx);
                    if !result.failed.is_empty() {
                        log(&format!("Couldn't delete {} clip(s)", result.failed.len()));
                    }
                });
            }
        }
    }

    fn focus_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &self.dialog else {
            return;
        };
        let handle = match &dialog.body {
            DialogBody::Rename { modal, .. } => {
                modal.read(cx).field().read(cx).focus_handle().clone()
            }
            DialogBody::Confirm { modal, .. } => modal.read(cx).focus_handle().clone(),
        };
        window.focus(&handle);
    }

    fn dialog_element(&self) -> Option<AnyElement> {
        match &self.dialog.as_ref()?.body {
            DialogBody::Rename { modal, .. } => Some(modal.clone().into_any_element()),
            DialogBody::Confirm { modal, .. } => Some(modal.clone().into_any_element()),
        }
    }

    // ---- recorder state ------------------------------------------------------------------

    fn status(&self) -> (u32, &'static str) {
        let state = &self.state;
        if !state.status.is_running() {
            (MUTED, "Recorder closed")
        } else if state.error.is_some() {
            (DANGER, "Error")
        } else if state.status == RecorderStatus::WaitingForGame {
            (LIVE, "Waiting for game")
        } else if state.status.is_enabled() {
            (LIVE, "Recording")
        } else {
            (MUTED, "Paused")
        }
    }

    // ---- titlebar ------------------------------------------------------------------------

    fn titlebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let tabs = segmented_control(
            "titlebar-tabs",
            TABS,
            self.tab.index(),
            cx.processor(|this, index: usize, _, cx| {
                this.set_tab(Tab::from_index(index), cx);
            }),
        );

        let actions = div()
            .flex()
            .items_center()
            .gap_2()
            .children(self.update_pill(cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    // Controls sit on the drag strip: their clicks must not start a window move.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(window_button("win-min", "–", false, |window, _| {
                        window.minimize_window();
                    }))
                    .child(window_button("win-close", "×", true, |_, _| request_close())),
            );

        div()
            .id("titlebar")
            .flex()
            .items_center()
            .justify_between()
            .flex_shrink_0()
            .h(px(TITLEBAR_HEIGHT))
            .pl_3()
            .pr_2()
            .bg(rgb(SURFACE))
            .border_b_1()
            .border_color(rgba(BORDER))
            .on_mouse_down(MouseButton::Left, |event, window, _| {
                begin_window_drag(event.position, window.scale_factor());
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(tabs),
            )
            .child(actions)
            .into_any_element()
    }

    fn update_pill(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.core.setup_pending() {
            return None;
        }
        let (label, enabled) = match &self.update.state {
            UpdateState::Available { .. } => ("Update available", true),
            UpdateState::Downloading => ("Downloading…", false),
            UpdateState::Ready { .. } => ("Restarting…", false),
            _ => return None,
        };
        Some(
            div()
                .flex()
                .items_center()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(button(
                    "btn-titlebar-update",
                    label,
                    ButtonVariant::Primary,
                    ButtonSize::Xs,
                    !enabled || self.update_busy(),
                    cx.listener(|this, _: &ClickEvent, _, cx| this.start_update(cx)),
                ))
                .into_any_element(),
        )
    }

    // ---- updates -------------------------------------------------------------------------

    fn check_updates(&mut self, cx: &mut Context<Self>) {
        if self.update_busy() || self.core.setup_pending() {
            return;
        }
        self.update.state = UpdateState::Checking;
        self.pages_gen += 1;
        cx.notify();

        let core = self.core.clone();
        spawn_bg(cx, move || core.check_for_updates(), |this, result, cx| {
            this.finish_update_task(result, false, cx);
        });
    }

    fn start_update(&mut self, cx: &mut Context<Self>) {
        if self.update_busy() || !matches!(self.update.state, UpdateState::Available { .. }) {
            return;
        }
        self.update.state = UpdateState::Downloading;
        self.pages_gen += 1;
        cx.notify();

        let core = self.core.clone();
        spawn_bg(
            cx,
            move || {
                let exe = std::env::current_exe()
                    .map_err(|e| format!("Could not locate clip.exe: {e}"))?;
                core.apply_update_blocking(&exe)
            },
            |this, result, cx| this.finish_update_task(result, true, cx),
        );
    }

    fn finish_update_task(
        &mut self,
        result: Result<UpdateStatus, String>,
        relaunch: bool,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(status) => {
                self.update = status;
                if relaunch {
                    self.relaunch_into_update();
                }
            }
            Err(e) => self.update.state = UpdateState::Failed { message: e },
        }
        self.pages_gen += 1;
        cx.notify();
    }

    /// Starts the freshly installed copy and lets it take over this instance.
    fn relaunch_into_update(&mut self) {
        match std::env::current_exe() {
            Ok(exe) => self.handoff_to(
                &exe,
                &exe_dir(),
                "--updated",
                "clip was updated, but restarting it failed",
            ),
            Err(e) => log(&format!("clip updated; restart it to finish: {e}")),
        }
    }

    // ---- clips toolbar -------------------------------------------------------------------

    fn clips_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let (dot, status) = if self.installing() {
            (MUTED, "Setup required")
        } else {
            self.status()
        };
        div()
            .id("clips-toolbar")
            .flex()
            .items_center()
            .justify_between()
            .flex_shrink_0()
            .h(px(TOOLBAR_HEIGHT))
            .px_3()
            .gap_2()
            .bg(rgb(BG))
            .border_b_1()
            .border_color(rgba(BORDER))
            .child(self.toolbar_status(dot, status))
            .child(self.toolbar_actions(cx))
            .into_any_element()
    }

    /// Recorder state on the left: the status dot plus pause/resume or "Start recorder".
    fn toolbar_status(&self, dot: u32, status: &'static str) -> AnyElement {
        let mut bar = div()
            .flex()
            .items_center()
            .gap_2()
            .h_full()
            .child(div().size(px(7.0)).rounded_full().bg(rgb(dot)).flex_shrink_0())
            .child(
                div()
                    .text_size(px(FS_SM))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(TEXT))
                    .child(status),
            );
        if self.installing() {
            return bar.into_any_element();
        }
        let core = self.core.clone();
        if self.state.status.is_running() {
            let enabled = self.state.status.is_enabled();
            bar = bar.child(toggle_switch(
                "chk-status-enabled",
                Check::enabled(enabled),
                true,
                move |on, window, _| {
                    if on != enabled {
                        let _ = core.pause_resume();
                        window.refresh();
                    }
                },
            ));
        } else {
            bar = bar.child(button(
                "btn-start-recorder",
                "Start recorder",
                ButtonVariant::Primary,
                ButtonSize::Toolbar,
                false,
                move |_, _, _| {
                    let _ = core.start_recorder();
                },
            ));
        }
        bar.into_any_element()
    }

    /// Clip count on the right, plus the selection actions when selecting.
    fn toolbar_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut bar = div().flex().items_center().gap_2().h_full().child(
            div()
                .text_size(px(FS_SM))
                .text_color(rgb(MUTED))
                .child(plural(self.state.clips_count as u64, "clip", "clips")),
        );
        if self.select_mode {
            let selected = self.selected.len();
            let all_selected = !self.clips.is_empty() && selected == self.clips.len();
            bar = bar
                .child(button(
                    "btn-clips-select-all",
                    if all_selected { "Deselect all" } else { "Select all" },
                    ButtonVariant::Secondary,
                    ButtonSize::Toolbar,
                    self.clips.is_empty(),
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        // "Deselect all" keeps selection mode on: the toolbar buttons stay put.
                        if all_selected {
                            this.selected.clear();
                            this.clips_gen += 1;
                        } else {
                            this.select_all();
                        }
                        cx.notify();
                    }),
                ))
                .child(button(
                    "btn-clips-delete-bulk",
                    if selected == 0 {
                        "Delete".to_string()
                    } else {
                        format!("Delete ({selected})")
                    },
                    ButtonVariant::DangerSolid,
                    ButtonSize::Toolbar,
                    selected == 0,
                    cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.confirm_delete_selected(window, cx);
                    }),
                ))
                .child(button(
                    "btn-clips-cancel-select",
                    "Cancel",
                    ButtonVariant::Secondary,
                    ButtonSize::Toolbar,
                    false,
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.clear_selection();
                        cx.notify();
                    }),
                ));
            return bar.into_any_element();
        }
        let core = self.core.clone();
        bar.child(button(
            "btn-clips-select",
            "Select clips",
            ButtonVariant::Secondary,
            ButtonSize::Toolbar,
            self.clips.is_empty(),
            cx.listener(|this, _: &ClickEvent, _, cx| {
                this.select_mode = true;
                this.selected.clear();
                this.clips_gen += 1;
                cx.notify();
            }),
        ))
        .child(button(
            "btn-clips-open-folder",
            "Open folder",
            ButtonVariant::Secondary,
            ButtonSize::Toolbar,
            false,
            move |_, _, _| core.open_folder(),
        ))
        .into_any_element()
    }

    // ---- delete confirmation -------------------------------------------------------------

    fn confirm_delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            return;
        }
        let paths = self.selected.clone();
        let spec = self.delete_confirm_spec(&paths);
        self.open_confirm_modal(spec, ConfirmAction::DeleteClips(paths), window, cx);
    }

    /// Copy for the delete confirmation: one clip shows its name and size, several show a total.
    fn delete_confirm_spec(&self, paths: &[String]) -> ConfirmSpec {
        let count = paths.len();
        if count == 1 {
            let mut spec = ConfirmSpec::new("Delete this clip?", "Delete").body(
                "It goes to the Windows Recycle Bin. If you change your mind, you can restore it from there.",
            );
            if let Some(clip) = self.clips.iter().find(|clip| clip.path == paths[0]) {
                spec = spec.subtitle(format!(
                    "{} · {}",
                    clip.display_name,
                    format_bytes(clip.size_bytes)
                ));
            }
            return spec;
        }
        let total: u64 = self
            .clips
            .iter()
            .filter(|clip| paths.contains(&clip.path))
            .map(|clip| clip.size_bytes)
            .sum();
        ConfirmSpec::new(format!("Delete {count} clips?"), "Delete")
            .subtitle(format!("{count} clips · {} total", format_bytes(total)))
            .body("They go to the Windows Recycle Bin. If you change your mind, you can restore them from there.")
    }

    // ---- page bodies ---------------------------------------------------------------------

    fn body(&self) -> AnyElement {
        let page: AnyElement = if let Some(trimmer) = &self.trimmer {
            trimmer.view.clone().into_any_element()
        } else {
            match self.tab {
                Tab::Clips => self.clips_view.clone().into_any_element(),
                Tab::Settings => self.settings_view.clone().into_any_element(),
                Tab::Cloudflare => self.cloudflare_view.clone().into_any_element(),
            }
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(page)
            .into_any_element()
    }

    /// Height of the page that is up, and the toolbar above it.
    fn page_height(&self, cx: &mut Context<Self>) -> (f32, f32) {
        if self.trimmer.is_some() {
            return (WINDOW_HEIGHT, 0.0);
        }
        match self.tab {
            Tab::Clips => (self.clips_view.read(cx).page_height(), TOOLBAR_HEIGHT),
            Tab::Settings => (self.settings_view.read(cx).content_height(), 0.0),
            Tab::Cloudflare => (self.cloudflare_view.read(cx).content_height(), 0.0),
        }
    }

    /// Fits the window height to the page that is up.
    fn fit_window_height(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_open() {
            return;
        }
        let target = if self.trimmer.is_some() {
            WINDOW_HEIGHT
        } else {
            let (page, toolbar) = self.page_height(cx);
            if page <= 0.0 {
                if !self.fit.awaiting {
                    self.fit.awaiting = true;
                    window.request_animation_frame();
                }
                return;
            }
            self.fit.awaiting = false;
            if self.fit.page.is_none_or(|last| (last - page).abs() > 0.5) {
                window.request_animation_frame();
            }
            self.fit.page = Some(page);
            TITLEBAR_HEIGHT + toolbar + page
        };
        let target = target.clamp(WINDOW_MIN_HEIGHT, max_window_height(window, cx));
        if self.fit.window.is_some_and(|last| (last - target).abs() < 0.5) {
            return;
        }
        self.fit.window = Some(target);
        if (target - f32::from(window.bounds().size.height)).abs() >= 0.5 {
            window.resize(size(px(WINDOW_WIDTH), px(target)));
        }
    }
}

/// The confirm dialog behind "Quit clip".
fn quit_confirm() -> ConfirmSpec {
    ConfirmSpec::new("Quit clip?", "Exit")
        .subtitle("Recording stops and everything closes.")
        .body("Recording stops and this window closes. Anything you haven't saved as a clip yet is lost.")
        .body("If you only want to close the window, use the X: clip keeps recording in the background.")
}

/// The confirm dialog behind the trimmer's "Replace original".
fn replace_confirm() -> ConfirmSpec {
    ConfirmSpec::new("Replace the original clip?", "Replace")
        .body("The trimmed version overwrites the clip file in place. This can't be undone.")
        .body("Use \"Save copy\" instead to keep both versions.")
}

fn window_button(
    id: &'static str,
    glyph: &'static str,
    danger: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .size(px(28.0))
        .rounded(px(RADIUS))
        .text_size(px(FS_MD))
        .cursor_pointer()
        .text_color(rgb(MUTED))
        .hover(move |style| {
            if danger {
                style.bg(rgb(CLOSE_HOVER)).text_color(rgb(crate::theme::ON_DANGER))
            } else {
                style.bg(rgb(CONTROL_HOVER)).text_color(rgb(TEXT))
            }
        })
        .child(glyph)
        .on_click(move |_, window, cx| on_click(window, cx))
}

impl Render for ShellView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Walk the clip folder only after this frame is on screen: the gallery starts empty
        // either way, and the scan must not compete with window creation.
        if self.scan == Scan::Deferred {
            self.scan = Scan::Idle;
            cx.on_next_frame(window, |this, _, cx| this.refresh_clips_async(cx));
        }
        self.flush_pending(window, cx);
        self.sync_clips_view(cx);
        self.sync_pages(window, cx);
        self.fit_window_height(window, cx);
        div()
            .flex()
            .flex_col()
            .relative()
            .size_full()
            .bg(rgb(BG))
            .font_family(theme::font_family())
            .text_color(rgb(TEXT))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.player.is_some() {
                    if this.on_player_key(event, cx) {
                        cx.stop_propagation();
                    }
                    return;
                }
                if this.trimmer.is_some() {
                    if this.on_trimmer_key(event, cx) {
                        cx.stop_propagation();
                    }
                    return;
                }
                this.on_clips_key(event, window, cx);
            }))
            .child(self.titlebar(cx))
            .when(self.tab == Tab::Clips && self.trimmer.is_none(), |el| {
                el.child(self.clips_toolbar(cx))
            })
            .child(self.body())
            .children(self.player.as_ref().map(|player| {
                div()
                    .absolute()
                    .inset_0()
                    .child(player.view.clone())
                    .into_any_element()
            }))
            .children(self.dialog_element())
    }
}

/// Tallest window a fitted page may ask for: the display the window sits on less a taskbar margin.
fn max_window_height(window: &Window, app: &App) -> f32 {
    const TASKBAR_MARGIN: f32 = 80.0;
    let displays = app.displays();
    let center = window.bounds().center();
    displays
        .iter()
        .find(|display| display.bounds().contains(&center))
        .or_else(|| displays.first())
        .map_or(f32::INFINITY, |display| {
            f32::from(display.bounds().size.height) - TASKBAR_MARGIN
        })
        .max(WINDOW_MIN_HEIGHT)
}

/// The shell's one window, recorded when gpui creates it so hide/show/drag/icon Win32 calls
/// act on the exact HWND rather than relying on a title lookup that can miss.
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

pub fn record_main_window() -> Option<HWND> {
    // This process's own window only: a separate `clip.exe` may own a window with the same
    // title, and latching onto it would hide/show/close the wrong app.
    let hwnd = find_current_process_window(ClipWindow::Settings.title());
    MAIN_HWND.store(hwnd.map_or(0, |h| h.0 as isize), Ordering::Relaxed);
    hwnd
}

fn main_window() -> Option<HWND> {
    let raw = MAIN_HWND.load(Ordering::Relaxed);
    if raw != 0 {
        let hwnd = HWND(raw as *mut std::ffi::c_void);
        if unsafe { IsWindow(hwnd) }.as_bool() {
            return Some(hwnd);
        }
    }
    // Stored handle is 0 or stale: re-find this process's own window, never another instance's.
    find_current_process_window(ClipWindow::Settings.title())
}

pub fn main_window_alive() -> bool {
    main_window().is_some()
}

pub fn hide_main_window() {
    let Some(hwnd) = main_window() else { return };
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

pub fn show_main_window() {
    let Some(hwnd) = main_window() else { return };
    unsafe {
        // Hidden after close-to-tray, and possibly minimized: show first, then restore.
        let _ = ShowWindow(hwnd, SW_SHOW);
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        // Windows denies foreground activation to background processes, so a tray click or a
        // second-instance wake can leave the window behind whatever has focus. The standard
        // fallback is a brief topmost round-trip, which moves it to the front without resizing
        // or moving it.
        if !SetForegroundWindow(hwnd).as_bool() {
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            let _ = SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn request_close() {
    let Some(hwnd) = main_window() else { return };
    unsafe {
        let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// Points both `WM_SETICON` slots and the class icons at the embedded `32512` resource.
pub fn apply_window_icons() {
    let Some(hwnd) = main_window() else { return };
    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else {
        return;
    };
    let instance = HINSTANCE(module.0);
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let metric = |id| {
        if dpi != 0 {
            unsafe { GetSystemMetricsForDpi(id, dpi) }
        } else {
            unsafe { GetSystemMetrics(id) }
        }
    };
    let slots = [
        (
            load_shared_app_icon(instance, metric(SM_CXICON), metric(SM_CYICON)),
            ICON_BIG as usize,
            GCLP_HICON,
        ),
        (
            load_shared_app_icon(instance, metric(SM_CXSMICON), metric(SM_CYSMICON)),
            ICON_SMALL as usize,
            GCLP_HICONSM,
        ),
    ];
    for (icon, wm_slot, class_slot) in slots {
        if icon.is_invalid() {
            continue;
        }
        unsafe {
            let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(wm_slot), LPARAM(icon.0 as isize));
            SetClassLongPtrW(hwnd, class_slot, icon.0 as isize);
        }
    }
}

fn load_shared_app_icon(instance: HINSTANCE, cx: i32, cy: i32) -> HANDLE {
    if cx <= 0 || cy <= 0 {
        return HANDLE::default();
    }
    unsafe {
        LoadImageW(
            instance,
            windows::core::PCWSTR(32512 as *const u16),
            IMAGE_ICON,
            cx,
            cy,
            LR_SHARED,
        )
    }
    .unwrap_or_default()
}

/// Frameless windows have no caption to grab, so hand the drag to Windows' own move loop.
fn begin_window_drag(pointer: Point<Pixels>, scale_factor: f32) {
    let Some(hwnd) = main_window() else { return };
    let (x, y) = device_point(pointer, scale_factor);
    unsafe {
        let _ = ReleaseCapture();
        SendMessageW(
            hwnd,
            WM_NCLBUTTONDOWN,
            WPARAM(HTCAPTION as usize),
            lparam_point(x, y),
        );
    }
}

/// The grab point `WM_NCLBUTTONDOWN` takes, in client *device* pixels.
fn device_point(pointer: Point<Pixels>, scale_factor: f32) -> (i32, i32) {
    (
        (f32::from(pointer.x) * scale_factor).round() as i32,
        (f32::from(pointer.y) * scale_factor).round() as i32,
    )
}

/// `MAKELPARAM` for a client point: two 16-bit halves preserving negative coordinates.
fn lparam_point(x: i32, y: i32) -> LPARAM {
    let packed = (i32::from(y as u16) << 16) | i32::from(x as u16);
    LPARAM(packed as isize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::point;

    #[test]
    fn caption_anchor_packs_client_coordinates() {
        assert_eq!(lparam_point(0, 0).0, 0);
        assert_eq!(lparam_point(10, 20).0, 0x000a | (0x0014 << 16));
        let packed = lparam_point(-5, -7).0 as u32;
        assert_eq!((packed & 0xffff) as i16, -5);
        assert_eq!((packed >> 16) as i16, -7);
        assert_eq!((lparam_point(300, 0).0 as u32 & 0xffff) as u16, 300);
    }

    #[test]
    fn caption_anchor_is_the_pointer_in_client_pixels() {
        assert_eq!(device_point(point(px(120.0), px(20.0)), 1.0), (120, 20));
        assert_eq!(device_point(point(px(120.0), px(20.0)), 1.5), (180, 30));
        assert_ne!(device_point(point(px(120.0), px(20.0)), 1.0), (0, 0));
    }
}
