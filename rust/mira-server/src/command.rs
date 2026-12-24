//! Commands from pull request comments. Authorization fails closed.
use crate::{
    Result, Shared,
    dispatch::Command,
    github::{Target, valid_name},
};
use mira_core::scheduler::PullRequest;
use regex::{Captures, Regex};
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use std::sync::{Arc, LazyLock};
use tokio::sync::mpsc;

pub(crate) const PAUSE_LABEL: &str = "mira-paused";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Verb {
    Review,
    ReviewRest,
    Help,
    Pause,
    Resume,
}

// Capture whole handles, so `@mira-bot` never reads as `@mira` plus text.
static MENTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@([A-Za-z0-9_-]+)(?:\[bot\])?\s*").unwrap());
static WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"@([A-Za-z0-9_-]+)(?:\[bot\])?\s+(\w+)").unwrap());
static IGNORE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)@([a-z0-9_-]+)(?:\[bot\])?[ \t]+ignore\b").unwrap());

fn is_bot(names: &[&str], c: &Captures) -> bool {
    names.iter().any(|n| n.eq_ignore_ascii_case(&c[1]))
}

/// Whether a pull request description opts out of automatic reviews.
pub(crate) fn ignores(text: &str, names: &[&str]) -> bool {
    IGNORE.captures_iter(text).any(|c| is_bot(names, &c))
}

pub(crate) fn parse(text: &str, names: &[&str]) -> Option<Verb> {
    if !MENTION.captures_iter(text).any(|c| is_bot(names, &c)) {
        return None;
    }
    // Pause and resume may appear mid-sentence. Other commands stand alone.
    if let Some(c) = WORD.captures_iter(text).find(|c| is_bot(names, c)) {
        match c[2].to_lowercase().as_str() {
            "pause" => return Some(Verb::Pause),
            "resume" => return Some(Verb::Resume),
            _ => {}
        }
    }
    let rest = MENTION.replace_all(text, |c: &Captures| {
        if is_bot(names, c) {
            String::new()
        } else {
            c[0].to_owned()
        }
    });
    match rest.trim().to_lowercase().as_str() {
        "review" | "review this" | "review this pr" => Some(Verb::Review),
        "review-rest" | "review rest" | "rest" | "continue" => Some(Verb::ReviewRest),
        "help" | "?" | "commands" => Some(Verb::Help),
        _ => None,
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct Actor {
    pub login: String,
    #[serde(default)]
    pub id: u64,
    #[serde(default, rename = "type")]
    pub kind: String,
}

/// The deployment's `commands` section. Repository files cannot set it.
#[derive(Deserialize)]
#[serde(default)]
pub(crate) struct Access {
    allowed_users: Vec<String>,
    blocked_users: Vec<String>,
    allow_repo_write_access: bool,
    review: Override,
    review_rest: Override,
    help: Override,
    pause: Override,
    resume: Override,
}

/// `allowed_users` replaces the shared list. `blocked_users` adds to it.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Override {
    allowed_users: Option<Vec<String>>,
    blocked_users: Option<Vec<String>>,
}

impl Default for Access {
    fn default() -> Self {
        Self {
            allowed_users: vec![],
            blocked_users: vec![],
            allow_repo_write_access: true,
            review: Override::default(),
            review_rest: Override::default(),
            help: Override::default(),
            pause: Override::default(),
            resume: Override::default(),
        }
    }
}

impl Access {
    /// The configured answer, or None if repository write access decides.
    fn listed(&self, verb: Verb, actor: &Actor) -> Option<bool> {
        let rule = match verb {
            Verb::Review => &self.review,
            Verb::ReviewRest => &self.review_rest,
            Verb::Help => &self.help,
            Verb::Pause => &self.pause,
            Verb::Resume => &self.resume,
        };
        let id = actor.id.to_string();
        let matches = |list: &[String]| {
            list.iter().any(|name| {
                let name = name.trim();
                name.eq_ignore_ascii_case(&actor.login) || (actor.id != 0 && name == id)
            })
        };
        if matches(&self.blocked_users) || rule.blocked_users.as_deref().is_some_and(matches) {
            Some(false)
        } else if matches(rule.allowed_users.as_ref().unwrap_or(&self.allowed_users)) {
            Some(true)
        } else if !self.allow_repo_write_access {
            Some(false)
        } else {
            None
        }
    }
}

fn help(bot: &str, history: bool) -> String {
    let rest = if history {
        format!(
            "| `@{bot} review-rest` | Review files that were skipped or failed. Aliases: `rest`, `continue`. |\n"
        )
    } else {
        String::new()
    };
    format!(
        "### Mira commands\n\n\
        Mention `@{bot}` in a PR comment followed by one of these verbs:\n\n\
        | Command | What it does |\n\
        |---|---|\n\
        | `@{bot} review` | Review the current commit. Works on paused PRs and retries failed reviews. |\n\
        {rest}\
        | `@{bot} pause` | Pause automatic reviews on this PR. Adds a `{PAUSE_LABEL}` label. |\n\
        | `@{bot} resume` | Resume automatic reviews from the next push. |\n\
        | `@{bot} help` | Show this message. Aliases: `?`, `commands`. |\n\n\
        To skip a PR entirely, include `@{bot} ignore` in the PR body."
    )
}

pub(crate) async fn run(
    shared: Arc<Shared>,
    tx: mpsc::Sender<Command>,
    pr: PullRequest,
    installation: Option<u64>,
    verb: Verb,
    actor: Actor,
) {
    if let Err(reason) = execute(&shared, tx, &pr, installation, verb, &actor).await {
        eprintln!(
            "Mira {verb:?} command failed for {}#{}: {reason}",
            pr.repo, pr.number
        );
    }
}

async fn execute(
    shared: &Shared,
    tx: mpsc::Sender<Command>,
    pr: &PullRequest,
    installation: Option<u64>,
    verb: Verb,
    actor: &Actor,
) -> Result<()> {
    if !valid_name(&actor.login) {
        return Err("invalid user");
    }
    let github = &shared.github;
    let listed = shared.access.listed(verb, actor);
    if listed == Some(false) {
        return Err("user not allowed");
    }
    let token = github.token(installation).await?;
    if listed.is_none() && !github.can_write(&pr.repo, &actor.login, &token).await? {
        return Err("user not allowed");
    }
    let target = Target {
        github,
        pr,
        token: &token,
        sha: "",
    };
    let label = format!("labels/{PAUSE_LABEL}");
    let bot = &shared.bot;
    let reply = match verb {
        Verb::Review => {
            return tx
                .send(Command::Review(pr.clone(), installation, false))
                .await
                .map_err(|_| "server is stopping");
        }
        Verb::ReviewRest => {
            let store = shared
                .store
                .as_ref()
                .ok_or("review-rest needs DATABASE_URL")?;
            let progress = store.progress(pr).await?;
            if progress.as_ref().is_some_and(|p| !p.remaining.is_empty()) {
                return tx
                    .send(Command::Review(pr.clone(), installation, true))
                    .await
                    .map_err(|_| "server is stopping");
            }
            if !shared.publish {
                return Err("no files left to review");
            }
            let login = &actor.login;
            if progress.is_some() {
                format!(
                    "> @{login}: nothing left to review — every file in this PR has already been covered. 🎉"
                )
            } else {
                format!(
                    "> @{login}: no earlier review of this PR is on record. Comment `@{bot} review` to start one."
                )
            }
        }
        Verb::Help => help(bot, shared.store.is_some()),
        Verb::Pause => {
            target
                .issue(Method::POST, "labels", &json!({"labels":[PAUSE_LABEL]}))
                .await?;
            format!(
                "Automatic reviews paused. You can still request a manual review by commenting `@{bot} review`."
            )
        }
        Verb::Resume => {
            target.issue(Method::DELETE, &label, &json!({})).await?;
            "Automatic reviews resumed.".into()
        }
    };
    target
        .issue(Method::POST, "comments", &json!({"body":reply}))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_need_a_whole_handle() {
        let names = ["mira", "mira-bot"];
        for (text, want) in [
            ("@mira review", Some(Verb::Review)),
            ("@Mira-Bot  Review this PR\n", Some(Verb::Review)),
            ("@mira-bot[bot] review", Some(Verb::Review)),
            ("review @mira", Some(Verb::Review)),
            ("@mira ?", Some(Verb::Help)),
            ("@mira review-rest", Some(Verb::ReviewRest)),
            ("@mira-bot continue", Some(Verb::ReviewRest)),
            ("hey @mira pause for now", Some(Verb::Pause)),
            ("cc @dev, @mira resume", Some(Verb::Resume)),
            ("@mirabelle review", None),
            ("@mira-other pause", None),
            ("review", None),
            ("@mira why is this unsafe?", None),
            ("@mira", None),
        ] {
            assert_eq!(parse(text, &names), want, "{text}");
        }
        assert!(ignores("Draft. @MIRA ignore", &names));
        assert!(!ignores("@mira\nignore whitespace", &names));
        assert!(!ignores("@mirabelle ignore", &names));
    }

    #[test]
    fn deny_lists_win_and_overrides_replace_the_allowlist() {
        let access: Access = yaml_serde::from_str(
            "{allowed_users: [Ann, '42'], blocked_users: [eve], pause: {allowed_users: [eve, bob]}, help: {blocked_users: [ann]}}",
        )
        .unwrap();
        let user = |login: &str, id| Actor {
            login: login.into(),
            id,
            kind: "User".into(),
        };
        assert_eq!(access.listed(Verb::Review, &user("ann", 1)), Some(true));
        assert_eq!(access.listed(Verb::Review, &user("x", 42)), Some(true));
        assert_eq!(access.listed(Verb::Help, &user("ann", 1)), Some(false));
        assert_eq!(access.listed(Verb::Pause, &user("ann", 1)), None);
        assert_eq!(access.listed(Verb::Pause, &user("Eve", 1)), Some(false));
        let closed: Access = yaml_serde::from_str("allow_repo_write_access: false").unwrap();
        assert_eq!(closed.listed(Verb::Review, &user("ann", 1)), Some(false));
    }
}
