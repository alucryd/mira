use crate::{
    Result, Shared,
    command::{Actor, Inline, PAUSE_LABEL, Verb, ignores, parse, parse_inline},
    dispatch::Command,
    github::{Branch, Head, Label, valid_name, valid_sha},
    stats,
    store::Merge,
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
use serde::Deserialize;
use serde_json::json;
use sha2::Sha256;
use std::{collections::HashMap, num::NonZeroU64, sync::Arc};
use tokio::sync::{mpsc, oneshot};

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Filters {
    allowed_authors: Vec<String>,
    blocked_authors: Vec<String>,
    allowed_base_branches: Vec<String>,
    allowed_base_branch_overrides: HashMap<String, Vec<String>>,
}

#[derive(Clone)]
pub(crate) struct Policy {
    filters: Filters,
    branches: GlobSet,
    overrides: HashMap<String, GlobSet>,
}

pub(crate) fn patterns(list: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for p in list {
        let p = p.trim();
        if p.is_empty() {
            return Err("empty branch glob");
        }
        builder.add(Glob::new(p).map_err(|_| "invalid branch glob")?);
    }
    builder.build().map_err(|_| "invalid branch globs")
}

impl Policy {
    pub fn new(filters: Filters) -> Result<Self> {
        let branches = patterns(&filters.allowed_base_branches)?;
        let mut overrides = HashMap::new();
        for (repo, list) in &filters.allowed_base_branch_overrides {
            overrides.insert(repo.to_lowercase(), patterns(list)?);
        }
        Ok(Self {
            filters,
            branches,
            overrides,
        })
    }

    /// Apply the repository's own policy from the dashboard.
    pub fn apply(&mut self, repo: &str, stored: Option<&str>) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(tag = "mode", rename_all = "snake_case")]
        enum Stored {
            Inherit,
            Disable,
            Override { branches: Vec<String> },
        }
        let Some(stored) = stored.filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let list = match serde_json::from_str(stored).map_err(|_| "invalid stored policy")? {
            Stored::Inherit => return Ok(()),
            Stored::Disable => vec![],
            Stored::Override { branches } => branches,
        };
        self.overrides.insert(repo.to_lowercase(), patterns(&list)?);
        Ok(())
    }

    pub fn accepts_sender(&self, sender: &str) -> bool {
        let user = sender.strip_suffix("[bot]").unwrap_or(sender);
        let matches = |list: &[String]| list.iter().any(|s| s == sender || s == user);
        !matches(&self.filters.blocked_authors)
            && (self.filters.allowed_authors.is_empty() || matches(&self.filters.allowed_authors))
    }

    pub fn skip(
        &self,
        repo: &str,
        branch: &Branch,
        body: Option<&str>,
        labels: &[Label],
        names: &[&str],
    ) -> Option<&'static str> {
        let allowed = if let Some(globs) = self.overrides.get(&repo.to_lowercase()) {
            globs.is_match(&branch.name)
        } else {
            self.branches.is_empty() || self.branches.is_match(&branch.name)
        };
        if !allowed || ignores(body.unwrap_or_default(), names) {
            Some("ignored")
        } else if labels.iter().any(|l| l.name == PAUSE_LABEL) {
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
struct CommentDelivery {
    action: String,
    repository: Repository,
    // Exactly one of these is present, depending on the event.
    issue: Option<Issue>,
    pull_request: Option<CommentedPr>,
    comment: Comment,
    installation: Option<Installation>,
}
#[derive(Deserialize)]
struct Issue {
    number: NonZeroU64,
    // Present only when the issue is a pull request.
    pull_request: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct CommentedPr {
    number: NonZeroU64,
    #[serde(default)]
    html_url: String,
}
#[derive(Deserialize)]
struct Comment {
    #[serde(default)]
    id: u64,
    in_reply_to_id: Option<u64>,
    #[serde(default)]
    path: String,
    line: Option<u64>,
    original_line: Option<u64>,
    #[serde(default)]
    body: String,
    user: Option<Actor>,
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
    #[serde(default)]
    html_url: String,
    user: Option<User>,
    merged_by: Option<User>,
}

pub(crate) struct Trigger {
    pub delivery: String,
    pub pr: PullRequest,
    pub installation: Option<u64>,
    pub push: Option<String>,
    pub merged: bool,
    /// The review limit now in effect.
    pub limit: usize,
    /// Set if this merge should be learned from.
    pub lesson: Option<Merge>,
    pub skip: Option<&'static str>,
    pub command: Option<(Verb, Actor)>,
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
    let event = header(&headers, "x-github-event");
    let parsed = match event {
        "pull_request" => {
            let parsed = pull_request(&endpoint.shared, &headers, &body).await;
            let reviewed =
                matches!(&parsed, Ok(Some(trigger)) if trigger.skip.is_none() && !trigger.merged);
            stats::record(&endpoint.shared, event, &body, reviewed);
            parsed
        }
        "pull_request_review" | "push" => {
            let recorded = stats::record(&endpoint.shared, event, &body, false);
            return status(if recorded { "processing" } else { "ignored" });
        }
        "issue_comment" | "pull_request_review_comment" => {
            comment(&endpoint.shared, &headers, &body).await
        }
        _ => return status("ignored"),
    };
    let trigger = match parsed {
        Ok(Some(trigger)) => trigger,
        Ok(None) => return status("ignored"),
        Err(code) => return code.into_response(),
    };
    let (respond, answer) = oneshot::channel();
    if endpoint
        .tx
        .try_send(Command::Delivery(Box::new(trigger), respond))
        .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match answer.await {
        Ok(reply) => status(reply),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

impl Repository {
    fn path(&self) -> std::result::Result<String, StatusCode> {
        if valid_name(&self.owner.login) && valid_name(&self.name) {
            Ok(format!("{}/{}", self.owner.login, self.name))
        } else {
            Err(StatusCode::BAD_REQUEST)
        }
    }
}

fn installation(
    shared: &Shared,
    value: Option<Installation>,
    required: bool,
) -> std::result::Result<Option<u64>, StatusCode> {
    let id = value.map(|i| i.id).filter(|id| *id != 0);
    if required && shared.github.needs_installation() && id.is_none() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(id)
}

async fn comment(
    shared: &Shared,
    headers: &HeaderMap,
    body: &[u8],
) -> std::result::Result<Option<Trigger>, StatusCode> {
    let data: CommentDelivery =
        serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let comment = data.comment;
    let Some(actor) = comment.user else {
        return Ok(None);
    };
    if data.action != "created" || actor.kind == "Bot" || shared.is_self(&actor.login) {
        return Ok(None);
    }
    let names = shared.names(&comment.body).await;
    let (number, verb) = match (data.issue, data.pull_request) {
        (Some(issue), _) if issue.pull_request.is_some() => {
            (issue.number, parse(&comment.body, &names))
        }
        (None, Some(pr)) => {
            let inline = Inline {
                comment: comment.id,
                parent: comment.in_reply_to_id,
                path: comment.path,
                line: comment.original_line.or(comment.line).unwrap_or_default(),
                body: comment.body,
                url: pr.html_url,
            };
            (pr.number, parse_inline(inline, &names))
        }
        _ => return Ok(None),
    };
    let Some(verb) = verb else {
        return Ok(None);
    };
    let repo = data.repository.path()?;
    // The other commands only write to GitHub.
    if !matches!(verb, Verb::Review | Verb::ReviewRest) && !shared.publish {
        return Ok(None);
    }
    let limit = shared.settings(&repo).await.limit;
    Ok(Some(Trigger {
        delivery: header(headers, "x-github-delivery").to_owned(),
        pr: PullRequest {
            platform: Platform::Github,
            repo,
            number,
        },
        installation: installation(shared, data.installation, true)?,
        push: None,
        merged: false,
        limit,
        lesson: None,
        skip: None,
        command: Some((verb, actor)),
    }))
}

async fn pull_request(
    shared: &Shared,
    headers: &HeaderMap,
    body: &[u8],
) -> std::result::Result<Option<Trigger>, StatusCode> {
    let data: Delivery = serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let merged = data.action == "closed" && data.pull_request.merged;
    if !merged && !matches!(data.action.as_str(), "opened" | "reopened" | "synchronize") {
        return Ok(None);
    }
    let repo = data.repository.path()?;
    let pr = data.pull_request;
    let push = if data.action == "synchronize" {
        let sha = pr.head.map(|h| h.sha).or(data.after);
        Some(
            sha.filter(|sha| valid_sha(sha))
                .ok_or(StatusCode::BAD_REQUEST)?,
        )
    } else {
        None
    };
    let login = |user: Option<User>| user.map(|u| u.login).unwrap_or_default();
    let sender = data.sender.map(|u| u.login).unwrap_or_default();
    let settings = shared.settings(&repo).await;
    let skip = if shared.is_self(&sender)
        || !settings.policy.accepts_sender(&sender)
        || (push.is_some() && !settings.on_sync)
    {
        Some("ignored")
    } else {
        let names = shared.names(pr.body.as_deref().unwrap_or_default()).await;
        settings
            .policy
            .skip(&repo, &pr.base, pr.body.as_deref(), &pr.labels, &names)
    };
    // As in Python, the author and branch filters do not apply to learning.
    let lesson = (merged && shared.publish && shared.store.is_some() && !shared.is_self(&sender))
        .then(|| Merge {
            url: pr.html_url,
            author: login(pr.user),
            by: login(pr.merged_by),
        });
    Ok(Some(Trigger {
        delivery: header(headers, "x-github-delivery").to_owned(),
        installation: installation(shared, data.installation, !merged && skip.is_none())?,
        pr: PullRequest {
            platform: Platform::Github,
            repo,
            number: pr.number,
        },
        push,
        merged,
        limit: settings.limit,
        lesson,
        skip,
        command: None,
    }))
}
