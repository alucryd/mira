//! Why a webhook did not lead to a review, for the dashboard's list. Python
//! writes the same rows and texts.
use crate::{
    Shared,
    github::valid_name,
    store::{Skip, now},
};
use serde_json::Value;
use std::sync::Arc;

/// The setting or check that decided, and an explanation.
pub(crate) type Reason = (&'static str, &'static str);

pub(crate) const BLOCKED: Reason = (
    "filter.blocked_authors",
    "The account matched the blocklist.",
);
pub(crate) const NOT_ALLOWED: Reason = (
    "filter.allowed_authors",
    "The account did not match the case-sensitive allowlist.",
);
pub(crate) const BASE_BRANCH: Reason = (
    "base_branch_policy",
    "The destination branch is outside the auto-review policy.",
);
pub(crate) const SYNC: Reason = (
    "review.review_on_synchronize",
    "Automatic reviews of new commits are disabled.",
);
pub(crate) const IGNORE: Reason = ("ignore", "The description contains an ignore command.");
pub(crate) const PAUSED: Reason = ("mira-paused", "Reviews are paused on this request.");
pub(crate) const DENIED: Reason = (
    "commands",
    "The command policy did not authorize this review request.",
);
pub(crate) const NO_REMAINING: Reason = ("review_rest", "There are no remaining files to review.");
pub(crate) const MERGED: Reason = ("state", "The request was merged while waiting for review.");
pub(crate) const BUSY: Reason = (
    "review_tracker",
    "A review is already queued or running for this request.",
);
pub(crate) const BOT: Reason = ("bot", "Bot activity is ignored to prevent loops.");
pub(crate) const NO_MENTION: Reason = ("mention", "The comment does not mention Mira.");
pub(crate) const NOT_PR: Reason = ("comment", "The comment is not on a pull or merge request.");
pub(crate) const DEFAULT_BRANCH: Reason = (
    "default_branch",
    "Only pushes to the default branch trigger indexing.",
);
pub(crate) const INDEX_STATUS: Reason = (
    "index_status",
    "Incremental indexing requires a ready or indexing repository.",
);
pub(crate) const NO_CHANGES: Reason = (
    "file_changes",
    "The push provided no file changes for incremental indexing.",
);
pub(crate) const EVENT: Reason = ("event", "This event or action does not trigger a review.");

/// Where a decision came from. Holds nothing else of the delivery.
pub(crate) struct Origin {
    shared: Arc<Shared>,
    skip: Skip,
}

/// None if decisions are not recorded.
pub(crate) type From = Option<Arc<Origin>>;

pub(crate) fn origin(shared: &Arc<Shared>, event: &str, delivery: &str, body: &[u8]) -> From {
    // A read-only trial must not change the database.
    if !shared.publish || shared.store.is_none() {
        return None;
    }
    let data: Value = serde_json::from_slice(body).ok()?;
    let repo = &data["repository"];
    let (owner, name) = (repo["owner"]["login"].as_str()?, repo["name"].as_str()?);
    if !valid_name(owner) || !valid_name(name) {
        return None;
    }
    let number = if event == "issue_comment" {
        let issue = &data["issue"];
        issue.get("pull_request").and(issue["number"].as_i64())
    } else {
        data["pull_request"]["number"].as_i64()
    };
    let known = |c: char| c.is_ascii_alphanumeric() || "_: -".contains(c);
    let valid = (1..=64).contains(&event.len()) && event.chars().all(known);
    Some(Arc::new(Origin {
        shared: shared.clone(),
        skip: Skip {
            repo: format!("{owner}/{name}"),
            number: number.and_then(|n| n.try_into().ok()).filter(|n| *n > 0),
            event: if valid { event } else { "unknown" }.to_owned(),
            delivery: delivery.to_owned(),
            installation: data["installation"]["id"].as_i64().filter(|id| *id > 0),
            received: now().ok()?,
        },
    }))
}

/// Store the decision in the background, so that nothing waits for it.
pub(crate) fn record(origin: &From, reason: Reason) {
    let Some(origin) = origin.clone() else {
        return;
    };
    tokio::spawn(async move {
        if let Some(store) = &origin.shared.store
            && let Err(error) = store.skipped(&origin.skip, reason).await
        {
            eprintln!("Mira skipped webhook not saved: {error}");
        }
    });
}
