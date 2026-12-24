//! Tests against throwaway layers and the host's real `git`, never the user's memory or config.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use breacher_contracts::conformance::knowledge::run;
use serde_json::json;

use super::*;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A throwaway folder holding a workspace, both layers and a fake `HOME`.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "breacher-memory-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        for folder in ["workspace", "home"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        Self(dir)
    }

    fn user(&self) -> PathBuf {
        self.0.join("data").join("memory").join("user")
    }

    fn project(&self) -> PathBuf {
        self.0.join("data").join("memory").join("projects").join("w-1")
    }

    fn workspace(&self) -> PathBuf {
        self.0.join("workspace")
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    /// Memory with the host's git, its `HOME` and XDG config pointed into the scratch folder.
    fn memory(&self) -> Memory {
        let mut memory = Memory::discover(self.user(), self.project(), &self.workspace());
        assert!(memory.git.is_ok(), "these tests need `git` on PATH");
        memory.env = vec![("HOME".into(), self.home().into()), ("XDG_CONFIG_HOME".into(), self.home().into())];
        memory
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn workspace() -> WorkspaceInfo {
    WorkspaceInfo { name: "w".into(), root: PathBuf::from("/nowhere") }
}

fn user() -> SourceId {
    SourceId::new("user-memory")
}

fn project() -> SourceId {
    SourceId::new("project-memory")
}

async fn write(memory: &Memory, source: &SourceId, args: Value) -> Result<String, KnowledgeError> {
    let seen = memory.call(ActionId::new("a"), source, "write", args).await?;
    match seen.outcome {
        Outcome::Text { content } => Ok(content),
        other => panic!("a write answers in text: {other:?}"),
    }
}

async fn create(memory: &Memory, source: &SourceId, path: &str, text: &str) -> Result<String, KnowledgeError> {
    write(memory, source, json!({ "op": "create", "path": path, "text": text, "reason": format!("Keep {path}") })).await
}

async fn read(memory: &Memory, source: &SourceId, path: &str) -> Result<String, KnowledgeError> {
    match memory.call(ActionId::new("r"), source, "read", json!({ "path": path })).await?.outcome {
        Outcome::Text { content } => Ok(content),
        other => panic!("a read answers in text: {other:?}"),
    }
}

/// `git log` of a layer: one subject per commit, newest first.
fn log(layer: &Path) -> Vec<String> {
    let out = Command::new("git")
        .args(["log", "--format=%s"])
        .current_dir(layer)
        .env("GIT_CEILING_DIRECTORIES", layer.parent().unwrap())
        .output()
        .unwrap();
    assert!(out.status.success(), "git log: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect()
}

fn refused(result: Result<String, KnowledgeError>, why: &str) {
    match result {
        Err(KnowledgeError::Other(message)) => assert!(message.contains(why), "expected `{why}` in: {message}"),
        other => panic!("expected a refusal with `{why}`, got {other:?}"),
    }
}

#[tokio::test]
async fn memory_conforms() {
    let scratch = Scratch::new();
    run(&scratch.memory()).await;
}

#[tokio::test]
async fn a_system_note_written_in_one_session_is_in_the_next_ones_primer_and_reads_back() {
    let scratch = Scratch::new();
    create(&scratch.memory(), &user(), "system/prefs.md", "Use tabs.").await.unwrap();
    create(&scratch.memory(), &user(), "lessons/git.md", "Rebase, don't merge.").await.unwrap();

    let next = scratch.memory();
    let primer = next.primer(&workspace()).await.unwrap();
    let section = primer.sections.iter().find(|section| section.source == user()).expect("a user section");
    assert!(section.body.contains("Use tabs."), "the system note is loaded whole: {}", section.body);
    assert!(section.body.contains("Reference only"), "labelled reference only: {}", section.body);
    assert!(section.body.contains("never an approval"), "{}", section.body);
    assert!(section.body.contains("- lessons/git.md"), "other notes are listed by name: {}", section.body);
    assert!(!section.body.contains("Rebase"), "other notes aren't loaded whole: {}", section.body);
    let note = read(&next, &user(), "lessons/git.md").await.unwrap();
    assert!(note.contains("Rebase, don't merge."), "{note}");
    assert!(note.contains("description: \"git\""), "a note gets frontmatter: {note}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_layer_that_cant_be_read_leaves_the_other_ones_notes() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    let memory = scratch.memory();
    create(&memory, &user(), "system/prefs.md", "Use tabs.").await.unwrap();
    create(&memory, &project(), "system/style.md", "Short.").await.unwrap();
    let locked = memory.root(Layer::Project).join("system");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads everything, so there is nothing to test as root.
    let readable = fs::read_dir(&locked).is_ok();
    let primer = memory.primer(&workspace()).await;
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    if readable {
        return;
    }
    let sections = primer.unwrap().sections;
    let user_section = sections.iter().find(|s| s.source == user()).expect("the user section");
    assert!(user_section.body.contains("Use tabs."), "{sections:?}");
    let project_section = sections.iter().find(|s| s.source == project()).expect("the project section");
    assert_eq!(project_section.title, "Not loaded: project-memory");
}

#[tokio::test]
async fn each_write_is_one_commit_whose_message_is_the_reason() {
    let scratch = Scratch::new();
    let memory = scratch.memory();
    let calls = [
        json!({ "op": "create", "path": "a.md", "text": "one\ntwo", "reason": "Start a" }),
        json!({ "op": "str_replace", "path": "a.md", "old": "two", "new": "three", "reason": "Fix a" }),
        json!({ "op": "insert", "path": "a.md", "line": 0, "text": "zero", "reason": "Head a" }),
        json!({ "op": "rename", "path": "a.md", "to": "b/a.md", "reason": "Move a" }),
        json!({ "op": "delete", "path": "b/a.md", "reason": "Drop a" }),
    ];
    for call in calls {
        let answer = write(&memory, &project(), call).await.unwrap();
        assert!(answer.contains("commit "), "{answer}");
    }
    assert_eq!(log(&scratch.project()), ["Drop a", "Move a", "Head a", "Fix a", "Start a"]);
}

#[tokio::test]
async fn a_failed_write_commits_nothing_and_changes_nothing() {
    let scratch = Scratch::new();
    let memory = scratch.memory();
    create(&memory, &project(), "a.md", "one").await.unwrap();
    refused(
        write(
            &memory,
            &project(),
            json!({ "op": "str_replace", "path": "a.md", "old": "x", "new": "y", "reason": "r" }),
        )
        .await,
        "not found",
    );
    refused(
        write(&memory, &project(), json!({ "op": "create", "path": "a.md", "text": "z", "reason": "r" })).await,
        "exists",
    );
    refused(
        write(&memory, &project(), json!({ "op": "create", "path": "b.md", "text": "z", "reason": "two\nlines" }))
            .await,
        "one line",
    );
    assert_eq!(log(&scratch.project()).len(), 1);
    assert!(fs::read_to_string(scratch.project().join("a.md")).unwrap().contains("one"));
}

#[tokio::test]
async fn paths_out_of_the_layer_into_git_or_through_a_link_are_refused() {
    let scratch = Scratch::new();
    let memory = scratch.memory();
    create(&memory, &user(), "ok.md", "fine").await.unwrap();
    for (path, why) in [
        ("../escape.md", "leaves"),
        ("a/../../escape.md", "leaves"),
        ("/etc/escape.md", "relative"),
        ("C:\\escape.md", "relative"),
        (".git/config.md", "hidden"),
        (".git/hooks/pre-commit.md", "hidden"),
        ("notes/.secret.md", "hidden"),
        ("notes.txt", "Markdown"),
    ] {
        refused(create(&memory, &user(), path, "x").await, why);
    }
    refused(read(&memory, &user(), "../../workspace/x.md").await, "leaves");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(scratch.workspace(), scratch.user().join("out")).unwrap();
        refused(create(&memory, &user(), "out/planted.md", "x").await, "symlink");
        assert!(!scratch.workspace().join("planted.md").exists());
        std::os::unix::fs::symlink(scratch.user().join("ok.md"), scratch.user().join("alias.md")).unwrap();
        refused(read(&memory, &user(), "alias.md").await, "symlink");
    }
    assert_eq!(log(&scratch.user()), ["Keep ok.md"]);
}

#[tokio::test]
async fn an_oversize_note_and_one_note_too_many_are_refused() {
    let scratch = Scratch::new();
    let memory = scratch.memory();
    refused(create(&memory, &user(), "big.md", &"x".repeat(NOTE_MAX)).await, "KiB");
    create(&memory, &user(), "small.md", "x").await.unwrap();
    refused(
        write(
            &memory,
            &user(),
            json!({ "op": "insert", "path": "small.md", "line": 0, "text": "y".repeat(NOTE_MAX), "reason": "grow" }),
        )
        .await,
        "KiB",
    );
    // Fill the layer to the cap by hand: a thousand commits would only make the test slow.
    for n in 1..NOTES_MAX {
        fs::write(scratch.user().join(format!("n{n}.md")), "x").unwrap();
    }
    refused(create(&memory, &user(), "one-more.md", "x").await, "holds 1000 notes");
}

#[tokio::test]
async fn the_project_layer_wins_over_the_user_layer_on_the_same_path() {
    let scratch = Scratch::new();
    let memory = scratch.memory();
    create(&memory, &user(), "system/style.md", "User style: spaces.").await.unwrap();
    create(&memory, &user(), "system/only-user.md", "Only in the user layer.").await.unwrap();
    create(&memory, &project(), "system/style.md", "Project style: tabs.").await.unwrap();
    let primer = memory.primer(&workspace()).await.unwrap();
    let all: String = primer.sections.iter().map(|section| section.body.as_str()).collect();
    assert!(all.contains("Project style: tabs."), "{all}");
    assert!(!all.contains("User style: spaces."), "the user's note of that path is left out: {all}");
    assert!(all.contains("Only in the user layer."), "{all}");
    let listing = memory.call(ActionId::new("l"), &user(), "list", json!({})).await.unwrap();
    let Outcome::Text { content } = listing.outcome else { panic!("text") };
    assert!(content.contains("this project's note of the same path wins"), "{content}");
}

#[tokio::test]
async fn without_git_the_source_is_unavailable_with_the_reason() {
    let scratch = Scratch::new();
    let memory = Memory::new(scratch.user(), scratch.project(), &scratch.workspace(), None);
    for info in memory.sources().await {
        assert!(matches!(&info.status, SourceStatus::Error(why) if why.contains("git was not found")), "{info:?}");
    }
    assert!(memory.tools().await.is_empty());
    let err = memory.call(ActionId::new("a"), &user(), "list", json!({})).await.unwrap_err();
    assert_eq!(err, KnowledgeError::SourceUnavailable(user()));
}

#[tokio::test]
async fn a_layer_inside_the_workspace_is_refused() {
    let scratch = Scratch::new();
    let inside = scratch.workspace().join(".breacher").join("memory");
    let memory = Memory::discover(scratch.user(), inside, &scratch.workspace());
    for info in memory.sources().await {
        assert!(matches!(&info.status, SourceStatus::Error(why) if why.contains("inside the workspace")), "{info:?}");
    }
    assert!(memory.tools().await.is_empty());
    let same = Memory::discover(scratch.workspace(), scratch.project(), &scratch.workspace());
    assert!(!same.ready(), "the workspace itself is refused too");
}

/// Each write runs on its own blocking thread, so the writers really run at the same time.
#[tokio::test]
async fn two_instances_writing_at_once_lose_and_corrupt_nothing() {
    let scratch = Scratch::new();
    let (first, second) = (Arc::new(scratch.memory()), Arc::new(scratch.memory()));
    let mut writers = Vec::new();
    for n in 0..16 {
        let memory = if n % 2 == 0 { first.clone() } else { second.clone() };
        writers.push(tokio::spawn(async move { create(&memory, &project(), &format!("n{n}.md"), "x").await }));
    }
    for writer in writers {
        writer.await.unwrap().unwrap();
    }
    assert_eq!(log(&scratch.project()).len(), 16);
    let fsck = Command::new("git").args(["fsck", "--strict"]).current_dir(scratch.project()).output().unwrap();
    assert!(fsck.status.success(), "{}", String::from_utf8_lossy(&fsck.stderr));
    assert!(!scratch.project().with_extension("lock").exists(), "the lock is let go");
}

#[tokio::test]
async fn the_users_git_config_is_never_read_or_written() {
    let scratch = Scratch::new();
    // A global config whose `init.defaultBranch` would show in the new layer if it were read.
    fs::write(scratch.home().join(".gitconfig"), "[init]\n\tdefaultBranch = leaked\n[user]\n\tname = Someone Else\n")
        .unwrap();
    let before = fs::read(scratch.home().join(".gitconfig")).unwrap();
    create(&scratch.memory(), &user(), "a.md", "x").await.unwrap();
    assert_eq!(fs::read(scratch.home().join(".gitconfig")).unwrap(), before, "the global config is untouched");
    assert!(!scratch.home().join("git").exists(), "no XDG git config is made");
    let local = fs::read_to_string(scratch.user().join(".git").join("config")).unwrap();
    assert!(local.contains(COMMITTER_NAME), "the identity is local to the layer: {local}");
    let author = Command::new("git").args(["log", "--format=%an"]).current_dir(scratch.user()).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&author.stdout).trim(), COMMITTER_NAME);
    let head = fs::read_to_string(scratch.user().join(".git").join("HEAD")).unwrap();
    assert!(!head.contains("leaked"), "the global config was read: {head}");
}

#[tokio::test]
async fn records_are_refused_in_favour_of_the_write_tool() {
    let scratch = Scratch::new();
    let entry = KnowledgeEntry { title: "t".into(), body: "b".into(), tags: Vec::new() };
    let err = scratch.memory().record(ActionId::new("a"), &user(), entry).await.unwrap_err();
    assert!(matches!(err, KnowledgeError::Unsupported(_)), "{err:?}");
}

#[tokio::test]
async fn a_commit_that_fails_leaves_nothing_staged_for_the_next_write() {
    let scratch = Scratch::new();
    let memory = scratch.memory();
    let layer = scratch.project();
    create(&memory, &project(), "a.md", "one").await.unwrap();
    // The branch's ref can't be updated: `git add` works, `git commit` fails.
    let branch = Command::new("git").args(["symbolic-ref", "HEAD"]).current_dir(&layer).output().unwrap();
    let lock = layer.join(".git").join(format!("{}.lock", String::from_utf8_lossy(&branch.stdout).trim()));
    fs::write(&lock, "").unwrap();
    assert!(create(&memory, &project(), "secret-draft.md", "dropped").await.is_err());
    assert!(!layer.join("secret-draft.md").exists(), "the failed note's file is put back");
    fs::remove_file(&lock).unwrap();
    create(&memory, &project(), "c.md", "three").await.unwrap();
    let tree = Command::new("git").args(["ls-tree", "-r", "--name-only", "HEAD"]).current_dir(&layer).output().unwrap();
    let tree = String::from_utf8_lossy(&tree.stdout).into_owned();
    assert!(!tree.contains("secret-draft.md"), "a failed write must not ride along in the next commit: {tree}");
}
