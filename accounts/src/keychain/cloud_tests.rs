//! Cloud accounts in the keychain (D-114): only the profile's name is stored; `get` asks the
//! cloud's tool for a session, once however many wait, keeps it in memory while it is good, and
//! never stores it. Fake sources only: no cloud tool is run.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use breacher_contracts::{AccountRef, AuthMethod, CloudSession, Credential, Credentials, CredentialsError, ProviderId};
use breacher_contracts::{Secret, Timestamp};

use super::store::{MemoryStore, SecretStore};
use super::{CLOUD_MARGIN_MS, KeychainConfig, KeychainCredentials, now_ms};
use crate::cloud::CloudSource;

/// Hands out a numbered token each time it's asked, valid for `life` ms (or with no expiry).
struct Source {
    asked: AtomicUsize,
    life: Option<u64>,
    fail: Option<&'static str>,
    /// How long each session takes to come.
    takes: Duration,
}

impl Source {
    fn new(life: Option<u64>) -> Arc<Self> {
        Arc::new(Self { asked: AtomicUsize::new(0), life, fail: None, takes: Duration::from_millis(20) })
    }
}

#[async_trait]
impl CloudSource for Source {
    fn provider(&self) -> ProviderId {
        ProviderId::new("vertex")
    }

    async fn session(&self, profile: &str) -> Result<CloudSession, String> {
        let n = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        // Slow, so callers that come together all wait on the one asking.
        tokio::time::sleep(self.takes).await;
        if let Some(why) = self.fail {
            return Err(why.into());
        }
        Ok(CloudSession::Bearer {
            token: Secret::new(format!("ya29.{profile}-token-{n}-not-real")),
            expires_at: self.life.map(|life| Timestamp(now_ms() + life)),
        })
    }
}

fn vertex(label: &str) -> AccountRef {
    AccountRef::new("vertex", label)
}

fn token(credential: &Credential) -> String {
    match credential {
        Credential::CloudSession(CloudSession::Bearer { token, .. }) => token.expose().to_string(),
        other => panic!("expected a session: {other:?}"),
    }
}

fn keychain(store: &Arc<MemoryStore>, source: &Arc<Source>) -> KeychainCredentials {
    let store: Arc<dyn SecretStore> = store.clone();
    KeychainCredentials::with_store(store, KeychainConfig { cloud: vec![source.clone()], ..KeychainConfig::default() })
}

#[tokio::test]
async fn only_the_profile_is_stored_and_the_session_comes_from_the_tool_once() {
    let (store, source) = (Arc::new(MemoryStore::default()), Source::new(Some(3_600_000)));
    let credentials = keychain(&store, &source);
    let info = credentials.add(vertex("work"), Credential::CloudProfile { profile: "prod".into() }).await.unwrap();
    assert_eq!((info.method, info.hint.as_deref()), (AuthMethod::Cloud, Some("prod")));
    assert_eq!(store.raw("breacher/vertex/work"), None, "no secret is stored for a cloud account");

    // Five callers at once: the tool is asked once, and all get its session.
    let account = vertex("work");
    let get = || credentials.get(&account);
    let (a, b, c, d, e) = tokio::join!(get(), get(), get(), get(), get());
    let got: Vec<String> = [a, b, c, d, e].into_iter().map(|c| token(&c.unwrap())).collect();
    assert!(got.iter().all(|t| t == "ya29.prod-token-1-not-real"), "{got:?}");
    assert_eq!(source.asked.load(Ordering::SeqCst), 1);
    assert_eq!(
        token(&credentials.get(&vertex("work")).await.unwrap()),
        "ya29.prod-token-1-not-real",
        "kept while good"
    );

    // The session is a secret held: fingerprinted, and nowhere in the store.
    let prints = credentials.fingerprints().await.unwrap();
    assert_eq!(prints.find("ya29.prod-token-1-not-real").len(), 1);
    assert!(store.names().iter().all(|name| !store.raw(name).unwrap_or_default().contains("token-1")), "never stored");

    // A restart (a new instance on the same store) keeps the account, and asks the tool again.
    let restarted = keychain(&store, &source);
    assert_eq!(token(&restarted.get(&vertex("work")).await.unwrap()), "ya29.prod-token-2-not-real");
}

#[tokio::test]
async fn a_session_about_to_expire_is_asked_for_again_and_one_without_an_expiry_is_kept_a_while() {
    let (store, source) = (Arc::new(MemoryStore::default()), Source::new(Some(CLOUD_MARGIN_MS + 60_000)));
    let credentials = keychain(&store, &source);
    credentials.add(vertex("work"), Credential::CloudProfile { profile: "prod".into() }).await.unwrap();
    credentials.get(&vertex("work")).await.unwrap();
    // Good for a minute past the margin: kept. Then it is due, and asked again.
    credentials.get(&vertex("work")).await.unwrap();
    assert_eq!(source.asked.load(Ordering::SeqCst), 1);
    credentials.inner.sessions.lock().unwrap().held.get_mut(&vertex("work")).unwrap().due = now_ms();
    assert_eq!(token(&credentials.get(&vertex("work")).await.unwrap()), "ya29.prod-token-2-not-real");

    // A tool that hands out what's already expired is refused, never used.
    let stale = Source::new(Some(1_000));
    let credentials = keychain(&store, &stale);
    let err = credentials.get(&vertex("work")).await.unwrap_err();
    assert!(matches!(&err, CredentialsError::RefreshFailed { why, .. } if why.contains("expired")), "{err:?}");

    let forever = Source::new(None);
    let credentials = keychain(&store, &forever);
    credentials.get(&vertex("work")).await.unwrap();
    credentials.get(&vertex("work")).await.unwrap();
    assert_eq!(forever.asked.load(Ordering::SeqCst), 1, "no expiry: reused for a while, not asked each step");
}

#[tokio::test]
async fn a_tool_that_fails_or_a_cloud_with_no_source_names_the_account() {
    let store = Arc::new(MemoryStore::default());
    let failing = Arc::new(Source {
        asked: AtomicUsize::new(0),
        life: None,
        fail: Some("run `gcloud auth login`"),
        takes: Duration::from_millis(20),
    });
    let credentials = keychain(&store, &failing);
    credentials.add(vertex("work"), Credential::CloudProfile { profile: "prod".into() }).await.unwrap();
    match credentials.get(&vertex("work")).await {
        Err(CredentialsError::RefreshFailed { account, why }) => {
            assert_eq!(account, vertex("work"));
            assert!(why.contains("gcloud auth login"), "{why}");
        }
        other => panic!("{other:?}"),
    }
    let store_dyn: Arc<dyn SecretStore> = store.clone();
    let none = KeychainCredentials::with_store(store_dyn, KeychainConfig::default());
    let err = none.get(&vertex("work")).await.unwrap_err();
    assert!(
        matches!(&err, CredentialsError::RefreshFailed { why, .. } if why.contains("no way to reach vertex")),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_session_is_never_stored_and_a_profile_name_must_be_only_a_name() {
    let (store, source) = (Arc::new(MemoryStore::default()), Source::new(None));
    let credentials = keychain(&store, &source);
    let session = Credential::CloudSession(CloudSession::Bearer { token: Secret::new("t"), expires_at: None });
    assert!(matches!(credentials.add(vertex("s"), session).await, Err(CredentialsError::Invalid(_))));
    for bad in ["a b", "x&calc", "-flag", ""] {
        let profile = Credential::CloudProfile { profile: bad.into() };
        assert!(matches!(credentials.add(vertex("p"), profile).await, Err(CredentialsError::Invalid(_))), "{bad:?}");
    }
    assert!(credentials.list(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn renaming_replacing_or_removing_forgets_the_session() {
    let (store, source) = (Arc::new(MemoryStore::default()), Source::new(Some(3_600_000)));
    let credentials = keychain(&store, &source);
    credentials.add(vertex("work"), Credential::CloudProfile { profile: "prod".into() }).await.unwrap();
    credentials.get(&vertex("work")).await.unwrap();
    // Pointed at another profile: its session, not the old one's.
    credentials.add(vertex("work"), Credential::CloudProfile { profile: "dev".into() }).await.unwrap();
    assert_eq!(token(&credentials.get(&vertex("work")).await.unwrap()), "ya29.dev-token-2-not-real");
    credentials.rename(&vertex("work"), "team").await.unwrap();
    assert_eq!(token(&credentials.get(&vertex("team")).await.unwrap()), "ya29.dev-token-3-not-real");
    credentials.remove(&vertex("team")).await.unwrap();
    assert!(credentials.inner.sessions.lock().unwrap().held.is_empty(), "nothing of a removed account is held");
    let prints = credentials.fingerprints().await.unwrap();
    assert!(prints.find("ya29.dev-token-3-not-real").is_empty());
}

#[tokio::test]
async fn the_listener_hears_a_new_session_before_it_is_handed_out() {
    let (store, source) = (Arc::new(MemoryStore::default()), Source::new(Some(3_600_000)));
    let credentials = keychain(&store, &source);
    credentials.add(vertex("work"), Credential::CloudProfile { profile: "prod".into() }).await.unwrap();
    let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
    let slot = heard.clone();
    credentials.on_new_secrets(Arc::new(move |prints| slot.lock().unwrap().push(prints)));
    let token = token(&credentials.get(&vertex("work")).await.unwrap());
    {
        let heard = heard.lock().unwrap();
        assert_eq!(heard.len(), 1, "told once, for the new session");
        assert_eq!(heard[0].find(&format!("ran it: {token}")).len(), 1, "the bare token is known");
    }
    credentials.get(&vertex("work")).await.unwrap();
    assert_eq!(heard.lock().unwrap().len(), 1, "a session already known isn't told again");
}

/// An interrupted turn drops its `get` while the listeners are being told: the session it fetched
/// isn't handed out, to this caller or the next, before they were.
#[tokio::test]
async fn a_session_whose_telling_was_cut_off_is_told_before_the_next_caller_gets_it() {
    let (store, source) = (Arc::new(MemoryStore::default()), Source::new(Some(3_600_000)));
    let credentials = Arc::new(keychain(&store, &source));
    credentials.add(vertex("work"), Credential::CloudProfile { profile: "prod".into() }).await.unwrap();
    let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
    let slot = heard.clone();
    credentials.on_new_secrets(Arc::new(move |prints| slot.lock().unwrap().push(prints)));

    let telling = credentials.inner.telling.lock().await;
    let call = {
        let credentials = credentials.clone();
        tokio::spawn(async move { credentials.get(&vertex("work")).await })
    };
    while credentials.inner.sessions().held.is_empty() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let account = vertex("work");
    let parallel = tokio::time::timeout(Duration::from_millis(200), credentials.get(&account)).await;
    assert!(parallel.is_err(), "not handed out while the listeners don't know it");
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    drop(telling);

    assert!(heard.lock().unwrap().is_empty());
    let token = token(&credentials.get(&vertex("work")).await.unwrap());
    let heard = heard.lock().unwrap();
    assert_eq!(heard.len(), 1, "told by the next caller");
    assert_eq!(heard[0].find(&token).len(), 1);
    assert_eq!(source.asked.load(Ordering::SeqCst), 1, "the session fetched is used, not asked for again");
}

/// Two tabs: each session's scrubber hears every new secret, until its session is gone.
#[tokio::test]
async fn every_listener_hears_a_new_session_and_one_that_is_gone_is_dropped() {
    type Heard = std::sync::Mutex<Vec<breacher_contracts::SecretFingerprints>>;
    let (store, source) = (Arc::new(MemoryStore::default()), Source::new(Some(3_600_000)));
    let credentials = keychain(&store, &source);
    credentials.add(vertex("work"), Credential::CloudProfile { profile: "prod".into() }).await.unwrap();
    let (first, second, always) = (Arc::new(Heard::default()), Arc::new(Heard::default()), Arc::new(Heard::default()));
    for tab in [&first, &second] {
        credentials.teach_new_secrets(tab, |tab, prints| tab.lock().unwrap().push(prints));
    }
    let slot = always.clone();
    credentials.on_new_secrets(Arc::new(move |prints| slot.lock().unwrap().push(prints)));
    let known = |heard: &Heard, token: &str| heard.lock().unwrap().last().is_some_and(|p| p.find(token).len() == 1);
    let one = token(&credentials.get(&vertex("work")).await.unwrap());
    assert!(known(&first, &one) && known(&second, &one) && known(&always, &one));

    // The first tab is closed: its scrubber isn't kept alive, and the others go on hearing.
    assert_eq!(Arc::strong_count(&first), 1);
    drop(first);
    credentials.forget_session(&vertex("work"));
    let two = token(&credentials.get(&vertex("work")).await.unwrap());
    assert!(known(&second, &two) && known(&always, &two));
    assert_eq!(credentials.inner.listeners.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_session_fetched_for_a_profile_the_account_no_longer_has_is_never_kept() {
    // A slow source, and the switch made once the fetch has started: no race with the timer
    // (Windows' timers tick every ~15 ms, so a 5 ms head start against a 20 ms fetch wasn't one).
    let source = Arc::new(Source {
        asked: AtomicUsize::new(0),
        life: Some(3_600_000),
        fail: None,
        takes: Duration::from_millis(500),
    });
    let store = Arc::new(MemoryStore::default());
    let credentials = Arc::new(keychain(&store, &source));
    credentials.add(vertex("work"), Credential::CloudProfile { profile: "prod".into() }).await.unwrap();
    // The fetch for `prod` is under way when the account is pointed at `dev`.
    let fetching = {
        let credentials = credentials.clone();
        tokio::spawn(async move { credentials.get(&vertex("work")).await })
    };
    while source.asked.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    credentials.add(vertex("work"), Credential::CloudProfile { profile: "dev".into() }).await.unwrap();
    let got = token(&fetching.await.unwrap().unwrap());
    assert!(got.starts_with("ya29.dev-"), "the new profile's session, not the old one's: {got}");
    assert_eq!(token(&credentials.get(&vertex("work")).await.unwrap()), got, "and it is the one kept");
    assert_eq!(source.asked.load(Ordering::SeqCst), 2, "asked again for the new profile");
}
