//! The offensive-tools installer wizard (`/tools`, Stage 20): a checklist of which toolkit tools
//! are installed and which are missing, with a keypress to install the missing OS tools on the
//! host. It is shown once on first run and re-opened anytime with `/tools`.
//!
//! Three groups are detected:
//!  - the install-at-setup OS tools (`packaging/toolkit/setup.sh`): nmap, gdb, pwndbg, radare2,
//!    john, binwalk, pwntools and (with `--ghidra`) Ghidra, present if their command is on a
//!    standard system path or the setup marker records them (reusing [`crate::toolkit`]);
//!  - the reproducible toolkit bundle (`packaging/toolkit/build.sh`), present when an unpacked
//!    bundle with a `manifest.json` is under the data directory or `BREACHER_TOOLKIT_DIR`;
//!  - the MCP runtime dependencies (node/npx, uv/uvx, docker), present if on `PATH`.
//!
//! Only the OS-tools install runs from here (by suspending the TUI and running `setup.sh` with
//! sudo, in `tui.rs`); the bundle build and the MCP-dependency installs are shown as notes.

use std::path::{Path, PathBuf};

/// Which group a tool belongs to, so the view and the installer can tell them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    /// The install-at-setup OS tools (`packaging/toolkit/setup.sh`).
    Os,
    /// The reproducible toolkit bundle (`packaging/toolkit/build.sh`), mounted read-only.
    Bundle,
    /// What MCP servers need to run: node/npx, uv/uvx, docker.
    Mcp,
}

/// One tool (or dependency) and whether it is present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tool {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) present: bool,
}

/// The tools wizard's state: whether it is open, how far it is scrolled, the last detection, and
/// what the last action said.
#[derive(Debug, Default)]
pub(crate) struct ToolsView {
    pub(crate) open: bool,
    /// Rows scrolled down (`pgup`/`pgdn`), when the checklist is too long for the screen.
    pub(crate) scroll: usize,
    /// The groups, each with its tools, from the last detection. Empty until first detected.
    pub(crate) groups: Vec<(Group, Vec<Tool>)>,
    /// What the last install or action said, shown under the checklist.
    pub(crate) note: Option<String>,
    /// Whether detection has run at least once (so the status line and empties read right).
    pub(crate) detected: bool,
}

impl ToolsView {
    /// Opens the view and detects afresh.
    pub(crate) fn open(&mut self) {
        self.open = true;
        self.scroll = 0;
        self.note = None;
        self.refresh();
    }

    /// Re-runs detection, keeping any note (the install action sets one).
    pub(crate) fn refresh(&mut self) {
        self.groups = detect_groups();
        self.detected = true;
    }

    /// How many OS tools are missing (only the install-at-setup group).
    pub(crate) fn missing_os(&self) -> usize {
        self.groups
            .iter()
            .filter(|(group, _)| *group == Group::Os)
            .flat_map(|(_, tools)| tools)
            .filter(|tool| !tool.present)
            .count()
    }

    /// Whether the install key should be offered: the host is Linux and some OS tool is missing.
    /// Elsewhere the toolkit can't be installed, so the key is not shown.
    pub(crate) fn can_install(&self) -> bool {
        cfg!(target_os = "linux") && self.missing_os() > 0
    }
}

/// The status bar's tools part: `tools: N missing`, counted across the detected groups, or `None`
/// when nothing has been detected yet or everything is present (so nothing is drawn).
pub(crate) fn status(view: &ToolsView) -> Option<String> {
    if !view.detected {
        return None;
    }
    let missing = view.groups.iter().flat_map(|(_, tools)| tools).filter(|tool| !tool.present).count();
    (missing > 0).then(|| format!("tools: {missing} missing"))
}

/// A group's heading and an optional note under it, for the view.
pub(crate) fn group_text(group: Group) -> (&'static str, Option<&'static str>) {
    match group {
        Group::Os => ("OS tools — installed by packaging/toolkit/setup.sh (sudo)", None),
        Group::Bundle => (
            "Toolkit bundle — built by packaging/toolkit/build.sh, mounted read-only",
            Some(
                "Build it with packaging/toolkit/build.sh, then set BREACHER_TOOLKIT_DIR (or BREACHER_TOOLKIT_BUNDLE + its SHA-256).",
            ),
        ),
        Group::Mcp => (
            "MCP runtime dependencies — for MCP servers",
            Some(
                "Install from nodejs.org (node/npx), astral.sh/uv (uv/uvx) or docker.com. Breacher registers MCP servers separately.",
            ),
        ),
    }
}

/// The install-at-setup OS tools, each as `(id, label)`. The id is what `setup.sh` records; the
/// command checked on PATH is mapped from it (pwntools → `pwn`, ghidra → `ghidraRun`).
const OS_TOOLS: [(&str, &str); 8] = [
    ("nmap", "nmap — port and service scanner"),
    ("gdb", "gdb — debugger"),
    ("pwndbg", "pwndbg — gdb exploitation plugin"),
    ("radare2", "radare2 — reverse engineering"),
    ("john", "john — password cracker"),
    ("binwalk", "binwalk — firmware and file carving"),
    ("pwntools", "pwntools — exploit development (pwn)"),
    ("ghidra", "ghidra — decompiler (ghidraRun; install with g)"),
];

/// The MCP runtime dependencies, each as `(id, label, candidate commands)`. Present if any of the
/// candidate commands is on PATH.
const MCP_DEPS: [(&str, &str, &[&str]); 3] = [
    ("node", "node / npx — Node.js MCP servers", &["npx", "node"]),
    ("uv", "uv / uvx — Python MCP servers", &["uvx", "uv"]),
    ("docker", "docker — containerized MCP servers", &["docker"]),
];

/// Detects every group afresh.
fn detect_groups() -> Vec<(Group, Vec<Tool>)> {
    let os = OS_TOOLS
        .iter()
        .map(|(id, label)| Tool { id: (*id).into(), label: (*label).into(), present: os_present(id) })
        .collect();
    let bundle = vec![Tool {
        id: "bundle".into(),
        label: "an unpacked toolkit bundle (manifest.json)".into(),
        present: bundle_present(),
    }];
    let mcp = MCP_DEPS
        .iter()
        .map(|(id, label, bins)| Tool {
            id: (*id).into(),
            label: (*label).into(),
            present: bins.iter().any(|bin| on_system_path(bin)),
        })
        .collect();
    vec![(Group::Os, os), (Group::Bundle, bundle), (Group::Mcp, mcp)]
}

/// Whether an install-at-setup OS tool is present (reusing [`crate::toolkit`] on Linux; elsewhere
/// the Linux toolkit can't be installed, so it is never present).
#[cfg(target_os = "linux")]
fn os_present(id: &str) -> bool {
    crate::toolkit::os_tool_present(id)
}

#[cfg(not(target_os = "linux"))]
fn os_present(_id: &str) -> bool {
    false
}

/// Whether an unpacked toolkit bundle is available (a directory with a `manifest.json`).
#[cfg(target_os = "linux")]
fn bundle_present() -> bool {
    data_root().map(|data| crate::toolkit::bundle_present(&data)).unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn bundle_present() -> bool {
    false
}

/// Whether a command is on `PATH`, with Windows' executable extensions. Mirrors the doctor's check,
/// but for the MCP dependencies, which are the same on every OS.
fn on_system_path(program: &str) -> bool {
    let names: Vec<String> = if cfg!(windows) {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT".into());
        exts.split(';').filter(|ext| !ext.is_empty()).map(|ext| format!("{program}{}", ext.to_lowercase())).collect()
    } else {
        vec![program.to_string()]
    };
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| names.iter().any(|name| dir.join(name).is_file()))
}

/// Breacher's data directory (`<data>/breacher`), where toolkit bundles are unpacked. Used for
/// bundle detection, which only looks for Linux toolkit bundles.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn data_root() -> Option<PathBuf> {
    crate::paths::data_dir(crate::paths::Platform::current(), &|name| std::env::var_os(name))
        .map(|dir| dir.join("breacher"))
}

/// Finds `packaging/toolkit/setup.sh` so the installer can run it: searches the current directory's
/// ancestors, then the executable's, for the first that holds it. `None` when Breacher isn't run
/// from (or beside) the Breacher repository.
pub(crate) fn setup_script() -> Option<PathBuf> {
    let rel = Path::new("packaging").join("toolkit").join("setup.sh");
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        roots.extend(exe.ancestors().map(Path::to_path_buf));
    }
    for root in roots {
        for dir in root.ancestors() {
            let candidate = dir.join(&rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(id: &str, present: bool) -> Tool {
        Tool { id: id.into(), label: id.into(), present }
    }

    fn view(groups: Vec<(Group, Vec<Tool>)>) -> ToolsView {
        ToolsView { detected: true, groups, ..ToolsView::default() }
    }

    #[test]
    fn the_status_counts_missing_tools_and_is_none_when_none_or_undetected() {
        assert_eq!(status(&ToolsView::default()), None, "nothing detected yet: nothing shown");
        let v = view(vec![
            (Group::Os, vec![tool("nmap", true), tool("gdb", false)]),
            (Group::Mcp, vec![tool("docker", false)]),
        ]);
        assert_eq!(status(&v).as_deref(), Some("tools: 2 missing"));
        let all_there = view(vec![(Group::Os, vec![tool("nmap", true)])]);
        assert_eq!(status(&all_there), None, "everything present: nothing shown");
    }

    #[test]
    fn missing_os_counts_only_the_os_group() {
        let v = view(vec![
            (Group::Os, vec![tool("nmap", true), tool("gdb", false)]),
            (Group::Mcp, vec![tool("docker", false)]),
        ]);
        assert_eq!(v.missing_os(), 1, "the missing docker is not an OS tool");
    }

    #[test]
    fn install_is_offered_only_on_linux_with_a_missing_os_tool() {
        let mut v = view(vec![(Group::Os, vec![tool("nmap", true)])]);
        assert!(!v.can_install(), "nothing missing: no install key");
        v.groups = vec![(Group::Os, vec![tool("nmap", false)])];
        assert_eq!(v.can_install(), cfg!(target_os = "linux"), "install runs on Linux only");
    }

    #[test]
    fn detection_fills_the_three_groups() {
        let groups = detect_groups();
        let kinds: Vec<Group> = groups.iter().map(|(group, _)| *group).collect();
        assert_eq!(kinds, [Group::Os, Group::Bundle, Group::Mcp]);
        assert_eq!(groups[0].1.len(), OS_TOOLS.len(), "every OS tool is listed");
    }

    #[test]
    fn the_setup_script_is_found_from_the_repository() {
        // The tests run inside the Breacher repository, which has packaging/toolkit/setup.sh.
        assert!(setup_script().is_some(), "setup.sh is found from the crate's directory");
    }
}
