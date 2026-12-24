//! Fakes for the accounts contract.

use std::sync::Mutex;

use async_trait::async_trait;

use breacher_contracts::{
    AccountInfo, AccountRef, Credential, Credentials, CredentialsError, ProviderId, Revocation, SecretFingerprints,
};

/// An in-memory [`Credentials`] fake.
#[derive(Debug, Default)]
pub struct MemoryCredentials {
    accounts: Mutex<Vec<(AccountInfo, Credential)>>,
}

#[async_trait]
impl Credentials for MemoryCredentials {
    async fn list(&self, provider: Option<&ProviderId>) -> Result<Vec<AccountInfo>, CredentialsError> {
        let all = self.accounts.lock().unwrap();
        Ok(all
            .iter()
            .map(|(info, _)| info.clone())
            .filter(|info| provider.is_none_or(|p| &info.account.provider == p))
            .collect())
    }

    async fn get(&self, account: &AccountRef) -> Result<Credential, CredentialsError> {
        let all = self.accounts.lock().unwrap();
        let credential = all
            .iter()
            .find(|(info, _)| info.account == *account)
            .map(|(_, credential)| credential.clone())
            .ok_or_else(|| CredentialsError::NotFound(account.clone()))?;
        match credential {
            // No renewing here: an expired token is refused, and the refresh token stays put.
            Credential::BearerToken { token, expires_at, .. } => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
                if expires_at.is_some_and(|at| u128::from(at.0) <= now.as_millis()) {
                    return Err(CredentialsError::Expired(account.clone()));
                }
                Ok(Credential::BearerToken { token, expires_at, refresh: None })
            }
            // The fake runs no cloud tools: a cloud account gets no session (D-114).
            Credential::CloudProfile { .. } => Err(CredentialsError::RefreshFailed {
                account: account.clone(),
                why: "the in-memory fake has no cloud tools".into(),
            }),
            other => Ok(other),
        }
    }

    async fn default_account(&self, provider: &ProviderId) -> Result<Option<AccountRef>, CredentialsError> {
        let all = self.accounts.lock().unwrap();
        Ok(all
            .iter()
            .find(|(info, _)| info.account.provider == *provider && info.is_default)
            .map(|(info, _)| info.account.clone()))
    }

    async fn add(&self, account: AccountRef, credential: Credential) -> Result<AccountInfo, CredentialsError> {
        if matches!(credential, Credential::CloudSession(_)) {
            return Err(CredentialsError::Invalid("a cloud session is never stored".into()));
        }
        let mut all = self.accounts.lock().unwrap();
        let first = !all.iter().any(|(info, _)| info.account.provider == account.provider);
        let is_default = match all.iter().position(|(info, _)| info.account == account) {
            Some(n) => all.remove(n).0.is_default,
            None => first,
        };
        let info = AccountInfo { account, method: credential.method(), is_default, hint: credential.display_hint() };
        all.push((info.clone(), credential));
        Ok(info)
    }

    async fn remove(&self, account: &AccountRef) -> Result<Revocation, CredentialsError> {
        let mut all = self.accounts.lock().unwrap();
        let found = all
            .iter()
            .position(|(info, _)| info.account == *account)
            .ok_or_else(|| CredentialsError::NotFound(account.clone()))?;
        let (_, credential) = all.remove(found);
        Ok(match credential {
            Credential::BearerToken { .. } => {
                Revocation::Unsupported { what_to_do: "the in-memory fake revokes nothing".into() }
            }
            _ => Revocation::NotApplicable,
        })
    }

    async fn rename(&self, account: &AccountRef, label: &str) -> Result<AccountInfo, CredentialsError> {
        let mut all = self.accounts.lock().unwrap();
        let renamed = AccountRef::new(account.provider.clone(), label);
        if all.iter().any(|(info, _)| info.account == renamed) {
            return Err(CredentialsError::Invalid(format!("`{renamed}` already exists")));
        }
        let (info, _) = all
            .iter_mut()
            .find(|(info, _)| info.account == *account)
            .ok_or_else(|| CredentialsError::NotFound(account.clone()))?;
        info.account = renamed;
        Ok(info.clone())
    }

    async fn set_default(&self, account: &AccountRef) -> Result<(), CredentialsError> {
        let mut all = self.accounts.lock().unwrap();
        if !all.iter().any(|(info, _)| info.account == *account) {
            return Err(CredentialsError::NotFound(account.clone()));
        }
        for (info, _) in all.iter_mut().filter(|(info, _)| info.account.provider == account.provider) {
            info.is_default = &info.account == account;
        }
        Ok(())
    }

    async fn validate(&self, account: &AccountRef) -> Result<(), CredentialsError> {
        self.get(account).await.map(|_| ())
    }

    async fn fingerprints(&self) -> Result<SecretFingerprints, CredentialsError> {
        let mut prints = SecretFingerprints::new(crate::fingerprint::salt()?);
        for (info, credential) in self.accounts.lock().unwrap().iter() {
            crate::fingerprint::add(&mut prints, &info.account, credential);
        }
        Ok(prints)
    }
}

#[cfg(test)]
mod tests {
    use breacher_contracts::conformance::credentials::run;

    use super::MemoryCredentials;

    #[tokio::test]
    async fn memory_credentials_conforms() {
        run(MemoryCredentials::default).await;
    }
}
