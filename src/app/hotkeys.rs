//! Global hotkeys: registering the configured shortcuts on the hotkey thread and the thread
//! messages used to reload or suspend them.

use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
};
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

use crate::app::keys::hotkey_name;
use crate::config::{Config, GlobalAction};

pub const WM_HOTKEY_RELOAD: u32 = WM_APP + 1;
pub const WM_HOTKEY_SUSPEND: u32 = WM_APP + 2;

pub fn register_hotkeys(cfg: &Config, running: bool) -> Vec<String> {
    unsafe {
        for a in GlobalAction::ALL {
            let _ = UnregisterHotKey(None, a.id());
        }
    }
    let mut failed = Vec::new();
    for a in GlobalAction::ALL {
        let (vk, mods) = cfg.hotkey(a);
        if vk == 0 || (a == GlobalAction::SaveClip && !(running && cfg.enabled)) {
            continue;
        }
        let ok = unsafe {
            RegisterHotKey(None, a.id(), HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0), vk).is_ok()
        };
        if !ok {
            failed.push(hotkey_name(vk, mods));
        }
    }
    failed
}

pub fn unregister_all_hotkeys() {
    unsafe {
        for a in GlobalAction::ALL {
            let _ = UnregisterHotKey(None, a.id());
        }
    }
}
