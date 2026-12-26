//! Reads older pull requests, reviews and commits from GitHub, for the reviewers
//! page. Fills the same rows as webhooks, so reading something twice is harmless.
use crate::{
    Result, Shared,
    dashboard::{App, Reply, missing, store},
    fetch::json,
    github::{Github, ReviewComment},
    pages::read,
    stats::{authored, brief_approval, by_reviewer, commented, committed, moment, now, reviewed},
    store::{PLATFORM, Store},
};
use axum::{
    Json,
    extract::{Path, State},
    response::IntoResponse,
};
use mira_core::scheduler::{Platform, PullRequest};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::Notify,
    time::{Instant, sleep},
};

/// Requests left to reviews, which share GitHub's hourly limit.
const SPARE: u64 = 200;
/// GitHub's largest page.
const PAGE: usize = 100;

/// Repositories to read, with their installations.
// shortcut: a restart forgets them, so an admin has to refresh again. Store them
// when histories take longer than servers run.
#[derive(Default)]
pub(crate) struct Queue {
    waiting: Mutex<BTreeMap<String, Option<u64>>>,
    added: Notify,
}

impl Queue {
    pub fn add(&self, repo: String, installation: Option<u64>) {
        self.waiting.lock().unwrap().insert(repo, installation);
        self.added.notify_one();
    }
}

/// Read one repository at a time, until the server stops.
pub(crate) async fn watch(shared: Arc<Shared>) {
    let Some(store) = &shared.store else {
        return;
    };
    let queue = &shared.history;
    loop {
        let next = queue.waiting.lock().unwrap().pop_first();
        let Some((repo, installation)) = next else {
            queue.added.notified().await;
            continue;
        };
        if let Err(reason) = repository(&shared.github, store, &repo, installation).await {
            eprintln!("Mira history of {repo} incomplete: {reason}");
        }
    }
}

struct Reader<'a> {
    github: &'a Github,
    repo: &'a str,
    installation: Option<u64>,
    token: String,
    since: Instant,
}

impl Reader<'_> {
    async fn get<T: DeserializeOwned + Default>(
        &mut self,
        path: &[&str],
        query: &str,
    ) -> Result<T> {
        for _ in 0..3 {
            // Tokens last an hour, and a large repository takes longer.
            if self.since.elapsed() > Duration::from_secs(1800) {
                self.token = self.github.token(self.installation).await?;
                self.since = Instant::now();
            }
            let reply = self.github.read(self.repo, path, query, &self.token);
            let response = reply.await?;
            let status = response.status();
            if status == 409 {
                return Ok(T::default()); // An empty repository has no commits.
            }
            let header =
                |name| -> Option<u64> { response.headers().get(name)?.to_str().ok()?.parse().ok() };
            let left = header("x-ratelimit-remaining");
            let later = header("retry-after");
            let refused = status == 429 || status == 403 && (left == Some(0) || later.is_some());
            let wait = if let Some(seconds) = later {
                seconds
            } else if left.is_some_and(|left| left < SPARE) {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let now = now() as u64;
                header("x-ratelimit-reset").map_or(60, |at| at.saturating_sub(now) + 1)
            } else if refused {
                60
            } else {
                0
            };
            let found = if refused {
                None
            } else {
                Some(json(response).await?)
            };
            sleep(Duration::from_secs(wait.min(3600))).await;
            if let Some(found) = found {
                return Ok(found);
            }
        }
        Err("GitHub's rate limit is used up")
    }

    async fn page<T: DeserializeOwned>(
        &mut self,
        path: &[&str],
        query: &str,
        page: usize,
    ) -> Result<Vec<T>> {
        let query = format!("{query}per_page={PAGE}&page={page}");
        self.get(path, &query).await
    }

    async fn all<T: DeserializeOwned>(&mut self, path: &[&str]) -> Result<Vec<T>> {
        let mut found = vec![];
        for page in 1.. {
            let more = self.page(path, "", page).await?;
            let last = more.len() < PAGE;
            found.extend(more);
            if last {
                break;
            }
        }
        Ok(found)
    }
}

async fn repository(
    github: &Github,
    store: &Store,
    repo: &str,
    installation: Option<u64>,
) -> Result<()> {
    #[derive(Deserialize)]
    struct Listed {
        number: u64,
    }
    let mut reader = Reader {
        github,
        repo,
        installation,
        token: github.token(installation).await?,
        since: Instant::now(),
    };
    let mut result = Ok(());
    for page in 1.. {
        // Oldest first, so that a new one does not move the others.
        let order = "state=all&sort=created&direction=asc&";
        let listed: Vec<Listed> = reader.page(&["pulls"], order, page).await?;
        for pull in &listed {
            // One that cannot be read does not hold back the others.
            if let Err(reason) = pull_request(&mut reader, store, pull.number).await {
                result = Err(reason);
            }
        }
        if listed.len() < PAGE {
            break;
        }
    }
    for page in 1.. {
        let commits: Vec<Value> = reader.page(&["commits"], "", page).await?;
        for commit in &commits {
            let details = &commit["commit"];
            let at = &details["author"]["date"];
            committed(
                store,
                repo,
                &commit["author"],
                &commit["sha"],
                &details["message"],
                at,
            )
            .await?;
        }
        if commits.len() < PAGE {
            break;
        }
    }
    result
}

async fn pull_request(reader: &mut Reader<'_>, store: &Store, number: u64) -> Result<()> {
    let pr = PullRequest {
        platform: Platform::Github,
        repo: reader.repo.to_owned(),
        number: number.try_into().map_err(|_| "invalid pull request")?,
    };
    let number = number.to_string();
    // The list leaves out the size.
    let details: Value = reader.get(&["pulls", &number], "").await?;
    let now = now();
    store.lifecycle(&pr, &details, moment, now).await?;
    let opened = moment(&details["created_at"]).unwrap_or(now);
    let asked = details["requested_reviewers"].as_array();
    for reviewer in asked.into_iter().flatten() {
        if let Some(login) = reviewer["login"].as_str() {
            store.requested(&pr, login, opened, true).await?;
        }
    }
    authored(store, &pr, &details, false).await?;
    if details["merged"] == true {
        authored(store, &pr, &details, true).await?;
    }
    let mut reviews: Vec<Value> = reader.all(&["pulls", &number, "reviews"]).await?;
    // One without a date is a draft that only its author sees.
    reviews.retain(|r| by_reviewer(r, &details) && moment(&r["submitted_at"]).is_some());
    let comments = if reviews.iter().any(brief_approval) {
        let path = ["pulls", &number, "comments"];
        reader.all::<ReviewComment>(&path).await.ok()
    } else {
        None
    };
    for review in &reviews {
        // As for webhooks, without the comments it is no rubber stamp.
        let bare = brief_approval(review)
            && comments
                .as_ref()
                .is_some_and(|comments| !commented(review, comments));
        reviewed(store, &pr, &details, review, bare).await?;
    }
    Ok(())
}

/// Read every repository again. The path is shared with contributors' pages.
pub(crate) async fn refresh(State(app): State<App>, Path(login): Path<String>) -> Reply {
    if !app.publish || login != "refresh" {
        return Err(missing().await);
    }
    let query = sqlx::query_as::<_, (String, i32)>(
        "SELECT owner||'/'||repo, installation_id FROM repos WHERE platform=$1",
    );
    let repos = read(query.bind(PLATFORM).fetch_all(&store(&app)?.pool)).await?;
    for (repo, installation) in repos {
        let installation = u64::try_from(installation).ok().filter(|id| *id != 0);
        app.history.add(repo, installation);
    }
    Ok(Json(json!({"status":"refreshing"})).into_response())
}
