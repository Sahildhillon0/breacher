//! Where the personal knowledge sources keep their files, per OS.
//!
//! Discovery only: a source reads these places, and a path the user configured replaces them.
//! The layout is taken from `cfg!` in the real thing and given in tests, so every OS's layout
//! is tested on one machine.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The OS whose layout to follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Linux,
    Mac,
    Windows,
}

impl Platform {
    /// The OS this build runs on.
    pub(crate) fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Linux
        }
    }
}

/// Reads an environment variable; in the real thing `std::env::var_os`.
pub(crate) type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// The user's home folder.
pub(crate) fn home(os: Platform, env: Env<'_>) -> Option<PathBuf> {
    match os {
        Platform::Linux | Platform::Mac => env("HOME").map(PathBuf::from),
        Platform::Windows => env("USERPROFILE").map(PathBuf::from).or_else(|| {
            let mut home = PathBuf::from(env("HOMEDRIVE")?);
            home.push(env("HOMEPATH")?);
            Some(home)
        }),
    }
}

/// Obsidian's vault registry, in every place it may be, most likely first. Obsidian keeps it in
/// its config folder; on Linux the Flatpak and Snap copies of Obsidian have their own.
pub(crate) fn obsidian_registries(os: Platform, env: Env<'_>) -> Vec<PathBuf> {
    let home = home(os, env);
    let mut places = Vec::new();
    match os {
        Platform::Linux => {
            let config =
                env("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| home.as_ref().map(|home| home.join(".config")));
            if let Some(config) = config {
                places.push(config.join("obsidian").join("obsidian.json"));
            }
            if let Some(home) = &home {
                places.push(
                    home.join(".var")
                        .join("app")
                        .join("md.obsidian.Obsidian")
                        .join("config")
                        .join("obsidian")
                        .join("obsidian.json"),
                );
                places.push(
                    home.join("snap")
                        .join("obsidian")
                        .join("current")
                        .join(".config")
                        .join("obsidian")
                        .join("obsidian.json"),
                );
            }
        }
        Platform::Mac => {
            if let Some(home) = home {
                places.push(home.join("Library").join("Application Support").join("obsidian").join("obsidian.json"));
            }
        }
        Platform::Windows => {
            if let Some(roaming) = env("APPDATA") {
                places.push(PathBuf::from(roaming).join("obsidian").join("obsidian.json"));
            }
        }
    }
    places
}

/// The vault to use: Obsidian's open one, else its most recently used, read from the first
/// registry that has one. `read` gives a registry file's text, or nothing when it can't be read.
pub(crate) fn obsidian_vault(os: Platform, env: Env<'_>, read: &dyn Fn(&Path) -> Option<String>) -> Option<PathBuf> {
    obsidian_registries(os, env).into_iter().find_map(|registry| read(&registry).and_then(|json| chosen_vault(&json)))
}

/// The vault a registry names: the open one first, else the newest. An entry without a path is
/// skipped, and ties go by path so the answer never depends on the registry's order.
fn chosen_vault(registry: &str) -> Option<PathBuf> {
    let registry: serde_json::Value = serde_json::from_str(registry).ok()?;
    let vaults = registry.get("vaults")?.as_object()?;
    let described = |vault: &serde_json::Value| -> Option<(bool, u64, PathBuf)> {
        let path = vault.get("path")?.as_str().filter(|path| !path.is_empty())?;
        let open = vault.get("open").and_then(serde_json::Value::as_bool).unwrap_or(false);
        let used = vault.get("ts").and_then(serde_json::Value::as_u64).unwrap_or(0);
        Some((open, used, PathBuf::from(path)))
    };
    let mut vaults: Vec<(bool, u64, PathBuf)> = vaults.values().filter_map(described).collect();
    vaults.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    vaults.into_iter().next().map(|(_, _, path)| path)
}

/// claude-mem's data folder: `CLAUDE_MEM_DATA_DIR`, else `~/.claude-mem` on every OS.
pub(crate) fn claude_mem_data(os: Platform, env: Env<'_>) -> Option<PathBuf> {
    if let Some(dir) = env("CLAUDE_MEM_DATA_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    home(os, env).map(|home| home.join(".claude-mem"))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::*;

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
        move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| OsString::from(v))
    }

    fn abs(path: &str) -> PathBuf {
        PathBuf::from(format!("/{path}"))
    }

    #[test]
    fn linux_reads_the_config_folder_then_flatpak_and_snap() {
        let places = obsidian_registries(Platform::Linux, &env(&[("HOME", "/home/me"), ("XDG_CONFIG_HOME", "/cfg")]));
        assert_eq!(
            places,
            [
                abs("cfg/obsidian/obsidian.json"),
                abs("home/me/.var/app/md.obsidian.Obsidian/config/obsidian/obsidian.json"),
                abs("home/me/snap/obsidian/current/.config/obsidian/obsidian.json"),
            ]
        );
        let fallback = obsidian_registries(Platform::Linux, &env(&[("HOME", "/home/me")]));
        assert_eq!(fallback[0], abs("home/me/.config/obsidian/obsidian.json"));
    }

    #[test]
    fn mac_and_windows_read_their_own_folders() {
        assert_eq!(
            obsidian_registries(Platform::Mac, &env(&[("HOME", "/Users/me")])),
            [abs("Users/me/Library/Application Support/obsidian/obsidian.json")]
        );
        assert_eq!(
            obsidian_registries(Platform::Windows, &env(&[("APPDATA", "/roaming")])),
            [abs("roaming/obsidian/obsidian.json")]
        );
    }

    #[test]
    fn windows_home_falls_back_to_drive_and_path() {
        assert_eq!(home(Platform::Windows, &env(&[("USERPROFILE", "/users/me")])), Some(abs("users/me")));
        assert_eq!(
            home(Platform::Windows, &env(&[("HOMEDRIVE", "/c"), ("HOMEPATH", "users/me")])),
            Some(abs("c/users/me"))
        );
        assert_eq!(home(Platform::Windows, &env(&[])), None);
    }

    #[test]
    fn claude_mem_lives_in_the_home_folder_or_where_it_is_told() {
        for os in [Platform::Linux, Platform::Mac] {
            assert_eq!(claude_mem_data(os, &env(&[("HOME", "/home/me")])), Some(abs("home/me/.claude-mem")));
        }
        assert_eq!(
            claude_mem_data(Platform::Windows, &env(&[("USERPROFILE", "/users/me")])),
            Some(abs("users/me/.claude-mem"))
        );
        assert_eq!(
            claude_mem_data(Platform::Linux, &env(&[("CLAUDE_MEM_DATA_DIR", "/data/mem")])),
            Some(abs("data/mem"))
        );
        assert_eq!(claude_mem_data(Platform::Linux, &env(&[])), None);
    }

    #[test]
    fn nothing_known_means_nothing_found() {
        assert_eq!(obsidian_registries(Platform::Linux, &env(&[])), Vec::<PathBuf>::new());
        assert_eq!(obsidian_registries(Platform::Windows, &env(&[])), Vec::<PathBuf>::new());
    }

    #[test]
    fn the_open_vault_wins_over_a_newer_closed_one() {
        let json = r#"{"vaults":{
            "a":{"path":"/vaults/old","ts":10,"open":true},
            "b":{"path":"/vaults/newer","ts":20}
        }}"#;
        assert_eq!(chosen_vault(json), Some(abs("vaults/old")));
    }

    #[test]
    fn the_newest_vault_is_used_when_none_is_open() {
        let json = r#"{"vaults":{
            "a":{"path":"/vaults/old","ts":10},
            "b":{"path":"/vaults/newest","ts":30},
            "c":{"path":"/vaults/mid","ts":20}
        }}"#;
        assert_eq!(chosen_vault(json), Some(abs("vaults/newest")));
    }

    #[test]
    fn a_broken_or_empty_registry_names_no_vault() {
        assert_eq!(chosen_vault("not json"), None);
        assert_eq!(chosen_vault(r#"{"vaults":{}}"#), None);
        assert_eq!(chosen_vault(r#"{"vaults":{"a":{"ts":3}}}"#), None, "an entry without a path is skipped");
        assert_eq!(chosen_vault(r#"{"vaults":{"a":{"path":"","ts":3}}}"#), None);
        assert_eq!(chosen_vault(r#"{}"#), None);
    }

    #[test]
    fn the_first_registry_that_names_a_vault_is_used() {
        let vars = env(&[("HOME", "/home/me"), ("XDG_CONFIG_HOME", "/cfg")]);
        let places = obsidian_registries(Platform::Linux, &vars);
        let reads = |path: &Path| {
            if path == places[0] {
                Some(r#"{"vaults":{"a":{"path":"/vaults/native","ts":1}}}"#.to_string())
            } else if path == places[1] {
                Some(r#"{"vaults":{"a":{"path":"/vaults/flatpak","ts":2}}}"#.to_string())
            } else {
                None
            }
        };
        assert_eq!(obsidian_vault(Platform::Linux, &vars, &reads), Some(abs("vaults/native")));
        let unreadable = |_: &Path| None;
        assert_eq!(obsidian_vault(Platform::Linux, &vars, &unreadable), None);
    }
}
