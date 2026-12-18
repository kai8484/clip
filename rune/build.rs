//! Embeds the app icon resource into the binary.
//!
//! `app.rc` places `assets/icon/app.ico` at resource id `32512` (`MAKEINTRESOURCEW(32512)`, the
//! id Windows resolves as `IDI_APPLICATION`), so the executable carries the same bitmap that
//! `shell::apply_window_icons` hands to `WM_SETICON`.

fn main() {
    let _ = embed_resource::compile("app.rc", embed_resource::NONE);
}
