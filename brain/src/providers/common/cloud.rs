//! What the cloud routes share (D-114, D-115): an account's session, the checks on the settings
//! that go into a cloud URL, and where each cloud's API is.

use breacher_contracts::{AccountRef, BrainError, CloudSession, Credential, Credentials, CredentialsError};

/// A cloud account's session, from the accounts module (which gets it from the cloud's own
/// tool). Anything else, or none, is an auth error that says why.
pub(crate) async fn session(credentials: &dyn Credentials, account: &AccountRef) -> Result<CloudSession, BrainError> {
    match credentials.get(account).await {
        Ok(Credential::CloudSession(session)) => Ok(session),
        Ok(other) => Err(BrainError::Auth(format!(
            "`{account}` uses {:?} sign-in, not a cloud profile, so it can't reach a cloud route",
            other.method()
        ))),
        Err(CredentialsError::RefreshFailed { why, .. }) => {
            Err(BrainError::Auth(format!("couldn't get credentials for `{account}`: {why}")))
        }
        Err(err @ (CredentialsError::NotFound(_) | CredentialsError::Expired(_) | CredentialsError::Invalid(_))) => {
            Err(BrainError::Auth(err.to_string()))
        }
        Err(err) => Err(BrainError::Other(err.to_string())),
    }
}

/// The token of a session that is one (Google Cloud, Microsoft Entra ID).
pub(crate) fn bearer(session: &CloudSession) -> Result<String, BrainError> {
    match session {
        CloudSession::Bearer { token, .. } => Ok(token.expose().to_string()),
        CloudSession::Aws { .. } => {
            Err(BrainError::Auth("this route needs a token, and the account gave AWS keys".into()))
        }
    }
}

/// What to scrub from text that came back: the secret that travelled with the request.
pub(crate) fn travelling_secret(session: &CloudSession) -> String {
    match session {
        CloudSession::Bearer { token, .. } => token.expose().to_string(),
        CloudSession::Aws { session_token, access_key_id, .. } => {
            session_token.as_ref().unwrap_or(access_key_id).expose().to_string()
        }
    }
}

/// A region, project or location id that goes into a host name or path: lower-case letters,
/// digits and `-`, as every cloud names them.
pub(crate) fn check_id(what: &str, id: &str) -> Result<(), BrainError> {
    let fits = !id.is_empty()
        && id.len() <= 63
        && !id.starts_with('-')
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if fits {
        Ok(())
    } else {
        Err(BrainError::Other(format!("`{id}` isn't a {what}: use lower-case letters, digits and -")))
    }
}

/// An Azure resource endpoint: `https://<name>.openai.azure.com`, `…services.ai.azure.com` or
/// `…cognitiveservices.azure.com`, with nothing after the host. Entra ID tokens go nowhere else.
pub(crate) fn check_azure_endpoint(endpoint: &str) -> Result<String, BrainError> {
    let trimmed = endpoint.trim().trim_end_matches('/');
    let host = trimmed.strip_prefix("https://").unwrap_or_default();
    let name = ["openai.azure.com", "services.ai.azure.com", "cognitiveservices.azure.com"]
        .iter()
        .find_map(|domain| host.strip_suffix(domain).and_then(|rest| rest.strip_suffix('.')));
    match name {
        Some(name) if check_id("resource name", &name.to_ascii_lowercase()).is_ok() => Ok(trimmed.to_string()),
        _ => Err(BrainError::Other(format!(
            "`{endpoint}` isn't an Azure resource endpoint: use https://<resource>.openai.azure.com or \
             https://<resource>.services.ai.azure.com"
        ))),
    }
}

/// Vertex AI's host for a location: the global endpoint, a multi-region one (`us`, `eu`), or a
/// region's own.
pub(crate) fn vertex_host(location: &str) -> String {
    match location {
        "global" => "aiplatform.googleapis.com".into(),
        "us" | "eu" => format!("aiplatform.{location}.rep.googleapis.com"),
        region => format!("{region}-aiplatform.googleapis.com"),
    }
}

/// An error body from any cloud, read for its kind and message: Anthropic's and Azure's
/// `{"error": {"type"|"code", "message"}}`, Google's `{"error": {"status", "message"}}`, AWS's
/// `{"message"}` (or `Message`) with `__type`.
pub(crate) fn error_parts(body: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else { return (None, None) };
    let text = |v: &serde_json::Value| v.as_str().map(str::to_string);
    let error = &value["error"];
    let kind = text(&error["type"])
        .or_else(|| text(&error["status"]))
        .or_else(|| text(&error["code"]))
        .or_else(|| text(&value["__type"]).map(|t| t.rsplit('#').next().unwrap_or_default().to_string()));
    let message = text(&error["message"])
        .or_else(|| text(&value["message"]))
        .or_else(|| text(&value["Message"]))
        .or_else(|| text(error));
    (kind, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_endpoints_that_go_into_urls_are_checked() {
        for good in ["us-east-1", "global", "my-project-123", "eu"] {
            assert!(check_id("region", good).is_ok(), "{good}");
        }
        for bad in ["", "US-EAST-1", "a.b", "a/b", "evil.com#", "-x", "a b"] {
            assert!(check_id("region", bad).is_err(), "{bad}");
        }
        assert_eq!(
            check_azure_endpoint("https://my-res.openai.azure.com/").unwrap(),
            "https://my-res.openai.azure.com"
        );
        assert!(check_azure_endpoint("https://my-res.services.ai.azure.com").is_ok());
        for bad in [
            "http://my-res.openai.azure.com",
            "https://my-res.openai.azure.com.evil.com",
            "https://evil.com/.openai.azure.com",
            "https://openai.azure.com",
            "https://a.b.openai.azure.com",
            "https://my-res.openai.azure.com/openai/v1",
        ] {
            assert!(check_azure_endpoint(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn vertex_hosts_follow_the_location() {
        assert_eq!(vertex_host("global"), "aiplatform.googleapis.com");
        assert_eq!(vertex_host("eu"), "aiplatform.eu.rep.googleapis.com");
        assert_eq!(vertex_host("us-east5"), "us-east5-aiplatform.googleapis.com");
    }

    #[test]
    fn each_clouds_error_body_is_read() {
        let google = br#"{"error": {"code": 403, "message": "Permission denied", "status": "PERMISSION_DENIED"}}"#;
        assert_eq!(error_parts(google), (Some("PERMISSION_DENIED".into()), Some("Permission denied".into())));
        let aws = br#"{"message": "The security token included in the request is expired"}"#;
        assert_eq!(error_parts(aws).1.as_deref(), Some("The security token included in the request is expired"));
        let azure = br#"{"error": {"code": "DeploymentNotFound", "message": "no such deployment"}}"#;
        assert_eq!(error_parts(azure), (Some("DeploymentNotFound".into()), Some("no such deployment".into())));
    }
}
