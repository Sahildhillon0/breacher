//! The container backend (D-175): the conformance suite and each guarantee, against a real
//! podman or docker. Needs `BREACHER_CONTAINER_DAEMON` (a static daemon, from
//! `scripts/build-static-daemon.sh`) and an image already on the machine
//! (`BREACHER_CONTAINER_IMAGE`, default `docker.io/library/debian:bookworm-slim`); skipped loudly
//! otherwise.

#![cfg(target_os = "linux")]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use breacher_contracts::{Outcome, Sandbox, SandboxAction};
use breacher_sandbox::bwrap::BwrapSandbox;
use breacher_sandbox::container::{self, Container};

use common::{KEPT, Scratch, sh, sh_out};

/// The engine, image and static daemon, or `None` after saying loudly what is missing.
fn setup() -> Option<(Container, PathBuf)> {
    let skip = |why: String| {
        eprintln!();
        eprintln!("==================================================================");
        eprintln!("SKIPPED: the container backend was NOT tested: {why}");
        eprintln!("==================================================================");
        None
    };
    let Some(daemon) = std::env::var_os("BREACHER_CONTAINER_DAEMON").map(PathBuf::from) else {
        return skip("set BREACHER_CONTAINER_DAEMON (scripts/build-static-daemon.sh builds one)".into());
    };
    let image =
        std::env::var("BREACHER_CONTAINER_IMAGE").unwrap_or_else(|_| "docker.io/library/debian:bookworm-slim".into());
    let path = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
    let env = ["XDG_RUNTIME_DIR", "HOME", "DOCKER_HOST", "CONTAINER_HOST"]
        .iter()
        .filter_map(|name| Some((name.to_string(), std::env::var_os(name)?)))
        .collect();
    match container::detect(container::HostOs::Linux, &path, env, &image, 2) {
        Ok(container) => Some((container, daemon)),
        Err(why) => skip(why),
    }
}

fn sandbox(workspace: &Path, container: &Container, daemon: &Path) -> BwrapSandbox {
    let mut config = common::config(workspace);
    config.daemon = daemon.to_path_buf();
    BwrapSandbox::in_container(config, container.clone()).expect("the container sandbox")
}

/// The id of the container `sb`'s daemon runs in, read from inside: the engine binds its own
/// `hostname` file, whose host path names the container.
async fn container_id(sb: &BwrapSandbox) -> String {
    let mounts = sh_out(sb, "cat /proc/self/mountinfo").await;
    let line = mounts.lines().find(|l| l.contains(" /etc/hostname ")).expect("the hostname mount");
    line.split(|c: char| !c.is_ascii_hexdigit())
        .find(|part| part.len() == 64)
        .unwrap_or_else(|| panic!("no container id in {line}"))
        .to_string()
}

/// Whether the engine still has the container `id`, running or not.
fn exists(container: &Container, id: &str) -> bool {
    container.command().args(["container", "inspect", id]).output().expect("inspect").status.success()
}

#[tokio::test]
async fn container_sandbox_conforms() {
    let Some((container, daemon)) = setup() else { return };
    let scratches = Mutex::new(Vec::new());
    breacher_contracts::conformance::sandbox::run(|| -> BwrapSandbox {
        let scratch = Scratch::new("container-conformance");
        let sandbox = sandbox(&scratch.workspace(), &container, &daemon);
        scratches.lock().unwrap().push(scratch);
        sandbox
    })
    .await;
}

#[tokio::test]
async fn the_container_holds_every_guarantee() {
    let Some((container, daemon)) = setup() else { return };
    let scratch = Scratch::new("container-guarantees");
    let ws = scratch.workspace();
    std::fs::create_dir_all(ws.join(KEPT)).unwrap();
    std::fs::write(ws.join(KEPT).join("keep.txt"), "kept\n").unwrap();
    let sb = sandbox(&ws, &container, &daemon);
    sb.protect(vec![format!("{KEPT}/**")]).await.expect("protect");
    let caps = sb.capabilities();
    assert!(caps.backend.starts_with(&format!("container ({})", container.engine.name())), "{caps:?}");

    // No network: only loopback, and nothing answers outside.
    let links = sh_out(&sb, "cat /proc/net/dev").await;
    assert!(!links.lines().skip(2).any(|l| !l.trim_start().starts_with("lo:")), "only lo: {links}");

    // A read-only root, and writes only in the workspace and the scratch mounts.
    let (code, _, _) = sh(&sb, "touch /etc/breacher-x || touch /usr/breacher-x || touch /breacher-x").await;
    assert_ne!(code, Some(0), "the root must be read-only");
    let (code, _, _) = sh(&sb, "echo hi > /workspace/made && echo t > /tmp/t").await;
    assert_eq!(code, Some(0));
    assert_eq!(std::fs::read_to_string(ws.join("made")).unwrap(), "hi\n", "the workspace is the real folder");

    // Protected paths stay read-only from commands.
    let (code, _, _) = sh(&sb, &format!("echo bad > {KEPT}/keep.txt")).await;
    assert_ne!(code, Some(0), "protected path written");
    let (code, _, _) = sh(&sb, &format!("mv {KEPT} moved")).await;
    assert_ne!(code, Some(0), "protected path moved");
    assert_eq!(std::fs::read_to_string(ws.join(KEPT).join("keep.txt")).unwrap(), "kept\n");

    // Landlock and seccomp are on inside the container, as under bubblewrap.
    assert!(sb.capabilities().isolated, "{:?}", sb.capabilities());

    // No capabilities, no new privileges, not root.
    let status = sh_out(&sb, "cat /proc/self/status").await;
    let field =
        |name: &str| status.lines().find_map(|l| l.strip_prefix(name)).map(str::trim).unwrap_or_default().to_string();
    assert_eq!(field("CapEff:"), "0000000000000000", "{status}");
    assert_eq!(field("CapBnd:"), "0000000000000000", "{status}");
    assert_eq!(field("NoNewPrivs:"), "1", "{status}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata(&ws).unwrap().uid().to_string();
        assert_eq!(sh_out(&sb, "id -u").await.trim(), owner, "commands run as the workspace's owner");
    }

    // The workspace's owner owns what the container writes.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata(&ws).unwrap().uid();
        assert_eq!(std::fs::metadata(ws.join("made")).unwrap().uid(), owner);
    }

    // The container goes when the sandbox does.
    let id = container_id(&sb).await;
    assert!(exists(&container, &id), "the container while it runs");
    // The daemon sets no_new_privs on itself too, so the engine's own setting is checked apart.
    let opts = container
        .command()
        .args(["container", "inspect", "--format", "{{.HostConfig.SecurityOpt}}", &id])
        .output()
        .expect("inspect");
    let opts = String::from_utf8_lossy(&opts.stdout);
    assert!(opts.contains("no-new-privileges"), "{opts}");
    // Landlock and the user's ids already stop writes to the root, so the flag is checked apart.
    let ro = container
        .command()
        .args(["container", "inspect", "--format", "{{.HostConfig.ReadonlyRootfs}}", &id])
        .output()
        .expect("inspect");
    assert_eq!(String::from_utf8_lossy(&ro.stdout).trim(), "true", "a read-only root");
    drop(sb);
    assert!(!exists(&container, &id), "the container was left behind");
}

#[tokio::test]
async fn a_killed_daemons_container_is_removed() {
    let Some((container, daemon)) = setup() else { return };
    let scratch = Scratch::new("container-kill");
    let sb = sandbox(&scratch.workspace(), &container, &daemon);
    let first = container_id(&sb).await;
    // Killed from outside (the daemon is PID 1, which ignores signals from inside): `--rm` removes
    // it, and the next call starts a new container.
    let killed = container.command().args(["kill", &first]).output().expect("kill");
    assert!(killed.status.success(), "{killed:?}");
    let _ = common::run(&sb, SandboxAction::ListDir { path: ".".into() }).await;
    let second = container_id(&sb).await;
    assert_ne!(first, second, "a new container");
    assert!(!exists(&container, &first), "the killed container is gone");
    drop(sb);
    assert!(!exists(&container, &second), "the container goes with the sandbox");
}

#[tokio::test]
async fn a_workspace_path_with_spaces_quotes_and_colons_mounts_exactly() {
    let Some((container, daemon)) = setup() else { return };
    let scratch = Scratch::new("container-odd");
    let odd = scratch.base.join("a b:c='d");
    std::fs::create_dir_all(&odd).unwrap();
    let sb = sandbox(&odd, &container, &daemon);
    match common::run(&sb, common::exec("echo ok > here && ls /workspace")).await.expect("exec").outcome {
        Outcome::Exec { exit_code: Some(0), stdout, .. } => assert_eq!(stdout, "here\n"),
        other => panic!("{other:?}"),
    }
    assert!(odd.join("here").is_file());
    drop(sb);

    let bad = scratch.base.join("x,readonly=false");
    std::fs::create_dir_all(&bad).unwrap();
    let sb = sandbox(&bad, &container, &daemon);
    let err = sb.health().await.expect_err("a comma must be refused");
    assert!(err.to_string().contains("can't be passed"), "{err}");
}
