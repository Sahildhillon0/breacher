//! The macOS sandbox's Seatbelt profile (Stage 16 PR C, D-169). UNVERIFIED on real
//! hardware: nothing here has run under `sandbox-exec`; the tests below only check the text
//! of the generated profile.
//!
//! [`profile`] writes an SBPL profile that denies everything by default, then allows: reading
//! the toolchain paths, reading and writing the workspace and the sandbox's own temp directory,
//! running programs from those places, a PTY, and outbound TCP to the network proxy's loopback
//! port only. Protected paths (D-080) are denied writes after the workspace rule, since in SBPL
//! the last matching rule wins. [`command`] builds the `sandbox-exec -p <profile> <daemon>`
//! arguments.
//!
//! Every path goes into the profile as an SBPL string literal. A path that can't be written as
//! one safely (not absolute, holding a control character such as a newline or NUL, or not
//! written the way Seatbelt matches it: `//`, `.`, `..`, a trailing `/`, or the `/tmp`, `/var`
//! and `/etc` links into `/private`) is refused, never altered; quotes and backslashes are escaped, and parentheses are harmless
//! inside a literal.
//!
//! These functions are plain and cross-platform, so their tests run on Linux too.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// What the profile allows. The harness's macOS wiring fills it in; this module reads no config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSpec {
    /// The only directory (with `temp`) commands may write. Absolute, canonical.
    pub workspace: PathBuf,
    /// The sandbox's private temp directory (`TMPDIR` inside). Absolute, canonical.
    pub temp: PathBuf,
    /// The `breacher-sandboxd` binary; it may be read and run.
    pub daemon: PathBuf,
    /// Directories that may be read and run from: the system and the toolchains.
    pub read_only: Vec<PathBuf>,
    /// Paths inside the workspace the project policy protects (D-080): readable, never written.
    pub protected: Vec<PathBuf>,
    /// The network proxy's loopback port, when the network is on; `None` allows no network.
    pub proxy_port: Option<u16>,
}

/// The system paths a shell and the usual toolchains read on macOS (Homebrew included).
pub const SYSTEM_READ: [&str; 8] =
    ["/usr", "/bin", "/sbin", "/System", "/Library", "/opt/homebrew", "/private/etc", "/dev"];

/// Why a path can't go into a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadPath(pub String);

impl std::fmt::Display for BadPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadPath {}

/// `path` as an SBPL string literal, quotes included.
pub fn literal(path: &Path) -> Result<String, BadPath> {
    let text = path.to_str().ok_or_else(|| BadPath(format!("{} is not valid UTF-8", path.display())))?;
    // A macOS profile names macOS paths, so this is a string check: `Path::is_absolute` would
    // refuse `/Users/me` on a Windows host, where the generator's tests also run.
    if !text.starts_with('/') {
        return Err(BadPath(format!("{text:?} is not an absolute path")));
    }
    if text.chars().any(char::is_control) {
        return Err(BadPath(format!("{text:?} holds a control character")));
    }
    // Seatbelt matches a rule against the path with symbolic links resolved, so a path written
    // any other way never matches: harmless for an allow, but a deny (a protected path) that
    // never matches leaves the path writable. `/tmp`, `/var` and `/etc` are links into
    // `/private` on macOS.
    let parts: Vec<&str> = text.split('/').skip(1).collect();
    if text != "/" && parts.iter().any(|c| c.is_empty() || *c == "." || *c == "..") {
        return Err(BadPath(format!("{text:?} is not a normalised path (`//`, `.`, `..` or a trailing `/`)")));
    }
    if matches!(parts.first(), Some(&("tmp" | "var" | "etc"))) {
        return Err(BadPath(format!("{text:?} goes through a symbolic link; name it under /private")));
    }
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    Ok(out)
}

/// The SBPL profile for `spec`.
pub fn profile(spec: &ProfileSpec) -> Result<String, BadPath> {
    let sub = |path: &Path| literal(path).map(|l| format!("(subpath {l})"));
    let workspace = sub(&spec.workspace)?;
    let temp = sub(&spec.temp)?;
    let daemon = format!("(literal {})", literal(&spec.daemon)?);
    let read_only = spec.read_only.iter().map(|p| sub(p)).collect::<Result<Vec<_>, _>>()?;
    let protected = spec.protected.iter().map(|p| sub(p)).collect::<Result<Vec<_>, _>>()?;

    let mut p = String::new();
    p.push_str("(version 1)\n(deny default)\n");
    p.push_str("(allow process-fork)\n(allow signal (target same-sandbox))\n(allow sysctl-read)\n");
    // The root directory itself, so path lookups can start; nothing under it by this rule.
    p.push_str("(allow file-read* (literal \"/\"))\n");
    let _ = writeln!(p, "(allow file-read* process-exec {daemon} {})", read_only.join(" "));
    let _ = writeln!(p, "(allow file-read* file-write* process-exec {workspace} {temp})");
    // The PTY of the user's terminal and the usual character devices.
    p.push_str("(allow pseudo-tty)\n");
    p.push_str("(allow file-read* file-write* file-ioctl (literal \"/dev/ptmx\") (literal \"/dev/null\") ");
    p.push_str("(literal \"/dev/tty\") (regex #\"^/dev/ttys[0-9]+$\"))\n");
    if !protected.is_empty() {
        // After the workspace rule: the last match wins.
        let _ = writeln!(p, "(deny file-write* {})", protected.join(" "));
        // Seatbelt checks the paths a call names, not what lies under them, so renaming a
        // directory that holds a protected path would move it out from under its rule (write it
        // at the new name, rename it back). The directories between the workspace and each
        // protected path can't be renamed, removed or changed; files in them still can.
        let ancestors = protected_ancestors(spec)?;
        if !ancestors.is_empty() {
            let _ = writeln!(p, "(deny file-write* {})", ancestors.join(" "));
        }
    }
    if let Some(port) = spec.proxy_port {
        let _ = writeln!(p, "(allow network-outbound (remote tcp \"localhost:{port}\"))");
    }
    Ok(p)
}

/// `(literal …)` for each directory strictly between the workspace and a protected path in it.
fn protected_ancestors(spec: &ProfileSpec) -> Result<Vec<String>, BadPath> {
    let root = spec.workspace.to_str().unwrap_or_default().trim_end_matches('/');
    let mut dirs: Vec<String> = Vec::new();
    for path in &spec.protected {
        let Some(text) = path.to_str() else { continue };
        let Some(rest) = text.strip_prefix(root).filter(|r| r.starts_with('/')) else { continue };
        let mut dir = root.to_owned();
        let parts: Vec<&str> = rest[1..].split('/').collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            dir.push('/');
            dir.push_str(part);
            if !dirs.contains(&dir) {
                dirs.push(dir.clone());
            }
        }
    }
    dirs.iter().map(|d| literal(Path::new(d)).map(|l| format!("(literal {l})"))).collect()
}

/// The arguments for `sandbox-exec` (the program itself not included): the profile, then the
/// daemon to run under it.
pub fn command(spec: &ProfileSpec) -> Result<Vec<OsString>, BadPath> {
    Ok(vec!["-p".into(), profile(spec)?.into(), spec.daemon.clone().into_os_string()])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ProfileSpec {
        ProfileSpec {
            workspace: "/Users/me/project".into(),
            temp: "/private/var/folders/xx/breacher-1".into(),
            daemon: "/opt/breacher/bin/breacher-sandboxd".into(),
            read_only: SYSTEM_READ.iter().map(PathBuf::from).collect(),
            protected: vec!["/Users/me/project/.env".into()],
            proxy_port: Some(4567),
        }
    }

    /// The rules (one per line) that allow `op`.
    fn allowing<'a>(profile: &'a str, op: &str) -> Vec<&'a str> {
        profile.lines().filter(|l| l.starts_with("(allow ") && l.contains(op)).collect()
    }

    #[test]
    fn everything_is_denied_by_default() {
        let p = profile(&spec()).unwrap();
        let mut lines = p.lines();
        assert_eq!(lines.next(), Some("(version 1)"));
        assert_eq!(lines.next(), Some("(deny default)"), "deny default comes before every allow");
        assert!(!p.contains("(allow default)"));
        assert!(!p.contains("(import "), "no system profile pulls in broad allows");
    }

    #[test]
    fn only_the_workspace_and_temp_are_writable() {
        let p = profile(&spec()).unwrap();
        let writes: Vec<&str> = allowing(&p, "file-write*").into_iter().filter(|l| !l.contains("/dev/")).collect();
        assert_eq!(
            writes,
            ["(allow file-read* file-write* process-exec (subpath \"/Users/me/project\") \
             (subpath \"/private/var/folders/xx/breacher-1\"))"]
        );
        for dir in SYSTEM_READ {
            assert!(!writes[0].contains(dir), "{dir} is not writable");
        }
    }

    #[test]
    fn protected_paths_are_denied_writes_after_the_workspace_allows_them() {
        let p = profile(&spec()).unwrap();
        let lines: Vec<&str> = p.lines().collect();
        let allow = lines.iter().position(|l| l.contains("(subpath \"/Users/me/project\")")).unwrap();
        let deny = lines.iter().position(|l| *l == "(deny file-write* (subpath \"/Users/me/project/.env\"))");
        assert!(deny.is_some_and(|deny| deny > allow), "{p}");
    }

    #[test]
    fn a_protected_path_cannot_be_moved_out_from_under_its_rule() {
        let deep = ProfileSpec {
            protected: vec!["/Users/me/project/config/keys/prod.pem".into(), "/Users/me/project/config/.env".into()],
            ..spec()
        };
        let p = profile(&deep).unwrap();
        let rule = "(deny file-write* (literal \"/Users/me/project/config\") \
                    (literal \"/Users/me/project/config/keys\"))";
        let at = p.lines().position(|l| l == rule);
        let allow = p.lines().position(|l| l.contains("(subpath \"/Users/me/project\")")).unwrap();
        assert!(at.is_some_and(|at| at > allow), "{p}");
        // Not the workspace itself, nothing outside it, and nothing for a top-level file.
        assert!(!p.contains("(literal \"/Users/me/project\")"), "{p}");
        assert!(!p.contains("(literal \"/Users/me\")"), "{p}");
        let top = profile(&spec()).unwrap();
        assert_eq!(top.lines().filter(|l| l.starts_with("(deny file-write*")).count(), 1, "{top}");
        // A protected path in a sibling that only shares the workspace's name as a prefix.
        let sibling = ProfileSpec { protected: vec!["/Users/me/project2/a/b".into()], ..spec() };
        assert!(!profile(&sibling).unwrap().contains("(literal \"/Users/me/project2/a\")"));
    }

    #[test]
    fn the_network_reaches_only_the_proxy_port() {
        let p = profile(&spec()).unwrap();
        assert_eq!(allowing(&p, "network"), ["(allow network-outbound (remote tcp \"localhost:4567\"))"]);
        let off = profile(&ProfileSpec { proxy_port: None, ..spec() }).unwrap();
        assert!(allowing(&off, "network").is_empty(), "{off}");
    }

    #[test]
    fn a_path_cannot_inject_rules() {
        let sneaky = PathBuf::from("/Users/me/a\") (allow default) (\"b");
        let p = profile(&ProfileSpec { workspace: sneaky, ..spec() }).unwrap();
        assert!(p.contains("(subpath \"/Users/me/a\\\") (allow default) (\\\"b\")"), "{p}");
        assert!(!p.lines().any(|l| l.starts_with("(allow default)")));
        assert_eq!(literal(Path::new("/a\\b")).unwrap(), "\"/a\\\\b\"");
        for bad in ["/a\n(allow default)", "/a\0b", "/a\rb", "relative/path"] {
            assert!(profile(&ProfileSpec { workspace: bad.into(), ..spec() }).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_path_seatbelt_would_never_match_is_refused() {
        // Seatbelt compares resolved paths, so a protected path written another way would never
        // be denied: refuse it rather than emit a rule that silently does nothing.
        for bad in [
            "/Users/me/project/sub/../.env",
            "/Users/me/project/./.env",
            "/Users/me/project//.env",
            "/Users/me/project/.env/",
            "/tmp/project/.env",
            "/var/folders/xx/.env",
            "/etc/hosts",
        ] {
            let spec = ProfileSpec { protected: vec![bad.into()], ..spec() };
            assert!(profile(&spec).is_err(), "{bad:?}");
        }
        assert!(literal(Path::new("/private/tmp/project/.env")).is_ok());
        assert!(literal(Path::new("/Users/me/tmp/a..b")).is_ok());
    }

    #[test]
    fn the_command_runs_the_daemon_under_the_profile() {
        let args = command(&spec()).unwrap();
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], "-p");
        assert_eq!(args[1], OsString::from(profile(&spec()).unwrap()));
        assert_eq!(args[2], "/opt/breacher/bin/breacher-sandboxd");
    }
}
