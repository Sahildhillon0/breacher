//! Getting the offensive-toolkit bundle ready on the host (Stage 18, #20).
//!
//! The sandbox mounts a bundle read-only (see `breacher_sandbox`); this puts one there. A bundle is
//! a `.tar.gz` built by `packaging/toolkit/build.sh`, named `breacher-toolkit-<version>-<target>`,
//! with a known SHA-256. Here it is verified against that hash and unpacked once under the data
//! directory; a later build downloads it from the release when it isn't already there.
//!
//! Verifying catches a damaged or swapped download. A bundle already unpacked (its `manifest.json`
//! present) is trusted and reused, so setup is paid once.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Where bundles are unpacked: `<data>/toolkit/<name>/`.
pub(crate) fn dir(data: &Path, name: &str) -> PathBuf {
    data.join("toolkit").join(name)
}

/// Ensures the bundle `name` from the archive at `tarball` is unpacked under `data` and returns its
/// directory. The archive must hash to `sha256` (lower-case hex). An already-unpacked bundle (its
/// `manifest.json` present) is reused without reading the archive.
///
/// It unpacks into a new folder beside the target and swaps it in, so a half-written bundle is
/// never mounted and two Breachers setting up at once don't tread on each other.
pub(crate) fn install(data: &Path, name: &str, tarball: &Path, sha256: &str) -> Result<PathBuf, String> {
    let dest = dir(data, name);
    if dest.join("manifest.json").is_file() {
        return Ok(dest);
    }
    let bytes = std::fs::read(tarball).map_err(|err| format!("can't read {}: {err}", tarball.display()))?;
    let got: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if got != sha256 {
        return Err(format!("the toolkit bundle's checksum doesn't match (got {got}): it was not used"));
    }
    std::fs::create_dir_all(dest.parent().unwrap_or(&dest))
        .map_err(|err| format!("can't make the toolkit directory: {err}"))?;
    let work = staging(&dest)?;
    let result = unpack_and_swap(tarball, &work, name, &dest);
    let _ = std::fs::remove_dir_all(&work);
    result.map(|()| dest)
}

/// A new, empty folder beside `dest` to unpack in; on Unix the owner's only (0700).
fn staging(dest: &Path) -> Result<PathBuf, String> {
    let parent = dest.parent().ok_or("the toolkit directory has no parent")?;
    for attempt in 0..16u32 {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
        let path = parent.join(format!(".breacher-toolkit-{}-{nanos:08x}-{attempt}", std::process::id()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("can't make a folder to unpack the toolkit in: {err}")),
        }
    }
    Err("couldn't make a folder to unpack the toolkit in".into())
}

/// Unpacks the archive with the system `tar` (which reads `.tar.gz` everywhere) and moves the
/// bundle it holds (`<work>/<name>/`) to `dest`. Fails if the archive doesn't hold that directory
/// with a manifest.
fn unpack_and_swap(tarball: &Path, work: &Path, name: &str, dest: &Path) -> Result<(), String> {
    let status = std::process::Command::new("tar")
        .arg("-xf")
        .arg(tarball)
        .arg("-C")
        .arg(work)
        .status()
        .map_err(|err| format!("couldn't run tar: {err}"))?;
    if !status.success() {
        return Err("tar couldn't unpack the toolkit bundle".into());
    }
    let unpacked = work.join(name);
    if !unpacked.join("manifest.json").is_file() {
        return Err(format!("the toolkit bundle has no {name}/manifest.json"));
    }
    // A leftover from a failed earlier try, if any, goes first.
    let _ = std::fs::remove_dir_all(dest);
    std::fs::rename(&unpacked, dest).map_err(|err| format!("couldn't put the toolkit in place: {err}"))
}

/// The toolkit bundle to mount, from the environment, or `None`. Interim until it is a release the
/// harness downloads and a `config.toml` setting; the environment keeps the project's style.
///  - `BREACHER_TOOLKIT_DIR`: an already-unpacked bundle directory, used as it is.
///  - `BREACHER_TOOLKIT_BUNDLE` + `BREACHER_TOOLKIT_SHA256`: a `.tar.gz` and its hash, verified and
///    unpacked under `data`.
///
/// A problem is logged and leaves the sandbox without a toolkit, never keeping it from starting.
pub(crate) fn configured(data: &Path) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("BREACHER_TOOLKIT_DIR") {
        let dir = PathBuf::from(dir);
        if dir.join("manifest.json").is_file() {
            return Some(dir);
        }
        tracing::warn!("BREACHER_TOOLKIT_DIR has no manifest.json: {}", dir.display());
        return None;
    }
    let bundle = PathBuf::from(std::env::var_os("BREACHER_TOOLKIT_BUNDLE")?);
    let sha = std::env::var("BREACHER_TOOLKIT_SHA256").ok()?;
    let Some(name) = bundle.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".tar.gz")) else {
        tracing::warn!("BREACHER_TOOLKIT_BUNDLE isn't a .tar.gz: {}", bundle.display());
        return None;
    };
    match install(data, name, &bundle, sha.trim()) {
        Ok(dir) => Some(dir),
        Err(why) => {
            tracing::warn!("the toolkit is off: {why}");
            None
        }
    }
}

/// Where `setup.sh` records the install-at-setup tools it installed (#20).
const SETUP_MARKER: &str = "/usr/local/share/breacher/toolkit-setup.json";

#[derive(serde::Deserialize)]
struct SetupMarker {
    tools: Vec<String>,
}

/// The install-at-setup tools (#20) `setup.sh` recorded, kept to those whose command is on PATH
/// right now. The presence check means a stale marker, or a container image that differs from this
/// host, doesn't make us claim a tool that isn't really there. Empty when nothing was set up.
pub(crate) fn setup_tools() -> Vec<breacher_contracts::ToolId> {
    let Ok(text) = std::fs::read_to_string(SETUP_MARKER) else {
        return Vec::new();
    };
    let Ok(marker) = serde_json::from_str::<SetupMarker>(&text) else {
        return Vec::new();
    };
    marker.tools.into_iter().filter(|id| on_path(binary_for(id))).map(breacher_contracts::ToolId::new).collect()
}

/// Whether an install-at-setup tool (#20) is available right now: its command is on a standard
/// system path, or the setup marker records it. Used by the tools wizard (`/tools`, Stage 20).
pub(crate) fn os_tool_present(id: &str) -> bool {
    on_path(binary_for(id)) || recorded(id)
}

/// Whether the setup marker lists `id` among the tools it installed.
fn recorded(id: &str) -> bool {
    std::fs::read_to_string(SETUP_MARKER)
        .ok()
        .and_then(|text| serde_json::from_str::<SetupMarker>(&text).ok())
        .is_some_and(|marker| marker.tools.iter().any(|tool| tool == id))
}

/// Whether an unpacked toolkit bundle (a directory with a `manifest.json`) is available: one named
/// by `BREACHER_TOOLKIT_DIR`, or any under `<data>/toolkit`. Used by the tools wizard (`/tools`).
pub(crate) fn bundle_present(data: &Path) -> bool {
    if let Some(dir) = std::env::var_os("BREACHER_TOOLKIT_DIR") {
        if PathBuf::from(dir).join("manifest.json").is_file() {
            return true;
        }
    }
    std::fs::read_dir(data.join("toolkit"))
        .map(|entries| entries.flatten().any(|entry| entry.path().join("manifest.json").is_file()))
        .unwrap_or(false)
}

/// The command a tool id provides, when it isn't the id itself.
fn binary_for(id: &str) -> &str {
    match id {
        "pwntools" => "pwn",
        "ghidra" => "ghidraRun",
        other => other,
    }
}

fn on_path(binary: &str) -> bool {
    ["/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .iter()
        .any(|base| Path::new(base).join(binary).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_ids_map_to_their_commands() {
        assert_eq!(binary_for("pwntools"), "pwn");
        assert_eq!(binary_for("ghidra"), "ghidraRun");
        assert_eq!(binary_for("nmap"), "nmap");
    }

    /// A tiny bundle archive (`<name>/manifest.json` + `<name>/bin/greet`) and its sha256.
    fn make_bundle(name: &str) -> (PathBuf, PathBuf, String) {
        let base = std::env::temp_dir().join(format!("breacher-tk-src-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bundle = base.join(name);
        std::fs::create_dir_all(bundle.join("bin")).unwrap();
        std::fs::write(bundle.join("manifest.json"), r#"{"version":"t","tools":[{"id":"greet"}]}"#).unwrap();
        std::fs::write(bundle.join("bin/greet"), "#!/bin/sh\necho hi\n").unwrap();
        let tarball = base.join(format!("{name}.tar.gz"));
        let ok = std::process::Command::new("tar")
            .arg("-czf")
            .arg(&tarball)
            .arg("-C")
            .arg(&base)
            .arg(name)
            .status()
            .unwrap();
        assert!(ok.success(), "tar must be available for this test");
        let sha: String = Sha256::digest(std::fs::read(&tarball).unwrap()).iter().map(|b| format!("{b:02x}")).collect();
        (base, tarball, sha)
    }

    #[test]
    fn a_verified_bundle_is_unpacked_and_reused() {
        let name = "breacher-toolkit-t-x";
        let (src, tarball, sha) = make_bundle(name);
        let data = std::env::temp_dir().join(format!("breacher-tk-data-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);

        let out = install(&data, name, &tarball, &sha).expect("installs");
        assert_eq!(out, dir(&data, name));
        assert!(out.join("manifest.json").is_file() && out.join("bin/greet").is_file());

        // Reused without the archive: it works even once the archive is gone.
        std::fs::remove_file(&tarball).unwrap();
        assert_eq!(install(&data, name, &tarball, &sha).expect("reuses"), out);

        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_wrong_checksum_is_refused_and_nothing_is_left() {
        let name = "breacher-toolkit-bad-x";
        let (src, tarball, _sha) = make_bundle(name);
        let data = std::env::temp_dir().join(format!("breacher-tk-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let err = install(&data, name, &tarball, &"0".repeat(64)).unwrap_err();
        assert!(err.contains("checksum doesn't match"), "{err}");
        assert!(!dir(&data, name).exists(), "a refused bundle leaves nothing");
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&data);
    }
}
