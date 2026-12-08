//! Unit tests for [`super`]: the module keeps them out of the shipped code.

use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

/// A directory that deletes itself, so a test needs no cleanup lines.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "clip-install-test-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn dir(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn default_install_dir_prefers_local_app_data() {
    let local = Some(Path::new(r"C:\Users\me\AppData\Local"));
    let profile = Some(Path::new(r"C:\Users\me"));
    let exe = Path::new(r"D:\Downloads");
    let expected = PathBuf::from(r"C:\Users\me\AppData\Local\Programs\clip");

    assert_eq!(default_install_dir_from(local, profile, exe), expected);
    // An empty LOCALAPPDATA counts as missing.
    assert_eq!(default_install_dir_from(Some(Path::new("")), profile, exe), expected);
    assert_eq!(default_install_dir_from(None, profile, exe), expected);
    assert_eq!(default_install_dir_from(None, None, exe), PathBuf::from(r"D:\Downloads\clip"));
}

#[test]
fn normalize_install_dir_keeps_clip_folders_and_extends_others() {
    let root = TempDir::new("normalize");
    let named = root.dir("CLIP");
    std::fs::write(named.join("something.txt"), b"x").unwrap();
    assert_eq!(normalize_install_dir(&named), named);

    let empty = root.dir("My Folder");
    assert_eq!(normalize_install_dir(&empty), empty);

    let missing = root.0.join("Games").join("clip");
    assert_eq!(normalize_install_dir(&missing), missing);

    let busy = root.dir("Games");
    std::fs::write(busy.join("game.exe"), b"x").unwrap();
    assert_eq!(normalize_install_dir(&busy), busy.join("clip"));

    assert_eq!(normalize_install_dir(Path::new(r"D:\Tools\ ")), PathBuf::from(r"D:\Tools"));
    assert_eq!(normalize_install_dir(Path::new("D:\\Tools\\\\")), PathBuf::from(r"D:\Tools"));
}

#[test]
fn same_dir_ignores_case_and_verbatim_prefix() {
    assert!(is_same_dir(Path::new(r"C:\Users\Me\clip"), Path::new(r"c:\users\me\CLIP")));
    assert!(is_same_dir(Path::new(r"\\?\C:\Users\Me\clip"), Path::new(r"C:\Users\Me\clip")));
    assert!(is_same_dir(Path::new(r"C:\Users\Me\clip\"), Path::new(r"C:\Users\Me\clip")));
    assert!(!is_same_dir(Path::new(r"C:\Users\Me\clip"), Path::new(r"C:\Users\Me\clip2")));
}

#[test]
fn install_into_creates_exe_data_and_clips() {
    let root = TempDir::new("fresh-install");
    let source = root.write("clip.exe", b"fake-exe-bytes");
    let target = root.0.join("Programs").join("clip");

    let out = install_into(&source, &target, InstallOptions::default()).unwrap();

    assert_eq!(out.installed_dir, target);
    assert_eq!(out.installed_exe, target.join("clip.exe"));
    assert_eq!(out.clips_dir, target.join("clips"));
    assert_eq!(out.mode, InstallMode::Copied);
    assert_eq!(std::fs::read(&out.installed_exe).unwrap(), b"fake-exe-bytes");
    assert!(out.clips_dir.is_dir());
    let saved = std::fs::read_to_string(target.join("data").join("config.json")).unwrap();
    let config: Config = serde_json::from_str(&saved).unwrap();
    assert_eq!(config.output_dir, out.clips_dir);
    assert_eq!(out.config.output_dir, out.clips_dir);
}

#[test]
fn install_into_preserves_existing_config() {
    let root = TempDir::new("preserve-config");
    let source = root.write("clip.exe", b"fake-exe-bytes");
    let target = root.dir("clip");
    std::fs::create_dir_all(target.join("data")).unwrap();
    let existing =
        Config { seconds: 45, output_dir: root.0.join("My Clips"), ..Config::default() };
    let original = serde_json::to_string_pretty(&existing).unwrap();
    std::fs::write(target.join("data").join("config.json"), &original).unwrap();

    let out = install_into(&source, &target, InstallOptions::default()).unwrap();

    assert_eq!(out.config.seconds, 45);
    assert_eq!(out.config.output_dir, root.0.join("My Clips"));
    let saved = std::fs::read_to_string(target.join("data").join("config.json")).unwrap();
    assert_eq!(saved, original);
}

#[test]
fn install_into_an_existing_clip_folder_is_in_place() {
    let root = TempDir::new("in-place");
    let exe_dir = root.dir("clip");
    let exe = exe_dir.join("clip.exe");
    std::fs::write(&exe, b"fake-exe-bytes").unwrap();

    let out = install_into(&exe, &exe_dir, InstallOptions::default()).unwrap();

    assert_eq!(out.mode, InstallMode::InPlace);
    assert_eq!(out.installed_exe, exe);
    assert_eq!(out.config.output_dir, exe_dir.join("clips"));
    assert!(exe_dir.join("data").join("config.json").is_file());
}

#[test]
fn install_into_rejects_unusable_targets() {
    let root = TempDir::new("invalid");
    let exe = root.write("clip.exe", b"fake-exe-bytes");

    assert!(install_into(&exe, Path::new(""), InstallOptions::default()).is_err());
    let err = install_into(&exe, Path::new(r"C:\"), InstallOptions::default()).unwrap_err();
    assert!(err.contains("drive root"), "unexpected error: {err}");
    assert!(install_into(&exe, Path::new(r"D:\Ga<mes"), InstallOptions::default()).is_err());
    let err = install_into(&exe, Path::new("myclip"), InstallOptions::default()).unwrap_err();
    assert!(err.contains("full folder path"), "unexpected error: {err}");
    // Nothing may be written next to the relative-looking target either.
    assert!(!Path::new("myclip").exists());
}

#[test]
fn install_into_saves_clips_dir_without_verbatim_prefix() {
    let root = TempDir::new("verbatim");
    let exe = root.write("clip.exe", b"fake-exe-bytes");
    let target = format!(r"\\?\{}", root.0.join("clip").display());

    let out = install_into(&exe, Path::new(&target), InstallOptions::default()).unwrap();

    assert_eq!(out.installed_dir, root.0.join("clip"));
    assert_eq!(out.config.output_dir, root.0.join("clip").join("clips"));
    let saved =
        std::fs::read_to_string(root.0.join("clip").join("data").join("config.json")).unwrap();
    assert!(!saved.contains(r"\\?\"), "verbatim prefix leaked into config: {saved}");
}
