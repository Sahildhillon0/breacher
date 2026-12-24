//! Conformance suite for [`Credentials`].

use crate::{
    AccountRef, AuthMethod, Credential, Credentials, CredentialsError, ProviderId, Revocation, Secret, Timestamp,
};

const PROVIDER: &str = "conformance-test";

fn acct(name: &str) -> AccountRef {
    AccountRef::new(PROVIDER, name)
}

fn key(s: &str) -> Credential {
    Credential::ApiKey(Secret::new(s))
}

/// Runs every scenario, each on a fresh store from `fresh`. Uses the provider id
/// `conformance-test`, so it is safe against a store that also holds real accounts.
pub async fn run<C: Credentials, F: Fn() -> C>(fresh: F) {
    add_get_list(&fresh()).await;
    defaults(&fresh()).await;
    replace_and_remove(&fresh()).await;
    unknown_is_not_found(&fresh()).await;
    fingerprints(&fresh()).await;
    rename(&fresh()).await;
    tokens(&fresh()).await;
    cloud(&fresh()).await;
}

/// Milliseconds since the epoch, now.
fn now() -> Timestamp {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    Timestamp(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

async fn add_get_list(c: &dyn Credentials) {
    let info = c.add(acct("a"), key("sk-conformance-aaaa-1111")).await.expect("add");
    assert_eq!(info.account, acct("a"));
    assert_eq!(info.method, AuthMethod::ApiKey);
    assert_eq!(info.hint.as_deref(), Some("1111"), "hint must be the last four characters");
    assert!(info.is_default, "first account for a provider becomes default");

    let got = c.get(&acct("a")).await.expect("get");
    assert_eq!(got, key("sk-conformance-aaaa-1111"));
    assert!(!format!("{got:?}").contains("conformance-aaaa"), "Debug must not reveal the secret");

    let listed = c.list(Some(&ProviderId::new(PROVIDER))).await.expect("list");
    assert!(listed.iter().any(|i| i.account == acct("a")));
    assert!(listed.iter().all(|i| i.account.provider.as_str() == PROVIDER), "provider filter must apply");
    for i in &listed {
        assert!(!format!("{i:?}").contains("conformance-aaaa"), "AccountInfo must not carry secrets");
    }
    c.validate(&acct("a")).await.expect("validate");
}

async fn defaults(c: &dyn Credentials) {
    c.add(acct("a"), key("sk-conformance-aaaa-1111")).await.unwrap();
    c.add(acct("b"), key("sk-conformance-bbbb-2222")).await.unwrap();
    let provider = ProviderId::new(PROVIDER);
    assert_eq!(c.default_account(&provider).await.unwrap(), Some(acct("a")));
    c.set_default(&acct("b")).await.expect("set_default");
    assert_eq!(c.default_account(&provider).await.unwrap(), Some(acct("b")));
    let defaults: Vec<_> = c.list(Some(&provider)).await.unwrap().into_iter().filter(|i| i.is_default).collect();
    assert_eq!(defaults.len(), 1, "exactly one default per provider");
}

async fn replace_and_remove(c: &dyn Credentials) {
    c.add(acct("a"), key("sk-conformance-old-0000")).await.unwrap();
    c.add(acct("a"), key("sk-conformance-new-9999")).await.unwrap();
    assert_eq!(c.get(&acct("a")).await.unwrap(), key("sk-conformance-new-9999"), "add must replace (rotation)");
    let count = c.list(Some(&ProviderId::new(PROVIDER))).await.unwrap().len();
    assert_eq!(count, 1, "replacing must not duplicate the account");
    let revocation = c.remove(&acct("a")).await.expect("remove");
    assert_eq!(revocation, Revocation::NotApplicable, "an API key the user made isn't Breacher's to revoke");
    assert!(matches!(c.get(&acct("a")).await, Err(CredentialsError::NotFound(_))));
    assert!(c.list(Some(&ProviderId::new(PROVIDER))).await.unwrap().is_empty());
}

async fn unknown_is_not_found(c: &dyn Credentials) {
    let ghost = acct("ghost");
    assert!(matches!(c.get(&ghost).await, Err(CredentialsError::NotFound(_))));
    assert!(matches!(c.remove(&ghost).await, Err(CredentialsError::NotFound(_))));
    assert!(matches!(c.set_default(&ghost).await, Err(CredentialsError::NotFound(_))));
    assert!(matches!(c.rename(&ghost, "other").await, Err(CredentialsError::NotFound(_))));
}

/// A rename keeps the secret, the method and the default flag, under the new label only; a
/// label already taken is refused and changes nothing.
async fn rename(c: &dyn Credentials) {
    c.add(acct("a"), key("sk-conformance-aaaa-1111")).await.unwrap();
    c.add(acct("b"), key("sk-conformance-bbbb-2222")).await.unwrap();
    let info = c.rename(&acct("a"), "c").await.expect("rename");
    assert_eq!(info.account, acct("c"));
    assert!(info.is_default, "the default stays with the account");
    assert_eq!(info.method, AuthMethod::ApiKey);
    assert_eq!(c.get(&acct("c")).await.unwrap(), key("sk-conformance-aaaa-1111"), "the secret moves with it");
    assert!(matches!(c.get(&acct("a")).await, Err(CredentialsError::NotFound(_))), "the old label is gone");
    assert_eq!(c.default_account(&ProviderId::new(PROVIDER)).await.unwrap(), Some(acct("c")));
    assert_eq!(c.list(Some(&ProviderId::new(PROVIDER))).await.unwrap().len(), 2, "renaming doesn't duplicate");

    assert!(matches!(c.rename(&acct("c"), "b").await, Err(CredentialsError::Invalid(_))), "the label is taken");
    assert_eq!(c.get(&acct("b")).await.unwrap(), key("sk-conformance-bbbb-2222"), "a refused rename changes nothing");
    assert_eq!(c.get(&acct("c")).await.unwrap(), key("sk-conformance-aaaa-1111"));
}

/// A sign-in token: `get` hands out the token and never its refresh token, and never one that
/// has expired; both are fingerprinted, since both are secrets held.
async fn tokens(c: &dyn Credentials) {
    let hour = 3_600_000;
    let fresh = Credential::BearerToken {
        token: Secret::new("tok-conformance-live-3333"),
        expires_at: Some(Timestamp(now().0 + hour)),
        refresh: Some(Secret::new("ref-conformance-live-4444")),
    };
    c.add(acct("t"), fresh).await.expect("add a token");
    match c.get(&acct("t")).await.expect("get a live token") {
        Credential::BearerToken { token, refresh, .. } => {
            assert_eq!(token.expose(), "tok-conformance-live-3333");
            assert!(refresh.is_none(), "get must never hand out the refresh token");
        }
        other => panic!("expected the token back, got {other:?}"),
    }
    let prints = c.fingerprints().await.expect("fingerprints");
    assert_eq!(prints.find("tok-conformance-live-3333").len(), 1, "the token is fingerprinted");
    assert_eq!(prints.find("ref-conformance-live-4444").len(), 1, "the refresh token is fingerprinted");

    // Expired, and nothing this store knows can renew a `conformance-test` token.
    let expired = Credential::BearerToken {
        token: Secret::new("tok-conformance-dead-5555"),
        expires_at: Some(Timestamp(now().0.saturating_sub(hour))),
        refresh: None,
    };
    c.add(acct("u"), expired).await.expect("add an expired token");
    match c.get(&acct("u")).await {
        Err(CredentialsError::Expired(account)) | Err(CredentialsError::RefreshFailed { account, .. }) => {
            assert_eq!(account, acct("u"), "the error names the account");
        }
        other => panic!("an expired token must not be handed out: {other:?}"),
    }
}

/// Every key held is found by its fingerprints, exactly, and nothing of it shows; a replaced or
/// removed key is no longer found.
async fn fingerprints(c: &dyn Credentials) {
    c.add(acct("a"), key("sk-conformance-old-0000")).await.unwrap();
    c.add(acct("b"), key("sk-conformance-bbbb-2222")).await.unwrap();
    let prints = c.fingerprints().await.expect("fingerprints");
    let text = "export KEY=sk-conformance-bbbb-2222\nother sk-conformance-old-0000.";
    let found = prints.find(text);
    let shown: Vec<&str> = found.iter().map(|k| &text[k.start..k.end]).collect();
    assert!(shown.contains(&"sk-conformance-bbbb-2222"), "every key must be fingerprinted: {shown:?}");
    assert!(shown.contains(&"sk-conformance-old-0000"), "every key must be fingerprinted: {shown:?}");
    assert!(prints.find("sk-conformance-bbbb-2223").is_empty(), "only the exact key matches");
    assert!(!format!("{prints:?}").contains("conformance"), "Debug must not reveal a secret");

    c.add(acct("a"), key("sk-conformance-new-9999")).await.unwrap();
    c.remove(&acct("b")).await.unwrap();
    let prints = c.fingerprints().await.expect("fingerprints");
    assert!(prints.find("sk-conformance-old-0000").is_empty(), "a replaced key is no longer held");
    assert!(prints.find("sk-conformance-bbbb-2222").is_empty(), "a removed key is no longer held");
    assert_eq!(prints.find("sk-conformance-new-9999").len(), 1, "the new key is");
}

/// A cloud account stores only its profile's name; `get` never hands that out (the brain needs
/// a session), and a session is never stored (D-114).
async fn cloud(c: &dyn Credentials) {
    let session = Credential::CloudSession(crate::CloudSession::Bearer {
        token: Secret::new("tok-conformance-cloud-6666"),
        expires_at: None,
    });
    assert!(
        matches!(c.add(acct("s"), session).await, Err(CredentialsError::Invalid(_))),
        "a cloud session is short-lived and must never be stored"
    );
    assert!(matches!(c.get(&acct("s")).await, Err(CredentialsError::NotFound(_))), "nothing was stored");

    let info = c.add(acct("p"), Credential::CloudProfile { profile: "work".into() }).await.expect("add a profile");
    assert_eq!((info.method, info.hint.as_deref()), (AuthMethod::Cloud, Some("work")));
    // Nothing this store knows makes `conformance-test` sessions.
    match c.get(&acct("p")).await {
        Err(CredentialsError::RefreshFailed { account, .. }) => assert_eq!(account, acct("p"), "it names the account"),
        Ok(Credential::CloudProfile { .. }) => panic!("get must hand out a session, never the profile reference"),
        other => panic!("expected no session for a provider with no source: {other:?}"),
    }
}
