//! The offensive toolkit bundle (Stage 18, #20): a bundle on the host is mounted read-only, its
//! tools run inside the sandbox and are reported, and nothing the agent runs can change them.
//! Linux only; skips loudly without bubblewrap.

#![cfg(target_os = "linux")]

mod common;

use std::path::Path;

use breacher_contracts::{Sandbox, ToolId};
use common::{Scratch, sh, sh_out};

/// Writes a bundle with one tool, `greet`, that prints `hi from the toolkit`. A shell writes the
/// script and closes it, so a process spawned elsewhere can't leave it open for writing when the
/// sandbox execs it ("Text file busy").
fn bundle(root: &Path) {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(root.join("manifest.json"), r#"{ "version": "test", "tools": [{ "id": "greet" }] }"#).unwrap();
    let greet = bin.join("greet");
    let written = std::process::Command::new("/bin/sh")
        .args(["-c", "printf '%s\\n' '#!/bin/sh' 'echo hi from the toolkit' > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(&greet)
        .status()
        .unwrap();
    assert!(written.success());
}

#[tokio::test]
async fn a_bundles_tools_run_inside_and_are_reported_and_read_only() {
    let scratch = Scratch::new("toolkit");
    let bundle_dir = scratch.workspace().parent().unwrap().join("toolkit-bundle");
    bundle(&bundle_dir);
    let mut config = common::config(&scratch.workspace());
    config.toolkit = Some(bundle_dir.clone());
    let Some(sb) = common::sandbox_with(config) else { return };

    // The sandbox reports the bundle's tools.
    assert_eq!(sb.capabilities().toolkit, vec![ToolId::new("greet")]);

    // The tool is on PATH and runs.
    assert_eq!(sh(&sb, "greet").await.1, "hi from the toolkit\n");
    assert_eq!(sh_out(&sb, "command -v greet").await.trim(), "/opt/breacher-toolkit/bin/greet");

    // The bundle is read-only from inside: a command can't change or add to it.
    assert_ne!(sh(&sb, "echo x >> /opt/breacher-toolkit/bin/greet").await.0, Some(0), "the tool must be read-only");
    assert_ne!(sh(&sb, "touch /opt/breacher-toolkit/bin/new").await.0, Some(0), "the bin must be read-only");
    // The host copy is untouched.
    assert_eq!(std::fs::read_to_string(bundle_dir.join("bin/greet")).unwrap().lines().count(), 2);

    let _ = std::fs::remove_dir_all(&bundle_dir);
}

#[tokio::test]
async fn without_a_bundle_there_is_no_toolkit() {
    let scratch = Scratch::new("no-toolkit");
    let Some(sb) = common::sandbox(&scratch.workspace()) else { return };
    assert!(sb.capabilities().toolkit.is_empty());
    assert_ne!(sh(&sb, "command -v greet").await.0, Some(0), "nothing extra is on PATH");
}

#[tokio::test]
async fn a_broken_bundle_leaves_the_sandbox_working_without_a_toolkit() {
    let scratch = Scratch::new("broken-toolkit");
    let broken = scratch.workspace().parent().unwrap().join("broken-bundle");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("manifest.json"), "not json").unwrap();
    let mut config = common::config(&scratch.workspace());
    config.toolkit = Some(broken.clone());
    let Some(sb) = common::sandbox_with(config) else { return };
    assert!(sb.capabilities().toolkit.is_empty(), "a broken bundle is ignored");
    assert_eq!(sh(&sb, "echo alive").await.1, "alive\n", "and the sandbox still works");
    let _ = std::fs::remove_dir_all(&broken);
}
