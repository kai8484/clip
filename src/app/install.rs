//! First-run install: where clip lives, and copying the executable plus its data there.
//!
//! The wizard defaults to `%LOCALAPPDATA%\Programs\clip`, but any user-writable folder works.
//! Everything clip needs (`clip.exe`, `data\`, `clips\`) stays inside the chosen folder.

use std::path::{Component, Path, PathBuf};

use windows::core::{HSTRING, Interface};
use windows::Win32::Foundation::{BOOL, HANDLE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    IShellLinkW, SHGetKnownFolderPath, ShellLink, FOLDERID_LocalAppData, KNOWN_FOLDER_FLAG,
};

use super::autostart;
use crate::config::{self, Config};
use crate::log::exe_dir;

/// Whether the running copy already lives in the target folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallMode {
    /// clip already runs from the target: nothing had to be copied.
    InPlace,
    /// clip was copied into the target: the shell has to launch that copy instead.
    Copied,
}

/// Result of [`install_into`].
#[derive(Debug)]
pub struct InstallOutcome {
    pub installed_dir: PathBuf,
    pub installed_exe: PathBuf,
    pub clips_dir: PathBuf,
    pub mode: InstallMode,
    /// The effective configuration of the installed copy.
    pub config: Config,
}

/// `%LOCALAPPDATA%\Programs\clip`, with fallbacks that still keep the install per-user.
pub fn default_install_dir() -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(local_app_data_folder);
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from);
    default_install_dir_from(local.as_deref(), profile.as_deref(), &exe_dir())
}

/// Testable form of [`default_install_dir`]: explicit sources, no environment lookups.
pub fn default_install_dir_from(
    local_app_data: Option<&Path>,
    user_profile: Option<&Path>,
    exe_dir: &Path,
) -> PathBuf {
    match (local_app_data, user_profile) {
        (Some(base), _) if !base.as_os_str().is_empty() => base.join("Programs").join("clip"),
        (_, Some(profile)) if !profile.as_os_str().is_empty() => profile
            .join("AppData")
            .join("Local")
            .join("Programs")
            .join("clip"),
        _ => exe_dir.join("clip"),
    }
}

/// `SHGetKnownFolderPath(FOLDERID_LocalAppData)`, used when the environment variable is missing.
fn local_app_data_folder() -> Option<PathBuf> {
    unsafe {
        let raw =
            SHGetKnownFolderPath(&FOLDERID_LocalAppData, KNOWN_FOLDER_FLAG(0), None::<&HANDLE>)
                .ok()?;
        let path = raw.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(raw.as_ptr().cast()));
        path
    }
}

/// Trims a picked folder and keeps `<picked>` unless it is an existing, non-empty folder that is
/// not already called `clip`; then `clip` is appended so the app stays contained in one folder.
pub fn normalize_install_dir(picked: &Path) -> PathBuf {
    let dir = clean_path(picked);
    if dir.as_os_str().is_empty() {
        return default_install_dir();
    }
    let named_clip = dir
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("clip"));
    if named_clip || !dir.exists() || is_empty_dir(&dir) {
        dir
    } else {
        dir.join("clip")
    }
}

/// Windows path comparison: case-insensitive, `\\?\`-agnostic, and trailing separators ignored.
pub fn is_same_dir(a: &Path, b: &Path) -> bool {
    compare_key(a) == compare_key(b)
}

/// Optional extras installed alongside the executable copy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstallOptions {
    pub create_shortcut: bool,
    pub start_with_windows: bool,
}

/// Target folder for automatic first-run relocation: stays in place if the exe already lives
/// inside a folder named `clip`, otherwise creates a `clip` subfolder next to the exe.
pub fn self_install_target(current_exe: &Path) -> PathBuf {
    let source_dir = current_exe.parent().unwrap_or(Path::new(""));
    let named_clip = source_dir
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("clip"));
    if named_clip {
        source_dir.to_path_buf()
    } else {
        source_dir.join("clip")
    }
}

/// First-run auto-install: relocates `current_exe` into a sibling `clip` folder if needed,
/// creates `data\config.json` and `clips\`, enables Start with Windows, and creates a Start Menu
/// shortcut.
pub fn auto_install(current_exe: &Path) -> Result<InstallOutcome, String> {
    let target = self_install_target(current_exe);
    install_into(
        current_exe,
        &target,
        InstallOptions { create_shortcut: true, start_with_windows: true },
    )
}

/// Deletes the original executable after a self-relocation handoff, retrying briefly while the
/// previous process releases its image lock.
pub fn cleanup_source_exe(old_exe: &Path) {
    if let Ok(current) = std::env::current_exe() {
        if is_same_dir(&current, old_exe) {
            return;
        }
    }
    for _ in 0..20 {
        if !old_exe.is_file() {
            return;
        }
        if std::fs::remove_file(old_exe).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Copies (or reuses) clip into `target_dir` and prepares `data\config.json` and `clips\`.
pub fn install_into(
    current_exe: &Path,
    target_dir: &Path,
    options: InstallOptions,
) -> Result<InstallOutcome, String> {
    // Drive roots must be rejected before normalization, which would otherwise turn `C:\` into
    // `C:\clip`.
    let requested = clean_path(target_dir);
    validate_target(&requested)?;
    let target = normalize_install_dir(&requested);

    let data_dir = target.join("data");
    let clips_dir = target.join("clips");
    let installed_exe = target.join("clip.exe");
    let source_dir = current_exe.parent().unwrap_or(Path::new(""));
    let mode = if is_same_dir(source_dir, &target) {
        InstallMode::InPlace
    } else {
        InstallMode::Copied
    };

    create_dir(&target)?;
    create_dir(&data_dir)?;
    create_dir(&clips_dir)?;
    ensure_writable(&target)?;
    if mode == InstallMode::Copied {
        copy_exe(current_exe, &installed_exe)?;
    }

    let config = load_or_create_config(&data_dir, &clips_dir)?;
    // Best effort: a missing Start Menu entry or autostart value never blocks an install.
    if options.create_shortcut {
        let _ = create_start_menu_shortcut(&installed_exe);
    }
    if options.start_with_windows {
        autostart::set_for_exe(&installed_exe, true);
    }

    Ok(InstallOutcome { installed_dir: target, installed_exe, clips_dir, mode, config })
}

/// Copies the running executable into `installed_exe`, naming the usual failure.
fn copy_exe(current_exe: &Path, installed_exe: &Path) -> Result<(), String> {
    match std::fs::copy(current_exe, installed_exe) {
        Ok(_) => Ok(()),
        // 5 = access denied, 32 = sharing violation: almost always a running clip.exe.
        Err(e) if installed_exe.is_file() && matches!(e.raw_os_error(), Some(5) | Some(32)) => {
            Err("clip.exe in that folder is currently running — close it first.".into())
        }
        Err(e) => Err(format!(
            "Could not copy clip.exe to {}: {e}",
            installed_exe.display()
        )),
    }
}

/// Trimmed path without trailing separators or a `\\?\` verbatim prefix; a bare `C:` becomes
/// the root `C:\`. Saved config and shortcuts must never carry the verbatim prefix.
fn clean_path(picked: &Path) -> PathBuf {
    let raw = picked.as_os_str().to_string_lossy();
    let plain = strip_verbatim(raw.trim());
    let plain = plain.trim_end_matches(['\\', '/']);
    if plain.len() == 2 && plain.ends_with(':') {
        PathBuf::from(format!("{plain}\\"))
    } else {
        PathBuf::from(plain)
    }
}

/// Removes a `\\?\` verbatim prefix, keeping UNC paths (`\\?\UNC\srv\share` -> `\\srv\share`).
fn strip_verbatim(raw: &str) -> String {
    match raw.strip_prefix(r"\\?\") {
        Some(rest) => match rest.strip_prefix(r"UNC\") {
            Some(unc) => format!(r"\\{unc}"),
            None => rest.to_string(),
        },
        None => raw.to_string(),
    }
}

fn compare_key(path: &Path) -> String {
    let slashed = path.as_os_str().to_string_lossy().replace('/', "\\");
    strip_verbatim(&slashed).trim_end_matches('\\').to_lowercase()
}

fn is_empty_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none())
}

fn validate_target(target: &Path) -> Result<(), String> {
    if target.as_os_str().is_empty() {
        return Err("Choose a folder to install clip.".into());
    }
    // A bare name like `myclip` would resolve against the process working directory, which is
    // not where the user thinks it is.
    if !target.is_absolute() {
        return Err("Choose a full folder path (or click Change to pick one).".into());
    }
    // Verbatim prefixes legitimately contain `?`, so validate the path after it.
    let checked = strip_verbatim(&target.as_os_str().to_string_lossy());
    if checked.contains('\0') || has_invalid_chars(&checked) {
        return Err("That folder name contains characters Windows can't use.".into());
    }
    if is_drive_root(target) {
        return Err(
            "Choose a folder inside a drive, not the drive root itself (for example D:\\Games\\clip)."
                .into(),
        );
    }
    Ok(())
}

fn has_invalid_chars(s: &str) -> bool {
    s.chars().enumerate().any(|(i, c)| match c {
        // Only the drive colon (`C:\...`) is allowed.
        ':' => !(i == 1 && s.as_bytes()[0].is_ascii_alphabetic()),
        '<' | '>' | '"' | '|' | '?' | '*' => true,
        c => c.is_control(),
    })
}

fn is_drive_root(target: &Path) -> bool {
    let mut tail = target
        .components()
        .skip_while(|part| !matches!(part, Component::RootDir));
    tail.next().is_some() && tail.next().is_none()
}

fn create_dir(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| write_error("create", dir, &e))
}

fn ensure_writable(dir: &Path) -> Result<(), String> {
    let probe = dir.join(".clip-write-test");
    let written = std::fs::write(&probe, b"clip");
    let _ = std::fs::remove_file(&probe);
    written.map_err(|e| write_error("write to", dir, &e))
}

fn write_error(verb: &str, dir: &Path, error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        return format!(
            "Windows did not allow writing to {}. Choose a folder in your user profile or another drive — Program Files needs an administrator.",
            dir.display()
        );
    }
    format!("Could not {verb} {}: {error}", dir.display())
}

/// Reuses `data\config.json` when it exists (sanitizing only the in-memory copy) and writes a
/// default one otherwise.
fn load_or_create_config(data_dir: &Path, clips_dir: &Path) -> Result<Config, String> {
    let path = data_dir.join("config.json");
    let fallback = Config { output_dir: clips_dir.to_path_buf(), ..Config::default() };
    let mut config = match std::fs::read(&path) {
        Ok(bytes) => config::parse(&String::from_utf8_lossy(&bytes), fallback).0,
        Err(_) => fallback,
    };
    config.sanitize();
    if !path.is_file() {
        config::save_to(data_dir, &config)
            .map_err(|e| format!("Could not write {}: {e}", path.display()))?;
    }
    Ok(config)
}

fn start_menu_programs_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("Microsoft").join("Windows").join("Start Menu").join("Programs"))
}

/// Creates `<APPDATA>\...\Programs\clip.lnk` through the Shell COM link object.
fn create_start_menu_shortcut(exe: &Path) -> windows::core::Result<()> {
    let Some(programs) = start_menu_programs_dir() else {
        return Ok(());
    };
    std::fs::create_dir_all(&programs).map_err(|e| {
        windows::core::Error::new(windows::Win32::Foundation::E_FAIL, e.to_string())
    })?;
    let link_path = programs.join("clip.lnk");
    let working_dir = exe.parent().unwrap_or(Path::new(""));

    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let created = (|| -> windows::core::Result<()> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(exe.as_os_str()))?;
            link.SetWorkingDirectory(&HSTRING::from(working_dir.as_os_str()))?;
            link.SetDescription(&HSTRING::from("clip instant-replay recorder"))?;
            link.SetIconLocation(&HSTRING::from(exe.as_os_str()), 0)?;
            let file: IPersistFile = link.cast()?;
            file.Save(&HSTRING::from(link_path.as_os_str()), BOOL(1))
        })();
        if com {
            CoUninitialize();
        }
        created
    }
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
