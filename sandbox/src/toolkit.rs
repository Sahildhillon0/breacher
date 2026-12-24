//! The offensive toolkit bundle (Stage 18, #20): tools provisioned inside the sandbox from a
//! prebuilt bundle on the host, mounted read-only.
//!
//! The bundle is built by `packaging/toolkit`; the harness verifies the download and extracts it
//! under the data directory. Here it is only read and mounted, so the agent's commands can run the
//! tools but nothing can change them. A bundle is a directory with a `manifest.json` and a `bin/`
//! of executables:
//!
//! ```text
//! <bundle>/
//!   manifest.json   { "version": "...", "tools": [ { "id": "ffuf" }, ... ] }
//!   bin/            the executables, put on PATH
//!   <tool files>/   anything a tool needs beside its launcher
//! ```

use std::path::{Path, PathBuf};

use breacher_contracts::{ToolId, ToolkitPreset, ToolkitProfile};
use serde::Deserialize;

/// Where a bundle is mounted inside the sandbox; its `bin/` goes first on `PATH`.
pub(crate) const INSIDE: &str = "/opt/breacher-toolkit";

/// The tools a preset starts with (#20). A profile names only its preset; the concrete set is
/// decided here, in the sandbox, over the tools Breacher can provide — the bundle (ffuf, sqlmap,
/// nuclei, httpx, gobuster, feroxbuster) and the install-at-setup tools (pwntools, binwalk, gdb,
/// pwndbg, radare2, john, nmap, ghidra). A tool a given host lacks is simply never advertised.
pub fn preset_tools(preset: ToolkitPreset) -> &'static [&'static str] {
    match preset {
        ToolkitPreset::Web => &["httpx", "ffuf", "gobuster", "feroxbuster", "sqlmap", "nuclei"],
        ToolkitPreset::Pwn => &["pwntools", "gdb", "pwndbg"],
        ToolkitPreset::Crypto => &["pwntools", "john"],
        ToolkitPreset::Rev => &["radare2", "ghidra", "gdb", "pwndbg", "binwalk"],
        ToolkitPreset::Forensics => &["binwalk", "john"],
        ToolkitPreset::Bounty => &["nmap", "httpx", "ffuf", "gobuster", "feroxbuster", "nuclei", "sqlmap"],
        ToolkitPreset::Minimal => &["httpx", "ffuf", "nmap"],
    }
}

/// The tools an engagement's toolkit profile selects (#20): its preset's set, then the profile's
/// `add`, with everything in `remove` left out. Order is the preset then the additions; duplicates
/// are dropped.
pub fn resolve(profile: &ToolkitProfile) -> Vec<ToolId> {
    let mut out: Vec<ToolId> = Vec::new();
    for name in preset_tools(profile.preset) {
        let id = ToolId::new(*name);
        if !out.contains(&id) {
            out.push(id);
        }
    }
    for id in &profile.add {
        if !out.contains(id) {
            out.push(id.clone());
        }
    }
    out.retain(|id| !profile.remove.contains(id));
    out
}

/// A bundle's `manifest.json`.
#[derive(Debug, Deserialize)]
struct Manifest {
    /// The bundle's version, for the log.
    version: String,
    /// The tools it provides.
    tools: Vec<ManifestTool>,
}

#[derive(Debug, Deserialize)]
struct ManifestTool {
    /// The tool's id, e.g. `ffuf`, matching a [`ToolId`].
    id: String,
}

/// A toolkit bundle on the host: its directory and the tools it provides.
#[derive(Debug, Clone)]
pub(crate) struct Toolkit {
    root: PathBuf,
    tools: Vec<ToolId>,
}

impl Toolkit {
    /// Reads the bundle at `root`. `None`, with a line in the log, when there is no readable
    /// manifest: a missing or broken bundle leaves the sandbox without a toolkit rather than
    /// keeping it from starting.
    pub(crate) fn load(root: &Path) -> Option<Self> {
        let manifest = match read_manifest(root) {
            Ok(manifest) => manifest,
            Err(why) => {
                tracing::warn!("the toolkit bundle at {} can't be used: {why}", root.display());
                return None;
            }
        };
        let tools: Vec<ToolId> = manifest.tools.into_iter().map(|tool| ToolId::new(tool.id)).collect();
        tracing::info!("toolkit {} with {} tools at {}", manifest.version, tools.len(), root.display());
        Some(Self { root: root.to_path_buf(), tools })
    }

    /// The bundle's directory on the host, mounted read-only into the sandbox.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The tools the bundle provides.
    pub(crate) fn ids(&self) -> &[ToolId] {
        &self.tools
    }
}

fn read_manifest(root: &Path) -> Result<Manifest, String> {
    let bytes = std::fs::read(root.join("manifest.json")).map_err(|err| err.to_string())?;
    serde_json::from_slice(&bytes).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle(tag: &str, manifest: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("breacher-toolkit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("manifest.json"), manifest).unwrap();
        dir
    }

    #[test]
    fn a_manifest_gives_the_tools_and_the_root() {
        let dir = bundle("ok", r#"{ "version": "2026.01", "tools": [{ "id": "ffuf" }, { "id": "sqlmap" }] }"#);
        let toolkit = Toolkit::load(&dir).expect("loads");
        assert_eq!(toolkit.ids(), [ToolId::new("ffuf"), ToolId::new("sqlmap")]);
        assert_eq!(toolkit.root(), dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_broken_bundle_is_none() {
        assert!(Toolkit::load(Path::new("/no/such/toolkit")).is_none());
        let dir = bundle("broken", "not json");
        assert!(Toolkit::load(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_preset_resolves_to_its_own_tools() {
        let web = resolve(&ToolkitProfile::preset(ToolkitPreset::Web));
        assert!(web.contains(&ToolId::new("ffuf")) && web.contains(&ToolId::new("sqlmap")));
        assert!(!web.contains(&ToolId::new("gdb")), "web shouldn't carry a debugger");
        let pwn = resolve(&ToolkitProfile::preset(ToolkitPreset::Pwn));
        assert!(pwn.contains(&ToolId::new("pwntools")) && pwn.contains(&ToolId::new("gdb")));
    }

    #[test]
    fn add_and_remove_adjust_the_preset() {
        let profile = ToolkitProfile {
            preset: ToolkitPreset::Pwn,
            add: vec![ToolId::new("ghidra"), ToolId::new("gdb")], // gdb already present: no duplicate
            remove: vec![ToolId::new("pwndbg")],
        };
        let got = resolve(&profile);
        assert!(got.contains(&ToolId::new("ghidra")));
        assert!(!got.contains(&ToolId::new("pwndbg")));
        assert_eq!(got.iter().filter(|id| *id == &ToolId::new("gdb")).count(), 1);
    }
}
