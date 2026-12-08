use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::SendError;

const TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const IAM_CREDENTIALS: &str = "https://iamcredentials.googleapis.com";
const LOGIN: &str = "run `gcloud auth application-default login`";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IapHeader {
    /// Leaves `Authorization` to the request's own auth, such as a Keycloak token.
    #[default]
    ProxyAuthorization,
    Authorization,
}

impl IapHeader {
    pub fn name(self) -> &'static str {
        match self {
            IapHeader::ProxyAuthorization => "Proxy-Authorization",
            IapHeader::Authorization => "Authorization",
        }
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Requests to `hosts` carry a Google ID token, for services behind Identity-Aware Proxy. The
/// token comes from the gcloud application default credentials of whoever runs cornu.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleIap {
    /// Exact host names, `*.domain` for its subdomains, or `*` for every host.
    pub hosts: Vec<String>,
    #[serde(skip_serializing_if = "IapHeader::is_default")]
    pub header: IapHeader,
    /// A service account to get the token for: the caller needs the Service Account Token
    /// Creator role on it. Empty to use the gcloud login itself.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub impersonate: String,
    /// The OAuth client ID of the IAP resource, which the token is made for; needed to
    /// impersonate a service account.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub audience: String,
    /// In place of `GOOGLE_APPLICATION_CREDENTIALS` or gcloud's default location.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<PathBuf>,
}

impl GoogleIap {
    pub fn applies_to(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.hosts.iter().any(|pattern| {
            let pattern = pattern.trim().to_ascii_lowercase();
            match pattern.strip_prefix("*.") {
                _ if pattern == "*" => true,
                Some(domain) => host.ends_with(&format!(".{domain}")),
                None => !pattern.is_empty() && host == pattern,
            }
        })
    }

    fn key(&self) -> String {
        format!(
            "{}|{}|{:?}",
            self.impersonate.trim(),
            self.audience.trim(),
            self.credentials
        )
    }
}

/// Where gcloud keeps the application default credentials, as Google's client libraries look.
pub fn default_credentials_path() -> Option<PathBuf> {
    let env = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    if let Some(path) = env("GOOGLE_APPLICATION_CREDENTIALS") {
        return Some(path.into());
    }
    let config = env("CLOUDSDK_CONFIG").map(PathBuf::from).or_else(|| {
        if cfg!(windows) {
            env("APPDATA").map(|dir| PathBuf::from(dir).join("gcloud"))
        } else {
            env("HOME").map(|dir| PathBuf::from(dir).join(".config").join("gcloud"))
        }
    })?;
    Some(config.join("application_default_credentials.json"))
}

#[derive(Deserialize)]
struct UserCredentials {
    client_id: String,
    client_secret: String,
    refresh_token: String,
    #[serde(default)]
    token_uri: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Credentials {
    AuthorizedUser(UserCredentials),
    ImpersonatedServiceAccount {
        service_account_impersonation_url: String,
        source_credentials: Box<Credentials>,
    },
    ServiceAccount {},
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IapToken {
    pub token: String,
    /// Unix seconds.
    pub expires: u64,
    pub email: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct IapCache(Arc<Mutex<Option<(String, IapToken)>>>);

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn iap(message: impl Into<String>) -> SendError {
    SendError::Iap(message.into())
}

pub(crate) async fn token(
    client: &reqwest::Client,
    cache: &IapCache,
    config: &GoogleIap,
) -> Result<IapToken, SendError> {
    let key = config.key();
    let cached = cache.0.lock().ok().and_then(|cached| cached.clone());
    if let Some((cached_key, token)) = cached
        && cached_key == key
        && token.expires > now() + 60
    {
        return Ok(token);
    }
    let token = fetch(client, config).await?;
    if let Ok(mut cached) = cache.0.lock() {
        *cached = Some((key, token.clone()));
    }
    Ok(token)
}

async fn fetch(client: &reqwest::Client, config: &GoogleIap) -> Result<IapToken, SendError> {
    let path = config
        .credentials
        .clone()
        .or_else(default_credentials_path)
        .ok_or_else(|| iap(format!("no gcloud credentials found: {LOGIN}")))?;
    let text = std::fs::read_to_string(&path).map_err(|error| {
        iap(format!(
            "could not read {}: {error}; {LOGIN}",
            path.display()
        ))
    })?;
    let credentials: Credentials =
        serde_json::from_str(&text).map_err(|error| iap(format!("{}: {error}", path.display())))?;
    match credentials {
        Credentials::AuthorizedUser(user) => {
            let tokens = refresh(client, &user).await?;
            let account = config.impersonate.trim();
            if account.is_empty() {
                let token = string(&tokens, "id_token").ok_or_else(|| {
                    iap(format!("the gcloud login gave no ID token: {LOGIN} again"))
                })?;
                Ok(parse(token))
            } else {
                let url = format!(
                    "{IAM_CREDENTIALS}/v1/projects/-/serviceAccounts/{account}:generateIdToken"
                );
                id_token_for(client, &url, &tokens, &config.audience).await
            }
        }
        Credentials::ImpersonatedServiceAccount {
            service_account_impersonation_url,
            source_credentials,
        } => {
            let Credentials::AuthorizedUser(user) = *source_credentials else {
                return Err(iap(format!(
                    "{}: only a gcloud user login can impersonate here",
                    path.display()
                )));
            };
            let tokens = refresh(client, &user).await?;
            let url = service_account_impersonation_url
                .replace(":generateAccessToken", ":generateIdToken");
            id_token_for(client, &url, &tokens, &config.audience).await
        }
        Credentials::ServiceAccount {} => Err(iap(
            "service account keys are not supported: log in with gcloud and impersonate the service account instead",
        )),
        Credentials::Unknown => Err(iap(format!(
            "{}: unsupported kind of credentials; {LOGIN}",
            path.display()
        ))),
    }
}

fn string(value: &serde_json::Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

async fn json_response(response: reqwest::Response) -> Result<serde_json::Value, SendError> {
    let status = response.status();
    let body = response.bytes().await?;
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    if status.is_success() {
        return Ok(value);
    }
    let error = &value["error"];
    let message = match (error.as_str(), string(&value, "error_description")) {
        (Some("invalid_grant"), _) => format!("the gcloud login has expired: {LOGIN}"),
        (Some(error), Some(description)) => format!("{error}: {description}"),
        (Some(error), None) => error.to_owned(),
        // Google APIs: {"error": {"code": 403, "message": "..."}}
        (None, _) => match string(error, "message") {
            Some(message) => format!("{status}: {message}"),
            None => format!("{status}: {}", String::from_utf8_lossy(&body).trim()),
        },
    };
    Err(iap(message))
}

async fn refresh(
    client: &reqwest::Client,
    user: &UserCredentials,
) -> Result<serde_json::Value, SendError> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("grant_type", "refresh_token"),
            ("client_id", user.client_id.as_str()),
            ("client_secret", user.client_secret.as_str()),
            ("refresh_token", user.refresh_token.as_str()),
        ])
        .finish();
    let response = client
        .post(user.token_uri.as_deref().unwrap_or(TOKEN_URI))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await?;
    json_response(response).await
}

async fn id_token_for(
    client: &reqwest::Client,
    url: &str,
    tokens: &serde_json::Value,
    audience: &str,
) -> Result<IapToken, SendError> {
    let audience = audience.trim();
    if audience.is_empty() {
        return Err(iap(
            "set the audience, the OAuth client ID of the IAP resource, to impersonate a service account",
        ));
    }
    let access = string(tokens, "access_token")
        .ok_or_else(|| iap("the gcloud login gave no access token"))?;
    let body = serde_json::json!({ "audience": audience, "includeEmail": true });
    let response = client
        .post(url)
        .bearer_auth(access)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await?;
    let value = json_response(response).await?;
    let token =
        string(&value, "token").ok_or_else(|| iap("the IAM Credentials API gave no token"))?;
    Ok(parse(token))
}

/// The expiry and account of a JWT, read without checking its signature: IAP checks it.
fn parse(token: String) -> IapToken {
    let claims: serde_json::Value = token
        .split('.')
        .nth(1)
        .and_then(|payload| URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok())
        .and_then(|json| serde_json::from_slice(&json).ok())
        .unwrap_or_default();
    IapToken {
        expires: claims["exp"].as_u64().unwrap_or_else(|| now() + 300),
        email: string(&claims, "email"),
        token,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_match_exactly_or_by_domain() {
        let config = GoogleIap {
            hosts: vec!["api.example.com".into(), "*.run.app".into()],
            ..Default::default()
        };
        assert!(config.applies_to("api.example.com"));
        assert!(config.applies_to("API.Example.com."));
        assert!(config.applies_to("svc-123.a.run.app"));
        assert!(!config.applies_to("run.app"));
        assert!(!config.applies_to("example.com"));
        assert!(!config.applies_to("evil-api.example.com"));
        assert!(!GoogleIap::default().applies_to("api.example.com"));
        let all = GoogleIap {
            hosts: vec!["*".into()],
            ..Default::default()
        };
        assert!(all.applies_to("anything.example"));
    }

    #[test]
    fn tokens_expose_their_expiry_and_account() {
        let payload = URL_SAFE_NO_PAD.encode(r#"{"exp":1900000000,"email":"ada@example.com"}"#);
        let token = parse(format!("header.{payload}.signature"));
        assert_eq!(token.expires, 1_900_000_000);
        assert_eq!(token.email.as_deref(), Some("ada@example.com"));
        assert!(parse("not a jwt".into()).expires > now());
    }

    #[test]
    fn stored_compactly() {
        let config = GoogleIap {
            hosts: vec!["api.example.com".into()],
            ..Default::default()
        };
        assert_eq!(
            toml::to_string(&config).unwrap(),
            "hosts = [\"api.example.com\"]\n"
        );
        let text = "hosts = [\"*\"]\nheader = \"authorization\"\nimpersonate = \"sa@p.iam.gserviceaccount.com\"\naudience = \"123.apps.googleusercontent.com\"\n";
        let parsed: GoogleIap = toml::from_str(text).unwrap();
        assert_eq!(parsed.header, IapHeader::Authorization);
        assert_eq!(toml::to_string(&parsed).unwrap(), text);
    }
}
