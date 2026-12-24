//! `breacher doctor` (Stage 17, D-186): checks this machine's setup without opening the TUI and
//! says what to fix. Each check prints one line, `ok`, `warn` or `FAIL`, with what to do when
//! it isn't ok; the command exits non-zero only when something would stop Breacher working.
//! It sets nothing up: no keychain entry is written and no session started. Where a check goes
//! through the code a start uses, it does what a start would and no more: the accounts check
//! takes the accounts lock (making `accounts.lock`), and the history check upgrades an existing
//! database to this version. With no data directory yet, neither runs, so nothing is created.

use std::path::{Path, PathBuf};

use breacher_accounts::StorageStatus;
use breacher_contracts::Credentials as _;

use crate::settings::Settings;

/// How one check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Ok,
    /// Works, but something is missing or weaker than it could be.
    Warn,
    /// Breacher can't work like this.
    Fail,
}

/// One check's line, and what to do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub(crate) status: Status,
    pub(crate) what: &'static str,
    pub(crate) said: String,
    pub(crate) fix: Option<String>,
}

impl Check {
    fn ok(what: &'static str, said: impl Into<String>) -> Self {
        Self { status: Status::Ok, what, said: said.into(), fix: None }
    }

    fn warn(what: &'static str, said: impl Into<String>, fix: impl Into<String>) -> Self {
        Self { status: Status::Warn, what, said: said.into(), fix: Some(fix.into()) }
    }

    fn fail(what: &'static str, said: impl Into<String>, fix: impl Into<String>) -> Self {
        Self { status: Status::Fail, what, said: said.into(), fix: Some(fix.into()) }
    }
}

/// Runs every check, prints them, and says whether none failed.
pub(crate) async fn run(settings: &Settings) -> bool {
    println!("breacher {} on {} ({})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH);
    let checks = checks(settings).await;
    for check in &checks {
        println!("{}", line(check));
    }
    let failed = checks.iter().filter(|c| c.status == Status::Fail).count();
    let warned = checks.iter().filter(|c| c.status == Status::Warn).count();
    println!();
    match (failed, warned) {
        (0, 0) => println!("Everything is ready."),
        (0, n) => println!("Ready, with {n} thing{} to look at.", if n == 1 { "" } else { "s" }),
        (n, _) => println!("{n} problem{} to fix before Breacher can work.", if n == 1 { "" } else { "s" }),
    }
    failed == 0
}

/// A check as it is printed.
pub(crate) fn line(check: &Check) -> String {
    let mark = match check.status {
        Status::Ok => "  ok  ",
        Status::Warn => " warn ",
        Status::Fail => " FAIL ",
    };
    let mut line = format!("[{mark}] {:<12} {}", check.what, check.said);
    if let Some(fix) = &check.fix {
        line.push_str(&format!("\n{:>22}→ {fix}", ""));
    }
    line
}

/// How long the sandbox check may take: a stuck container engine's `info` never answers.
const SANDBOX_PATIENCE: std::time::Duration = std::time::Duration::from_secs(15);

async fn checks(settings: &Settings) -> Vec<Check> {
    let db = crate::paths::db_path();
    // The data directory exists once Breacher has started here; until then the checks that would
    // make it (the accounts lock, the history) are left out, so doctor creates nothing.
    let started = db.as_deref().and_then(Path::parent).is_some_and(Path::exists);
    let mut checks = vec![config(crate::paths::config_file()), data(db.clone())];
    checks.push(history(db).await);
    let summary = tokio::task::spawn_blocking(crate::workplace::sandbox_summary);
    checks.push(match tokio::time::timeout(SANDBOX_PATIENCE, summary).await {
        Ok(Ok(summary)) => sandbox(summary),
        Ok(Err(err)) => Check::warn("sandbox", format!("the check broke: {err}"), "run breacher doctor again"),
        Err(_) => Check::warn(
            "sandbox",
            format!("the container engine didn't answer within {} s", SANDBOX_PATIENCE.as_secs()),
            "restart Docker Desktop or Podman (`docker info` should answer at once), then run breacher doctor again",
        ),
    });
    checks.push(directory());
    checks.push(if started { accounts(settings).await } else { accounts_before_start(settings) });
    checks.push(git(on_path("git")));
    checks.push(service(crate::serve::is_running().await));
    checks.push(update().await);
    checks
}

/// Whether a newer release is out (D-189). When the update check is turned off, GitHub isn't
/// asked here either: turning it off means no request at all, `breacher update` aside.
async fn update() -> Check {
    let config_off = crate::config::read(crate::paths::config_file().as_deref()).0.update_check_off;
    if !crate::update::enabled(false, config_off, &|name| std::env::var(name).ok()) {
        return Check::ok("update", "the check is off (run breacher update to look now)");
    }
    let current = crate::update::Version::current();
    match crate::update::latest().await {
        Ok(latest) if latest.version > current => Check::warn(
            "update",
            format!("{} is available (this is {current}): {}", latest.version, latest.url),
            "run `breacher update`",
        ),
        Ok(_) => Check::ok("update", format!("{current} is the latest release")),
        Err(why) => Check::ok("update", format!("couldn't check for a newer release: {why}")),
    }
}

/// `config.toml`: absent is fine. One that can't be read or isn't TOML fails, since nothing
/// from it is used; one with bad entries is a warning, since the rest of it is used.
pub(crate) fn config(path: Option<PathBuf>) -> Check {
    let Some(path) = path else {
        return Check::warn(
            "config",
            "no config directory",
            "set XDG_CONFIG_HOME or HOME (APPDATA on Windows) to have a config.toml",
        );
    };
    let (config, problems) = match crate::config::inspect(&path) {
        crate::config::Inspected::Missing => {
            return Check::ok("config", format!("none at {} (the defaults are used)", path.display()));
        }
        crate::config::Inspected::Unusable(why) => {
            return Check::fail(
                "config",
                format!("{}: {why}; nothing from it is used", path.display()),
                "fix the file, or move it away to use the defaults",
            );
        }
        crate::config::Inspected::Parsed(config, problems) => (config, problems),
    };
    let servers = config.mcp.len();
    let used = format!(
        "{}: sessions start in {:?}; {servers} MCP server{}",
        path.display(),
        config.default_mode,
        if servers == 1 { "" } else { "s" }
    );
    if problems.is_empty() {
        return Check::ok("config", used);
    }
    Check::warn(
        "config",
        format!("{used}; not used: {}", problems.join("; ")),
        "fix those entries; the rest of the file is used",
    )
}

/// The data directory: where history, accounts, memory and logs go. It must exist or be
/// creatable, and be writable.
pub(crate) fn data(db: Option<PathBuf>) -> Check {
    let Some(dir) = db.as_deref().and_then(Path::parent).map(Path::to_path_buf) else {
        return Check::fail("data", "no data directory", "set XDG_DATA_HOME or HOME (LOCALAPPDATA on Windows)");
    };
    match writable(&dir) {
        Ok(true) => Check::ok("data", dir.display().to_string()),
        Ok(false) => Check::ok("data", format!("{} (made on first start)", dir.display())),
        Err(err) => Check::fail("data", format!("{} can't be written: {err}", dir.display()), "fix its permissions"),
    }
}

/// Whether `dir` can be written: `Ok(false)` when it doesn't exist yet but its nearest existing
/// parent can be written. Writes and removes one temporary file; changes nothing else.
fn writable(dir: &Path) -> std::io::Result<bool> {
    let existing = dir.ancestors().find(|dir| dir.exists()).unwrap_or(dir);
    let probe = existing.join(format!(".breacher-doctor-{}", std::process::id()));
    std::fs::write(&probe, b"")?;
    let _ = std::fs::remove_file(&probe);
    Ok(existing == dir)
}

/// The history database opens (it is upgraded on the way, as a start would). One that doesn't
/// is a warning: Breacher then runs with history off (D-058).
async fn history(db: Option<PathBuf>) -> Check {
    let Some(db) = db else { return Check::warn("history", "nowhere to keep it", "see the data line") };
    if !db.exists() {
        return Check::ok("history", "none yet (made on first start)");
    }
    match breacher_db::SqliteStore::open(db.clone()).await {
        Ok(_) => Check::ok("history", db.display().to_string()),
        Err(err) => Check::warn(
            "history",
            format!("{}: {err}; Breacher will run with history off", db.display()),
            "move the file away to start a new history",
        ),
    }
}

/// Which sandbox the sandboxed places would use, or why there is none. Without one, This
/// directory and the demo still work, so it is a warning.
pub(crate) fn sandbox(summary: Result<String, String>) -> Check {
    match summary {
        Ok(said) => Check::ok("sandbox", said),
        Err(why) => Check::warn("sandbox", "none: only This directory (no isolation) can be used", why),
    }
}

/// Whether this directory can be worked in (the workspace guard: not home, not a system
/// folder, not Breacher's own).
fn directory() -> Check {
    let Ok(here) = std::env::current_dir() else {
        return Check::warn("this folder", "the current directory can't be read", "start Breacher in a project folder");
    };
    match crate::workplace::directory_problem(&here) {
        None => Check::ok("this folder", here.display().to_string()),
        Some(why) => {
            Check::warn("this folder", format!("{}: {why}", here.display()), "start Breacher in a project folder")
        }
    }
}

/// The providers with a key in the environment, as `; keys from the environment: ...`.
fn from_env(settings: &Settings) -> String {
    let env: Vec<&str> = settings.env_keys.iter().map(|(provider, _)| *provider).collect();
    if env.is_empty() { String::new() } else { format!("; keys from the environment: {}", env.join(", ")) }
}

/// Before the first start: the keychain isn't touched (that would make the data directory), so
/// only the environment's keys are known.
fn accounts_before_start(settings: &Settings) -> Check {
    if settings.env_keys.is_empty() {
        return Check::warn(
            "accounts",
            "none yet (Breacher hasn't been started here)",
            "start breacher and type /connect, then a, to add one (or set ANTHROPIC_API_KEY or another provider's key)",
        );
    }
    Check::ok("accounts", format!("not checked before the first start{}", from_env(settings)))
}

/// Whether accounts can be kept, and whether there is one to use.
async fn accounts(settings: &Settings) -> Check {
    let models = match crate::wiring::Models::new(settings) {
        Ok(models) => models,
        Err(err) => return Check::fail("accounts", err, "this is a bug in Breacher: please report it with this line"),
    };
    let from_env = from_env(settings);
    match models.storage().await {
        StorageStatus::Ready => {}
        StorageStatus::NoKeychain(why) => {
            return Check::warn(
                "accounts",
                format!("no OS keychain ({why}){from_env}"),
                "accounts are kept in an encrypted file instead; you'll be asked for its passphrase",
            );
        }
        StorageStatus::Locked(why) => {
            return Check::fail(
                "accounts",
                format!("the keychain is locked: {why}"),
                "unlock it (or allow Breacher) and run again",
            );
        }
        StorageStatus::Unreadable(why) => {
            return Check::fail(
                "accounts",
                format!("the account list can't be read: {why}"),
                "Breacher never overwrites it: restore the file from a backup, or move it away to start with no accounts",
            );
        }
    }
    match models.credentials.list(None).await {
        Ok(list) if list.is_empty() => Check::warn(
            "accounts",
            "none yet",
            "start breacher and type /connect, then a, to add one (or set ANTHROPIC_API_KEY or another provider's key)",
        ),
        Ok(list) => {
            let names: Vec<String> = list.iter().map(|info| info.account.to_string()).collect();
            Check::ok("accounts", format!("{}{from_env}", names.join(", ")))
        }
        Err(err) => Check::fail(
            "accounts",
            format!("the accounts can't be listed: {err}"),
            "check the OS keychain is unlocked and allows Breacher, then run again",
        ),
    }
}

/// `git`: agent memory and worktrees need it; everything else works without.
pub(crate) fn git(found: Option<PathBuf>) -> Check {
    match found {
        Some(path) => Check::ok("git", path.display().to_string()),
        None => Check::warn("git", "not found on PATH", "install git for agent memory and worktrees"),
    }
}

fn service(running: bool) -> Check {
    Check::ok(
        "service",
        if running { "a background service is running (breacher --stop ends it)" } else { "not running" },
    )
}

/// The first `program` on `PATH` (with Windows' executable extensions).
fn on_path(program: &str) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".into());
        exts.split(';').filter(|e| !e.is_empty()).map(|ext| format!("{program}{}", ext.to_lowercase())).collect()
    } else {
        vec![program.to_string()]
    };
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).flat_map(|dir| names.iter().map(move |name| dir.join(name))).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("breacher-doctor-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_missing_config_is_fine_and_a_broken_one_fails() {
        let dir = scratch("config");
        assert_eq!(config(Some(dir.join("config.toml"))).status, Status::Ok);
        std::fs::write(dir.join("config.toml"), "default_mode = \"plan\"\n").unwrap();
        let good = config(Some(dir.join("config.toml")));
        assert_eq!(good.status, Status::Ok, "{good:?}");
        assert!(good.said.contains("Plan"), "{}", good.said);
        std::fs::write(dir.join("config.toml"), "default_mode = [\n").unwrap();
        let broken = config(Some(dir.join("config.toml")));
        assert_eq!(broken.status, Status::Fail, "nothing from a file that isn't TOML is used");
        assert!(broken.fix.is_some());
        // A bad entry is skipped and the rest used, as the app does: a warning, not a failure.
        std::fs::write(dir.join("config.toml"), "[mcp.good]\ncommand = \"echo\"\n[mcp.bad]\n").unwrap();
        let partial = config(Some(dir.join("config.toml")));
        assert_eq!(partial.status, Status::Warn, "{partial:?}");
        assert!(partial.said.contains("1 MCP server") && partial.said.contains("`bad`"), "{}", partial.said);
        std::fs::write(dir.join("config.toml"), "default_mode = \"locked\"\n").unwrap();
        let locked = config(Some(dir.join("config.toml")));
        assert_eq!(locked.status, Status::Warn);
        assert!(locked.said.contains("sessions start in Ask"), "{}", locked.said);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_data_directory_may_not_exist_yet_and_nothing_is_left_behind() {
        let dir = scratch("data");
        let db = dir.join("breacher").join("history.db");
        let check = data(Some(db));
        assert_eq!(check.status, Status::Ok);
        assert!(check.said.contains("made on first start"), "{}", check.said);
        assert!(!dir.join("breacher").exists(), "doctor made the directory");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "the probe file was left");
        assert_eq!(data(None).status, Status::Fail);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_sandbox_is_a_warning_that_says_why() {
        assert_eq!(sandbox(Ok("bubblewrap".into())).status, Status::Ok);
        let none = sandbox(Err("bwrap isn't installed".into()));
        assert_eq!(none.status, Status::Warn);
        assert_eq!(none.fix.as_deref(), Some("bwrap isn't installed"));
    }

    #[test]
    fn lines_show_the_status_and_the_fix() {
        let shown = line(&Check::fail("config", "broken", "fix it"));
        assert!(shown.starts_with("[ FAIL ] config"), "{shown}");
        assert!(shown.contains("→ fix it"), "{shown}");
        assert!(!line(&Check::ok("git", "/usr/bin/git")).contains('→'));
        assert_eq!(git(None).status, Status::Warn);
    }
}
