//! What people did on GitHub, for the dashboard's contributor and review
//! statistics. Every row has a key, so a repeated delivery changes nothing.
use crate::{
    Result, Shared,
    github::{ReviewComment, Target, valid_name},
    store::{Contribution, Store},
};
use mira_core::scheduler::{Platform, PullRequest};
use serde_json::{Value, json};
use std::{sync::Arc, time::SystemTime};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// Seconds since 1970. None if absent or invalid.
pub(crate) fn moment(value: &Value) -> Option<f64> {
    let time = OffsetDateTime::parse(value.as_str()?, &Rfc3339).ok()?;
    #[allow(clippy::cast_precision_loss)]
    Some(time.unix_timestamp() as f64)
}

pub(crate) fn now() -> f64 {
    let elapsed = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    elapsed.unwrap_or_default().as_secs_f64()
}

fn is_bot(user: &Value) -> bool {
    text(user, "type") == "Bot" || text(user, "login").ends_with("[bot]")
}

/// Whether a comment says more than "looks good". The same rule as Python's
/// `review_signals.py`, whose other phrases are too short to count anyway.
fn substantive(comment: &str) -> bool {
    let words = comment
        .to_lowercase()
        .replace(|c: char| !matches!(c, 'a'..='z' | '0'..='9' | ' '), " ");
    let words = words.split_whitespace().collect::<Vec<_>>().join(" ");
    words.len() >= 15 && !matches!(&*words, "looks good to me" | "looks good thanks")
}

/// Store a delivery in the background, so that GitHub does not wait for it.
/// `reviewed` tells whether it also starts an automatic review. Returns
/// whether statistics are kept at all.
pub(crate) fn record(shared: &Arc<Shared>, event: &str, body: &[u8], reviewed: bool) -> bool {
    let Ok(data) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let repo = &data["repository"];
    let (owner, name) = (text(&repo["owner"], "login"), text(repo, "name"));
    // A read-only trial must not change the database.
    if !shared.publish
        || shared.store.is_none()
        || !valid_name(owner)
        || !valid_name(name)
        || shared.is_self(text(&data["sender"], "login"))
    {
        return false;
    }
    let repo = format!("{owner}/{name}");
    let relevant = match event {
        "pull_request" => true,
        "pull_request_review" => data["action"] == "submitted",
        "push" => {
            let branch = data["repository"]["default_branch"]
                .as_str()
                .unwrap_or("main");
            text(&data, "ref").strip_prefix("refs/heads/") == Some(branch)
        }
        _ => false,
    };
    if relevant {
        let (shared, event) = (shared.clone(), event.to_owned());
        tokio::spawn(async move {
            let stored = match &*event {
                "push" => push(&shared, &repo, &data).await,
                "pull_request" => pull_request(&shared, &repo, &data, reviewed).await,
                _ => review(&shared, &repo, &data).await,
            };
            if let Err(reason) = stored {
                eprintln!("Mira statistics not saved for {repo}: {reason}");
            }
        });
    }
    relevant
}

fn pull(repo: &str, data: &Value) -> Result<PullRequest> {
    let number = data["pull_request"]["number"].as_u64();
    Ok(PullRequest {
        platform: Platform::Github,
        repo: repo.to_owned(),
        number: number
            .and_then(|n| n.try_into().ok())
            .ok_or("missing pull request number")?,
    })
}

async fn pull_request(shared: &Shared, repo: &str, data: &Value, reviewed: bool) -> Result<()> {
    let store = shared.store.as_ref().ok_or("missing database")?;
    let pr = pull(repo, data)?;
    let details = &data["pull_request"];
    let now = now();
    store.lifecycle(&pr, details, moment, now).await?;
    let reviewer = text(&data["requested_reviewer"], "login");
    match text(data, "action") {
        // A team has no login of its own.
        "review_requested" if !reviewer.is_empty() => {
            store.requested(&pr, reviewer, now, false).await?
        }
        "review_request_removed" if !reviewer.is_empty() => {
            store.unrequested(&pr, reviewer).await?;
        }
        _ => {}
    }
    let merged = data["action"] == "closed" && details["merged"] == true;
    if merged || reviewed {
        authored(store, &pr, details, merged).await?;
    }
    Ok(())
}

/// Count a pull request for its author, when opened or merged.
pub(crate) async fn authored(
    store: &Store,
    pr: &PullRequest,
    details: &Value,
    merged: bool,
) -> Result<()> {
    let (kind, prefix, at) = if merged {
        ("pr_merged", "prm", &details["merged_at"])
    } else {
        ("pr_opened", "pr", &details["created_at"])
    };
    store
        .contribution(
            &pr.repo,
            &details["user"],
            &Contribution {
                kind,
                key: format!("{prefix}:{}", pr.number),
                at: moment(at).unwrap_or_else(now),
                number: pr.number.get(),
                title: text(details, "title"),
                size: ["additions", "deletions", "changed_files"]
                    .map(|key| details[key].as_u64().unwrap_or_default()),
                merged,
                bot: is_bot(&details["user"]),
            },
        )
        .await
}

/// Whether a person reviewed someone else's work. Answering on one's own pull
/// request is not a review.
pub(crate) fn by_reviewer(review: &Value, details: &Value) -> bool {
    let reviewer = text(&review["user"], "login");
    !reviewer.is_empty() && !is_bot(&review["user"]) && reviewer != text(&details["user"], "login")
}

/// An approval whose text says nothing. Its comments on the diff still may.
pub(crate) fn brief_approval(review: &Value) -> bool {
    text(review, "state").eq_ignore_ascii_case("approved") && !substantive(text(review, "body"))
}

/// Whether the review came with a real comment on the diff.
pub(crate) fn commented(review: &Value, comments: &[ReviewComment]) -> bool {
    let id = review["id"].as_u64();
    comments
        .iter()
        .any(|c| c.pull_request_review_id == id && substantive(&c.body))
}

async fn review(shared: &Shared, repo: &str, data: &Value) -> Result<()> {
    let store = shared.store.as_ref().ok_or("missing database")?;
    let (review, details) = (&data["review"], &data["pull_request"]);
    if !by_reviewer(review, details) {
        return Ok(());
    }
    let pr = pull(repo, data)?;
    let bare = brief_approval(review) && uncommented(shared, &pr, data).await;
    store.lifecycle(&pr, details, moment, now()).await?;
    reviewed(store, &pr, details, review, bare).await
}

/// Store a review, and count it for the reviewer.
pub(crate) async fn reviewed(
    store: &Store,
    pr: &PullRequest,
    details: &Value,
    review: &Value,
    bare: bool,
) -> Result<()> {
    let user = &review["user"];
    let at = moment(&review["submitted_at"]).unwrap_or_else(now);
    let state = text(review, "state").to_lowercase();
    store
        .reviewed(pr, text(user, "login"), at, &state, bare)
        .await?;
    store
        .contribution(
            &pr.repo,
            user,
            &Contribution {
                kind: "review",
                key: format!("review:{}", review["id"]),
                at,
                number: pr.number.get(),
                title: text(details, "title"),
                size: [0; 3],
                merged: false,
                bot: false,
            },
        )
        .await
}

/// Whether the review came without a real comment on the diff. If GitHub
/// cannot tell, do not call it a rubber stamp.
async fn uncommented(shared: &Shared, pr: &PullRequest, data: &Value) -> bool {
    let look = async {
        let token = shared
            .github
            .token(data["installation"]["id"].as_u64())
            .await?;
        let target = Target {
            github: &shared.github,
            pr,
            token: &token,
            sha: "",
        };
        target.review_comments().await
    };
    look.await
        .is_ok_and(|comments| !commented(&data["review"], &comments))
}

/// Commits that reach the default branch, as in GitHub's own graph.
async fn push(shared: &Shared, repo: &str, data: &Value) -> Result<()> {
    let store = shared.store.as_ref().ok_or("missing database")?;
    let settings = shared.settings(repo).await;
    if settings
        .policy
        .sender(text(&data["sender"], "login"))
        .is_some()
    {
        return Ok(());
    }
    for commit in data["commits"].as_array().into_iter().flatten() {
        let author = json!({"login":commit["author"]["username"]});
        let (sha, message, at) = (&commit["id"], &commit["message"], &commit["timestamp"]);
        committed(store, repo, &author, sha, message, at).await?;
    }
    Ok(())
}

/// Count a commit. Without a GitHub account there is nobody to count it for.
pub(crate) async fn committed(
    store: &Store,
    repo: &str,
    author: &Value,
    sha: &Value,
    message: &Value,
    at: &Value,
) -> Result<()> {
    let Some(sha) = sha.as_str().filter(|sha| !sha.is_empty()) else {
        return Ok(());
    };
    let message = message.as_str().unwrap_or_default().split('\n').next();
    let title: String = message.unwrap_or_default().chars().take(200).collect();
    store
        .contribution(
            repo,
            author,
            &Contribution {
                kind: "commit",
                key: format!("commit:{sha}"),
                at: moment(at).unwrap_or_else(now),
                number: 0,
                title: &title,
                size: [0; 3],
                merged: false,
                bot: is_bot(author),
            },
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::substantive;

    #[test]
    fn short_praise_is_not_a_review() {
        for text in [
            "",
            "LGTM!! 🚀",
            "Looks good\nto me.",
            "looks good, thanks",
            "+1",
        ] {
            assert!(!substantive(text), "{text}");
        }
        assert!(substantive("Checked the overflow case."));
    }
}
