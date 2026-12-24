//! Per-OS locations for Breacher's own files. Every OS has its case here, and each case is tested
//! on every OS.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The operating systems Breacher places files for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Linux,
    Mac,
    Windows,
}

impl Platform {
    /// The OS this binary was built for. Other Unixes follow the Linux (XDG) layout.
    pub(crate) const fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Linux
        }
    }
}

/// Where Breacher's logs go: `<data dir>/breacher/logs`.
pub(crate) fn log_dir() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("logs"))
}

/// Where Breacher's history lives: `<data dir>/breacher/breacher.db` (D-053).
pub(crate) fn db_path() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("breacher.db"))
}

/// The encrypted file accounts live in when there is no OS keychain (D-090):
/// `<data dir>/breacher/accounts.enc`.
pub(crate) fn accounts_file() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("accounts.enc"))
}

/// The file every change to the accounts is locked on (D-088): `<data dir>/breacher/accounts.lock`.
pub(crate) fn accounts_lock() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("accounts.lock"))
}

/// The accounts pinned to workspaces (D-105): `<data dir>/breacher/pins.json`.
pub(crate) fn pins_file() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("pins.json"))
}

/// Where agents' git worktrees live (Stage 13, D-150): `<data dir>/breacher/worktrees`.
pub(crate) fn worktrees_dir() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("worktrees"))
}

/// Where audit exports are written (#4, Stage 14): `<data dir>/breacher/exports`.
pub(crate) fn exports_dir() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("exports"))
}

/// Where evidence reports are written (`/report`, #25, Stage 21): `<data dir>/breacher/reports`.
pub(crate) fn reports_dir() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("reports"))
}

/// The marker that the tools wizard has been shown once (`/tools`, Stage 20):
/// `<data dir>/breacher/tools-wizard-seen`. Its presence stops the first-run auto-open. The wizard
/// auto-opens on Linux only, so this is unused elsewhere.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn tools_wizard_marker() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name))
        .map(|dir| dir.join("breacher").join("tools-wizard-seen"))
}

/// The background service's socket (Stage 13, D-151): `<data dir>/breacher/serve.sock`.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn serve_socket() -> Option<PathBuf> {
    data_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("serve.sock"))
}

/// Agent memory's two layers (D-166): `<data dir>/breacher/memory/user` and
/// `<data dir>/breacher/memory/projects/<workspace id>` for the workspace at `root`.
pub(crate) fn memory_dirs(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let memory = data_dir(Platform::current(), &|name| std::env::var_os(name))?.join("breacher").join("memory");
    Some((memory.join("user"), memory.join("projects").join(workspace_id(root))))
}

/// A workspace's id for its memory (D-166): its folder's name, made safe for every OS, then the
/// first 16 hex digits of the SHA-256 of its path as sessions record it. The name is for people
/// looking at the folder; the hash keeps two projects of the same name apart.
pub(crate) fn workspace_id(root: &Path) -> String {
    let name: String = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '-' })
        .take(40)
        .collect();
    let digest = Sha256::digest(root.to_string_lossy().as_bytes());
    let hash: String = digest[..8].iter().map(|byte| format!("{byte:02x}")).collect();
    if name.is_empty() { hash } else { format!("{name}-{hash}") }
}

/// The user's own policy (#5, D-079): `<config dir>/breacher/policy.toml`.
pub(crate) fn policy_path() -> Option<PathBuf> {
    config_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("policy.toml"))
}

/// The user's config: `<config dir>/breacher/config.toml` (Stage 12).
pub(crate) fn config_file() -> Option<PathBuf> {
    config_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("config.toml"))
}

/// The user's slash-command templates: `<config dir>/breacher/commands`.
pub(crate) fn commands_dir() -> Option<PathBuf> {
    config_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("commands"))
}

/// The user's own skills: `<config dir>/breacher/skills`.
pub(crate) fn skills_dir() -> Option<PathBuf> {
    config_dir(Platform::current(), &|name| std::env::var_os(name)).map(|dir| dir.join("breacher").join("skills"))
}

/// The per-user config directory:
/// * Linux: `$XDG_CONFIG_HOME`, else `~/.config`;
/// * macOS: `~/Library/Application Support`;
/// * Windows: `%APPDATA%`.
pub(crate) fn config_dir(os: Platform, env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name: &str| env(name).map(PathBuf::from).filter(|path| path.is_absolute());
    match os {
        Platform::Linux => var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|home| home.join(".config"))),
        Platform::Mac => var("HOME").map(|home| home.join("Library").join("Application Support")),
        Platform::Windows => var("APPDATA"),
    }
}

/// The per-user data directory:
/// * Linux: `$XDG_DATA_HOME`, else `~/.local/share`;
/// * macOS: `~/Library/Application Support`;
/// * Windows: `%LOCALAPPDATA%`.
///
/// Relative or empty values are ignored, as the XDG spec requires.
pub(crate) fn data_dir(os: Platform, env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |name: &str| env(name).map(PathBuf::from).filter(|path| path.is_absolute());
    match os {
        Platform::Linux => var("XDG_DATA_HOME").or_else(|| var("HOME").map(|home| home.join(".local").join("share"))),
        Platform::Mac => var("HOME").map(|home| home.join("Library").join("Application Support")),
        Platform::Windows => var("LOCALAPPDATA"),
    }
}

/// Whether `a` and `b` are one directory, spelled the same or not: Windows gives the current
/// directory as it was typed, in whatever case. Only for comparing; a directory is used and shown
/// as given (D-105). It looks at no disk: a session list compares many, some long gone.
pub(crate) fn same_directory(a: &Path, b: &Path) -> bool {
    let folded = |path: &Path| path.to_string_lossy().to_lowercase();
    // As paths, so separators and a trailing one don't count.
    a == b || (cfg!(windows) && Path::new(&folded(a)) == Path::new(&folded(b)))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// An absolute path in this OS's syntax, so `is_absolute` holds on every OS.
    fn abs(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    fn env(vars: &[(&str, PathBuf)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let vars: Vec<(String, PathBuf)> = vars.iter().map(|(k, v)| ((*k).to_string(), v.clone())).collect();
        move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone().into_os_string())
    }

    #[test]
    fn a_directory_is_the_same_however_windows_spells_it() {
        let same = |a: &str, b: &str| same_directory(Path::new(a), Path::new(b));
        assert!(same("/work/app", "/work/app/"));
        assert!(!same("/work/app", "/work/app2"));
        assert_eq!(same(r"C:\Users\Me\App", r"c:\users\me\APP"), cfg!(windows));
        assert_eq!(same(r"C:\Users\Me\App", "c:/Users/me/app/"), cfg!(windows));
        assert_eq!(same("/work/App", "/work/app"), cfg!(windows), "elsewhere these are two directories");
    }

    #[test]
    fn linux_prefers_xdg_data_home() {
        let env = env(&[("XDG_DATA_HOME", abs("xdg")), ("HOME", abs("home"))]);
        assert_eq!(data_dir(Platform::Linux, &env), Some(abs("xdg")));
    }

    #[test]
    fn linux_falls_back_to_local_share() {
        let env = env(&[("XDG_DATA_HOME", PathBuf::from("relative")), ("HOME", abs("home"))]);
        assert_eq!(data_dir(Platform::Linux, &env), Some(abs("home").join(".local").join("share")));
    }

    #[test]
    fn macos_uses_application_support() {
        let env = env(&[("HOME", abs("home"))]);
        assert_eq!(data_dir(Platform::Mac, &env), Some(abs("home").join("Library").join("Application Support")));
    }

    #[test]
    fn windows_uses_local_app_data() {
        let env = env(&[("LOCALAPPDATA", abs("local")), ("HOME", abs("home"))]);
        assert_eq!(data_dir(Platform::Windows, &env), Some(abs("local")));
    }

    #[test]
    fn nothing_set_means_no_data_dir() {
        let env = env(&[]);
        for os in [Platform::Linux, Platform::Mac, Platform::Windows] {
            assert_eq!(data_dir(os, &env), None);
        }
    }

    #[test]
    fn the_history_lives_under_breacher() {
        if let Some(path) = db_path() {
            assert!(path.ends_with(Path::new("breacher").join("breacher.db")));
        }
    }

    #[test]
    fn the_users_policy_lives_in_the_config_directory() {
        let linux = env(&[("XDG_CONFIG_HOME", abs("cfg")), ("HOME", abs("home"))]);
        assert_eq!(config_dir(Platform::Linux, &linux), Some(abs("cfg")));
        let home = env(&[("HOME", abs("home"))]);
        assert_eq!(config_dir(Platform::Linux, &home), Some(abs("home").join(".config")));
        assert_eq!(config_dir(Platform::Windows, &env(&[("APPDATA", abs("roaming"))])), Some(abs("roaming")));
    }

    #[test]
    fn a_workspace_id_is_its_safe_name_and_a_hash_of_its_path() {
        let id = workspace_id(&abs("my project"));
        assert!(id.starts_with("my-project-"), "{id}");
        assert_eq!(id.len(), "my-project-".len() + 16);
        assert_eq!(id, workspace_id(&abs("my project")), "the same path, the same id");
        assert_ne!(workspace_id(&abs("a").join("w")), workspace_id(&abs("b").join("w")), "same name, other path");
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), "{id}");
    }

    #[test]
    fn logs_live_under_breacher() {
        if let Some(dir) = log_dir() {
            assert!(dir.ends_with(Path::new("breacher").join("logs")));
        }
    }

    #[test]
    fn reports_live_under_breacher() {
        if let Some(dir) = reports_dir() {
            assert!(dir.ends_with(Path::new("breacher").join("reports")));
        }
    }
}
