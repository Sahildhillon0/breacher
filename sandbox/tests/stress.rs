//! What working in a directory costs: commands, floods of output, jobs, checkpoints and the repo
//! map on a large workspace. By hand:
//!
//! ```text
//! cargo test --release -p breacher-sandbox --test stress -- --ignored --nocapture --test-threads 1
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use breacher_contracts::{ActionId, Outcome, Sandbox, SandboxAction};
use breacher_sandbox::checkpoint::{CheckpointConfig, DEFAULT_CAP};
use breacher_sandbox::host::{HostConfig, HostSandbox};
use breacher_sandbox::{JobLimits, LspConfig};

/// What the controller asks the repo map to leave out in a real session (its `sensitive.rs`).
const EXCLUDE: [&str; 27] = [
    "**/.env",
    "**/.env.*",
    "**/*.pem",
    "**/*.key",
    "**/*.p12",
    "**/*.pfx",
    "**/*.jks",
    "**/*.keystore",
    "**/*.ppk",
    "**/*.kdbx",
    "**/*.tfvars",
    "**/*.tfstate",
    "**/id_*",
    "**/.npmrc",
    "**/.pypirc",
    "**/.netrc",
    "**/_netrc",
    "**/.git-credentials",
    "**/.pgpass",
    "**/.htpasswd",
    "**/credentials",
    "**/*credentials.json",
    "**/secrets.*",
    "**/.secrets",
    "**/kubeconfig",
    "**/.kube/config",
    "**/.docker/config.json",
];

fn ms(name: &str, took: Duration) {
    println!("STRESS {name} = {:.3} ms", took.as_secs_f64() * 1e3);
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("breacher-stress-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("work")).unwrap();
        Self(dir)
    }

    fn work(&self) -> PathBuf {
        self.0.join("work")
    }

    fn sandbox(&self) -> HostSandbox {
        self.sandbox_storing_in("checkpoints")
    }

    fn sandbox_storing_in(&self, store: &str) -> HostSandbox {
        HostSandbox::new(HostConfig {
            root: self.work(),
            hidden_env: Vec::new(),
            jobs: JobLimits::default(),
            shell: None,
            checkpoints: Some(CheckpointConfig { dir: self.0.join(store), cap: DEFAULT_CAP }),
            lsp: LspConfig::default(),
        })
        .unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `files` Rust files of about 2 KiB, 100 to a folder.
fn fill(root: &Path, files: usize) {
    for n in 0..files {
        let dir = root.join(format!("src/d{}", n / 100));
        std::fs::create_dir_all(&dir).unwrap();
        let text: String = (0..20)
            .map(|f| format!("pub fn item_{n}_{f}(input: u32) -> u32 {{\n    item_{}_{f}(input + {f})\n}}\n\n", n / 2))
            .collect();
        std::fs::write(dir.join(format!("f{n}.rs")), text).unwrap();
    }
}

async fn run(sandbox: &HostSandbox, action: SandboxAction) -> Outcome {
    sandbox.execute(ActionId::new("t"), action).await.unwrap().outcome
}

fn exec(command: &str, background: bool) -> SandboxAction {
    SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: Some(60_000), background }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a stress run, by hand"]
async fn commands_and_floods() {
    let scratch = Scratch::new("exec");
    let sandbox = scratch.sandbox();
    let mut samples = Vec::new();
    for _ in 0..20 {
        let at = Instant::now();
        assert!(matches!(run(&sandbox, exec("echo hi", false)).await, Outcome::Exec { exit_code: Some(0), .. }));
        samples.push(at.elapsed());
    }
    samples.sort();
    ms("exec.echo_median", samples[10]);
    ms("exec.echo_max", samples[19]);
    // A command that prints 40 MB: only the end is kept, and it must not stall.
    std::fs::write(scratch.work().join("big.txt"), "0123456789012345678901234567890123456789\r\n".repeat(1_000_000))
        .unwrap();
    let command = if cfg!(windows) { "cmd /c type big.txt" } else { "cat big.txt" };
    let at = Instant::now();
    let Outcome::Exec { stdout, .. } = run(&sandbox, exec(command, false)).await else { panic!("exec") };
    ms("exec.flood_40MB", at.elapsed());
    println!("STRESS exec.flood_kept = {} KiB", stdout.len() / 1024);
    // Eight at once.
    let at = Instant::now();
    futures::future::join_all((0..8).map(|_| run(&sandbox, exec("echo hi", false)))).await;
    ms("exec.eight_at_once", at.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a stress run, by hand"]
async fn a_large_workspace() {
    for files in [500_usize, 5_000] {
        let scratch = Scratch::new(&format!("files{files}"));
        fill(&scratch.work(), files);
        let sandbox = scratch.sandbox();
        let at = Instant::now();
        let first = sandbox.checkpoint().await.unwrap();
        ms(&format!("checkpoint.first_{files}_files"), at.elapsed());
        let at = Instant::now();
        sandbox.checkpoint().await.unwrap();
        ms(&format!("checkpoint.unchanged_{files}_files"), at.elapsed());
        // Files written within 2 s of the first are read again by the second; now none are.
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        sandbox.checkpoint().await.unwrap();
        let at = Instant::now();
        sandbox.checkpoint().await.unwrap();
        ms(&format!("checkpoint.unchanged_settled_{files}_files"), at.elapsed());
        // A new session's first: on Windows the antivirus scans a new file when it is first
        // read, which is most of what the first one above takes.
        let again = scratch.sandbox_storing_in("checkpoints-2");
        let at = Instant::now();
        again.checkpoint().await.unwrap();
        ms(&format!("checkpoint.first_scanned_{files}_files"), at.elapsed());
        drop(again);
        for n in 0..50 {
            std::fs::write(scratch.work().join(format!("src/d0/f{n}.rs")), "changed").unwrap();
        }
        let at = Instant::now();
        let undone = sandbox.restore(&first).await.unwrap();
        ms(&format!("checkpoint.restore_50_of_{files}"), at.elapsed());
        assert_eq!(undone.changes.len(), 50);
        let map = || SandboxAction::RepoMap { budget: 2_000, exclude: EXCLUDE.map(String::from).to_vec() };
        for name in ["first", "again"] {
            let at = Instant::now();
            assert!(matches!(run(&sandbox, map()).await, Outcome::Text { .. }));
            ms(&format!("repomap.{name}_{files}_files"), at.elapsed());
        }
    }
}
