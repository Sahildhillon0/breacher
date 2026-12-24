//! Exercise the real CLI without a provider, keychain, personal policy or history.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

const KEY: &str = "fixture-only-credential-472935108";

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("breacher-ci-{name}-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        assert!(Command::new("git").current_dir(&base).args(["init", "-q", "repo"]).status().unwrap().success());
        Self(base)
    }

    fn breacher(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_breacher"));
        cmd.current_dir(self.0.join("repo")).env_clear();
        for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd.env("HOME", &self.0).env("APPDATA", &self.0).env("ANTHROPIC_API_KEY", KEY);
        cmd
    }

    fn run(&self) -> Command {
        let mut cmd = self.breacher();
        cmd.args(["run", "--ci", "--fake", "--task"]);
        cmd
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn records(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[test]
fn missing_or_invalid_budget_refuses_before_start() {
    let scratch = Scratch::new("refuse");
    for flags in [&[][..], &["--steps", "0"], &["--cost-usd", "-1"]] {
        let output = scratch.run().arg("hello").args(flags).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(!scratch.0.join("repo/.breacher-ci").exists());
        if flags.is_empty() {
            assert!(String::from_utf8(output.stderr).unwrap().contains("budget"));
        }
    }
}

#[test]
fn stricter_project_limit_finishes_denial_and_seals_the_scrubbed_session() {
    let scratch = Scratch::new("budget");
    let repo = scratch.0.join("repo");
    fs::write(repo.join("AGENTS.md"), "```breacher-policy\n[budgets]\nsteps_per_turn = 1\n```\n").unwrap();
    let task = scratch.0.join("input");
    fs::write(&task, format!("Check this: {KEY}")).unwrap();
    let output = scratch.run().arg(task).args(["--allow-edits", "--steps", "9"]).output().unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let events = records(&output.stdout);
    assert!(events.iter().any(|v| v["event"] == "secret_redacted"));
    assert!(events.iter().any(|v| v["observation"]["outcome"]["kind"] == "denied"));
    assert!(!events.iter().any(|v| v["event"] == "action_started"));
    assert_eq!(events.last().unwrap()["event"], "session_ended");
    let dir = repo.join(".breacher-ci");
    let audit = dir.join("audit.jsonl");
    let verified = scratch.breacher().arg("--verify").arg(&audit).output().unwrap();
    assert!(verified.status.success(), "{verified:?}");
    let log = fs::read(audit).unwrap();
    let rows = records(&log);
    let action = rows.iter().find(|v| v["kind"] == "action").unwrap();
    assert_eq!(action["verdict"]["verdict"], "deny");
    assert!(action["verdict"]["reason"].as_str().unwrap().contains("no human"));
    let summary = fs::read_to_string(dir.join("summary.md")).unwrap();
    assert!(summary.contains("stopped before it was done") && summary.contains("1 denied"));
    for bytes in [&output.stdout[..], &output.stderr, &log, summary.as_bytes()] {
        assert!(!std::str::from_utf8(bytes).unwrap().contains(KEY));
    }
}

#[test]
fn events_go_only_to_file_and_patch_includes_new_files_without_staging_outputs() {
    let scratch = Scratch::new("outputs");
    let repo = scratch.0.join("repo");
    fs::write(repo.join("hello.txt"), "hello\n").unwrap();
    let output = scratch.run().args(["hi", "--tokens", "10", "--events", "events.jsonl"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty());
    let events = records(&fs::read(repo.join("events.jsonl")).unwrap());
    assert_eq!(events.first().unwrap()["event"], "session_started");
    assert_eq!(events.last().unwrap()["event"], "session_ended");
    let patch = fs::read_to_string(repo.join(".breacher-ci/changes.patch")).unwrap();
    assert!(patch.contains("+hello") && patch.contains("hello.txt"), "{patch}");
    assert!(!patch.contains("events.jsonl") && !patch.contains(".breacher-ci"));
    let index = Command::new("git").current_dir(repo).arg("ls-files").output().unwrap();
    assert!(index.status.success() && index.stdout.is_empty());
}

#[test]
fn a_folder_without_git_is_refused_before_anything_runs() {
    let scratch = Scratch::new("no-git");
    let plain = scratch.0.join("plain");
    fs::create_dir(&plain).unwrap();
    fs::write(plain.join(".git"), "not a repository").unwrap();
    let output = scratch.run().current_dir(&plain).args(["hi", "--steps", "3"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty() && !plain.join(".breacher-ci").exists());
    assert!(String::from_utf8(output.stderr).unwrap().contains("a Git workspace is needed"));
}

#[test]
fn what_the_user_ignores_everywhere_stays_out_of_the_patch() {
    let scratch = Scratch::new("ignored");
    let repo = scratch.0.join("repo");
    fs::write(scratch.0.join("ignore"), "*.junk\n").unwrap();
    let ignore = scratch.0.join("ignore").to_string_lossy().replace('\\', "/");
    fs::write(scratch.0.join(".gitconfig"), format!("[core]\n\texcludesFile = \"{ignore}\"\n")).unwrap();
    fs::write(repo.join("a.junk"), "junk\n").unwrap();
    fs::write(repo.join("b.txt"), "kept\n").unwrap();
    let output = scratch.run().args(["hi", "--steps", "3"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let patch = fs::read_to_string(repo.join(".breacher-ci/changes.patch")).unwrap();
    assert!(patch.contains("b.txt") && !patch.contains("a.junk"), "{patch}");
}

#[test]
fn patch_redaction_prevents_success_and_publication() {
    let scratch = Scratch::new("patch");
    fs::write(scratch.0.join("repo/new.txt"), KEY).unwrap();
    let output = scratch.run().args(["hi", "--minutes", "1"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let patch = fs::read_to_string(scratch.0.join("repo/.breacher-ci/changes.patch")).unwrap();
    assert!(!patch.contains(KEY) && patch.contains("anthropic-key"));
    let summary = fs::read_to_string(scratch.0.join("repo/.breacher-ci/summary.md")).unwrap();
    assert!(summary.starts_with("## Breacher CI: failed"), "{summary}");
}

#[test]
fn the_action_can_stage_a_binary_patch_byte_for_byte() {
    let scratch = Scratch::new("binary");
    let repo = scratch.0.join("repo");
    let bytes = [0, 255, 128, 13, 10, 42];
    fs::write(repo.join("image.bin"), bytes).unwrap();
    let output = scratch.run().args(["hi", "--steps", "3"]).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let applied = Command::new("git")
        .current_dir(&repo)
        .args(["apply", "--cached", ".breacher-ci/changes.patch"])
        .output()
        .unwrap();
    assert!(applied.status.success(), "{applied:?}");
    let staged = Command::new("git").current_dir(repo).args(["show", ":image.bin"]).output().unwrap();
    assert!(staged.status.success());
    assert_eq!(staged.stdout, bytes);
}

#[test]
fn binary_encoding_cannot_hide_a_key_from_the_publication_check() {
    let scratch = Scratch::new("binary-secret");
    let repo = scratch.0.join("repo");
    fs::write(repo.join("blob.bin"), [&[0, 255][..], KEY.as_bytes()].concat()).unwrap();
    let output = scratch.run().args(["hi", "--steps", "3"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(fs::read(repo.join(".breacher-ci/changes.patch")).unwrap().is_empty());
    assert!(fs::read_to_string(repo.join(".breacher-ci/summary.md")).unwrap().starts_with("## Breacher CI: failed"));
}
