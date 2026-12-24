//! GitHub API access. Construct every request from a trusted API base and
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

/// Only send mutating requests once. A missing reply does not imply rejection.
pub(crate) struct Target<'a> {
    pub github: &'a Github,
    pub pr: &'a PullRequest,
    pub token: &'a str,
    pub sha: &'a str,
}

impl Target<'_> {
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}/repos/{}/{}", self.github.base, self.pr.repo, path);
        self.github
            .client
            .request(method, url)
            .bearer_auth(self.token)
            .timeout(std::time::Duration::from_secs(10))
    }

    pub async fn start(&self) -> Result<u64> {
        let body = json!({
            "name":"Mira","head_sha":self.sha,"status":"in_progress",
            "output":{"title":"Code Review In Progress","summary":"Mira is analyzing your code changes…"}
        });
        let response = self
            .request(reqwest::Method::POST, "check-runs")
            .json(&body)
            .send()
            .await
            .map_err(|_| "check creation unconfirmed")?;
        if response.status() != 201 {
            return Err("check creation rejected");
        }
        let bytes = limited_body(response, 512 * 1024).await?;
        #[derive(Deserialize)]
        struct Check {
            id: u64,
        }
        serde_json::from_slice::<Check>(&bytes)
            .map(|c| c.id)
            .map_err(|_| "missing check ID")
    }

    pub async fn finish(
        &self,
        id: u64,
        conclusion: &str,
        title: &str,
        summary: &str,
    ) -> Result<()> {
        let completed = time::OffsetDateTime::now_utc()
            .replace_nanosecond(0)
            .unwrap()
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|_| "invalid completion time")?;
        let body = json!({
            "status":"completed","conclusion":conclusion,"completed_at":completed,
            "output":{"title":title,"summary":summary}
        });
        let response = self
            .request(reqwest::Method::PATCH, &format!("check-runs/{id}"))
            .json(&body)
            .send()
            .await
            .map_err(|_| "check completion unconfirmed")?;
        if response.status() != 200 {
            return Err("check completion rejected");
        }
        Ok(())
    }

    pub async fn post(&self, slug: &str, body: &serde_json::Value) -> Option<u16> {
        let path = format!("pulls/{}/{}", self.pr.number, slug);
        self.request(reqwest::Method::POST, &path)
            .json(body)
            .send()
            .await
            .ok()
            .map(|r| r.status().as_u16())
    }

    pub async fn threads(&self) -> Result<Vec<Thread>> {
        const QUERY: &str = r#"query($owner:String!,$repo:String!,$number:Int!,$cursor:String){
            viewer { login }
            repository(owner:$owner,name:$repo){ pullRequest(number:$number){
                reviewThreads(first:100,after:$cursor){
                    pageInfo{hasNextPage endCursor}
                    nodes{isResolved isOutdated comments(first:1){nodes{author{login} path line originalLine body}}}
                }
            }}
        }"#;
        let (owner, repo) = self.pr.repo.split_once('/').ok_or("invalid repository")?;
        let base = self
            .github
            .base
            .strip_suffix("/api/v3")
            .unwrap_or(&self.github.base);
        let url = if base != self.github.base {
            format!("{base}/api/graphql")
        } else {
            format!("{base}/graphql")
        };
        let mut threads = vec![];
        let mut cursor = None::<String>;
        let mut seen = std::collections::HashSet::new();
        loop {
            let variables =
                json!({"owner":owner,"repo":repo,"number":self.pr.number,"cursor":cursor});
            let response = self
                .github
                .client
                .post(&url)
                .bearer_auth(self.token)
                .json(&json!({"query":QUERY,"variables":variables}))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|_| "thread lookup failed")?;
            let data: serde_json::Value =
                serde_json::from_slice(&limited_body(response, 8 * 1024 * 1024).await?)
                    .map_err(|_| "invalid thread response")?;
            if !data["errors"].is_null() {
                return Err("thread lookup incomplete");
            }
            let viewer = data["data"]["viewer"]["login"]
                .as_str()
                .ok_or("missing viewer")?
                .trim_end_matches("[bot]");
            let page = &data["data"]["repository"]["pullRequest"]["reviewThreads"];
            for thread in page["nodes"].as_array().ok_or("missing review threads")? {
                if thread["isResolved"] != false || thread["isOutdated"] != false {
                    continue;
                }
                let first = &thread["comments"]["nodes"][0];
                let Some(author) = first["author"]["login"].as_str() else {
                    continue;
                };
                if !author
                    .trim_end_matches("[bot]")
                    .eq_ignore_ascii_case(viewer)
                {
                    continue;
                }
                threads.push(Thread {
                    path: first["path"].as_str().unwrap_or_default().into(),
                    line: first["line"]
                        .as_u64()
                        .or_else(|| first["originalLine"].as_u64())
                        .unwrap_or_default(),
                    body: first["body"].as_str().unwrap_or_default().into(),
                });
            }
            if !page["pageInfo"]["hasNextPage"]
                .as_bool()
                .ok_or("missing page info")?
            {
                break;
            }
            let next = page["pageInfo"]["endCursor"]
                .as_str()
                .ok_or("missing cursor")?;
            if !seen.insert(next.to_owned()) {
                return Err("repeated thread cursor");
            }
            cursor = Some(next.into());
        }
        Ok(threads)
    }
}

pub(crate) struct Thread {
    pub path: String,
    pub line: u64,
    pub body: String,
}
