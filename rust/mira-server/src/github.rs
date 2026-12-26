//! GitHub API access. Construct every request from a trusted API base and
//! validated repository coordinates, never from URLs supplied by a webhook.
use crate::{Result, base_url, command::Actor, fetch, limited_body};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use mira_core::scheduler::PullRequest;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::OnceCell;

pub(crate) struct Github {
    base: String,
    pub client: Client,
    credentials: Credentials,
    slug: OnceCell<String>,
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
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub user: Option<Author>,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct Author {
    pub login: String,
    #[serde(default)]
    pub avatar_url: String,
}

#[derive(Deserialize)]
pub(crate) struct Label {
    pub name: String,
}

#[derive(Deserialize, Default)]
pub(crate) struct Branch {
    #[serde(rename = "ref")]
    pub name: String,
    #[serde(default)]
    repo: Option<Visibility>,
}

#[derive(Deserialize)]
struct Visibility {
    private: Option<bool>,
}

impl State {
    /// Whether the repository is private, if known.
    pub fn private(&self) -> Option<bool> {
        self.base.repo.as_ref()?.private
    }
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
            slug: OnceCell::new(),
        })
    }

    pub fn repo_url(&self, repo: &str) -> Result<Url> {
        Url::parse(&format!("{}/repos/{repo}", self.base)).map_err(|_| "invalid repository URL")
    }

    pub fn needs_installation(&self) -> bool {
        matches!(self.credentials, Credentials::App { .. })
    }

    pub async fn token(&self, installation: Option<u64>) -> Result<String> {
        match &self.credentials {
            Credentials::Token(token) => Ok(token.clone()),
            Credentials::App { id, key } => {
                let installation = installation.ok_or("missing installation")?;
                let response = self
                    .client
                    .post(format!(
                        "{}/app/installations/{installation}/access_tokens",
                        self.base
                    ))
                    .bearer_auth(app_jwt(*id, key)?)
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

    /// The App's own handle. A failed lookup is retried on the next mention.
    pub async fn slug(&self) -> Option<&str> {
        let Credentials::App { id, key } = &self.credentials else {
            return None;
        };
        let lookup = self.slug.get_or_try_init(|| async {
            #[derive(Deserialize)]
            struct App {
                slug: String,
            }
            let response = self
                .client
                .get(format!("{}/app", self.base))
                .bearer_auth(app_jwt(*id, key)?)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|_| "app lookup failed")?;
            serde_json::from_slice::<App>(&limited_body(response, 1024 * 1024).await?)
                .map(|app| app.slug)
                .map_err(|_| "invalid app response")
        });
        match lookup.await {
            Ok(slug) => Some(slug),
            Err(reason) => {
                eprintln!("Mira App handle unavailable: {reason}");
                None
            }
        }
    }

    /// Where the App is installed. A failed page fails the whole list, so that nothing
    /// looks uninstalled by mistake.
    pub async fn installations(&self) -> Result<Vec<i32>> {
        let Credentials::App { id, key } = &self.credentials else {
            return Err("GitHub App not configured");
        };
        let found = self
            .list("app/installations", &app_jwt(*id, key)?, |page| page)
            .await?;
        let ids = found.iter().map(|one| one["id"].as_i64()?.try_into().ok());
        ids.collect::<Option<_>>().ok_or("invalid installation")
    }

    /// The repositories of an installation.
    pub async fn installed(&self, installation: i32) -> Result<Vec<Value>> {
        let token = self.token(u64::try_from(installation).ok()).await?;
        self.list(
            "installation/repositories",
            &token,
            |page| &page["repositories"],
        )
        .await
    }

    async fn list(
        &self,
        path: &str,
        token: &str,
        rows: impl Fn(&Value) -> &Value,
    ) -> Result<Vec<Value>> {
        let mut found = vec![];
        for page in 1.. {
            let url = format!("{}/{path}?per_page=100&page={page}", self.base);
            let request = self.client.get(url).bearer_auth(token).send();
            let body = fetch::json(request.await.map_err(|_| "GitHub request failed")?).await?;
            let more = rows(&body).as_array().ok_or("invalid GitHub list")?;
            found.extend_from_slice(more);
            if more.len() < 100 {
                break;
            }
        }
        Ok(found)
    }

    /// Any lookup failure except an unknown collaborator is an error.
    pub async fn can_write(&self, repo: &str, login: &str, token: &str) -> Result<bool> {
        #[derive(Deserialize)]
        struct Access {
            permission: String,
        }
        let response = self
            .client
            .get(format!(
                "{}/repos/{repo}/collaborators/{login}/permission",
                self.base
            ))
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| "permission lookup failed")?;
        if response.status() == 404 {
            return Ok(false);
        }
        let response = response
            .error_for_status()
            .map_err(|_| "permission lookup failed")?;
        let access: Access = serde_json::from_slice(&limited_body(response, 1024 * 1024).await?)
            .map_err(|_| "invalid permission response")?;
        Ok(matches!(
            access.permission.as_str(),
            "admin" | "maintain" | "push" | "write"
        ))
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

fn app_jwt(id: u64, key: &EncodingKey) -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "invalid clock")?
        .as_secs();
    let claims = json!({"iat":now.saturating_sub(60),"exp":now+540,"iss":id.to_string()});
    encode(&Header::new(Algorithm::RS256), &claims, key).map_err(|_| "app signing failed")
}

/// Safe as one URL path segment.
pub fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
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
            .timeout(Duration::from_secs(10))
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

    /// Write to the pull request's issue. Removing a missing label succeeds.
    pub async fn issue(
        &self,
        method: reqwest::Method,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<()> {
        let missing_ok = method == reqwest::Method::DELETE;
        let status = self
            .request(method, &format!("issues/{}/{path}", self.pr.number))
            .json(body)
            .send()
            .await
            .map_err(|_| "GitHub write unconfirmed")?
            .status();
        if status.is_success() || (missing_ok && status == 404) {
            Ok(())
        } else {
            Err("GitHub write rejected")
        }
    }

    pub async fn review_comment(&self, id: u64) -> Result<ReviewComment> {
        let response = self
            .request(reqwest::Method::GET, &format!("pulls/comments/{id}"))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|_| "comment lookup failed")?;
        serde_json::from_slice(&limited_body(response, 1024 * 1024).await?)
            .map_err(|_| "invalid comment response")
    }

    pub async fn set_description(&self, text: &str) -> Result<()> {
        let status = self
            .request(reqwest::Method::PATCH, &format!("pulls/{}", self.pr.number))
            .json(&json!({"body":text}))
            .send()
            .await
            .map_err(|_| "GitHub write unconfirmed")?
            .status();
        if status.is_success() {
            Ok(())
        } else {
            Err("GitHub write rejected")
        }
    }

    /// Update our comment with this marker, or add it. Never touch a comment
    /// by someone else, whatever it contains.
    pub async fn upsert(&self, marker: &str, text: &str) -> Result<()> {
        const QUERY: &str = r#"query($owner:String!,$repo:String!,$number:Int!,$cursor:String){
            repository(owner:$owner,name:$repo){ pullRequest(number:$number){
                comments(first:100,after:$cursor){
                    pageInfo{hasNextPage endCursor}
                    nodes{databaseId viewerDidAuthor body}
                }
            }}
        }"#;
        let (owner, repo) = self.pr.repo.split_once('/').ok_or("invalid repository")?;
        let mut cursor = serde_json::Value::Null;
        let mut found = None;
        for _ in 0..50 {
            let variables =
                json!({"owner":owner,"repo":repo,"number":self.pr.number,"cursor":cursor});
            let data = self.graphql(QUERY, variables).await?;
            let page = &data["data"]["repository"]["pullRequest"]["comments"];
            let nodes = page["nodes"].as_array().ok_or("missing comments")?;
            found = nodes
                .iter()
                .find(|c| {
                    c["viewerDidAuthor"] == true
                        && c["body"].as_str().is_some_and(|b| b.contains(marker))
                })
                .and_then(|c| c["databaseId"].as_u64());
            if found.is_some() || page["pageInfo"]["hasNextPage"] != true {
                break;
            }
            cursor = page["pageInfo"]["endCursor"].clone();
        }
        let (method, path) = match found {
            Some(id) => (reqwest::Method::PATCH, format!("issues/comments/{id}")),
            None => (
                reqwest::Method::POST,
                format!("issues/{}/comments", self.pr.number),
            ),
        };
        let status = self
            .request(method, &path)
            .json(&json!({"body":text}))
            .send()
            .await
            .map_err(|_| "GitHub write unconfirmed")?
            .status();
        if status.is_success() {
            Ok(())
        } else {
            Err("GitHub write rejected")
        }
    }

    async fn graphql(
        &self,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let base = &self.github.base;
        let url = match base.strip_suffix("/api/v3") {
            Some(host) => format!("{host}/api/graphql"),
            None => format!("{base}/graphql"),
        };
        let response = self
            .github
            .client
            .post(url)
            .bearer_auth(self.token)
            .json(&json!({"query":query,"variables":variables}))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|_| "GraphQL request failed")?;
        let data: serde_json::Value =
            serde_json::from_slice(&limited_body(response, 8 * 1024 * 1024).await?)
                .map_err(|_| "invalid GraphQL response")?;
        if data["errors"].is_null() {
            Ok(data)
        } else {
            Err("GraphQL request incomplete")
        }
    }

    pub async fn resolve(&self, thread: &str) -> Result<()> {
        const MUTATION: &str =
            "mutation($id:ID!){resolveReviewThread(input:{threadId:$id}){thread{isResolved}}}";
        let data = self.graphql(MUTATION, json!({"id":thread})).await?;
        if data["data"]["resolveReviewThread"]["thread"]["isResolved"] == true {
            Ok(())
        } else {
            Err("thread not resolved")
        }
    }

    /// A text file at the reviewed commit.
    pub async fn file(&self, path: &str) -> Result<String> {
        self.github
            .file(&self.pr.repo, self.sha, path, 4 * 1024 * 1024, self.token)
            .await?
            .ok_or("file is missing, too large or not text")
    }

    /// Every comment on a line of the diff, by anyone.
    pub async fn review_comments(&self) -> Result<Vec<ReviewComment>> {
        let mut comments = vec![];
        for page in 1.. {
            let path = format!("pulls/{}/comments?per_page=100&page={page}", self.pr.number);
            let response = self
                .request(reqwest::Method::GET, &path)
                .send()
                .await
                .and_then(|r| r.error_for_status())
                .map_err(|_| "comment lookup failed")?;
            let batch: Vec<ReviewComment> =
                serde_json::from_slice(&limited_body(response, 16 * 1024 * 1024).await?)
                    .map_err(|_| "invalid comment response")?;
            let last = batch.len() < 100;
            comments.extend(batch);
            if last {
                break;
            }
        }
        Ok(comments)
    }

    /// Unresolved threads the bot opened, including outdated ones.
    pub async fn threads(&self) -> Result<Vec<Thread>> {
        let mut threads = self.all_threads().await?;
        threads.retain(|t| !t.resolved);
        Ok(threads)
    }

    /// Every thread the bot opened.
    pub async fn all_threads(&self) -> Result<Vec<Thread>> {
        const QUERY: &str = r#"query($owner:String!,$repo:String!,$number:Int!,$cursor:String){
            viewer { login }
            repository(owner:$owner,name:$repo){ pullRequest(number:$number){
                reviewThreads(first:100,after:$cursor){
                    pageInfo{hasNextPage endCursor}
                    nodes{id isResolved isOutdated comments(first:1){nodes{id author{login} path line originalLine body}}}
                }
            }}
        }"#;
        let (owner, repo) = self.pr.repo.split_once('/').ok_or("invalid repository")?;
        let mut threads = vec![];
        let mut cursor = None::<String>;
        let mut seen = std::collections::HashSet::new();
        loop {
            let variables =
                json!({"owner":owner,"repo":repo,"number":self.pr.number,"cursor":cursor});
            let data = self.graphql(QUERY, variables).await?;
            let viewer = data["data"]["viewer"]["login"]
                .as_str()
                .ok_or("missing viewer")?
                .trim_end_matches("[bot]");
            let page = &data["data"]["repository"]["pullRequest"]["reviewThreads"];
            for thread in page["nodes"].as_array().ok_or("missing review threads")? {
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
                    id: thread["id"].as_str().unwrap_or_default().into(),
                    root: first["id"].as_str().unwrap_or_default().into(),
                    resolved: thread["isResolved"] != false,
                    outdated: thread["isOutdated"] != false,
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

#[derive(Default, Deserialize)]
pub(crate) struct ReviewComment {
    pub node_id: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub path: String,
    pub line: Option<u64>,
    pub original_line: Option<u64>,
    pub pull_request_review_id: Option<u64>,
    pub user: Option<Actor>,
}

pub(crate) struct Thread {
    pub id: String,
    /// Node ID of the comment that opened the thread.
    pub root: String,
    pub resolved: bool,
    pub outdated: bool,
    pub path: String,
    pub line: u64,
    pub body: String,
}
