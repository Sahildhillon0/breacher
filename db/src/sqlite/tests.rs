use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use breacher_contracts::conformance::store::run;
use breacher_contracts::{
    AccountRef, Action, ActionId, ActionRecord, ActionRequest, Content, Message, NewSession, Observation, Outcome,
    ProviderId, Role, SandboxAction, Store, StoreError, Timestamp, Verdict, WorkspaceInfo,
};
use futures::executor::block_on;

use super::{SqliteStore, latest};

/// A fresh folder for one test, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("breacher-db-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn db(&self) -> PathBuf {
        self.0.join("breacher").join("breacher.db")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_session(at: u64) -> NewSession {
    NewSession {
        workspace: WorkspaceInfo { name: "demo".into(), root: std::env::temp_dir().join("demo") },
        account: AccountRef::new("anthropic", "default"),
        started_at: Timestamp(at),
        engagement: None,
    }
}

fn user(text: &str) -> Message {
    Message::text(Role::User, text, Timestamp(1))
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_store_conforms_in_memory() {
    run(|| block_on(SqliteStore::in_memory()).expect("in-memory store")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_store_conforms_on_a_file() {
    let scratch = Scratch::new("conformance");
    let n = AtomicUsize::new(0);
    run(|| {
        let path = scratch.0.join(format!("db-{}.db", n.fetch_add(1, Ordering::SeqCst)));
        block_on(SqliteStore::open(path)).expect("file store")
    })
    .await;
}

#[tokio::test]
async fn the_bundled_sqlite_has_fts5() {
    let store = SqliteStore::in_memory().await.unwrap();
    let options = store
        .call(|conn| {
            let mut query = conn.prepare("PRAGMA compile_options").map_err(super::backend)?;
            let rows = query.query_map([], |row| row.get::<_, String>(0)).map_err(super::backend)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(super::backend)
        })
        .await
        .unwrap();
    assert!(options.iter().any(|o| o == "ENABLE_FTS5"), "{options:?}");
}

/// Everything a session holds, of every kind, comes back after the file is closed and opened
/// again by a new store.
#[tokio::test]
async fn reopening_the_file_returns_everything() {
    let scratch = Scratch::new("reopen");
    let request = ActionRequest {
        id: ActionId::new("toolu_1"),
        action: Action::Sandbox {
            action: SandboxAction::Exec { command: "ls".into(), cwd: None, timeout_ms: None, background: false },
        },
        reason: Some("look".into()),
    };
    let observation = Observation::new(
        ActionId::new("toolu_1"),
        Outcome::Exec { exit_code: Some(0), stdout: "a.rs\n".into(), stderr: String::new() },
    );
    let messages = vec![
        user("list it"),
        Message {
            role: Role::Agent,
            content: Content::Reasoning {
                provider: ProviderId::new("anthropic"),
                data: serde_json::json!({ "type": "thinking", "thinking": "", "signature": "sig==", "n": 1.5 }),
            },
            at: Timestamp(2),
        },
        Message::text(Role::Agent, "Looking.", Timestamp(3)),
        Message { role: Role::Agent, content: Content::Action { request: request.clone() }, at: Timestamp(4) },
        Message {
            role: Role::Observation,
            content: Content::Observation { observation: observation.clone() },
            at: Timestamp(5),
        },
        Message { role: Role::Agent, content: Content::Summary { text: "listed".into() }, at: Timestamp(6) },
    ];
    let record = ActionRecord {
        request,
        verdict: Verdict::Allow,
        approved_by: Some(breacher_contracts::ApprovedBy::User),
        observation: Some(observation),
        checkpoint: Some(breacher_contracts::CheckpointId::new("run-1.3")),
        at: Timestamp(5),
    };

    let id = {
        let store = SqliteStore::open(scratch.db()).await.unwrap();
        let info = store.create_session(new_session(100)).await.unwrap();
        for message in &messages {
            store.append_message(&info.id, message.clone()).await.unwrap();
        }
        store.append_action(&info.id, record.clone()).await.unwrap();
        info.id
    };

    let store = SqliteStore::open(scratch.db()).await.unwrap();
    let loaded = store.load_session(&id).await.unwrap();
    assert_eq!(loaded.messages, messages);
    assert_eq!(loaded.actions, vec![record]);
    assert_eq!(loaded.info.first_message.as_deref(), Some("list it"));
    assert_eq!(loaded.info.started_at, Timestamp(100));
    assert_eq!(store.list_sessions().await.unwrap(), vec![loaded.info]);
}

/// A file written before usage was kept (version 1) is brought up to date with its sessions
/// intact, and usage recorded after survives reopening.
#[tokio::test]
async fn a_version_1_file_gains_usage_and_keeps_its_sessions() {
    let scratch = Scratch::new("v1");
    std::fs::create_dir_all(scratch.db().parent().unwrap()).unwrap();
    {
        let mut conn = raw(&scratch.db());
        let tx = conn.transaction().unwrap();
        tx.execute_batch(crate::sqlite::MIGRATIONS[0]).unwrap();
        tx.pragma_update(None, "user_version", 1).unwrap();
        tx.execute(
            "INSERT INTO sessions (id, workspace, account, started_at) VALUES ('old', ?1, ?2, 7)",
            [
                serde_json::to_string(&new_session(7).workspace).unwrap(),
                serde_json::to_string(&new_session(7).account).unwrap(),
            ],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    let account = new_session(7).account;
    let usage =
        breacher_contracts::Usage { input_tokens: 3, output_tokens: 4, cached_tokens: 0, cost_micro_usd: Some(5) };
    {
        let store = SqliteStore::open(scratch.db()).await.unwrap();
        assert_eq!(user_version(&scratch.db()), latest());
        let old = breacher_contracts::SessionId::new("old");
        let info = store.load_session(&old).await.unwrap().info;
        assert_eq!((info.started_at, info.engagement), (Timestamp(7), None));
        let record = |usage| breacher_contracts::UsageRecord {
            account: account.clone(),
            model: "m".into(),
            usage,
            at: Timestamp(8),
        };
        store.record_usage(&old, record(Some(usage))).await.unwrap();
        store.record_usage(&old, record(None)).await.unwrap();
    }
    let store = SqliteStore::open(scratch.db()).await.unwrap();
    let mut expected = breacher_contracts::AccountUsage::new(account);
    expected.add(Some(&usage));
    expected.add(None);
    assert_eq!(store.usage_by_account().await.unwrap(), vec![expected]);
}

/// A file from before engagements (version 2, the last one without them) keeps its sessions, which
/// belong to none, and can hold new ones that do.
#[tokio::test]
async fn a_version_2_file_gains_engagements_and_keeps_its_sessions() {
    let scratch = Scratch::new("v2");
    std::fs::create_dir_all(scratch.db().parent().unwrap()).unwrap();
    {
        let mut conn = raw(&scratch.db());
        let tx = conn.transaction().unwrap();
        for step in &crate::sqlite::MIGRATIONS[..2] {
            tx.execute_batch(step).unwrap();
        }
        tx.pragma_update(None, "user_version", 2).unwrap();
        tx.execute(
            "INSERT INTO sessions (id, workspace, account, started_at, first_message) VALUES ('old', ?1, ?2, 7, 'hi')",
            [
                serde_json::to_string(&new_session(7).workspace).unwrap(),
                serde_json::to_string(&new_session(7).account).unwrap(),
            ],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO messages (session_id, text, body) VALUES ('old', 'hi', ?1)",
            [serde_json::to_string(&user("hi")).unwrap()],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    let linked = {
        let store = SqliteStore::open(scratch.db()).await.unwrap();
        let engagement = store
            .create_engagement(breacher_contracts::NewEngagement {
                kind: breacher_contracts::EngagementKind::Bounty { classes: vec![] },
                title: "acme".into(),
                workspace: new_session(8).workspace,
                targets: vec![],
                scope: breacher_contracts::Scope::empty(),
                toolkit: breacher_contracts::ToolkitProfile::default(),
                flag_format: None,
                created_at: Timestamp(8),
            })
            .await
            .unwrap();
        store.create_session(NewSession { engagement: Some(engagement.id), ..new_session(8) }).await.unwrap()
    };
    assert_eq!(user_version(&scratch.db()), latest());
    let store = SqliteStore::open(scratch.db()).await.unwrap();
    let old = store.load_session(&breacher_contracts::SessionId::new("old")).await.unwrap();
    assert_eq!((old.info.engagement.clone(), old.messages), (None, vec![user("hi")]));
    assert_eq!(store.search("hi").await.unwrap().len(), 1, "still found");
    assert!(linked.engagement.is_some());
    assert_eq!(store.list_sessions().await.unwrap(), vec![linked, old.info], "kept across a reopen");
}

/// A plain connection, patient with a store thread still closing its own.
fn raw(path: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    conn
}

fn user_version(path: &Path) -> i64 {
    let conn = raw(path);
    conn.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap()
}

/// A new (or empty) file is migrated to the latest version; on Unix it is private.
#[tokio::test]
async fn an_empty_file_is_migrated() {
    let scratch = Scratch::new("migrate");
    std::fs::create_dir_all(scratch.db().parent().unwrap()).unwrap();
    std::fs::write(scratch.db(), b"").unwrap();
    let store = SqliteStore::open(scratch.db()).await.unwrap();
    store.create_session(new_session(1)).await.unwrap();
    drop(store);
    assert_eq!(user_version(&scratch.db()), latest());

    // Opening again applies nothing twice.
    let store = SqliteStore::open(scratch.db()).await.unwrap();
    assert_eq!(store.list_sessions().await.unwrap().len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn a_new_file_is_readable_by_its_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new("private");
    let store = SqliteStore::open(scratch.db()).await.unwrap();
    store.create_session(new_session(1)).await.unwrap();
    let mode = std::fs::metadata(scratch.db()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

/// A file from a newer Breacher is refused with a clear error, and not changed at all.
#[tokio::test]
async fn a_newer_file_is_refused_and_left_alone() {
    let scratch = Scratch::new("newer");
    {
        let store = SqliteStore::open(scratch.db()).await.unwrap();
        store.create_session(new_session(1)).await.unwrap();
    }
    {
        let conn = raw(&scratch.db());
        conn.pragma_update(None, "user_version", latest() + 1).unwrap();
        // Everything into the main file before the snapshot. The first store closes its
        // connection on its own thread, possibly after this; once the WAL is empty its closing
        // checkpoint has nothing to write. Retry while that connection is still busy.
        loop {
            let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0)).unwrap();
            if busy == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    let before = std::fs::read(scratch.db()).unwrap();
    let Err(StoreError::Backend(message)) = SqliteStore::open(scratch.db()).await else {
        panic!("a newer file must be refused")
    };
    assert!(message.contains("newer Breacher") && message.contains(&scratch.db().display().to_string()), "{message}");
    assert_eq!(std::fs::read(scratch.db()).unwrap(), before, "the file must not change");
    assert_eq!(user_version(&scratch.db()), latest() + 1);
}

/// A file that isn't a database gives an error naming it, and is left exactly as it was.
#[tokio::test]
async fn a_corrupt_file_is_reported_and_left_alone() {
    let scratch = Scratch::new("corrupt");
    std::fs::create_dir_all(scratch.db().parent().unwrap()).unwrap();
    let garbage: Vec<u8> = (0..8192u32).map(|i| (i * 7 + 3) as u8).collect();
    std::fs::write(scratch.db(), &garbage).unwrap();
    let Err(StoreError::Backend(message)) = SqliteStore::open(scratch.db()).await else {
        panic!("a corrupt file must be an error")
    };
    assert!(message.contains(&scratch.db().display().to_string()), "names the file: {message}");
    assert!(message.contains("left as it is"), "{message}");
    assert_eq!(std::fs::read(scratch.db()).unwrap(), garbage, "the file must not change");
}

/// Two stores (two Breacher instances) writing to one file at the same time both succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_connections_write_at_once() {
    let scratch = Scratch::new("two");
    let first = Arc::new(SqliteStore::open(scratch.db()).await.unwrap());
    let second = Arc::new(SqliteStore::open(scratch.db()).await.unwrap());
    let a = first.create_session(new_session(1)).await.unwrap().id;
    let b = second.create_session(new_session(2)).await.unwrap().id;
    let write =
        |store: Arc<SqliteStore>, mine: breacher_contracts::SessionId, shared: breacher_contracts::SessionId| {
            tokio::spawn(async move {
                for i in 0..100 {
                    store.append_message(&mine, user(&format!("own {i}"))).await.unwrap();
                    store.append_message(&shared, user(&format!("shared {i}"))).await.unwrap();
                }
            })
        };
    let (x, y) = (write(first.clone(), a.clone(), b.clone()), write(second.clone(), b.clone(), a.clone()));
    x.await.unwrap();
    y.await.unwrap();
    for (store, id) in [(&first, &a), (&second, &b)] {
        let messages = store.load_session(id).await.unwrap().messages;
        assert_eq!(messages.len(), 200);
        let own: Vec<_> = messages
            .iter()
            .filter_map(|m| match &m.content {
                Content::Text { text } if text.starts_with("own") => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(own, (0..100).map(|i| format!("own {i}")).collect::<Vec<_>>(), "one writer's order is kept");
    }
}

/// Several instances starting at once on a new path all get the history. Each round is one chance
/// for them to meet while the file changes to WAL mode.
#[test]
fn instances_opening_a_new_file_at_once_all_succeed() {
    let scratch = Scratch::new("together");
    for round in 0..40 {
        let path = scratch.0.join(format!("{round}.db"));
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let open = || {
                start.wait();
                block_on(SqliteStore::open(path.clone())).map(drop)
            };
            let all: Vec<_> = (0..4).map(|_| scope.spawn(open)).collect();
            for opened in all {
                assert_eq!(opened.join().unwrap(), Ok(()), "round {round}");
            }
        });
    }
}

/// The change to WAL mode waits for another instance's lock, which SQLite itself doesn't do.
#[tokio::test]
async fn opening_a_new_file_waits_for_a_lock_on_it() {
    let scratch = Scratch::new("locked");
    let path = scratch.0.join("new.db");
    let other = raw(&path);
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        other.execute_batch("ROLLBACK").unwrap();
    });
    let store = SqliteStore::open(&path).await.unwrap();
    release.join().unwrap();
    store.create_session(new_session(1)).await.unwrap();
}

/// A kind of action or content this build doesn't have is said to come from a newer Breacher, not
/// to be damage; only its own session is affected.
#[tokio::test]
async fn a_record_from_a_newer_breacher_is_named_as_one() {
    let scratch = Scratch::new("future");
    let store = SqliteStore::open(scratch.db()).await.unwrap();
    let fine = store.create_session(new_session(1)).await.unwrap().id;
    let known = serde_json::to_string(&user("hi")).unwrap();
    let message = known.replace("\"text\"", "\"from_the_future\"");
    assert_ne!(known, message);
    let action = r#"{"request":{"id":"a","action":{"target":"from_the_future"},"reason":null},"verdict":"allow","observation":null,"at":1}"#;
    for (table, body) in [("messages", message.as_str()), ("actions", action)] {
        let id = store.create_session(new_session(2)).await.unwrap().id;
        raw(&scratch.db())
            .execute(&format!("INSERT INTO {table} (session_id, body) VALUES (?1, ?2)"), [id.as_str(), body])
            .unwrap();
        let Err(StoreError::Backend(error)) = store.load_session(&id).await else { panic!("{table}: must not load") };
        assert!(error.contains("newer Breacher") && error.contains("from_the_future"), "{table}: {error}");
    }
    assert!(store.load_session(&fine).await.is_ok());
    assert_eq!(store.list_sessions().await.unwrap().len(), 3);
}

/// An account's total counts what other instances add, and reads each record only once: it is
/// asked for before every step.
#[tokio::test]
async fn an_accounts_total_reads_only_the_new_records() {
    let scratch = Scratch::new("total");
    let (first, second) =
        (SqliteStore::open(scratch.db()).await.unwrap(), SqliteStore::open(scratch.db()).await.unwrap());
    let id = first.create_session(new_session(1)).await.unwrap().id;
    let account = new_session(1).account;
    let record = |account: &AccountRef, cost| breacher_contracts::UsageRecord {
        account: account.clone(),
        model: "m".into(),
        usage: Some(breacher_contracts::Usage {
            input_tokens: 1,
            output_tokens: 1,
            cached_tokens: 0,
            cost_micro_usd: Some(cost),
        }),
        at: Timestamp(1),
    };
    first.record_usage(&id, record(&account, 5)).await.unwrap();
    assert_eq!(first.usage_of_account(&account).await.unwrap().cost_micro_usd, 5);
    // Reading the counted record again would now be an error.
    raw(&scratch.db()).execute("UPDATE usage SET body = 'read already'", []).unwrap();
    assert_eq!(first.usage_of_account(&account).await.unwrap().cost_micro_usd, 5);
    second.record_usage(&id, record(&account, 7)).await.unwrap();
    second.record_usage(&id, record(&AccountRef::new("anthropic", "other"), 100)).await.unwrap();
    let total = first.usage_of_account(&account).await.unwrap();
    assert_eq!((total.cost_micro_usd, total.steps), (12, 2));
}

/// A search nobody waits for any more doesn't run; a write always does.
#[tokio::test]
async fn an_abandoned_read_is_skipped_and_an_abandoned_write_is_not() {
    let store = SqliteStore::in_memory().await.unwrap();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let ran = Arc::new(AtomicUsize::new(0));
    let add = |n: usize| {
        let ran = ran.clone();
        move |_: &mut rusqlite::Connection| {
            ran.fetch_add(n, Ordering::SeqCst);
            Ok(())
        }
    };
    {
        // The first job holds the thread while the others queue behind it and are dropped.
        let mut busy = Box::pin(store.call(move |_| {
            let _ = wait.recv();
            Ok(())
        }));
        let mut read = Box::pin(store.call_if_wanted(add(1)));
        let mut write = Box::pin(store.call(add(10)));
        assert!(futures::poll!(&mut busy).is_pending());
        assert!(futures::poll!(&mut read).is_pending());
        assert!(futures::poll!(&mut write).is_pending());
    }
    go.send(()).unwrap();
    store.call_if_wanted(add(100)).await.unwrap();
    assert_eq!(ran.load(Ordering::SeqCst), 110);
}

/// With many matches in each session, every hit is its session's best message, and a snippet is
/// made for that one only.
#[tokio::test]
async fn search_makes_a_snippet_only_for_each_sessions_best_match() {
    let store = SqliteStore::in_memory().await.unwrap();
    let filler = "word ".repeat(40);
    let mut sessions = Vec::new();
    for s in 0..3 {
        let id = store.create_session(new_session(s)).await.unwrap().id;
        for m in 0..30 {
            let text = if m == 17 { format!("world{s} best") } else { format!("world {filler}{m}") };
            store.append_message(&id, user(&text)).await.unwrap();
        }
        sessions.push(id);
    }
    let hits = store.search("worl").await.unwrap();
    assert_eq!(hits.len(), 3);
    for (s, id) in sessions.iter().enumerate() {
        let hit = hits.iter().find(|hit| hit.session == *id).unwrap();
        assert_eq!(hit.snippet, format!("world{s} best"));
    }
    let made = store.call(|conn| super::snippets(conn, "\"worl\"*", &[(18, String::new()), (48, String::new())]));
    let mut made: Vec<_> = made.await.unwrap().into_iter().collect();
    made.sort();
    assert_eq!(made, vec![(18, "world0 best".to_string()), (48, "world1 best".to_string())]);
}

#[tokio::test]
async fn search_ranks_the_best_match_first_and_ignores_case() {
    let store = SqliteStore::in_memory().await.unwrap();
    let long = store.create_session(new_session(1)).await.unwrap().id;
    let short = store.create_session(new_session(2)).await.unwrap().id;
    let none = store.create_session(new_session(3)).await.unwrap().id;
    let filler = "word ".repeat(60);
    store.append_message(&long, user(&format!("{filler} a needle somewhere\n{filler}"))).await.unwrap();
    store.append_message(&short, user("the NEEDLE, the needle")).await.unwrap();
    store.append_message(&none, user("nothing to see")).await.unwrap();
    // Not searched: only text messages are.
    let summary = Message { role: Role::Agent, content: Content::Summary { text: "needle".into() }, at: Timestamp(1) };
    store.append_message(&none, summary).await.unwrap();

    let hits = store.search("NeEdLe").await.unwrap();
    let sessions: Vec<_> = hits.iter().map(|h| h.session.clone()).collect();
    assert_eq!(sessions, vec![short, long.clone()], "best match first, one hit per session");
    let snippet = &hits[1].snippet;
    assert!(snippet.contains("needle") && snippet.len() < 200, "short, around the match: {snippet:?}");
    assert!(!snippet.chars().any(char::is_control), "one line: {snippet:?}");

    assert_eq!(store.search("need").await.unwrap().len(), 2, "the last word may be a prefix");
    assert_eq!(store.search("needle nothing").await.unwrap().len(), 0, "every word must match");
    assert!(store.search("  ").await.unwrap().is_empty());
    for odd in ["\"", "needle AND (", "NEAR(x", "*", "a:b"] {
        assert!(store.search(odd).await.is_ok(), "typed text is never FTS5 syntax: {odd}");
    }
}

#[test]
fn snippets_are_one_line() {
    assert_eq!(super::one_line("a\nb\r\n\tc  \u{1b}[31md"), "a b c [31md");
}

#[tokio::test(flavor = "multi_thread")]
async fn evidence_appends_and_loads_oldest_first() {
    use breacher_contracts::{
        Category, EngagementId, EngagementKind, EvidenceKind, NewEngagement, NewEvidence, Scope, ToolkitProfile,
    };
    let store = SqliteStore::in_memory().await.unwrap();
    let engagement = store
        .create_engagement(NewEngagement {
            kind: EngagementKind::Ctf { category: Category::Web },
            title: "login".into(),
            workspace: new_session(0).workspace,
            targets: vec![],
            scope: Scope::empty(),
            toolkit: ToolkitProfile::default(),
            flag_format: None,
            created_at: Timestamp(0),
        })
        .await
        .unwrap()
        .id;
    assert!(store.load_evidence(&engagement).await.unwrap().is_empty(), "no evidence yet");
    let first = store
        .append_evidence(NewEvidence {
            engagement: engagement.clone(),
            kind: EvidenceKind::Flag { value: "flag{one}".into() },
        })
        .await
        .unwrap();
    assert!(!first.id.as_str().is_empty(), "the store assigns an id");
    let second = store
        .append_evidence(NewEvidence {
            engagement: engagement.clone(),
            kind: EvidenceKind::Note { text: "a note".into() },
        })
        .await
        .unwrap();
    let loaded = store.load_evidence(&engagement).await.unwrap();
    assert_eq!(loaded, vec![first, second], "evidence loads oldest first");
    assert!(store.load_evidence(&EngagementId::new("ghost")).await.unwrap().is_empty(), "unknown engagement is empty");
    // An item for an unknown engagement is refused (the foreign key).
    assert!(matches!(
        store
            .append_evidence(NewEvidence {
                engagement: EngagementId::new("ghost"),
                kind: EvidenceKind::Note { text: "x".into() },
            })
            .await,
        Err(StoreError::EngagementNotFound(_))
    ));
}
