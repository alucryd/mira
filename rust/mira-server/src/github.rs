//! GitHub read access. Construct every request from a trusted API base and
//! validated repository coordinates, never from URLs supplied by a webhook.
use crate::{Result, base_url, limited_body};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use mira_core::scheduler::PullRequest;
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) struct Github {
    base: String,
    client: Client,
    credentials: Credentials,
}

enum Credentials {
    Token(String),
    App { id: u64, key: EncodingKey },
}

#[derive(Deserialize)]
pub(crate) struct Head {
    pub sha: String,
}

#[derive(Deserialize)]
pub(crate) struct State {
    pub head: Head,
    pub state: String,
    #[serde(default)]
    pub merged: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub labels: Vec<Label>,
    pub base: Branch,
}

#[derive(Deserialize)]
pub(crate) struct Label {
    pub name: String,
}

#[derive(Deserialize, Default)]
pub(crate) struct Branch {
    #[serde(rename = "ref")]
    pub name: String,
}

impl Github {
    pub fn new(
        client: Client,
        api: &str,
        id: Option<u64>,
        private_key: Option<String>,
        token: Option<String>,
    ) -> Result<Self> {
        let base = base_url(api)?;
        let credentials = match (id, private_key, token) {
            (Some(id), Some(pem), _) => {
                let pem = if let Some(path) = pem.strip_prefix('@') {
                    std::fs::read_to_string(path).map_err(|_| "could not read GitHub App key")?
                } else {
                    pem
                };
                let key = EncodingKey::from_rsa_pem(pem.as_bytes())
                    .map_err(|_| "invalid GitHub App key")?;
                Credentials::App { id, key }
            }
            (None, None, Some(token)) if !token.trim().is_empty() => Credentials::Token(token),
            _ => return Err("configure GitHub App ID and private key, or MIRA_GIT_TOKEN"),
        };
        Ok(Self {
            client,
            base,
            credentials,
        })
    }

    pub fn needs_installation(&self) -> bool {
        matches!(self.credentials, Credentials::App { .. })
    }

    pub async fn token(&self, installation: Option<u64>) -> Result<String> {
        match &self.credentials {
            Credentials::Token(token) => Ok(token.clone()),
            Credentials::App { id, key } => {
                let installation = installation.ok_or("missing installation")?;
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| "invalid clock")?
                    .as_secs();
                let claims =
                    json!({"iat":now.saturating_sub(60),"exp":now+540,"iss":id.to_string()});
                let jwt = encode(&Header::new(Algorithm::RS256), &claims, key)
                    .map_err(|_| "app signing failed")?;
                let response = self
                    .client
                    .post(format!(
                        "{}/app/installations/{installation}/access_tokens",
                        self.base
                    ))
                    .bearer_auth(jwt)
                    .send()
                    .await
                    .and_then(|r| r.error_for_status())
                    .map_err(|_| "installation token request failed")?;
                #[derive(Deserialize)]
                struct Token {
                    token: String,
                }
                let bytes = limited_body(response, 1024 * 1024).await?;
                serde_json::from_slice::<Token>(&bytes)
                    .map(|t| t.token)
                    .map_err(|_| "invalid installation token response")
            }
        }
    }

    async fn get(&self, pr: &PullRequest, token: &str, accept: &str) -> Result<Vec<u8>> {
        let url = format!("{}/repos/{}/pulls/{}", self.base, pr.repo, pr.number);
        let response = self
            .client
            .get(url)
            .bearer_auth(token)
            .header("Accept", accept)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|_| "GitHub request failed")?;
        limited_body(response, 16 * 1024 * 1024).await
    }

    pub async fn state(&self, pr: &PullRequest, token: &str) -> Result<State> {
        let bytes = self.get(pr, token, "application/vnd.github+json").await?;
        let state: State =
            serde_json::from_slice(&bytes).map_err(|_| "invalid pull request response")?;
        if !valid_sha(&state.head.sha) {
            return Err("invalid head SHA");
        }
        Ok(state)
    }

    pub async fn diff(&self, pr: &PullRequest, token: &str) -> Result<String> {
        let bytes = self.get(pr, token, "application/vnd.github.diff").await?;
        String::from_utf8(bytes).map_err(|_| "invalid diff encoding")
    }
}

pub fn valid_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}
