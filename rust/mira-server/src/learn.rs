//! Learn from a merged pull request: which findings stood, and what people
//! wrote in their own reviews.
use crate::{
    Result, Shared,
    command::{MARKER, addressed, complete, room},
    delivery::{metadata, severity},
    github::Target,
    store::{Event, Merge},
};
use mira_core::{
    review::learn::{Suggestion, request, suggestions},
    scheduler::PullRequest,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::sync::watch;

pub(crate) async fn run(
    shared: Arc<Shared>,
    pr: PullRequest,
    installation: Option<u64>,
    merge: Merge,
    closing: watch::Receiver<()>,
) {
    if let Err(reason) = execute(&shared, &pr, installation, &merge, closing).await {
        eprintln!(
            "Mira learning failed for {}#{}: {reason}",
            pr.repo, pr.number
        );
    }
}

async fn execute(
    shared: &Shared,
    pr: &PullRequest,
    installation: Option<u64>,
    merge: &Merge,
    closing: watch::Receiver<()>,
) -> Result<()> {
    let store = shared.store.as_ref().ok_or("missing database")?;
    let token = shared.github.token(installation).await?;
    let target = Target {
        github: &shared.github,
        pr,
        token: &token,
        sha: "",
    };
    // A merge is only learned from once, so do not record half of it.
    let findings: Vec<Event> = target
        .all_threads()
        .await?
        .iter()
        .filter_map(|thread| {
            let (category, severity, title) = metadata(thread);
            (!category.is_empty()).then(|| Event {
                path: thread.path.clone(),
                line: thread.line,
                category,
                severity,
                title,
                signal: "accepted",
                actor: merge.by.clone(),
            })
        })
        .collect();
    let mut human = vec![];
    for comment in target.review_comments().await? {
        let body = comment.body.trim();
        let user = comment.user.unwrap_or_default();
        // Mira's own comments, other bots and commands say nothing about how
        // this team reviews. With a personal token Mira is a normal user.
        if body.is_empty()
            || user.kind == "Bot"
            || shared.is_self(&user.login)
            || body.contains(MARKER)
            || severity(body).is_some()
            || addressed(body, &shared.names(body).await).is_some()
        {
            continue;
        }
        human.push(Event {
            path: comment.path,
            line: comment.line.or(comment.original_line).unwrap_or_default(),
            category: "human_review",
            severity: "",
            title: body.chars().take(2000).collect(),
            signal: "human_review",
            actor: user.login,
        });
    }
    let reviewed = !human.is_empty();
    if !store.merged(pr, merge, findings, human).await? || !reviewed {
        return Ok(());
    }
    let settings = shared.settings(&pr.repo).await;
    let (comments, decided) = store
        .human_reviews(pr, settings.config.llm.include_author_metadata)
        .await?;
    let Some((messages, count)) = request(&comments, &decided, room(&settings)) else {
        return Ok(());
    };
    let reply = complete(shared, &settings, messages, Some(0.0), true, closing).await?;
    let rules = suggestions(&reply)
        .ok_or("invalid model answer")?
        .into_iter()
        .map(|(text, evidence)| Suggestion {
            // Keyed by its text, so a decision never carries over to another rule.
            pattern: format!(
                "__llm_pattern_{}__",
                &hex::encode(Sha256::digest(&text))[..16]
            ),
            text,
            source: "human_pattern",
            category: "human_review".into(),
            samples: evidence.max(count),
        })
        .collect();
    store.suggest(pr, rules).await
}
