//! Tests against fixture vaults in throwaway folders, never a real vault.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use breacher_contracts::conformance::knowledge::run;
use breacher_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Outcome, SourceId, SourceStatus, WorkspaceInfo,
};
use serde_json::json;

use super::*;

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A throwaway vault, removed when the test ends.
struct Vault(PathBuf);

impl Vault {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "breacher-obsidian-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    fn source(&self) -> Obsidian {
        Obsidian::at(Some(self.0.clone()))
    }
}

impl Drop for Vault {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn workspace(name: &str) -> WorkspaceInfo {
    WorkspaceInfo { name: name.into(), root: PathBuf::from("/nowhere") }
}

async fn call(source: &Obsidian, tool: &str, args: serde_json::Value) -> String {
    let seen = source.call(ActionId::new("a"), &SourceId::new(ID), tool, args).await.unwrap();
    match seen.outcome {
        Outcome::Text { content } => content,
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_found_vault_conforms() {
    let vault = Vault::new();
    vault.write("note.md", "hello");
    run(&vault.source()).await;
}

#[tokio::test]
async fn a_missing_vault_conforms_and_says_missing() {
    let source = Obsidian::at(None);
    run(&source).await;
    let sources = source.sources().await;
    assert_eq!(sources[0].id, SourceId::new(ID));
    assert_eq!(sources[0].status, SourceStatus::Missing);
    assert!(source.tools().await.is_empty());
    assert!(source.primer(&workspace("w")).await.unwrap().sections.is_empty());
}

#[tokio::test]
async fn the_tools_are_read_only() {
    let vault = Vault::new();
    let tools = vault.source().tools().await;
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["search", "read", "links"]);
    assert!(tools.iter().all(|tool| tool.source == SourceId::new(ID) && !tool.mutating));
}

#[tokio::test]
async fn search_finds_by_name_frontmatter_tag_and_text_with_the_name_first() {
    let vault = Vault::new();
    vault.write("auth.md", "the sign-in notes");
    vault.write("Projects/token.md", "How the auth flow renews a token.");
    vault.write("Notes/tags.md", "---\ntags: [auth]\n---\nLoose notes.");
    vault.write("Elsewhere/unrelated.md", "nothing here");
    let answer = call(&vault.source(), "search", json!({ "query": "auth" })).await;
    let auth = answer.find("auth.md").expect("the name match");
    let token = answer.find("Projects/token.md").expect("the text match");
    let tags = answer.find("Notes/tags.md").expect("the tag match");
    assert!(auth < token && auth < tags, "the name match comes first: {answer}");
    assert!(!answer.contains("unrelated.md"));
    assert!(answer.contains("How the auth flow"), "a matching line is shown: {answer}");
}

#[tokio::test]
async fn search_respects_the_limit_and_needs_a_query() {
    let vault = Vault::new();
    for name in ["one.md", "two.md", "three.md"] {
        vault.write(name, "same text");
    }
    let answer = call(&vault.source(), "search", json!({ "query": "same", "limit": 2 })).await;
    assert_eq!(answer.matches(".md").count(), 2, "{answer}");
    let err = vault.source().call(ActionId::new("a"), &SourceId::new(ID), "search", json!({})).await.unwrap_err();
    assert!(matches!(err, KnowledgeError::Other(why) if why.contains("query")));
    let err = vault
        .source()
        .call(ActionId::new("a"), &SourceId::new(ID), "search", json!({ "query": "x", "limit": 0 }))
        .await
        .unwrap_err();
    assert!(matches!(err, KnowledgeError::Other(why) if why.contains("limit")));
}

#[tokio::test]
async fn read_returns_a_note_and_refuses_every_way_out() {
    let vault = Vault::new();
    vault.write("Projects/note.md", "# A note\n\nIts text.");
    vault.write(".obsidian/hidden.md", "Obsidian's own");
    vault.write("plain.txt", "not a note");
    let outside = std::env::temp_dir().join(format!("breacher-outside-{}.md", std::process::id()));
    fs::write(&outside, "outside").unwrap();
    let source = vault.source();
    let answer = call(&source, "read", json!({ "path": "Projects/note.md" })).await;
    assert!(answer.contains("Its text."), "{answer}");
    let id = SourceId::new(ID);
    for path in [
        "../outside.md".to_string(),
        outside.display().to_string(),
        ".obsidian/hidden.md".to_string(),
        "plain.txt".to_string(),
        "no-such.md".to_string(),
    ] {
        let err = source.call(ActionId::new("a"), &id, "read", json!({ "path": path })).await.unwrap_err();
        assert!(matches!(err, KnowledgeError::Other(_)), "{path}: {err:?}");
    }
    fs::remove_file(&outside).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn a_link_to_elsewhere_is_not_read() {
    let vault = Vault::new();
    let outside = std::env::temp_dir().join(format!("breacher-linked-{}.md", std::process::id()));
    fs::write(&outside, "secret").unwrap();
    std::os::unix::fs::symlink(&outside, vault.path().join("linked.md")).unwrap();
    let err = vault
        .source()
        .call(ActionId::new("a"), &SourceId::new(ID), "read", json!({ "path": "linked.md" }))
        .await
        .unwrap_err();
    assert!(matches!(err, KnowledgeError::Other(_)), "{err:?}");
    fs::remove_file(&outside).unwrap();
}

#[tokio::test]
async fn links_shows_what_a_note_points_to_and_what_points_to_it() {
    let vault = Vault::new();
    vault.write("A.md", "See [[B]] and [[B#part|the B part]].");
    vault.write("B.md", "Back to [[A|the A note]].");
    vault.write("Folder/C.md", "Also [[B]].");
    let answer = call(&vault.source(), "links", json!({ "path": "A.md" })).await;
    assert_eq!(answer.matches("[[B]]").count(), 2, "both links point at B: {answer}");
    assert!(answer.contains("B.md"), "B links back: {answer}");
    let answer = call(&vault.source(), "links", json!({ "path": "B.md" })).await;
    assert!(answer.contains("A.md") && answer.contains("Folder/C.md"), "backlinks: {answer}");
    let out_only = call(&vault.source(), "links", json!({ "path": "A.md", "direction": "out" })).await;
    assert!(!out_only.contains("Notes linking"), "{out_only}");
}

#[tokio::test]
async fn links_names_notes_by_their_path_in_the_vault() {
    let vault = Vault::new();
    vault.write("Projects/Breacher.md", "Itself: [[Breacher]]. Out: [[Log]].");
    vault.write("Log.md", "[[Projects/Breacher]]");
    vault.write("Projects/Sub/Near.md", "[[../breacher.MD]]");
    vault.write("Table.md", "| [[Breacher\\|an alias]] |");
    vault.write("Other.md", "[[ects/Breacher]] [[Sub/Breacher]] [[./Breacher]] [[../Breacher]]");
    let answer = call(&vault.source(), "links", json!({ "path": "Projects/Breacher.md" })).await;
    assert_eq!(
        answer,
        "Links out of `Projects/Breacher.md`:\n- [[Breacher]]\n- [[Log]]\n\n\
         Notes linking to `Projects/Breacher.md`:\n- Log.md\n- Projects/Sub/Near.md\n- Table.md\n"
    );
}

#[test]
fn a_link_with_a_folder_points_at_the_note_in_that_folder() {
    for (link, from, points) in [
        ("Breacher", "Log.md", true),
        ("Projects/Breacher", "Log.md", true),
        ("/work/projects/breacher.md", "Log.md", true),
        ("Archive/Breacher", "Log.md", false),
        ("jects/Breacher", "Log.md", false),
        ("./Breacher", "Work/Projects/Log.md", true),
        ("../Projects/Breacher", "Work/Other/Log.md", true),
        ("../../Breacher", "Log.md", false),
        ("/", "Log.md", false),
    ] {
        assert_eq!(resolves(link, from, "Work/Projects/Breacher.md"), points, "[[{link}]] in {from}");
    }
}

#[tokio::test]
async fn reading_the_vault_leaves_the_async_thread_free_and_ends_when_told_to_stop() {
    let vault = Vault::new();
    for number in 0..200 {
        vault.write(&format!("{number}.md"), "same text");
    }
    let source = vault.source();
    let id = SourceId::new(ID);
    for (tool, args) in [("search", json!({ "query": "same" })), ("links", json!({ "path": "1.md" }))] {
        let mut asked = source.call(ActionId::new("a"), &id, tool, args);
        assert!(futures::poll!(&mut asked).is_pending(), "{tool} blocked its thread until it was done");
    }
    let project = workspace("p");
    assert!(futures::poll!(source.primer(&project)).is_pending());

    source.stop.store(true, Ordering::Relaxed);
    let args = json!({ "query": "same" });
    assert!(matches!(source.search(&args), Err(KnowledgeError::Other(why)) if why.contains("interrupted")));
    // What stopped is one look, not the vault.
    assert!(call(&source, "search", args).await.contains("200 note(s)"));
}

#[tokio::test]
async fn a_look_nobody_waits_for_is_told_to_stop() {
    let limit = Duration::from_secs(5);
    let (started, has_started) = mpsc::channel();
    let (ended, has_ended) = mpsc::channel();
    let source = Vault::new().source();
    let mut look = Box::pin(source.blocking(move |vault| {
        let _ = started.send(());
        let since = Instant::now();
        // Gives up in the end, so a look that is never told fails the test and doesn't hang it.
        while vault.check_stop().is_ok() && since.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = ended.send(vault.check_stop().is_err());
        Ok(())
    }));
    assert!(futures::poll!(&mut look).is_pending());
    has_started.recv_timeout(limit).expect("the look starts");
    assert!(has_ended.try_recv().is_err(), "it goes on while it is waited for");

    drop(look);
    assert_eq!(has_ended.recv_timeout(limit * 2), Ok(true), "it was never told that nobody waits");
}

#[test]
fn a_look_through_the_vault_is_bounded_by_every_file_in_it() {
    let vault = Vault::new();
    for number in 0..5 {
        vault.write(&format!("attachments/{number}.png"), "");
    }
    vault.write("a.md", "");
    let source = vault.source();
    assert_eq!(source.notes_up_to(10, 100).map(|(notes, cut)| (notes.len(), cut)), Ok((1, false)));
    assert!(source.notes_up_to(10, 3).unwrap().1, "it says there was more");
    assert!(source.notes_up_to(1, 100).unwrap().1);
}

#[tokio::test]
async fn the_project_note_is_found_by_name_without_reading_and_else_by_the_shortest_path() {
    let vault = Vault::new();
    vault.write("breacher-old.md", "Old.");
    vault.write("Deep/Down/named.md", &format!("---\nproject: Breacher\n---\n{}", "é".repeat(HEAD_MAX as usize)));
    vault.write("Up/named.md", "---\nproject: 'breacher'\n---\n");
    let title = async || vault.source().primer(&workspace("breacher")).await.unwrap().sections[0].title.clone();
    assert_eq!(title().await, "Project note: Up/named.md");
    fs::remove_file(vault.path().join("Up/named.md")).unwrap();
    assert_eq!(title().await, "Project note: Deep/Down/named.md", "its frontmatter, however long the note");
    fs::remove_file(vault.path().join("Deep/Down/named.md")).unwrap();
    assert_eq!(title().await, "Project note: breacher-old.md");
}

#[tokio::test]
async fn the_primer_is_the_project_note() {
    let vault = Vault::new();
    vault.write("Projects/breacher.md", "The breacher project.");
    vault.write("Archive/breacher-old.md", "Old notes.");
    vault.write("Other.md", "---\nproject: breacher\n---\nFrontmatter project note.");
    let primer = vault.source().primer(&workspace("breacher")).await.unwrap();
    assert_eq!(primer.sections.len(), 1);
    assert_eq!(primer.sections[0].title, "Project note: Projects/breacher.md");
    assert!(primer.sections[0].body.contains("The breacher project."));

    let by_frontmatter = {
        let vault = Vault::new();
        vault.write("Deep/Other.md", "---\nproject: breacher\n---\nFrontmatter project note.");
        vault.source().primer(&workspace("breacher")).await.unwrap()
    };
    assert_eq!(by_frontmatter.sections[0].title, "Project note: Deep/Other.md");
    assert!(vault.source().primer(&workspace("another")).await.unwrap().sections.is_empty());
}

#[tokio::test]
async fn a_session_note_is_added_and_never_overwritten() {
    let vault = Vault::new();
    let source = vault.source().with_sessions("Sessions");
    let entry = KnowledgeEntry { title: "Fix parser".into(), body: "Did the thing.".into(), tags: vec!["rust".into()] };
    let first = source.record(ActionId::new("a1"), &SourceId::new(ID), entry.clone()).await.unwrap();
    let second = source.record(ActionId::new("a2"), &SourceId::new(ID), entry).await.unwrap();
    let location = |seen: breacher_contracts::Observation| match seen.outcome {
        Outcome::Recorded { location } => location.unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(location(first), "Sessions/Fix parser.md");
    assert_eq!(location(second), "Sessions/Fix parser 2.md");
    let text = fs::read_to_string(vault.path().join("Sessions/Fix parser.md")).unwrap();
    assert!(text.starts_with("---\nsource: breacher\n"), "{text}");
    assert!(text.contains("tags: [\"rust\"]"), "{text}");
    assert!(text.contains("Did the thing."), "{text}");
}

#[tokio::test]
async fn a_session_folder_outside_the_vault_or_in_dot_folders_is_refused() {
    let vault = Vault::new();
    let entry = KnowledgeEntry { title: "t".into(), body: "b".into(), tags: vec![] };
    for folder in ["../escape", "/absolute", ".obsidian", "Notes/.trash"] {
        let source = vault.source().with_sessions(folder);
        let err = source.record(ActionId::new("a"), &SourceId::new(ID), entry.clone()).await.unwrap_err();
        assert!(matches!(err, KnowledgeError::Other(_)), "{folder}: {err:?}");
    }
    assert!(!vault.path().join("escape").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_session_folder_linking_out_of_the_vault_is_refused() {
    let vault = Vault::new();
    let outside = std::env::temp_dir().join(format!("breacher-session-link-{}", std::process::id()));
    let _ = fs::remove_dir_all(&outside);
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, vault.path().join("Sessions")).unwrap();
    let entry = KnowledgeEntry { title: "t".into(), body: "b".into(), tags: vec![] };
    let err = vault.source().record(ActionId::new("a"), &SourceId::new(ID), entry).await.unwrap_err();
    assert!(matches!(err, KnowledgeError::Other(_)), "{err:?}");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "nothing is written outside the vault");
    fs::remove_dir_all(&outside).unwrap();
}

#[tokio::test]
async fn an_unknown_source_or_tool_is_refused() {
    let vault = Vault::new();
    let source = vault.source();
    let err = source.call(ActionId::new("a"), &SourceId::new("ghost"), "search", json!({})).await.unwrap_err();
    assert_eq!(err, KnowledgeError::SourceUnavailable(SourceId::new("ghost")));
    let err = source.call(ActionId::new("a"), &SourceId::new(ID), "write", json!({})).await.unwrap_err();
    assert!(matches!(err, KnowledgeError::UnknownTool { .. }));
}
