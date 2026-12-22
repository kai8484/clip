use super::{ShellView, TITLE};
use clip::{
    app::{
        runtime::SharedApp,
        state::{tray_tooltip, RecorderState},
    },
    config::{self, AudioChannel, Config},
};
use rune::{AppHandle, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec};
pub fn presentation(state: &RecorderState, cfg: &Config) -> (String, Vec<TrayItem>) {
    let active = state.status.is_running() && cfg.enabled;
    let tip = tray_tooltip(
        cfg,
        state.status.is_running(),
        state.error.as_deref(),
        state.game.as_deref(),
    );

    (
        tip,
        vec![
            TrayItem::action("save", "Save clip now").enabled(active),
            TrayItem::action("folder", "Open clips folder"),
            TrayItem::Separator,
            TrayItem::check("record", "Recording", active),
            TrayItem::check("mic", "Microphone", cfg.audio_enabled(AudioChannel::Mic)),
            TrayItem::Separator,
            TrayItem::action("open", "Open clip"),
            TrayItem::action("exit", "Exit"),
        ],
    )
}

pub fn create(
    core: SharedApp,
    h: AppHandle<ShellView>,
    state: &RecorderState,
    cfg: &Config,
    scrub_builder: std::sync::Arc<clip::scrub_cache::ScrubBuilder>,
) -> Result<Tray, Box<dyn std::error::Error>> {
    let img = image::load_from_memory(include_bytes!("../../assets/icon/tray32.png"))?.into_rgba8();
    let (w, height) = img.dimensions();
    let rgba = img.into_raw();
    #[cfg(feature = "dev")]
    let rgba = tint_dev(rgba);
    let (tip, menu) = presentation(state, cfg);
    let spec = TraySpec::new(TITLE, TITLE, TrayIcon::rgba(w, height, rgba))
        .tooltip(tip)
        .menu(menu);
    Ok(Tray::new(spec, move |event| {
        // Run recorder and shutdown actions on the thread that acquired the instance mutex.
        let core = core.clone();
        let window = h.clone();
        let scrub_builder = scrub_builder.clone();
        h.update(move |shell, _| {
            let id = match event {
                TrayEvent::Activate { .. } => "open",
                TrayEvent::Menu(ref id) => id.as_str(),
                _ => return,
            };
            match id {
                "open" => {
                    window.open();
                    scrub_builder.wake();
                }
                "save" => core.trigger_save(),
                "folder" => core.open_folder(),
                "record" if !core.setup_pending() => {
                    core.perform_toggle_recording(false);
                }
                "mic" if !core.setup_pending() => {
                    let mut cfg = core.lock().cfg.clone();
                    cfg.audio_channels.toggle(AudioChannel::Mic);
                    cfg.sanitize();
                    let _ = config::save(&cfg);
                    core.apply_config(cfg, None);
                }
                "exit" if core.lock().running => {
                    window.open();
                    scrub_builder.wake();
                    shell.confirm(crate::modals::ConfirmAction::Quit);
                }
                "exit" => core.shutdown_core(),
                _ => {}
            }
        });
    })?)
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
