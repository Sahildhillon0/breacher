//! Stage 9 tests: many accounts, the sharded registry and its migration, two instances at once,
//! renaming, renewing and revoking tokens, and the encrypted file. All on in-memory or temporary
//! stores; nothing touches the real keychain or the network.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use breacher_contracts::{
    AccountRef, AuthMethod, Credential, Credentials, CredentialsError, ProviderId, Revocation, Secret, Timestamp,
};

use super::registry::{ENTRY_LIMIT, units};
use super::store::Reach;
use super::store::{MemoryStore, SecretStore, StoreError};
use super::{Imported, KeychainConfig, KeychainCredentials, REGISTRY, StorageStatus, now_ms};
use crate::issuer::{RATE_LIMIT_TRIES, RenewError, Renewed, TokenIssuer, TokenKind};

fn acct(provider: &str, label: &str) -> AccountRef {
    AccountRef::new(provider, label)
}

fn key(text: &str) -> Credential {
    Credential::ApiKey(Secret::new(text))
}

fn over(store: &Arc<dyn SecretStore>, config: KeychainConfig) -> KeychainCredentials {
    KeychainCredentials::with_store(store.clone(), config)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("breacher-accounts-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A keychain that takes its time reading, so two instances interleave between a read and a
/// write the way two real processes can.
struct Slow(Arc<MemoryStore>);

impl SecretStore for Slow {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
        std::thread::sleep(Duration::from_millis(3));
        self.0.get(name)
    }
    fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
        self.0.set(name, value)
    }
    fn delete(&self, name: &str) -> Result<(), StoreError> {
        self.0.delete(name)
    }
}

#[tokio::test]
async fn two_instances_adding_at_once_lose_nothing() {
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = Arc::new(Slow(memory.clone()));
    let lock = scratch("concurrent").join("accounts.lock");
    let config = || KeychainConfig { lock_file: Some(lock.clone()), ..KeychainConfig::default() };
    // Two instances: separate in-process locks, one keychain, one lock file.
    let (one, two) = (Arc::new(over(&store, config())), Arc::new(over(&store, config())));
    let mut tasks = Vec::new();
    for n in 0..8 {
        for (who, credentials) in [("one", one.clone()), ("two", two.clone())] {
            tasks.push(tokio::spawn(async move {
                let provider = if n % 2 == 0 { "gemini" } else { "openai" };
                credentials.add(acct(provider, &format!("{who}-{n}")), key(&format!("sk-{who}-{n}-0000"))).await
            }));
        }
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    let listed = one.list(None).await.unwrap();
    assert_eq!(
        listed.len(),
        16,
        "every add survived: {:?}",
        listed.iter().map(|a| a.account.to_string()).collect::<Vec<_>>()
    );
    for provider in ["gemini", "openai"] {
        let defaults = listed.iter().filter(|a| a.account.provider.as_str() == provider && a.is_default).count();
        assert_eq!(defaults, 1, "one default for {provider}");
    }
}

#[tokio::test]
async fn a_provider_holds_as_many_accounts_as_fit_one_windows_entry_and_no_more() {
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    let credentials = over(&store, KeychainConfig::default());
    let mut added = 0;
    let err = loop {
        let label = format!("account-number-{added:02}");
        match credentials.add(acct("gemini", &label), key(&format!("AIza-key-{added:04}-abcd"))).await {
            Ok(_) => added += 1,
            Err(err) => break err,
        }
        assert!(added < 200, "the limit never hit");
    };
    assert!(added >= 12, "a dozen accounts with long labels fit: {added}");
    let CredentialsError::Invalid(message) = err else { panic!("{err:?}") };
    assert!(message.contains("gemini has too many accounts") && message.contains("Windows"), "{message}");
    assert_eq!(credentials.list(None).await.unwrap().len(), added, "the refused add changed nothing");
    let refused = format!("breacher/gemini/account-number-{added:02}");
    assert_eq!(memory.raw(&refused), None, "nor left its key behind, where nothing lists it");
    // A rename that no longer fits: refused the same way, with no second copy of the key.
    let (before, long) = (memory.names(), "x".repeat(64));
    let err = credentials.rename(&acct("gemini", "account-number-00"), &long).await.unwrap_err();
    assert!(matches!(&err, CredentialsError::Invalid(why) if why.contains("too many accounts")), "{err:?}");
    assert_eq!(memory.names(), before);
    for name in memory.names().iter().filter(|name| name.starts_with(REGISTRY)) {
        assert!(units(&memory.raw(name).unwrap()) <= ENTRY_LIMIT, "{name} fits");
    }
    // Another provider has its own entry, so it isn't affected.
    credentials.add(acct("openai", "work"), key("sk-openai-work-0000")).await.unwrap();
}

/// Counts what is read from the keychain.
struct Counting(MemoryStore, AtomicUsize);

impl SecretStore for Counting {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        self.0.get(name)
    }
    fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
        self.0.set(name, value)
    }
    fn delete(&self, name: &str) -> Result<(), StoreError> {
        self.0.delete(name)
    }
}

#[tokio::test]
async fn several_settings_take_one_read_of_the_registry() {
    let counting = Arc::new(Counting(MemoryStore::default(), AtomicUsize::new(0)));
    let store: Arc<dyn SecretStore> = counting.clone();
    let credentials = over(&store, KeychainConfig::default());
    let mut names = Vec::new();
    for n in 0..8 {
        let account = acct(["gemini", "openai", "mistral", "groq", "test"][n % 5], &format!("me-{n}"));
        credentials.add(account.clone(), key(&format!("sk-test-{n}-0000"))).await.unwrap();
        names.push(format!("model.{account}"));
    }
    credentials.set_setting(&names[3], Some("a-model")).await.unwrap();
    credentials.set_setting("model.test:env", Some("env-model")).await.unwrap();
    names.extend(["model.test:env".to_string(), "not a name".to_string()]);
    counting.1.store(0, Ordering::SeqCst);
    let found = credentials.settings(&names).await.unwrap();
    assert_eq!(counting.1.load(Ordering::SeqCst), 6, "the index and five providers, once each");
    let mut expected = vec![None; 10];
    (expected[3], expected[8]) = (Some("a-model".to_string()), Some("env-model".to_string()));
    assert_eq!(found, expected, "in the order asked; a name that can't be one has no value");
}

#[tokio::test]
async fn a_stage_3_registry_opens_and_is_rewritten_sharded_on_the_first_change() {
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    // Exactly what Stage 3 wrote: one entry with every account and setting.
    store
        .set(
            REGISTRY,
            r#"{"version":1,"accounts":[{"account":{"provider":"anthropic","account":"default"},"method":"api_key","is_default":true,"hint":"7f3a"},{"account":{"provider":"local","account":"default"},"method":"local","is_default":true,"hint":"http://localhost:1234/v1"}],"settings":{"active_account":"local:default","model.local:default":"qwen3-8b"}}"#,
        )
        .unwrap();
    store.set("breacher/anthropic/default", "sk-ant-stage3-key-7f3a").unwrap();
    let credentials = over(&store, KeychainConfig::default());

    assert_eq!(credentials.list(None).await.unwrap().len(), 2, "the old registry opens");
    assert_eq!(credentials.get(&acct("anthropic", "default")).await.unwrap(), key("sk-ant-stage3-key-7f3a"));
    assert_eq!(credentials.setting("model.local:default").await.unwrap().as_deref(), Some("qwen3-8b"));
    assert!(memory.raw(REGISTRY).unwrap().contains("\"version\":1"), "reading writes nothing");

    credentials.add(acct("gemini", "work"), key("AIza-gemini-work-0001")).await.unwrap();
    let index = memory.raw(REGISTRY).unwrap();
    assert_eq!(
        index,
        r#"{"version":2,"providers":["anthropic","gemini","local"],"settings":{"active_account":"local:default"}}"#
    );
    assert!(
        memory.raw("breacher/_registry/local").unwrap().contains(r#""s":{"model":"qwen3-8b"}"#),
        "the model moved to its account"
    );
    let relaunched = over(&store, KeychainConfig::default());
    assert_eq!(relaunched.list(None).await.unwrap().len(), 3);
    assert_eq!(relaunched.setting("model.local:default").await.unwrap().as_deref(), Some("qwen3-8b"));
    assert_eq!(relaunched.setting("active_account").await.unwrap().as_deref(), Some("local:default"));
}

#[tokio::test]
async fn renaming_moves_the_secrets_the_settings_and_the_active_account() {
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    let credentials = over(&store, KeychainConfig::default());
    let token = Credential::BearerToken {
        token: Secret::new("tok-signed-in-0001"),
        expires_at: Some(Timestamp(now_ms() + 3_600_000)),
        refresh: Some(Secret::new("ref-signed-in-0002")),
    };
    credentials.add(acct("openai", "default"), token).await.unwrap();
    credentials.set_setting("model.openai:default", Some("gpt-5")).await.unwrap();
    credentials.set_setting("active_account", Some("openai:default")).await.unwrap();

    let info = credentials.rename(&acct("openai", "default"), "work").await.unwrap();
    assert_eq!((info.account, info.method, info.is_default), (acct("openai", "work"), AuthMethod::SignIn, true));
    assert_eq!(credentials.setting("model.openai:work").await.unwrap().as_deref(), Some("gpt-5"));
    assert_eq!(credentials.setting("active_account").await.unwrap().as_deref(), Some("openai:work"));
    assert_eq!(
        memory.names(),
        ["breacher/_registry", "breacher/_registry/openai", "breacher/openai/work", "breacher/openai/work/refresh"],
        "nothing is left under the old name"
    );
    for bad in ["Work", "env", "has space", ""] {
        assert!(credentials.rename(&acct("openai", "work"), bad).await.is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn removing_takes_the_accounts_settings_and_the_active_account_with_it() {
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    let credentials = over(&store, KeychainConfig::default());
    credentials.add(acct("gemini", "work"), key("AIza-gemini-work-0001")).await.unwrap();
    credentials.set_setting("model.gemini:work", Some("gemini-2.5-pro")).await.unwrap();
    credentials.set_setting("active_account", Some("gemini:work")).await.unwrap();
    assert_eq!(credentials.remove(&acct("gemini", "work")).await.unwrap(), Revocation::NotApplicable);
    assert_eq!(credentials.setting("active_account").await.unwrap(), None, "no session starts with a removed account");
    assert_eq!(memory.names(), ["breacher/_registry"], "its shard and secret are gone");
    credentials.add(acct("gemini", "work"), key("AIza-gemini-work-0002")).await.unwrap();
    assert_eq!(credentials.setting("model.gemini:work").await.unwrap(), None, "a new account starts clean");
}

/// Renews tokens for `test`, slowly, counting; fails when told to; records what it revokes.
struct Issuer {
    renewals: AtomicUsize,
    revocations: AtomicUsize,
    revoked: std::sync::Mutex<Vec<(String, TokenKind)>>,
    fail: Option<&'static str>,
}

impl Issuer {
    fn new(fail: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            renewals: AtomicUsize::new(0),
            revocations: AtomicUsize::new(0),
            revoked: std::sync::Mutex::new(Vec::new()),
            fail,
        })
    }
}

#[async_trait]
impl TokenIssuer for Issuer {
    fn provider(&self) -> ProviderId {
        ProviderId::new("test")
    }
    async fn renew(&self, refresh: &Secret) -> Result<Renewed, RenewError> {
        let n = self.renewals.fetch_add(1, Ordering::SeqCst) + 1;
        tokio::time::sleep(Duration::from_millis(30)).await;
        if let Some(why) = self.fail {
            return Err(RenewError::Failed(why.to_string()));
        }
        assert_eq!(refresh.expose(), "ref-test-0001", "renewed with the stored refresh token");
        Ok(Renewed {
            token: Secret::new(format!("tok-renewed-{n}-abcd")),
            expires_at: Some(Timestamp(now_ms() + 3_600_000)),
            refresh: Some(Secret::new("ref-test-0001")),
        })
    }
    async fn revoke(&self, token: &Secret, kind: TokenKind) -> Result<(), String> {
        self.revocations.fetch_add(1, Ordering::SeqCst);
        self.revoked.lock().unwrap().push((token.expose().to_string(), kind));
        match self.fail {
            Some(why) => Err(why.to_string()),
            None => Ok(()),
        }
    }
}

fn expiring(seconds_left: i64) -> Credential {
    Credential::BearerToken {
        token: Secret::new("tok-old-0000-abcd"),
        expires_at: Some(Timestamp(now_ms().saturating_add_signed(seconds_left * 1000))),
        refresh: Some(Secret::new("ref-test-0001")),
    }
}

#[tokio::test]
async fn callers_needing_a_renewal_at_once_share_one() {
    let issuer = Issuer::new(None);
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());
    let credentials =
        Arc::new(over(&store, KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() }));
    credentials.add(acct("test", "me"), expiring(30)).await.unwrap();
    let calls: Vec<_> = (0..6)
        .map(|_| {
            let credentials = credentials.clone();
            tokio::spawn(async move { credentials.get(&acct("test", "me")).await })
        })
        .collect();
    let mut tokens = Vec::new();
    for call in calls {
        match call.await.unwrap().unwrap() {
            Credential::BearerToken { token, refresh, .. } => {
                assert!(refresh.is_none());
                tokens.push(token.expose().to_string());
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(issuer.renewals.load(Ordering::SeqCst), 1, "one renewal for six callers");
    assert!(tokens.iter().all(|t| t == "tok-renewed-1-abcd"), "{tokens:?}");
    // Stored: a restart uses it without renewing.
    let relaunched = over(&store, KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    let Credential::BearerToken { token, .. } = relaunched.get(&acct("test", "me")).await.unwrap() else { panic!() };
    assert_eq!(token.expose(), "tok-renewed-1-abcd");
    assert_eq!(issuer.renewals.load(Ordering::SeqCst), 1);
}

/// The scrubber hears a renewed token before it is handed out (D-114): text holding it can be
/// scrubbed from the first moment it is in use.
#[tokio::test]
async fn a_renewed_token_is_told_to_the_listener_before_it_is_handed_out() {
    let issuer = Issuer::new(None);
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());
    let credentials = over(&store, KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "me"), expiring(30)).await.unwrap();
    let heard = Arc::new(std::sync::Mutex::new(None));
    let slot = heard.clone();
    credentials.on_new_secrets(Arc::new(move |prints| *slot.lock().unwrap() = Some(prints)));
    let Credential::BearerToken { token, .. } = credentials.get(&acct("test", "me")).await.unwrap() else { panic!() };
    let prints = heard.lock().unwrap().take().expect("told");
    assert_eq!(prints.find(token.expose()).len(), 1, "the renewed token is known");
}

/// A renewed token is stored before the listeners are told: a caller that reads it meanwhile, here
/// or in another Breacher, gets it only once its own listeners know it.
#[tokio::test]
async fn a_renewed_token_read_from_the_keychain_is_told_before_it_is_handed_out() {
    type Heard = std::sync::Mutex<Vec<breacher_contracts::SecretFingerprints>>;
    let issuer = Issuer::new(None);
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    let config = || KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() };
    let (one, two) = (Arc::new(over(&store, config())), over(&store, config()));
    one.add(acct("test", "me"), expiring(30)).await.unwrap();
    let (heard_one, heard_two) = (Arc::new(Heard::default()), Arc::new(Heard::default()));
    for (credentials, heard) in [(&*one, &heard_one), (&two, &heard_two)] {
        // As a session starts: its scrubber reads what is held, then hears of what comes.
        credentials.fingerprints().await.unwrap();
        credentials.teach_new_secrets(heard, |heard, prints| heard.lock().unwrap().push(prints));
    }

    let telling = one.inner.telling.lock().await;
    let call = {
        let one = one.clone();
        tokio::spawn(async move { one.get(&acct("test", "me")).await })
    };
    while memory.raw("breacher/test/me").as_deref() != Some("tok-renewed-1-abcd") {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let account = acct("test", "me");
    let parallel = tokio::time::timeout(Duration::from_millis(200), one.get(&account)).await;
    assert!(parallel.is_err(), "not handed out while the listeners don't know it");
    drop(telling);
    call.await.unwrap().unwrap();
    one.get(&account).await.unwrap();
    assert_eq!(heard_one.lock().unwrap().len(), 1, "a token already known isn't told again");

    let Credential::BearerToken { token, .. } = two.get(&account).await.unwrap() else { panic!() };
    assert_eq!(issuer.renewals.load(Ordering::SeqCst), 1);
    let heard = heard_two.lock().unwrap();
    assert_eq!(heard.last().expect("told").find(token.expose()).len(), 1, "renewed by the other instance");
}

/// Is rate limited `busy` times, asking for a wait of `wait`, then renews.
struct Busy {
    asked: AtomicUsize,
    busy: usize,
    wait: Duration,
}

#[async_trait]
impl TokenIssuer for Busy {
    fn provider(&self) -> ProviderId {
        ProviderId::new("test")
    }
    async fn renew(&self, _refresh: &Secret) -> Result<Renewed, RenewError> {
        if self.asked.fetch_add(1, Ordering::SeqCst) < self.busy {
            return Err(RenewError::RateLimited { retry_after: Some(self.wait), why: "HTTP 429".into() });
        }
        Ok(Renewed {
            token: Secret::new("tok-after-the-wait-abcd"),
            expires_at: Some(Timestamp(now_ms() + 3_600_000)),
            refresh: None,
        })
    }
    async fn revoke(&self, _token: &Secret, _kind: TokenKind) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn a_rate_limited_renewal_is_tried_again_a_few_times() {
    for (busy, works) in [(RATE_LIMIT_TRIES as usize - 1, true), (RATE_LIMIT_TRIES as usize, false)] {
        let issuer = Arc::new(Busy { asked: AtomicUsize::new(0), busy, wait: Duration::ZERO });
        let credentials = KeychainCredentials::in_memory(KeychainConfig {
            issuers: vec![issuer.clone()],
            ..KeychainConfig::default()
        });
        credentials.add(acct("test", "me"), expiring(30)).await.unwrap();
        match credentials.get(&acct("test", "me")).await {
            Ok(Credential::BearerToken { token, .. }) if works => assert_eq!(token.expose(), "tok-after-the-wait-abcd"),
            Err(CredentialsError::RefreshFailed { why, .. }) if !works => assert_eq!(why, "HTTP 429"),
            other => panic!("{busy}: {other:?}"),
        }
        assert_eq!(issuer.asked.load(Ordering::SeqCst), RATE_LIMIT_TRIES as usize);
    }
}

/// While a rate limit is waited out, the accounts stay usable; the wait ends with its caller.
#[tokio::test]
async fn waiting_out_a_rate_limit_holds_no_lock_and_ends_with_the_caller() {
    let issuer = Arc::new(Busy { asked: AtomicUsize::new(0), busy: 1, wait: Duration::from_secs(30) });
    let config = KeychainConfig {
        lock_file: Some(scratch("rate-limited").join("accounts.lock")),
        issuers: vec![issuer.clone()],
        ..KeychainConfig::default()
    };
    let credentials = Arc::new(KeychainCredentials::in_memory(config));
    credentials.add(acct("test", "me"), expiring(30)).await.unwrap();
    credentials.add(acct("test", "other"), key("sk-other-account-0000")).await.unwrap();
    let call = {
        let credentials = credentials.clone();
        tokio::spawn(async move { credentials.get(&acct("test", "me")).await })
    };
    while issuer.asked.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let other = acct("test", "other");
    let got = tokio::time::timeout(Duration::from_secs(10), credentials.get(&other)).await;
    got.expect("the accounts lock is free").unwrap();
    assert!(!call.is_finished(), "still waiting");
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    // The account's turn is free again too, and the refresh token still works.
    let account = acct("test", "me");
    let got = tokio::time::timeout(Duration::from_secs(10), credentials.get(&account)).await;
    let Credential::BearerToken { token, .. } = got.expect("no wait left behind").unwrap() else { panic!() };
    assert_eq!(token.expose(), "tok-after-the-wait-abcd");
    assert_eq!(issuer.asked.load(Ordering::SeqCst), 2);
}

/// An interrupted turn drops its `get`. The provider may have rotated the refresh token by then, so
/// the renewal must still be finished and stored.
#[tokio::test]
async fn a_caller_that_is_dropped_doesnt_lose_the_rotated_refresh_token() {
    let issuer = Arc::new(Rotating { used: std::sync::Mutex::new(Vec::new()) });
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    let config = KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() };
    let credentials = Arc::new(over(&store, config));
    credentials.add(acct("test", "me"), expiring(30)).await.unwrap();
    let call = {
        let credentials = credentials.clone();
        tokio::spawn(async move { credentials.get(&acct("test", "me")).await })
    };
    while issuer.used.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled(), "dropped while the provider was asked");
    assert!(!credentials.finish_renewals(Duration::ZERO).await, "still under way");
    assert!(credentials.finish_renewals(Duration::from_secs(10)).await);
    assert_eq!(memory.raw("breacher/test/me/refresh").as_deref(), Some("ref-rotated-1-abcd"));
    let Credential::BearerToken { token, .. } = credentials.get(&acct("test", "me")).await.unwrap() else { panic!() };
    assert_eq!(token.expose(), "tok-rotated-1-abcd");
    assert_eq!(*issuer.used.lock().unwrap(), ["ref-test-0001"], "the old refresh token is never sent again");
}

#[tokio::test]
async fn a_token_with_time_left_is_not_renewed() {
    let issuer = Issuer::new(None);
    let credentials =
        KeychainCredentials::in_memory(KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "me"), expiring(600)).await.unwrap();
    credentials.get(&acct("test", "me")).await.unwrap();
    assert_eq!(issuer.renewals.load(Ordering::SeqCst), 0, "ten minutes left: used as it is");
}

#[tokio::test]
async fn a_failed_renewal_names_the_account_and_never_falls_back_to_another() {
    let issuer = Issuer::new(Some("the provider said invalid_grant"));
    let credentials =
        KeychainCredentials::in_memory(KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "other"), key("sk-other-account-0000")).await.unwrap();
    credentials.add(acct("test", "me"), expiring(-10)).await.unwrap();
    let err = credentials.get(&acct("test", "me")).await.unwrap_err();
    let CredentialsError::RefreshFailed { account, why } = &err else { panic!("{err:?}") };
    assert_eq!(account, &acct("test", "me"));
    assert!(why.contains("invalid_grant"));
    let shown = err.to_string();
    assert!(shown.contains("test:me") && shown.contains("sign in again"), "{shown}");
    assert!(!shown.contains("ref-test") && !shown.contains("tok-old"), "{shown}");

    // No issuer for the provider, or no refresh token: also named, never another account.
    let bare = KeychainCredentials::in_memory(KeychainConfig::default());
    bare.add(acct("test", "me"), expiring(-10)).await.unwrap();
    assert!(matches!(bare.get(&acct("test", "me")).await, Err(CredentialsError::RefreshFailed { .. })));
    let dead = Credential::BearerToken {
        token: Secret::new("tok-dead-0000-abcd"),
        expires_at: Some(Timestamp(1)),
        refresh: None,
    };
    bare.add(acct("test", "dead"), dead).await.unwrap();
    assert_eq!(bare.get(&acct("test", "dead")).await.unwrap_err(), CredentialsError::Expired(acct("test", "dead")));
}

#[tokio::test]
async fn removing_a_signed_in_account_revokes_its_token_or_says_what_to_do() {
    let issuer = Issuer::new(None);
    let credentials =
        KeychainCredentials::in_memory(KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "me"), expiring(600)).await.unwrap();
    assert_eq!(credentials.remove(&acct("test", "me")).await.unwrap(), Revocation::Revoked);
    assert_eq!(
        *issuer.revoked.lock().unwrap(),
        [("ref-test-0001".to_string(), TokenKind::Refresh), ("tok-old-0000-abcd".to_string(), TokenKind::Access)],
        "the long-lived refresh token is revoked, first; then the access token"
    );

    let failing = Issuer::new(Some("the provider is down"));
    let credentials =
        KeychainCredentials::in_memory(KeychainConfig { issuers: vec![failing.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "me"), expiring(600)).await.unwrap();
    let Revocation::Failed { why } = credentials.remove(&acct("test", "me")).await.unwrap() else { panic!() };
    assert!(why.contains("the provider is down") && why.contains("revoke it"), "{why}");
    assert!(credentials.list(None).await.unwrap().is_empty(), "removed anyway");

    // An issuer for the provider doesn't claim a user-made API key was revoked.
    let issuer = Issuer::new(None);
    let credentials =
        KeychainCredentials::in_memory(KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "key"), key("sk-user-made-0001")).await.unwrap();
    assert_eq!(credentials.remove(&acct("test", "key")).await.unwrap(), Revocation::NotApplicable);
    assert!(issuer.revoked.lock().unwrap().is_empty(), "nothing was revoked at the provider");

    let openrouter =
        Credential::BearerToken { token: Secret::new("sk-or-v1-signed-0000"), expires_at: None, refresh: None };
    credentials.add(acct("openrouter", "default"), openrouter).await.unwrap();
    let Revocation::Unsupported { what_to_do } = credentials.remove(&acct("openrouter", "default")).await.unwrap()
    else {
        panic!()
    };
    assert!(what_to_do.contains("openrouter.ai/settings/keys"), "{what_to_do}");
}

#[tokio::test]
async fn an_account_whose_secret_is_gone_can_be_removed_and_costs_the_others_nothing() {
    let issuer = Issuer::new(None);
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    let credentials = over(&store, KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    credentials.add(acct("openai", "work"), key("sk-openai-work-0000")).await.unwrap();
    credentials.add(acct("test", "refresh-gone"), expiring(600)).await.unwrap();
    credentials.add(acct("test", "all-gone"), expiring(600)).await.unwrap();
    for name in ["breacher/test/refresh-gone/refresh", "breacher/test/all-gone", "breacher/test/all-gone/refresh"] {
        memory.delete(name).unwrap();
    }
    // Using it is still an error; the others' secrets, and what is left of its own, are known.
    assert!(matches!(credentials.get(&acct("test", "all-gone")).await, Err(CredentialsError::Storage(_))));
    let prints = credentials.fingerprints().await.unwrap();
    assert_eq!(prints.find("a=sk-openai-work-0000 b=tok-old-0000-abcd").len(), 2);

    let gone = credentials.remove(&acct("test", "all-gone")).await.unwrap();
    assert!(matches!(&gone, Revocation::Failed { why } if why.contains("missing")), "{gone:?}");
    assert!(issuer.revoked.lock().unwrap().is_empty());
    let partly = credentials.remove(&acct("test", "refresh-gone")).await.unwrap();
    assert!(matches!(&partly, Revocation::Failed { why } if why.contains("refresh token")), "{partly:?}");
    assert_eq!(*issuer.revoked.lock().unwrap(), [("tok-old-0000-abcd".to_string(), TokenKind::Access)]);
    assert_eq!(credentials.list(None).await.unwrap().len(), 1, "both are gone from the list");

    // One that can't be read is not one that is gone: nothing is removed without revoking it.
    credentials.add(acct("test", "me"), expiring(600)).await.unwrap();
    memory.break_as("the collection is locked", Reach::Refused);
    assert!(credentials.remove(&acct("test", "me")).await.is_err());
    assert!(credentials.fingerprints().await.is_err());
}

#[tokio::test]
async fn without_a_keychain_the_encrypted_file_keeps_the_accounts_once_unlocked() {
    let dir = scratch("encrypted");
    let file = dir.join("accounts.enc");
    let broken = Arc::new(MemoryStore::default());
    broken.break_with("the OS keychain is not available (no Secret Service)");
    let store: Arc<dyn SecretStore> = broken.clone();
    let credentials = over(&store, KeychainConfig::default());
    let StorageStatus::NoKeychain(why) = credentials.storage_status().await else { panic!() };
    assert!(why.contains("no Secret Service"));
    assert!(
        credentials.add(acct("gemini", "work"), key("AIza-gemini-0001-wxyz")).await.is_err(),
        "nowhere to keep it yet"
    );

    credentials.use_encrypted_file(&file, Secret::new("a long passphrase"), true).await.unwrap();
    assert_eq!(credentials.storage_status().await, StorageStatus::Ready);
    assert_eq!(credentials.encrypted_file(), Some(file.clone()));
    credentials.add(acct("gemini", "work"), key("AIza-gemini-0001-wxyz")).await.unwrap();
    credentials.add(acct("gemini", "home"), key("AIza-gemini-0002-wxyz")).await.unwrap();
    let raw = std::fs::read(&file).unwrap();
    assert!(!raw.windows(5).any(|w| w == b"AIza-" || w == b"gemin"), "no key or name in plain text");

    // The next session: the keychain is still missing; the file opens with the passphrase only.
    let next = over(&store, KeychainConfig::default());
    let err = next.use_encrypted_file(&file, Secret::new("wrong"), false).await.unwrap_err();
    assert!(matches!(&err, CredentialsError::Invalid(m) if m.contains("passphrase is wrong")), "{err:?}");
    assert!(next.list(None).await.is_err(), "still nothing switched");
    let err = next.use_encrypted_file(&file, Secret::new("other"), true).await.unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(std::fs::read(&file).unwrap(), raw, "never replaced");
    next.use_encrypted_file(&file, Secret::new("a long passphrase"), false).await.unwrap();
    assert_eq!(next.list(None).await.unwrap().len(), 2);
    assert_eq!(next.get(&acct("gemini", "home")).await.unwrap(), key("AIza-gemini-0002-wxyz"));
}

/// Renews by rotating the refresh token, as many providers do: each refresh token works once.
struct Rotating {
    used: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl TokenIssuer for Rotating {
    fn provider(&self) -> ProviderId {
        ProviderId::new("test")
    }
    async fn renew(&self, refresh: &Secret) -> Result<Renewed, RenewError> {
        let n = {
            let mut used = self.used.lock().unwrap();
            used.push(refresh.expose().to_string());
            used.len()
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(Renewed {
            token: Secret::new(format!("tok-rotated-{n}-abcd")),
            expires_at: Some(Timestamp(now_ms() + 3_600_000)),
            refresh: Some(Secret::new(format!("ref-rotated-{n}-abcd"))),
        })
    }
    async fn revoke(&self, _token: &Secret, _kind: TokenKind) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn two_instances_needing_a_renewal_at_once_use_the_refresh_token_once() {
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());
    let lock = scratch("renew-two").join("accounts.lock");
    let issuer = Arc::new(Rotating { used: std::sync::Mutex::new(Vec::new()) });
    let config = || KeychainConfig {
        lock_file: Some(lock.clone()),
        issuers: vec![issuer.clone() as Arc<dyn TokenIssuer>],
        ..KeychainConfig::default()
    };
    let (one, two) = (Arc::new(over(&store, config())), Arc::new(over(&store, config())));
    let first = Credential::BearerToken {
        token: Secret::new("tok-first-0000-abcd"),
        expires_at: Some(Timestamp(now_ms() + 5_000)),
        refresh: Some(Secret::new("ref-first-0001")),
    };
    one.add(acct("test", "me"), first).await.unwrap();
    let calls: Vec<_> = [one.clone(), two.clone(), one.clone(), two.clone()]
        .into_iter()
        .map(|credentials| tokio::spawn(async move { credentials.get(&acct("test", "me")).await }))
        .collect();
    let mut tokens = Vec::new();
    for call in calls {
        let Credential::BearerToken { token, .. } = call.await.unwrap().unwrap() else { panic!() };
        tokens.push(token.expose().to_string());
    }
    assert_eq!(*issuer.used.lock().unwrap(), ["ref-first-0001"], "one renewal across both instances");
    assert!(tokens.iter().all(|t| t == "tok-rotated-1-abcd"), "{tokens:?}");
    let next = over(&store, config());
    let Credential::BearerToken { token, .. } = next.get(&acct("test", "me")).await.unwrap() else { panic!() };
    assert_eq!(token.expose(), "tok-rotated-1-abcd", "the rotated tokens are what's stored");
}

#[tokio::test]
async fn a_locked_or_refused_keychain_is_not_offered_the_encrypted_file() {
    let memory = Arc::new(MemoryStore::default());
    memory.break_as("the OS keychain can't be accessed (the collection is locked)", Reach::Refused);
    let store: Arc<dyn SecretStore> = memory.clone();
    let StorageStatus::Locked(why) = over(&store, KeychainConfig::default()).storage_status().await else { panic!() };
    assert!(why.contains("locked"), "{why}");
    memory.break_as("the OS keychain failed (no secret service provider or dbus session found)", Reach::Missing);
    assert!(matches!(over(&store, KeychainConfig::default()).storage_status().await, StorageStatus::NoKeychain(_)));
}

#[tokio::test]
async fn a_lock_that_cant_be_taken_is_not_a_missing_keychain() {
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());
    // A directory in the lock file's place: it can't be opened.
    let lock_file = Some(scratch("lock-is-a-directory"));
    let credentials = over(&store, KeychainConfig { lock_file, ..KeychainConfig::default() });
    let status = credentials.storage_status().await;
    assert!(matches!(&status, StorageStatus::Unreadable(why) if why.contains("lock")), "{status:?}");
}

#[tokio::test]
async fn the_encrypted_files_accounts_move_into_a_keychain_that_came_back() {
    let dir = scratch("import");
    let file = dir.join("accounts.enc");
    // A day without a keychain: two accounts in the file.
    let missing = Arc::new(MemoryStore::default());
    missing.break_with("no Secret Service");
    let missing: Arc<dyn SecretStore> = missing;
    let then = over(&missing, KeychainConfig::default());
    then.use_encrypted_file(&file, Secret::new("a long passphrase"), true).await.unwrap();
    then.add(acct("gemini", "work"), key("AIza-from-file-0001")).await.unwrap();
    then.add(acct("gemini", "home"), key("AIza-from-file-0002")).await.unwrap();
    then.set_setting("model.gemini:work", Some("gemini-2.5-pro")).await.unwrap();
    then.set_setting("active_account", Some("gemini:work")).await.unwrap();

    // The keychain is back, and already holds `gemini:home`.
    let memory = Arc::new(MemoryStore::default());
    let keychain: Arc<dyn SecretStore> = memory.clone();
    let now = over(&keychain, KeychainConfig::default());
    now.add(acct("gemini", "home"), key("AIza-in-keychain-0003")).await.unwrap();
    let raw = std::fs::read(&file).unwrap();
    let err = now.import_encrypted_file(&file, Secret::new("wrong")).await.unwrap_err();
    assert!(err.to_string().contains("passphrase is wrong"), "{err}");
    assert_eq!(std::fs::read(&file).unwrap(), raw, "a failed import leaves the file");
    assert_eq!(now.list(None).await.unwrap().len(), 1, "and changes nothing");

    let report = now.import_encrypted_file(&file, Secret::new("a long passphrase")).await.unwrap();
    assert_eq!(report, Imported { moved: vec![acct("gemini", "work")], kept: vec![acct("gemini", "home")] });
    assert!(!file.exists(), "moved, so the file goes");
    assert_eq!(now.get(&acct("gemini", "work")).await.unwrap(), key("AIza-from-file-0001"));
    assert_eq!(now.get(&acct("gemini", "home")).await.unwrap(), key("AIza-in-keychain-0003"), "the keychain's is kept");
    assert_eq!(now.setting("model.gemini:work").await.unwrap().as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(now.setting("active_account").await.unwrap().as_deref(), Some("gemini:work"));
    let defaults = now.list(None).await.unwrap().into_iter().filter(|a| a.is_default).count();
    assert_eq!(defaults, 1, "still one default for the provider");
}

#[test]
fn a_write_the_keychain_doesnt_keep_is_tried_again_and_never_lost_silently() {
    use std::cell::{Cell, RefCell};

    use crate::keychain::store::{StoreError, write_verified};
    // Every third write stores nothing, as gnome-keyring did (D-113).
    let stored = RefCell::new(String::new());
    let writes = Cell::new(0);
    let write = || {
        writes.set(writes.get() + 1);
        *stored.borrow_mut() = if writes.get() % 3 == 1 { String::new() } else { "value".into() };
        Ok(())
    };
    assert_eq!(write_verified(write, || Ok(Some(stored.borrow().clone())), "value"), Ok(()));
    assert_eq!(*stored.borrow(), "value");
    assert_eq!(writes.get(), 2, "the lost write was done again");

    // A keychain that never keeps it: an error, after a few tries.
    let tries = Cell::new(0);
    let never = write_verified(
        || {
            tries.set(tries.get() + 1);
            Ok(())
        },
        || Ok(Some(String::new())),
        "value",
    );
    assert!(matches!(&never, Err(StoreError(why, _)) if why.contains("didn't keep")), "{never:?}");
    assert_eq!(tries.get(), 8);
}

/// Against the real keychain, by hand: many writes in a row, each one kept (D-113).
#[test]
#[ignore = "touches the real OS keychain; run by hand"]
fn the_real_keychain_keeps_every_write() {
    use crate::keychain::store::{OsKeychain, SecretStore};
    let (store, name) = (OsKeychain, "breacher-test/write-check");
    let mut lost = 0;
    for i in 0..40 {
        let value = format!(r#"{{"n":{i},"a":"{{\"b\":1}}"}}"#);
        store.set(name, &value).unwrap();
        if store.get(name).unwrap().as_deref() != Some(value.as_str()) {
            lost += 1;
        }
    }
    store.delete(name).unwrap();
    assert_eq!(lost, 0, "of 40 writes");
}
