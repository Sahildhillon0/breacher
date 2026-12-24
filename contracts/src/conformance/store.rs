//! Conformance suite for [`Store`].

use super::{T0, account, id, workspace};
use crate::{
    AccountRef, AccountUsage, Action, ActionRecord, ActionRequest, ApprovedBy, Category, Content, EngagementId,
    EngagementKind, FlagFormat, Message, NewEngagement, NewSession, Observation, Outcome, Role, SandboxAction, Scope,
    SessionId, Store, StoreError, Target, TargetKind, Timestamp, ToolkitPreset, ToolkitProfile, Usage, UsageRecord,
    Verdict,
};

fn new_session(at: Timestamp) -> NewSession {
    NewSession { workspace: workspace(), account: account(), started_at: at, engagement: None }
}

/// Runs every scenario, each on a fresh store from `fresh`.
pub async fn run<S: Store, F: Fn() -> S>(fresh: F) {
    create_then_load(&fresh()).await;
    appends_keep_order(&fresh()).await;
    unknown_session_is_not_found(&fresh()).await;
    list_is_newest_first(&fresh()).await;
    search_finds_text(&fresh()).await;
    summaries_keep_their_marker(&fresh()).await;
    first_message_is_the_first_user_text(&fresh()).await;
    usage_adds_up_per_account_and_unknown_is_never_zero(&fresh()).await;
    engagements_round_trip(&fresh()).await;
    a_session_keeps_its_engagement(&fresh()).await;
}

async fn a_session_keeps_its_engagement(store: &dyn Store) {
    let engagement = store
        .create_engagement(NewEngagement {
            kind: EngagementKind::Ctf { category: Category::Web },
            title: "login".into(),
            workspace: workspace(),
            targets: vec![],
            scope: Scope::empty(),
            toolkit: ToolkitProfile::default(),
            flag_format: None,
            created_at: T0,
        })
        .await
        .unwrap()
        .id;
    let linked = NewSession { engagement: Some(engagement.clone()), ..new_session(T0) };
    // One engagement, several sessions.
    for _ in 0..2 {
        let info = store.create_session(linked.clone()).await.expect("a session of an engagement");
        assert_eq!(info.engagement.as_ref(), Some(&engagement), "create_session returns the engagement");
        assert_eq!(store.load_session(&info.id).await.unwrap().info, info, "load_session keeps the engagement");
        assert!(store.list_sessions().await.unwrap().contains(&info), "list_sessions keeps the engagement");
    }
    let plain = store.create_session(new_session(T0)).await.unwrap();
    assert_eq!(store.load_session(&plain.id).await.unwrap().info.engagement, None, "an ordinary session has none");

    let before = store.list_sessions().await.unwrap().len();
    let ghost = NewSession { engagement: Some(EngagementId::new("ghost")), ..new_session(T0) };
    assert!(
        matches!(store.create_session(ghost).await, Err(StoreError::EngagementNotFound(_))),
        "a session for an unknown engagement must be refused"
    );
    assert_eq!(store.list_sessions().await.unwrap().len(), before, "a refused session isn't stored");
}

async fn engagements_round_trip(store: &dyn Store) {
    let ghost = EngagementId::new("ghost");
    assert!(
        matches!(store.load_engagement(&ghost).await, Err(StoreError::EngagementNotFound(_))),
        "an unknown engagement is not found"
    );
    assert!(store.list_engagements().await.unwrap().is_empty(), "nothing created yet");

    let new = NewEngagement {
        kind: EngagementKind::Ctf { category: Category::Pwn },
        title: "baby-rev".into(),
        workspace: workspace(),
        targets: vec![Target {
            kind: TargetKind::Remote { host: "ctf.example".into(), port: 1337, tls: false },
            label: "service".into(),
        }],
        scope: Scope::empty(),
        toolkit: ToolkitProfile::preset(ToolkitPreset::Pwn),
        flag_format: Some(FlagFormat { pattern: r"flag\{.*\}".into() }),
        created_at: T0,
    };
    let created = store.create_engagement(new).await.expect("create_engagement");
    assert_eq!(created.title, "baby-rev");
    assert!(!created.id.as_str().is_empty(), "the store assigns an id");
    assert_eq!(
        store.load_engagement(&created.id).await.expect("load_engagement"),
        created,
        "an engagement round-trips"
    );

    // A later engagement lists first (newest first).
    let mut later = NewEngagement {
        kind: EngagementKind::Bounty { classes: vec![] },
        title: "acme bounty".into(),
        workspace: workspace(),
        targets: vec![],
        scope: Scope::empty(),
        toolkit: ToolkitProfile::default(),
        flag_format: None,
        created_at: Timestamp(T0.0 + 1000),
    };
    later.scope.in_scope.push(crate::ScopeRule { host: "acme.com".into(), ports: None, path_prefix: None });
    let newer = store.create_engagement(later).await.unwrap();
    let listed = store.list_engagements().await.unwrap();
    assert_eq!(listed.len(), 2, "both engagements listed");
    assert_eq!(listed[0].id, newer.id, "list_engagements is newest first");

    // Update persists a grown engagement.
    let mut changed = created.clone();
    changed.targets.push(Target { kind: TargetKind::File { path: "chall.bin".into() }, label: "binary".into() });
    store.update_engagement(&changed).await.expect("update_engagement");
    assert_eq!(store.load_engagement(&created.id).await.unwrap(), changed, "the update persists");

    // Updating an unknown engagement is not found.
    let mut orphan = changed;
    orphan.id = EngagementId::new("orphan-does-not-exist");
    assert!(
        matches!(store.update_engagement(&orphan).await, Err(StoreError::EngagementNotFound(_))),
        "updating an unknown engagement is not found"
    );
}

async fn create_then_load(store: &dyn Store) {
    let info = store.create_session(new_session(T0)).await.expect("create_session");
    assert_eq!(info.workspace, workspace());
    assert_eq!(info.account, account());
    assert_eq!(info.started_at, T0);
    assert_eq!(info.first_message, None, "no user message yet");
    let record = store.load_session(&info.id).await.expect("load_session");
    assert_eq!(record.info, info);
    assert!(record.messages.is_empty() && record.actions.is_empty());
    let listed = store.list_sessions().await.expect("list_sessions");
    assert!(listed.iter().any(|s| s.id == info.id), "new session missing from list");
}

async fn appends_keep_order(store: &dyn Store) {
    let s = store.create_session(new_session(T0)).await.unwrap().id;
    let first = Message::text(Role::User, "first", Timestamp(1));
    let request = ActionRequest {
        id: id(1),
        action: Action::Sandbox { action: SandboxAction::ListDir { path: ".".into() } },
        reason: None,
    };
    let proposal =
        Message { role: Role::Agent, content: Content::Action { request: request.clone() }, at: Timestamp(2) };
    let observation = Observation::new(id(1), Outcome::Listing { entries: vec![] });
    store.append_message(&s, first.clone()).await.unwrap();
    store.append_message(&s, proposal.clone()).await.unwrap();
    let record = ActionRecord {
        request,
        verdict: Verdict::Allow,
        approved_by: Some(ApprovedBy::User),
        observation: Some(observation),
        checkpoint: Some(crate::CheckpointId::new("c1")),
        at: Timestamp(3),
    };
    store.append_action(&s, record.clone()).await.unwrap();
    let loaded = store.load_session(&s).await.unwrap();
    assert_eq!(loaded.messages, vec![first, proposal], "messages must round-trip in order");
    assert_eq!(loaded.actions, vec![record], "actions must round-trip");
}

async fn unknown_session_is_not_found(store: &dyn Store) {
    let ghost = SessionId::new("conformance-does-not-exist");
    assert!(matches!(store.load_session(&ghost).await, Err(StoreError::NotFound(_))));
    let msg = Message::text(Role::User, "x", T0);
    assert!(matches!(store.append_message(&ghost, msg).await, Err(StoreError::NotFound(_))));
}

async fn list_is_newest_first(store: &dyn Store) {
    let older = store.create_session(new_session(Timestamp(10))).await.unwrap().id;
    let newer = store.create_session(new_session(Timestamp(20))).await.unwrap().id;
    let ids: Vec<_> = store.list_sessions().await.unwrap().into_iter().map(|s| s.id).collect();
    let pos = |x: &SessionId| ids.iter().position(|i| i == x).expect("session listed");
    assert!(pos(&newer) < pos(&older), "list_sessions must be newest first");
}

async fn search_finds_text(store: &dyn Store) {
    let s = store.create_session(new_session(T0)).await.unwrap().id;
    store.append_message(&s, Message::text(Role::User, "find the Needle here", T0)).await.unwrap();
    let hits = store.search("needle").await.unwrap();
    assert!(hits.iter().any(|h| h.session == s), "case-insensitive search must find the message");
    assert!(store.search("zz-absent-term-zz").await.unwrap().is_empty());
}

/// D-029: a `Done` summary must come back as a summary, never as agent text, so a resumed
/// session can keep it away from the brain.
async fn summaries_keep_their_marker(store: &dyn Store) {
    let s = store.create_session(new_session(T0)).await.unwrap().id;
    let said = Message::text(Role::Agent, "all done", Timestamp(1));
    let summary =
        Message { role: Role::Agent, content: Content::Summary { text: "ran the tests".into() }, at: Timestamp(2) };
    store.append_message(&s, said.clone()).await.unwrap();
    store.append_message(&s, summary.clone()).await.unwrap();
    let loaded = store.load_session(&s).await.unwrap();
    assert_eq!(loaded.messages, vec![said, summary], "a summary must keep its marker (D-029)");
}

/// `first_message` is the first user text, whatever comes before or after it.
async fn first_message_is_the_first_user_text(store: &dyn Store) {
    let s = store.create_session(new_session(T0)).await.unwrap().id;
    store.append_message(&s, Message::text(Role::System, "a note", Timestamp(1))).await.unwrap();
    store.append_message(&s, Message::text(Role::Agent, "hello", Timestamp(2))).await.unwrap();
    store.append_message(&s, Message::text(Role::User, "fix the build", Timestamp(3))).await.unwrap();
    store.append_message(&s, Message::text(Role::User, "and the tests", Timestamp(4))).await.unwrap();
    let first = Some("fix the build".to_string());
    assert_eq!(store.load_session(&s).await.unwrap().info.first_message, first, "first user text");
    let listed = store.list_sessions().await.unwrap().into_iter().find(|i| i.id == s).expect("listed");
    assert_eq!(listed.first_message, first, "list_sessions carries the first user text");
}

async fn usage_adds_up_per_account_and_unknown_is_never_zero(store: &dyn Store) {
    assert!(store.usage_by_account().await.unwrap().is_empty(), "nothing used yet");
    let work = AccountRef::new("gemini", "work");
    let home = AccountRef::new("anthropic", "default");
    assert_eq!(store.usage_of_account(&work).await.unwrap(), AccountUsage::new(work.clone()), "nothing used yet");
    let record = |account: &AccountRef, usage: Option<Usage>| UsageRecord {
        account: account.clone(),
        model: "m".into(),
        usage,
        at: Timestamp(5),
    };
    let priced = Usage { input_tokens: 100, output_tokens: 10, cached_tokens: 0, cost_micro_usd: Some(2_000) };
    let unpriced = Usage { input_tokens: 50, output_tokens: 5, cached_tokens: 0, cost_micro_usd: None };
    let first = store.create_session(new_session(T0)).await.unwrap().id;
    let second = store.create_session(new_session(Timestamp(1))).await.unwrap().id;
    store.record_usage(&first, record(&work, Some(priced))).await.unwrap();
    store.record_usage(&first, record(&home, Some(unpriced))).await.unwrap();
    store.record_usage(&second, record(&work, Some(priced))).await.unwrap();
    store.record_usage(&second, record(&work, None)).await.unwrap();
    let mut home_total = AccountUsage::new(home.clone());
    home_total.add(Some(&unpriced));
    let mut work_total = AccountUsage::new(work.clone());
    work_total.add(Some(&priced));
    work_total.add(Some(&priced));
    work_total.add(None);
    let mut expected = vec![home_total, work_total];
    expected.sort_by_cached_key(|row| row.account.to_string());
    assert_eq!(store.usage_by_account().await.unwrap(), expected, "one row per account, across sessions");
    for row in &expected {
        assert_eq!(store.usage_of_account(&row.account).await.unwrap(), *row, "one account's row, across sessions");
    }
    let work_row = &expected.iter().find(|u| u.account == work).unwrap();
    assert_eq!((work_row.cost_micro_usd, work_row.unknown_steps, work_row.steps), (4_000, 1, 2));
    // One session's own usage, per account (a resumed session's budgets start from it).
    let mut second_work = AccountUsage::new(work.clone());
    second_work.add(Some(&priced));
    second_work.add(None);
    assert_eq!(store.usage_of_session(&second).await.unwrap(), vec![second_work], "only that session's");
    assert_eq!(store.usage_of_session(&first).await.unwrap().len(), 2, "both accounts it used");
    let unknown = SessionId::new("no-such-session");
    assert!(store.usage_of_session(&unknown).await.unwrap().is_empty(), "an unknown session used nothing");
    assert!(matches!(
        store.record_usage(&unknown, record(&work, None)).await,
        Err(StoreError::NotFound(id)) if id == unknown
    ));
}
