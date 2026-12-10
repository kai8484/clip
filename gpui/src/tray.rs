//! `tray-icon` + `muda` tray: the icon, the menu items the runtime keeps in sync, and the event
//! forwarding that turns clicks into [`TrayAction`]s.
//!
//! The tray icon and its items are `Rc`-based, so everything here lives on the GPUI main thread,
//! whose message loop pumps the hidden window `tray-icon` creates. Menu/icon events arrive on
//! `muda`'s own thread, so they are forwarded through `notify` instead of touching core state.

use std::error::Error;
use std::sync::Arc;

use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

use clip::app::state::{tray_tooltip, RecorderState};
use clip::config::{AudioChannel, Config};

/// What a tray menu item or tray icon click asks the app to do.
#[derive(Clone, Copy, Debug)]
pub enum TrayAction {
    SaveClip,
    OpenFolder,
    ToggleRecording,
    ToggleMic,
    OpenWindow,
    Quit,
}

/// Initial recorder/setup state the tray is built with, before the first sync.
pub struct TrayInit {
    pub running: bool,
    pub setup_pending: bool,
}

/// The tray icon plus the handles [`TrayUi::sync`] keeps current.
pub struct TrayUi {
    icon: TrayIcon,
    save: MenuItem,
    toggle: CheckMenuItem,
    mic: CheckMenuItem,
}

impl TrayUi {
    /// Builds the tray icon and menu and installs the global menu/tray event handlers.
    pub fn new(
        cfg: &Config,
        init: TrayInit,
        notify: impl Fn(TrayAction) + Send + Sync + 'static,
    ) -> Result<Self, Box<dyn Error>> {
        let TrayInit { running, setup_pending } = init;
        let notify: Arc<dyn Fn(TrayAction) + Send + Sync> = Arc::new(notify);

        let save = MenuItem::new("Save clip now", cfg.enabled && !setup_pending, None);
        let open_folder = MenuItem::new("Open clips folder", true, None);
        let toggle = CheckMenuItem::new("Recording", !setup_pending, cfg.enabled, None);
        let mic = CheckMenuItem::new("Microphone", !setup_pending, cfg.audio_enabled(AudioChannel::Mic), None);
        let open_window = MenuItem::new("Open clip", true, None);
        let quit = MenuItem::new("Exit", true, None);
        let sep_a = PredefinedMenuItem::separator();
        let sep_b = PredefinedMenuItem::separator();

        let menu = Menu::new();
        menu.append_items(&[
            &save,
            &open_folder,
            &sep_a,
            &toggle,
            &mic,
            &open_window,
            &sep_b,
            &quit,
        ])?;

        let routes = [
            (save.id().clone(), TrayAction::SaveClip),
            (open_folder.id().clone(), TrayAction::OpenFolder),
            (toggle.id().clone(), TrayAction::ToggleRecording),
            (mic.id().clone(), TrayAction::ToggleMic),
            (open_window.id().clone(), TrayAction::OpenWindow),
            (quit.id().clone(), TrayAction::Quit),
        ];
        let menu_notify = notify.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if let Some((_, action)) = routes.iter().find(|(id, _)| *id == event.id) {
                menu_notify(*action);
            }
        })));

        let click_notify = notify.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            // Windows reports a quick second click as `DoubleClick`, not another `Click`, so both
            // shapes must open the window or a double-click on the tray icon does nothing.
            match event {
                TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                } => click_notify(TrayAction::OpenWindow),
                _ => {}
            }
        }));

        let icon = TrayIconBuilder::new()
            .with_tooltip(tray_tooltip(cfg, running, None, None))
            .with_icon(tray_icon()?)
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()?;

        Ok(Self {
            icon,
            save,
            toggle,
            mic,
        })
    }

    /// Mirrors the runtime's state into the tooltip and the check/enabled flags.
    pub fn sync(&self, state: &RecorderState, cfg: &Config) {
        let active = state.status.is_running() && cfg.enabled;
        let tip = tray_tooltip(
            cfg,
            state.status.is_running(),
            state.error.as_deref(),
            state.game.as_deref(),
        );
        let _ = self.icon.set_tooltip(Some(tip));
        self.toggle.set_checked(active);
        self.mic.set_checked(cfg.audio_enabled(AudioChannel::Mic));
        self.save.set_enabled(active);
    }
}

/// Decodes the bundled 32x32 tray png into the RGBA buffer `tray-icon` wants.
fn tray_icon() -> Result<Icon, Box<dyn Error>> {
    let mut decoder = png::Decoder::new(include_bytes!("../../assets/icon/tray32.png") as &[u8]);
    // EXPAND turns palettes and tRNS into plain channels so only four layouts remain below.
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buf)?;
    let data = &buf[..frame.buffer_size()];
    let rgba: Vec<u8> = match frame.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => data
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 0xFF])
            .collect(),
        png::ColorType::GrayscaleAlpha => data
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => data.iter().flat_map(|&v| [v, v, v, 0xFF]).collect(),
        png::ColorType::Indexed => return Err("indexed png survived EXPAND".into()),
    };
    #[cfg(feature = "dev")]
    let rgba = tint_dev(rgba);
    Ok(Icon::from_rgba(rgba, frame.width, frame.height)?)
}

/// Dev builds recolour the tray icon amber so it is told apart from an installed copy at a glance.
/// Each pixel keeps its luminance and alpha, so the glyph stays as legible as the original.
#[cfg(feature = "dev")]
fn tint_dev(rgba: Vec<u8>) -> Vec<u8> {
    // Amber used for the dev icon: white areas of the source become this hue.
    const AMBER: [f32; 3] = [255.0, 176.0, 32.0];
    rgba.chunks_exact(4)
        .flat_map(|p| {
            let l = (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0;
            [
                (AMBER[0] * l) as u8,
                (AMBER[1] * l) as u8,
                (AMBER[2] * l) as u8,
                p[3],
            ]
        })
        .collect()
}
