use crate::{
    Result, Shared,
    dispatch::Command,
    github::{Branch, Head, Label, valid_sha},
};
use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use globset::{Glob, GlobSet, GlobSetBuilder};
use hmac::{Hmac, Mac};
use mira_core::scheduler::{Platform, PullRequest};
use regex::Regex;
use serde::Deserialize;
use serde_json::json;
use sha2::Sha256;
use std::{collections::HashMap, num::NonZeroU64, sync::Arc};
use tokio::sync::{mpsc, oneshot};

#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Filters {
    allowed_authors: Vec<String>,
    blocked_authors: Vec<String>,
    allowed_base_branches: Vec<String>,
    allowed_base_branch_overrides: HashMap<String, Vec<String>>,
}

pub(crate) struct Policy {
    filters: Filters,
    bot: String,
    ignore: Regex,
    branches: GlobSet,
    overrides: HashMap<String, GlobSet>,
}

fn patterns(list: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for p in list {
        builder.add(Glob::new(p).map_err(|_| "invalid branch glob")?);
    }
    builder.build().map_err(|_| "invalid branch globs")
}

impl Policy {
    pub fn new(filters: Filters, bot: String) -> Result<Self> {
        let ignore = Regex::new(&format!(r"(?i)@{}[ \t]+ignore\b", regex::escape(&bot)))
            .map_err(|_| "invalid bot name")?;
        let branches = patterns(&filters.allowed_base_branches)?;
        let mut overrides = HashMap::new();
        for (repo, list) in &filters.allowed_base_branch_overrides {
            overrides.insert(repo.to_lowercase(), patterns(list)?);
        }
        Ok(Self {
            filters,
            bot: format!("{bot}[bot]"),
            ignore,
            branches,
            overrides,
        })
    }

    fn accepts_sender(&self, sender: &str) -> bool {
        let user = sender.strip_suffix("[bot]").unwrap_or(sender);
        let matches = |list: &[String]| list.iter().any(|s| s == sender || s == user);
        sender != self.bot
            && !matches(&self.filters.blocked_authors)
            && (self.filters.allowed_authors.is_empty() || matches(&self.filters.allowed_authors))
    }

    pub fn skip(
        &self,
        repo: &str,
        branch: &Branch,
        body: Option<&str>,
        labels: &[Label],
    ) -> Option<&'static str> {
        let allowed = if let Some(globs) = self.overrides.get(&repo.to_lowercase()) {
            globs.is_match(&branch.name)
        } else {
            self.branches.is_empty() || self.branches.is_match(&branch.name)
        };
        if !allowed || self.ignore.is_match(body.unwrap_or_default()) {
            Some("ignored")
        } else if labels.iter().any(|l| l.name == "mira-paused") {
            Some("paused")
        } else {
            None
        }
    }
}

#[derive(Deserialize)]
struct Delivery {
    action: String,
    repository: Repository,
    pull_request: Pr,
    installation: Option<Installation>,
    sender: Option<User>,
    after: Option<String>,
}
#[derive(Deserialize)]
struct Installation {
    id: u64,
}
#[derive(Deserialize)]
struct User {
    login: String,
}
#[derive(Deserialize)]
struct Repository {
    name: String,
    owner: User,
}
#[derive(Deserialize)]
struct Pr {
    number: NonZeroU64,
    head: Option<Head>,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    base: Branch,
    body: Option<String>,
    #[serde(default)]
    labels: Vec<Label>,
}

pub(crate) struct Trigger {
    pub delivery: String,
    pub pr: PullRequest,
    pub installation: Option<u64>,
    pub push: Option<String>,
    pub merged: bool,
    pub skip: Option<&'static str>,
}

#[derive(Clone)]
pub(crate) struct Endpoint {
    pub shared: Arc<Shared>,
    pub tx: mpsc::Sender<Command>,
    pub secret: Arc<str>,
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

fn verified(secret: &str, headers: &HeaderMap, body: &[u8]) -> bool {
    let Some(value) = header(headers, "x-hub-signature-256").strip_prefix("sha256=") else {
        return false;
    };
    let mut signature = [0u8; 32];
    if hex::decode_to_slice(value, &mut signature).is_err() {
        return false;
    }
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(body);
    mac.verify_slice(&signature).is_ok()
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

fn status(s: &str) -> Response {
    Json(json!({"status":s})).into_response()
}

pub(crate) async fn receive(
    State(endpoint): State<Endpoint>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !verified(&endpoint.secret, &headers, &body) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"invalid signature"})),
        )
            .into_response();
    }
    if header(&headers, "x-github-event") != "pull_request" {
        return status("ignored");
    }
    let Ok(data) = serde_json::from_slice::<Delivery>(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let merged = data.action == "closed" && data.pull_request.merged;
    if !merged && !matches!(data.action.as_str(), "opened" | "reopened" | "synchronize") {
        return status("ignored");
    }
    if !valid_name(&data.repository.owner.login) || !valid_name(&data.repository.name) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let repo = format!("{}/{}", data.repository.owner.login, data.repository.name);
    let pr = data.pull_request;
    let push = if data.action == "synchronize" {
        let Some(sha) = pr
            .head
            .map(|h| h.sha)
            .or(data.after)
            .filter(|sha| valid_sha(sha))
        else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        Some(sha)
    } else {
        None
    };
    let shared = &endpoint.shared;
    let sender = data.sender.map(|u| u.login).unwrap_or_default();
    let skip = if !shared.policy.accepts_sender(&sender) || (push.is_some() && !shared.on_sync) {
        Some("ignored")
    } else {
        shared
            .policy
            .skip(&repo, &pr.base, pr.body.as_deref(), &pr.labels)
    };
    let installation = data.installation.map(|i| i.id).filter(|id| *id != 0);
    if !merged && skip.is_none() && shared.github.needs_installation() && installation.is_none() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let trigger = Trigger {
        delivery: header(&headers, "x-github-delivery").to_owned(),
        pr: PullRequest {
            platform: Platform::Github,
            repo,
            number: pr.number,
        },
        installation,
        push,
        merged,
        skip,
    };
    let (respond, answer) = oneshot::channel();
    if endpoint
        .tx
        .try_send(Command::Delivery(trigger, respond))
        .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match answer.await {
        Ok(reply) => status(reply),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
