//! CodeGraph against a scripted server that runs as a child process, in workspaces that are
//! indexed and workspaces that are not.

use std::path::PathBuf;

use breacher_contracts::conformance::knowledge::run;
use breacher_contracts::{ActionId, Knowledge, KnowledgeError, Outcome, SourceId, SourceStatus, WorkspaceInfo};
use serde_json::json;

use super::{CodeGraph, ID, INDEX_DIR, RESULT_CAP, capped, find_in, index_command};
use crate::mcp::tests::{CHILD_ENV, Reply, child_spec, serve_blocking};

/// A workspace folder that is removed when it goes out of scope.
struct Workspace(PathBuf);

impl Workspace {
    fn new(name: &str, indexed: bool) -> Self {
        let root = std::env::temp_dir().join(format!("breacher-codegraph-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(if indexed { root.join(INDEX_DIR) } else { root.clone() }).unwrap();
        Self(root)
    }

    fn info(&self) -> WorkspaceInfo {
        WorkspaceInfo { name: "w".into(), root: self.0.clone() }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn id() -> ActionId {
    ActionId::new("act-1")
}

fn codegraph(workspace: &Workspace, test: &str) -> CodeGraph {
    CodeGraph::new(workspace.0.clone(), Some(child_spec(test, workspace.0.clone())))
}

fn explore() -> SourceId {
    SourceId::new(ID)
}

/// Runs as CodeGraph's server in the tests below: it lists `codegraph_explore`, answers a query
/// with the callers it was asked about, and answers `fail` and `flood` the way a tool does when
/// it fails and when it has too much to say.
#[test]
fn fake_codegraph() {
    if std::env::var_os(CHILD_ENV).is_none() {
        return;
    }
    serve_blocking(|method, params| {
        Some(match method {
            "initialize" => Reply::Result(json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": {} } })),
            "tools/list" => Reply::Result(json!({ "tools": [{
                "name": "codegraph_explore",
                "description": "Explores the code graph.",
                "inputSchema": { "type": "object", "properties": { "query": { "type": "string" } } },
            }] })),
            "tools/call" => match params["arguments"]["query"].as_str() {
                Some("fail") => {
                    Reply::Result(json!({ "content": [{ "type": "text", "text": "no index" }], "isError": true }))
                }
                Some("flood") => {
                    Reply::Result(json!({ "content": [{ "type": "text", "text": "x".repeat(RESULT_CAP * 2) }] }))
                }
                Some("pid") => {
                    Reply::Result(json!({ "content": [{ "type": "text", "text": std::process::id().to_string() }] }))
                }
                Some(query) => Reply::Result(
                    json!({ "content": [{ "type": "text", "text": format!("{query} is called by run") }] }),
                ),
                None => Reply::Error(-32602, "no query"),
            },
            _ => return None,
        })
    });
}

fn text_of(outcome: &Outcome) -> &str {
    match outcome {
        Outcome::Text { content } => content,
        other => panic!("not text: {other:?}"),
    }
}

#[tokio::test]
async fn an_indexed_workspace_makes_it_a_ready_source_with_the_servers_tools() {
    let workspace = Workspace::new("ready", true);
    let graph = codegraph(&workspace, "codegraph::tests::fake_codegraph");
    let sources = graph.sources().await;
    assert_eq!((sources[0].id.as_str(), &sources[0].status), (ID, &SourceStatus::Ready));
    let tools = graph.tools().await;
    assert_eq!(tools.len(), 1);
    assert_eq!((tools[0].name.as_str(), tools[0].mutating, tools[0].source.as_str()), ("codegraph_explore", false, ID));
}

#[tokio::test]
async fn a_question_goes_through_the_server_and_comes_back_as_the_observation() {
    let workspace = Workspace::new("call", true);
    let graph = codegraph(&workspace, "codegraph::tests::fake_codegraph");
    let seen = graph.call(id(), &explore(), "codegraph_explore", json!({ "query": "parse" })).await.unwrap();
    assert_eq!(seen.action_id, id());
    assert_eq!(text_of(&seen.outcome), "parse is called by run");
}

#[tokio::test]
async fn an_answer_that_is_too_long_is_cut_with_a_note() {
    let workspace = Workspace::new("flood", true);
    let graph = codegraph(&workspace, "codegraph::tests::fake_codegraph");
    let seen = graph.call(id(), &explore(), "codegraph_explore", json!({ "query": "flood" })).await.unwrap();
    let text = text_of(&seen.outcome);
    assert!(text.len() < RESULT_CAP + 100, "{} bytes", text.len());
    assert!(text.ends_with("[answer cut at 32 KiB]"), "{}", &text[text.len() - 40..]);
}

#[test]
fn text_is_cut_on_a_character_boundary() {
    let long = "é".repeat(RESULT_CAP);
    assert!(capped(&long).starts_with('é'));
    assert_eq!(capped("short"), "short");
}

#[tokio::test]
async fn what_the_tool_says_failed_is_an_error_not_an_answer() {
    let workspace = Workspace::new("fail", true);
    let graph = codegraph(&workspace, "codegraph::tests::fake_codegraph");
    let err = graph.call(id(), &explore(), "codegraph_explore", json!({ "query": "fail" })).await.unwrap_err();
    assert_eq!(err, KnowledgeError::Other("CodeGraph: no index".into()));
}

#[tokio::test]
async fn a_question_answered_with_an_error_does_not_restart_the_server() {
    let workspace = Workspace::new("refused", true);
    let graph = codegraph(&workspace, "codegraph::tests::fake_codegraph");
    let explore = explore();
    let pid = || graph.call(id(), &explore, "codegraph_explore", json!({ "query": "pid" }));
    let before = pid().await.unwrap().outcome;
    let refused = graph.call(id(), &explore, "codegraph_explore", json!({})).await.unwrap_err();
    assert!(refused.to_string().contains("no query"), "{refused}");
    assert_eq!(graph.sources().await[0].status, SourceStatus::Ready);
    assert_eq!(pid().await.unwrap().outcome, before);
}

#[tokio::test]
async fn a_workspace_that_was_never_indexed_is_missing_and_offers_nothing() {
    let workspace = Workspace::new("bare", false);
    let graph = codegraph(&workspace, "codegraph::tests::fake_codegraph");
    assert_eq!(graph.sources().await[0].status, SourceStatus::Missing);
    assert!(graph.tools().await.is_empty());
    let err = graph.call(id(), &explore(), "codegraph_explore", json!({ "query": "x" })).await.unwrap_err();
    assert_eq!(err, KnowledgeError::SourceUnavailable(explore()));
}

#[tokio::test]
async fn an_indexed_workspace_without_the_program_is_missing() {
    let workspace = Workspace::new("noprogram", true);
    let graph = CodeGraph::new(workspace.0.clone(), None);
    assert_eq!(graph.sources().await[0].status, SourceStatus::Missing);
    assert!(graph.tools().await.is_empty());
}

#[tokio::test]
async fn a_server_that_will_not_start_is_an_error_status_that_says_why() {
    let workspace = Workspace::new("broken", true);
    let mut launch = child_spec("codegraph::tests::fake_codegraph", workspace.0.clone());
    launch.program = workspace.0.join("no-such-codegraph");
    let graph = CodeGraph::new(workspace.0.clone(), Some(launch));
    assert!(graph.tools().await.is_empty());
    let status = graph.sources().await.remove(0).status;
    assert!(matches!(&status, SourceStatus::Error(why) if why.contains("no-such-codegraph")), "{status:?}");
    assert!(graph.link.lock().await.cooling(), "the next step leaves it alone");
}

#[tokio::test]
async fn it_keeps_no_notes_and_asks_for_nothing_at_the_start_of_a_session() {
    let workspace = Workspace::new("notes", true);
    let graph = codegraph(&workspace, "codegraph::tests::fake_codegraph");
    assert!(graph.primer(&workspace.info()).await.unwrap().sections.is_empty());
    let entry = breacher_contracts::KnowledgeEntry { title: "t".into(), body: "b".into(), tags: vec![] };
    let err = graph.record(id(), &explore(), entry).await.unwrap_err();
    assert!(matches!(err, KnowledgeError::Unsupported(_)), "{err:?}");
}

#[tokio::test]
async fn the_indexer_is_told_to_build_a_first_index_and_to_update_one_that_exists() {
    let fresh = Workspace::new("fresh", false);
    assert_eq!(index_command(&fresh.0), (&["init", "-y"][..], "built the index"));
    let kept = Workspace::new("kept", true);
    assert_eq!(index_command(&kept.0), (&["sync"][..], "brought the index up to date"));
}

#[tokio::test]
async fn indexing_without_the_program_says_so() {
    let workspace = Workspace::new("noindexer", false);
    let graph = CodeGraph::new(workspace.0.clone(), None);
    let err = graph.index(&explore(), &workspace.info()).await.unwrap_err();
    assert!(matches!(&err, KnowledgeError::Other(why) if why.contains("not found")), "{err:?}");
}

#[tokio::test]
async fn indexing_with_a_program_that_cannot_run_says_so() {
    let workspace = Workspace::new("cannotrun", false);
    let mut launch = child_spec("codegraph::tests::fake_codegraph", workspace.0.clone());
    launch.program = workspace.0.join("no-such-codegraph");
    let graph = CodeGraph::new(workspace.0.clone(), Some(launch));
    let err = graph.index(&explore(), &workspace.info()).await.unwrap_err();
    assert!(matches!(&err, KnowledgeError::Other(why) if why.contains("could not run")), "{err:?}");
}

#[tokio::test]
async fn codegraph_conforms_to_the_knowledge_contract() {
    let workspace = Workspace::new("conforms", true);
    run(&codegraph(&workspace, "codegraph::tests::fake_codegraph")).await;
}

#[test]
fn a_program_is_found_by_its_name_with_or_without_its_extension_and_by_its_full_path() {
    let bin = Workspace::new("on-path", false);
    for name in ["npx", "npx.cmd", "python3.12.exe"] {
        std::fs::write(bin.0.join(name), "").unwrap();
    }
    let path = std::env::join_paths([std::env::temp_dir().join("breacher-no-such-folder"), bin.0.clone()]).unwrap();
    let windows = |name: &str| find_in(name, Some(&path), ";.EXE;.CMD");
    assert_eq!(windows("npx"), Some(bin.0.join("npx.cmd")), "never the shell script beside it");
    assert_eq!(windows("npx.cmd"), Some(bin.0.join("npx.cmd")));
    assert_eq!(windows("python3.12"), Some(bin.0.join("python3.12.exe")), "a dot is not an extension");
    assert_eq!(windows("nope.cmd"), None);
    let full = |name: &str| find_in(bin.0.join(name).to_str().unwrap(), None, ".EXE;.CMD");
    assert_eq!(full("npx.cmd"), Some(bin.0.join("npx.cmd")));
    assert_eq!(full("npx"), Some(bin.0.join("npx.cmd")));
    assert_eq!(full("nope"), None);
    let unix = |name: &str| find_in(name, Some(&path), "");
    assert_eq!(unix("npx"), Some(bin.0.join("npx")));
    assert_eq!(unix("npx.exe"), None);
}
