use crate::{
    Result, Shared,
    command::{Actor, Inline, PAUSE_LABEL, Verb, addressed, ignores, parse, parse_inline},
    dispatch::Command,
    github::{Branch, Head, Label, valid_name, valid_sha},
    installs::Change,
    push::Push,
    skips::{self, Reason},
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
use tokio::sync::oneshot;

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

    /// Why this person's activity is not reviewed, if so.
    pub fn sender(&self, sender: &str) -> Option<Reason> {
        let user = sender.strip_suffix("[bot]").unwrap_or(sender);
        let matches = |list: &[String]| list.iter().any(|s| s == sender || s == user);
        if matches(&self.filters.blocked_authors) {
            Some(skips::BLOCKED)
        } else if !self.filters.allowed_authors.is_empty()
            && !matches(&self.filters.allowed_authors)
        {
            Some(skips::NOT_ALLOWED)
        } else {
            None
        }
    }

    pub fn skip(
        &self,
        repo: &str,
        branch: &Branch,
        body: Option<&str>,
        labels: &[Label],
        names: &[&str],
    ) -> Option<Reason> {
        let allowed = if let Some(globs) = self.overrides.get(&repo.to_lowercase()) {
            globs.is_match(&branch.name)
        } else {
            self.branches.is_empty() || self.branches.is_match(&branch.name)
        };
        if !allowed {
            Some(skips::BASE_BRANCH)
        } else if ignores(body.unwrap_or_default(), names) {
            Some(skips::IGNORE)
        } else if labels.iter().any(|l| l.name == PAUSE_LABEL) {
            Some(skips::PAUSED)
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
    pub skip: Option<Reason>,
    pub command: Option<(Verb, Actor)>,
    pub origin: skips::From,
}

/// Why a delivery needs no further work.
enum Rejected {
    Invalid(StatusCode),
    Ignored(Option<Reason>),
}

impl From<StatusCode> for Rejected {
    fn from(code: StatusCode) -> Self {
        Self::Invalid(code)
    }
}

#[derive(Clone)]
pub(crate) struct Endpoint {
    pub shared: Arc<Shared>,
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
    let delivery = header(&headers, "x-github-delivery");
    let origin = skips::origin(&endpoint.shared, event, delivery, &body);
    let ignored = |reason: Option<Reason>| {
        if let Some(reason) = reason {
            skips::record(&origin, reason);
        }
        status("ignored")
    };
    let parsed = match event {
        "pull_request" => {
            let parsed = pull_request(&endpoint.shared, &headers, &body).await;
            let reviewed =
                matches!(&parsed, Ok(trigger) if trigger.skip.is_none() && !trigger.merged);
            stats::record(&endpoint.shared, event, &body, reviewed);
            parsed
        }
        "pull_request_review" | "push" => {
            if stats::record(&endpoint.shared, event, &body, false) {
                if event == "push"
                    && let Some(push) = Push::read(&body)
                    && endpoint
                        .shared
                        .tx
                        .try_send(Command::Index(Box::new(push), origin))
                        .is_err()
                {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                return status("processing");
            }
            return ignored(unrecorded(&endpoint.shared, event, &body));
        }
        "issue_comment" | "pull_request_review_comment" => {
            comment(&endpoint.shared, &headers, &body).await
        }
        "installation" | "installation_repositories" | "repository" => {
            let shared = &endpoint.shared;
            let change = match event {
                "repository" => Change::renamed(&body),
                _ => Change::read(&body),
            };
            let Some(change) = change else {
                return ignored(Some(skips::EVENT));
            };
            // A read-only trial must not change the list of repositories.
            if !shared.publish || shared.store.is_none() {
                return ignored(None);
            }
            return match shared.tx.try_send(Command::Installed(change)) {
                Ok(()) => status("processing"),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            };
        }
        _ => return ignored(Some(skips::EVENT)),
    };
    let mut trigger = match parsed {
        Ok(trigger) => trigger,
        Err(Rejected::Ignored(reason)) => return ignored(reason),
        Err(Rejected::Invalid(code)) => return code.into_response(),
    };
    // Mira learns from a merge whatever the filters say.
    if let Some(reason) = trigger.skip
        && (!trigger.merged || reason == skips::BOT)
    {
        skips::record(&origin, reason);
    }
    trigger.origin = origin;
    let (respond, answer) = oneshot::channel();
    if endpoint
        .shared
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

/// Why nothing happens with a review or a push. Pushes to the default branch
/// that are not indexed get their reason later.
fn unrecorded(shared: &Shared, event: &str, body: &[u8]) -> Option<Reason> {
    let data: serde_json::Value = serde_json::from_slice(body).ok()?;
    if event == "push" {
        let default = data["repository"]["default_branch"]
            .as_str()
            .unwrap_or("main");
        let pushed = data["ref"].as_str()?.strip_prefix("refs/heads/");
        return (pushed != Some(default)).then_some(skips::DEFAULT_BRANCH);
    }
    if data["action"] != "submitted" {
        return Some(skips::EVENT);
    }
    let own = shared.is_self(data["sender"]["login"].as_str()?);
    own.then_some(skips::BOT)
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
) -> std::result::Result<Trigger, Rejected> {
    let data: CommentDelivery =
        serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let comment = data.comment;
    let Some(actor) = comment.user else {
        return Err(Rejected::Ignored(None));
    };
    let ignored = |reason| Err(Rejected::Ignored(Some(reason)));
    if data.action != "created" {
        return ignored(skips::EVENT);
    }
    if actor.kind == "Bot" || shared.is_self(&actor.login) {
        return ignored(skips::BOT);
    }
    let names = shared.names(&comment.body).await;
    let mentioned = addressed(&comment.body, &names).is_some();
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
        _ => return ignored(skips::NOT_PR),
    };
    let Some(verb) = verb else {
        let reason = (!mentioned).then_some(skips::NO_MENTION);
        return Err(Rejected::Ignored(reason));
    };
    let repo = data.repository.path()?;
    // The other commands only write to GitHub.
    if !matches!(verb, Verb::Review | Verb::ReviewRest) && !shared.publish {
        return Err(Rejected::Ignored(None));
    }
    let limit = shared.settings(&repo).await.limit;
    Ok(Trigger {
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
        origin: None,
    })
}

async fn pull_request(
    shared: &Shared,
    headers: &HeaderMap,
    body: &[u8],
) -> std::result::Result<Trigger, Rejected> {
    let data: Delivery = serde_json::from_slice(body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let merged = data.action == "closed" && data.pull_request.merged;
    if !merged && !matches!(data.action.as_str(), "opened" | "reopened" | "synchronize") {
        return Err(Rejected::Ignored(Some(skips::EVENT)));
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
    let skip = if shared.is_self(&sender) {
        Some(skips::BOT)
    } else if push.is_some() && !settings.on_sync {
        Some(skips::SYNC)
    } else if let Some(reason) = settings.policy.sender(&sender) {
        Some(reason)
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
    Ok(Trigger {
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
        origin: None,
    })
}
