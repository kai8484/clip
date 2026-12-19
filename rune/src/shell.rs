use crate::{
    clips_view::{fmt_size, ClipsView},
    icons::Icon,
    modals::{ConfirmAction, Dialog},
    theme::*,
    widgets::{self, sized_button, Button::*, ButtonSize::*},
};
use clip::app::{
    runtime::SharedApp,
    state::{FrontendConfig, RecorderState, RecorderStatus},
    update::{UpdateState, UpdateStatus},
};
use rune::{col, el, row, text, AppHandle, Color as C, Cx, El, Key, KeyEvent, Tx};

#[derive(Default)]
pub struct ShellView {
    pub tray: Option<rune::Tray>,
    pub state: Option<RecorderState>,
    pub config: Option<FrontendConfig>,
    pub update: Option<UpdateStatus>,
    pub core: Option<SharedApp>,
    pub handle: Option<AppHandle<Self>>,
    pub clips: ClipsView,
    pub dialog: Option<Dialog>,
    pub error: Option<String>,
    pub player: Option<crate::player_view::PlayerView>,
    pub trimmer: Option<crate::trimmer_view::TrimmerView>,
    pub settings: crate::settings_view::SettingsView,
    pub cloud: crate::cloudflare_view::CloudflareView,
    tab: usize,
    pub(crate) max_height: std::cell::OnceCell<f32>,
    page_height: f32,
    fitted_height: Option<f32>,
    revision: u64,
}
pub fn label(s: impl Into<String>) -> El {
    text(s.into()).font(style(FS_SM)).color(C::srgb(TEXT))
}
pub fn button(title: &str, kind: widgets::Button, f: impl Fn(&mut ShellView) + 'static) -> El {
    widgets::button(title, kind, f)
}
impl ShellView {
    // Tooling uses the spec factory directly, without the desktop runtime.
    pub fn headless() -> Self {
        let cfg = clip::config::Config::default();
        let clips = ClipsView::headless(&cfg.output_dir);
        Self {
            config: Some(FrontendConfig::from_config(&cfg)),
            state: Some(RecorderState {
                status: RecorderStatus::Closed,
                seconds: cfg.seconds,
                clips_count: clips.items.len(),
                hotkey_label: clip::app::keys::hotkey_name(cfg.hotkey_vk, cfg.hotkey_mods),
                game: None,
                error: None,
                encoder: None,
                autostart: false,
                app_dir: clip::log::app_dir().display().to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
            }),
            clips,
            ..Self::default()
        }
    }

    pub fn new(
        core: SharedApp,
        handle: AppHandle<Self>,
        state: RecorderState,
        tray: Option<rune::Tray>,
    ) -> Self {
        let config = FrontendConfig::from_config(&core.lock().cfg);
        Self {
            config: Some(config),
            update: Some(core.get_update_status()),
            core: Some(core),
            handle: Some(handle),
            state: Some(state),
            tray,
            ..Self::default()
        }
    }
    pub fn accept_state(&mut self, state: RecorderState) {
        if self
            .state
            .as_ref()
            .is_some_and(|old| old.clips_count != state.clips_count)
        {
            self.refresh()
        }
        self.state = Some(state)
    }
    pub fn background<T: Send + 'static>(
        &self,
        work: impl FnOnce(SharedApp) -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T) + Send + 'static,
    ) {
        if let (Some(core), Some(handle)) = (self.core.clone(), self.handle.clone()) {
            std::thread::spawn(move || {
                let result = work(core);
                handle.update(move |s, _| done(s, result))
            });
        }
    }
    pub fn refresh(&mut self) {
        self.revision += 1;
        let revision = self.revision;
        self.background(
            |c| c.list_clips(),
            move |s, list| {
                if revision == s.revision {
                    s.clips.replace(list);
                    if s.player.is_none() && std::env::args().any(|a| a == "--benchmark-playback") {
                        if let Some(clip) = s.clips.items.first().cloned() {
                            s.open_player(clip);
                        }
                    }
                    if let Some(current) = &mut s.state {
                        current.clips_count = s.clips.items.len();
                    }
                    if s.player
                        .as_ref()
                        .is_some_and(|p| !s.clips.items.iter().any(|c| c.path == p.clip.path))
                    {
                        s.player = None
                    }
                }
            },
        )
    }
    /// Reserve the job before spawning, including time spent waiting for player shutdown.
    pub fn clip_job<T: Send + 'static>(
        &self,
        work: impl FnOnce(SharedApp) -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T) + Send + 'static,
    ) {
        let Some(job) = self.core.as_ref().and_then(|c| c.lock().updates.activity.start_job()) else {
            return;
        };
        self.background(move |core| {
            let _job = job;
            work(core)
        }, done)
    }
    fn titlebar(&self) -> El {
        let mut bar = row()
            .w_full()
            .h(TITLEBAR_HEIGHT)
            .border_sides([0., 0., 1., 0.], rgba(BORDER))
            .fill(C::srgb(SURFACE))
            .center_y()
            .px(8.)
            .gap(6.)
            .window_drag()
            .child(widgets::segmented_control(
                &["Clips", "Settings", "Cloud"],
                self.tab,
                |s: &mut Self, i| {
                    if s.tab == i || s.trimmer.as_ref().is_some_and(|t| t.busy()) {
                        return;
                    }
                    s.cancel_capture();
                    s.tab = i;
                    s.max_height.take();
                    s.page_height = 0.;
                    if i == 1 {
                        s.load_mics()
                    } else if i == 2 {
                        s.open_cloud()
                    }
                    s.close_media();
                    s.clips.clear()
                },
            ))
            .child(el().grow(1.));
        if !self.setup() {
            if let Some(status) = &self.update {
                let update = match status.state {
                    UpdateState::Available { .. } => Some("Updating…"),
                    UpdateState::Checking => Some("Checking…"),
                    UpdateState::Downloading => Some("Downloading…"),
                    UpdateState::Ready { .. } => Some("Restarting…"),
                    _ => None,
                };
                if let Some(title) = update {
                    bar = bar.child(label(title))
                }
            }
        }
        bar.child(
            el().size(28., 28.)
                .radius(RADIUS)
                .center()
                .cursor(rune::Cursor::Pointer)
                .hover_group()
                .hover_fill(C::srgb(CONTROL_HOVER))
                .child(Icon::Minimize.render(15., MUTED).group_color(C::srgb(TEXT)))
                .on_press(|s: &mut Self| {
                    if s.handle.is_none() {
                        return;
                    }
                    use windows::Win32::UI::{
                        Input::KeyboardAndMouse::GetActiveWindow,
                        WindowsAndMessaging::{ShowWindow, SW_MINIMIZE},
                    };
                    // The titlebar click runs on the active window's UI thread.
                    unsafe {
                        let hwnd = GetActiveWindow();
                        if !hwnd.is_invalid() {
                            let _ = ShowWindow(hwnd, SW_MINIMIZE);
                        }
                    }
                }),
        )
        .child(
            el().size(28., 28.)
                .radius(RADIUS)
                .center()
                .cursor(rune::Cursor::Pointer)
                .hover_group()
                .hover_fill(C::srgb(CLOSE_HOVER))
                .child(
                    Icon::Close
                        .render(15., MUTED)
                        .group_color(C::srgb(ON_DANGER)),
                )
                .on_press(|s: &mut Self| {
                    if s.tray.is_some() {
                        if let Some(h) = &s.handle {
                            h.close()
                        }
                    } else {
                        s.confirm(ConfirmAction::Quit)
                    }
                }),
        )
    }
    fn setup(&self) -> bool {
        self.core.as_ref().is_some_and(SharedApp::setup_pending)
    }
    fn toolbar(&self) -> El {
        let mut bar = row()
            .h(TOOLBAR_HEIGHT)
            .border_sides([0., 0., 1., 0.], rgba(BORDER))
            .w_full()
            .px(PAGE_PAD)
            .py(8.)
            .gap(8.)
            .items_center();
        let g = &self.clips;
        let state = self.state.as_ref();
        let running = state.is_some_and(|s| s.status.is_running());
        let enabled = state.is_some_and(|s| s.status.is_enabled());
        let setup = self.setup();
        let (color, status) = if setup {
            (MUTED, "Setup required")
        } else if !running {
            (MUTED, "Recorder closed")
        } else if state.is_some_and(|s| s.error.is_some()) {
            (DANGER, "Error")
        } else if state.is_some_and(|s| s.status == RecorderStatus::WaitingForGame) {
            (LIVE, "Waiting for game")
        } else if enabled {
            (LIVE, "Recording")
        } else {
            (MUTED, "Paused")
        };
        let mut status_group = row()
            .items_center()
            .gap(8.)
            .child(el().size(7., 7.).radius(4.).fill(C::srgb(color)))
            .child(label(status).font(weighted(FS_SM, 600.)));
        if !setup {
            let change = move |s: &mut Self| {
                if let Some(c) = &s.core {
                    match if running {
                        c.pause_resume()
                    } else {
                        c.start_recorder()
                    } {
                        Ok(v) => s.accept_state(v),
                        Err(e) => s.error = Some(e),
                    }
                }
            };
            status_group = status_group.child(if running {
                widgets::switch(enabled, true, false, move |s, _| change(s))
            } else {
                sized_button("Start recorder", Primary, Toolbar, false, change)
            })
        }
        bar = bar.child(status_group).child(el().grow(1.));
        let count = g.items.len();
        if g.selecting {
            let n = g.selected.len();
            let actions = row()
                .items_center()
                .gap(8.)
                .child(sized_button(
                    &format!("Delete ({n})"),
                    DestructiveGhost,
                    Toolbar,
                    n == 0,
                    Self::delete_selected,
                ))
                .child(sized_button(
                    if n == count {
                        "Deselect all"
                    } else {
                        "Select all"
                    },
                    Secondary,
                    Toolbar,
                    false,
                    |s: &mut Self| s.clips.toggle_all(),
                ))
                .child(sized_button(
                    "Cancel",
                    Ghost,
                    Toolbar,
                    false,
                    |s: &mut Self| s.clips.clear(),
                ));
            return bar.child(actions);
        }
        let mut summary = format!("{count} {}", if count == 1 { "clip" } else { "clips" });
        if count > 0 {
            let total_bytes: u64 = g.items.iter().map(|c| c.size_bytes).sum();
            summary.push_str(" · ");
            summary.push_str(&fmt_size(total_bytes));
        }
        let actions = row()
            .items_center()
            .gap(8.)
            .child(widgets::card_subtitle(summary))
            .child(sized_button(
                "Select clips",
                Secondary,
                Toolbar,
                count == 0,
                |s: &mut Self| s.clips.selecting = true,
            ))
            .child(sized_button(
                "Open folder",
                Secondary,
                Toolbar,
                false,
                Self::open_folder,
            ));
        bar.child(actions)
    }
    pub fn open_folder(&mut self) {
        if let Some(c) = &self.core {
            c.open_folder()
        }
    }
    // Measure the natural page inside its scroll viewport, including page padding.
    pub(crate) fn measure_page(&self, page: El, rows: usize) -> El {
        page.on_layout(move |s: &mut Self, rect| {
            let height = rect[3];
            s.page_height = if rows > 2 {
                let pitch = (height - 2. * PAGE_PAD + 8.) / rows as f32;
                2. * pitch - 8. + 2. * PAGE_PAD
            } else {
                height
            };
        })
    }

    pub fn view(&self, cx: &mut Cx<Self>) -> El {
        cx.reduced_motion(true);
        let (w, h) = cx.window_size();
        // Reduced motion still fades colours and opacity. Hover has its own curves.
        let mut root = col()
            .key("shell-root")
            .on_mount(|shell: &mut Self, _| {
                if shell.handle.is_none() {
                    return;
                }
                use windows::Win32::{
                    Graphics::Dwm::{
                        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
                    },
                    UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId},
                };
                let title = windows::core::HSTRING::from(crate::TITLE);
                // Only style our own window. Older Windows versions ignore this preference.
                unsafe {
                    let Ok(hwnd) = FindWindowW(None, &title) else { return };
                    let mut pid = 0;
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    if pid == std::process::id() {
                        crate::trimmer_view::install_drag_filter(hwnd);
                        let corners = DWMWCP_ROUND;
                        let _ = DwmSetWindowAttribute(
                            hwnd,
                            DWMWA_WINDOW_CORNER_PREFERENCE,
                            std::ptr::from_ref(&corners).cast(),
                            std::mem::size_of_val(&corners) as u32,
                        );
                    }
                }
            })
            .instant_changes()
            .instant_entrances()
            .motion(rune::Spring::NONE)
            .hover_motion_within(rune::Anim::INSTANT, rune::Anim::INSTANT)
            .w_full()
            .h_full()
            .fill(C::srgb(BG))
            .child(self.titlebar());
        root = if self.tab == 0 {
            root.child(self.toolbar()).child(self.gallery(w))
        } else if self.tab == 1 {
            root.child(self.settings_view(w))
        } else {
            root.child(self.cloud_view())
        };
        if self.dialog.is_none() && (self.trimmer.is_some() || self.page_height > 0.) {
            let height = if self.trimmer.is_some() {
                WINDOW_HEIGHT
            } else {
                TITLEBAR_HEIGHT + self.page_height + if self.tab == 0 { TOOLBAR_HEIGHT } else { 0. }
            };
            let target = height.clamp(WINDOW_MIN_HEIGHT, *self.max_height.get_or_init(max_window_height));
            if self
                .fitted_height
                .is_none_or(|last| (target - last).abs() >= 0.5)
            {
                root = root.child(
                    el().absolute(0., 0.)
                        .size(1., 1.)
                        .key(format!("fit-{target}"))
                        .on_layout_tx(move |s: &mut Self, _, tx| {
                            s.fitted_height = Some(target);
                            if (target - h).abs() >= 0.5 {
                                tx.resize_window_instant((WINDOW_WIDTH, target));
                            }
                        }),
                );
            }
        }
        if let Some(t) = &self.trimmer {
            let area_h = h - TITLEBAR_HEIGHT;
            let card_w = (w - 2. * PAGE_PAD).max(1.);
            let card_h = (area_h - 2. * PAGE_PAD).max(1.);
            root = root.child(
                media_overlay(w, area_h, t.view(card_w, card_h))
                    .absolute(0., TITLEBAR_HEIGHT),
            );
        } else if let Some(c) = &self.player {
            root = root.child(
                c.view(self, w, h - TITLEBAR_HEIGHT)
                    .absolute(0., TITLEBAR_HEIGHT),
            )
        }
        if let Some(menu) = self.context_menu(w, h) {
            root = root.child(menu)
        }
        if let Some(message) = &self.error {
            root = root.child(
                row()
                    .absolute(0., TITLEBAR_HEIGHT)
                    .w(w)
                    .h(TOOLBAR_HEIGHT)
                    .center_y()
                    .px(INSET)
                    .gap(GAP)
                    .fill(C::srgb(SURFACE))
                    .child(
                        label(message)
                            .color(C::srgb(DANGER))
                            .min_w(0.)
                            .grow(1.)
                            .truncate()
                            .help(message.clone()),
                    )
                    .child(sized_button("×", DestructiveGhost, Toolbar, false, |s: &mut Self| {
                        s.error = None;
                    })),
            );
        }
        if let Some(dialog) = &self.dialog {
            root = root.child(dialog.render())
        }
        root
    }
    pub fn key(&mut self, e: &KeyEvent, tx: &mut Tx) -> bool {
        if self.dialog.is_some() {
            match e.key {
                Key::Escape => self.cancel_dialog(),
                Key::Enter => self.submit(),
                _ => return false,
            }
            return true;
        }
        if self.player.is_some() || self.trimmer.is_some() {
            return self.media_key(&e.key);
        }
        if self.tab == 2 && e.key == Key::Enter {
            self.cloud_enter()
        }
        if e.key == Key::Escape {
            self.cancel_capture();
            if self.clips.menu.take().is_none() {
                self.clips.clear()
            }
            return true;
        }
        if self.tab != 0 {
            return false;
        }
        if e.is_command('a') {
            self.clips.select_all()
        } else if e.key == Key::Delete {
            self.delete_selected()
        } else if e.key == Key::Function(2) {
            if let Some(c) = self.clips.target() {
                self.rename(c, tx)
            }
        } else {
            return false;
        }
        true
    }
}

pub(crate) fn media_overlay(w: f32, h: f32, card: El) -> El {
    col()
        .key("media-overlay")
        .size(w, h)
        .center()
        .fill(rgba(OVERLAY))
        .on_press(ShellView::close_media)
        .child(card)
}
fn max_window_height() -> f32 {
    use windows::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY},
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::GetActiveWindow,
            WindowsAndMessaging::{FindWindowW, GetWindowRect},
        },
    };
    unsafe {
        let mut hwnd = GetActiveWindow();
        if hwnd.is_invalid() {
            hwnd =
                FindWindowW(None, &windows::core::HSTRING::from(crate::TITLE)).unwrap_or_default();
        }
        let mut rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rect);
        let center = POINT {
            x: (rect.left + rect.right) / 2,
            y: (rect.top + rect.bottom) / 2,
        };
        let monitor = MonitorFromPoint(center, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return f32::INFINITY;
        }
        let dpi = GetDpiForWindow(hwnd).max(96) as f32;
        ((info.rcMonitor.bottom - info.rcMonitor.top) as f32 * 96. / dpi - 80.)
            .max(WINDOW_MIN_HEIGHT)
    }
}
