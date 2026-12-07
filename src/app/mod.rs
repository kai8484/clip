//! Windows app lifecycle: executable modes, global hotkeys, instance coordination and the pure
//! domain state shared by every UI shell.

pub mod autostart;
pub mod clips;
pub mod hotkeys;
pub mod install;
pub mod instance;
pub mod keys;
pub mod mode;
pub mod runtime;
pub mod state;
pub mod update;
