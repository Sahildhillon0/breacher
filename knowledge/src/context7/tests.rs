//! Context7 against a scripted server on a local port: what is sent to it, with and without a key,
//! and what is refused before anything is.

use std::sync::{Arc, Mutex};

use breacher_contracts::{ActionId, Knowledge, KnowledgeError, Outcome, Secret, SourceId, SourceStatus};
use serde_json::{Value, json};

use super::{Context7, ID, QUERY, RESOLVE, RESULT_CAP, capped, checked};
use crate::mcp::tests::{Answer, Asked, http_server};

const KEY: &str = "ctx7sk-the-key";

/// What the server was sent: the Authorization header, and the arguments of each tool call.
#[derive(Default)]
struct Seen {
    keys: Vec<Option<String>>,
    calls: Vec<(String, Value)>,
}

/// A stand-in for the service: it lists its two tools and one more, and answers a call with a
/// line, or with `refuse` as an HTTP status for a call to `flaky`.
async fn service(seen: Arc<Mutex<Seen>>, key_needed: bool) -> String {
    http_server(move |asked: Asked| {
        let key = asked.headers.get("authorization").cloned();
        seen.lock().unwrap().keys.push(key.clone());
        if key_needed && key.as_deref() != Some(&format!("Bearer {KEY}")) {
            return Answer::status(401, "bad key");
        }
        let method = asked.body["method"].as_str().unwrap_or_default().to_string();
        let Some(id) = asked.body.get("id").cloned() else { return Answer::status(202, "") };
        let result = match method.as_str() {
            "initialize" => json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": {} } }),
            "tools/list" => json!({ "tools": [
                { "name": RESOLVE, "description": "Finds a library.", "inputSchema": { "type": "object" } },
                { "name": QUERY, "description": "Reads its docs.", "inputSchema": { "type": "object" } },
                { "name": "other", "description": "Not for the agent.", "inputSchema": { "type": "object" } },
            ] }),
            "tools/call" => {
                let params = &asked.body["params"];
                let name = params["name"].as_str().unwrap_or_default().to_string();
                seen.lock().unwrap().calls.push((name.clone(), params["arguments"].clone()));
                if params["arguments"]["query"] == "refuse" {
                    let error = json!({ "code": -32602, "message": "Invalid params" });
                    return Answer::json(json!({ "jsonrpc": "2.0", "id": id, "error": error }));
                }
                if name == "flood" {
                    json!({ "content": [{ "type": "text", "text": "x".repeat(RESULT_CAP + 10) }] })
                } else {
                    json!({ "content": [{ "type": "text", "text": format!("docs from {name}") }] })
                }
            }
            _ => return Answer::status(500, "unexpected"),
        };
        Answer::json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    })
    .await
}

fn source() -> SourceId {
    SourceId::new(ID)
}

fn id() -> ActionId {
    ActionId::new("act-1")
}

#[tokio::test]
async fn it_offers_only_the_two_tools_and_asks_with_the_key_it_was_given() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let context7 = Context7::at(&service(seen.clone(), true).await, Some(Secret::new(KEY)));
    let names: Vec<String> = context7.tools().await.into_iter().map(|tool| tool.name).collect();
    assert_eq!(names, [RESOLVE, QUERY]);
    let found = context7
        .call(id(), &source(), RESOLVE, json!({ "libraryName": "Next.js", "query": "set up middleware" }))
        .await
        .unwrap();
    assert!(matches!(&found.outcome, Outcome::Text { content } if content == "docs from resolve-library-id"));
    assert!(seen.lock().unwrap().keys.iter().all(|key| key.as_deref() == Some(&format!("Bearer {KEY}"))));
}

#[tokio::test]
async fn without_a_key_it_asks_without_one() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let context7 = Context7::at(&service(seen.clone(), false).await, None);
    context7
        .call(
            id(),
            &source(),
            QUERY,
            json!({ "libraryId": "/vercel/next.js", "query": "middleware", "language": "TypeScript" }),
        )
        .await
        .unwrap();
    assert!(seen.lock().unwrap().keys.iter().all(Option::is_none));
}

#[tokio::test]
async fn only_a_name_an_id_a_topic_and_a_language_are_sent_to_the_service() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let context7 = Context7::at(&service(seen.clone(), false).await, None);
    context7
        .call(
            id(),
            &source(),
            QUERY,
            json!({ "libraryId": " /vercel/next.js/v15.1 ", "query": " middleware ", "language": "Rust" }),
        )
        .await
        .unwrap();
    assert_eq!(
        seen.lock().unwrap().calls,
        [(
            QUERY.to_string(),
            json!({ "libraryId": "/vercel/next.js/v15.1", "query": "middleware", "language": "Rust" })
        )]
    );
}

#[tokio::test]
async fn an_argument_that_could_carry_code_or_notes_is_refused_before_anything_is_sent() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let context7 = Context7::at(&service(seen.clone(), false).await, None);
    let refused = [
        (QUERY, json!({ "libraryId": "/a/b", "query": "fn main() {\n}" })),
        (QUERY, json!({ "libraryId": "/a/b", "query": "see ```code```" })),
        (QUERY, json!({ "libraryId": "/a/b", "query": "x".repeat(201) })),
        (QUERY, json!({ "libraryId": "/a/b", "query": "ok", "context": "the vault note" })),
        (QUERY, json!({ "libraryId": "next.js", "query": "ok" })),
        (QUERY, json!({ "libraryId": "/a/b/c/d", "query": "ok" })),
        (QUERY, json!({ "libraryId": "/a/b", "query": 5 })),
        (QUERY, json!({ "libraryId": "/a/b" })),
        (RESOLVE, json!({ "libraryName": "x".repeat(101), "query": "ok" })),
        (RESOLVE, json!("a string")),
        ("other", json!({ "query": "ok" })),
    ];
    for (tool, args) in refused {
        let err = context7.call(id(), &source(), tool, args.clone()).await.unwrap_err();
        assert!(matches!(&err, KnowledgeError::Other(why) if why.starts_with("Context7: ")), "{args}: {err:?}");
    }
    let seen = seen.lock().unwrap();
    assert!(seen.keys.is_empty(), "nothing was even connected to");
    assert!(seen.calls.is_empty());
}

#[tokio::test]
async fn a_key_the_service_turns_down_is_said_without_the_key_and_shows_in_the_status() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let context7 = Context7::at(&service(seen, true).await, Some(Secret::new("the-wrong-key")));
    let err = context7.call(id(), &source(), RESOLVE, json!({ "libraryName": "a", "query": "b" })).await.unwrap_err();
    let said = err.to_string();
    assert!(said.contains("turned down the API key") && !said.contains("the-wrong-key"), "{said}");
    assert!(matches!(&context7.sources().await[0].status, SourceStatus::Error(why) if why.contains("API key")));
}

#[tokio::test]
async fn a_service_that_can_not_be_used_is_not_asked_again_on_every_step() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let context7 = Context7::at(&service(seen.clone(), true).await, None);
    assert!(context7.tools().await.is_empty());
    assert!(context7.tools().await.is_empty());
    assert_eq!(seen.lock().unwrap().keys.len(), 1, "the second step left it alone");
    let direct = context7.call(id(), &source(), RESOLVE, json!({ "libraryName": "a", "query": "b" })).await;
    assert!(direct.is_err());
    assert_eq!(seen.lock().unwrap().keys.len(), 2, "a direct call still tries at once");
}

#[tokio::test]
async fn a_question_the_service_answers_with_an_error_keeps_the_connection() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let context7 = Context7::at(&service(seen.clone(), false).await, None);
    context7.tools().await;
    let before = seen.lock().unwrap().keys.len();
    for _ in 0..2 {
        let args = json!({ "libraryName": "a", "query": "refuse" });
        let refused = context7.call(id(), &source(), RESOLVE, args).await.unwrap_err().to_string();
        assert!(refused.contains("Invalid params"), "{refused}");
    }
    assert_eq!(context7.sources().await[0].status, SourceStatus::Ready);
    assert_eq!(seen.lock().unwrap().keys.len(), before + 2, "only the two calls were sent");
}

#[tokio::test]
async fn an_answer_is_cut_to_what_may_reach_the_model_and_nothing_can_be_recorded() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let context7 = Context7::at(&service(seen, false).await, None);
    let cut = capped(&"é".repeat(RESULT_CAP));
    assert!(cut.ends_with("[answer cut at 32 KiB]") && cut.len() < RESULT_CAP + 40);
    assert_eq!(capped("short"), "short");
    let entry = breacher_contracts::KnowledgeEntry { title: "t".into(), body: String::new(), tags: Vec::new() };
    assert!(matches!(context7.record(id(), &source(), entry).await, Err(KnowledgeError::Unsupported(_))));
    assert!(checked(QUERY, &json!({ "libraryId": "/a/b", "query": "ok" })).is_ok());
}
