//! Lets admins index repositories from the dashboard and follow the progress.
use crate::{
    Result,
    admin::{MODELS, save},
    dashboard::{App, Body, Failure, Reply, missing, store},
    dispatch::Command,
    pages::{not_found, read, registered, rounded},
    push::Update,
    store::{PLATFORM, now},
};
use axum::{
    Json, Router,
    extract::State,
    response::IntoResponse,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use tokio::sync::Notify;

struct End {
    status: &'static str,
    at: f64,
    error: String,
}

/// An index run that an admin started.
pub(crate) struct Job {
    started: f64,
    /// Files stored so far.
    pub done: AtomicUsize,
    pub stop: Notify,
    end: Mutex<Option<End>>,
}

impl Job {
    pub fn finish(&self, status: &'static str, error: String) {
        let at = now().unwrap_or_default();
        *self.end.lock().unwrap() = Some(End { status, at, error });
    }
}

/// The last job of each repository since the server started.
#[derive(Default)]
pub(crate) struct Jobs(Mutex<BTreeMap<String, Arc<Job>>>);

impl Jobs {
    /// None if one is running already.
    fn start(&self, repo: &str) -> Result<Option<Arc<Job>>> {
        let mut jobs = self.0.lock().unwrap();
        if jobs
            .get(repo)
            .is_some_and(|job| job.end.lock().unwrap().is_none())
        {
            return Ok(None);
        }
        let job = Arc::new(Job {
            started: now()?,
            done: AtomicUsize::new(0),
            stop: Notify::new(),
            end: Mutex::new(None),
        });
        jobs.insert(repo.into(), job.clone());
        Ok(Some(job))
    }

    /// False if there is nothing to cancel.
    fn cancel(&self, repo: &str) -> bool {
        let jobs = self.0.lock().unwrap();
        let running = jobs
            .get(repo)
            .filter(|job| job.end.lock().unwrap().is_none());
        // Kept for a job that has not begun to listen.
        running.inspect(|job| job.stop.notify_one()).is_some()
    }

    fn list(&self) -> Vec<Value> {
        let jobs = self.0.lock().unwrap();
        let shown = jobs.iter().map(|(repo, job)| {
            let end = job.end.lock().unwrap();
            let (status, at, error) = match &*end {
                Some(end) => (end.status, end.at, &*end.error),
                None => ("indexing", 0.0, ""),
            };
            // Python does not count the total either.
            json!({"repo":repo,"status":status,"files_total":0,"files_done":job.done.load(Relaxed),
                "started_at":job.started,"finished_at":at,"error":error})
        });
        shown.collect()
    }
}

/// Whether a new job started, or None if this is not a registered GitHub
/// repository.
async fn start(app: &App, owner: &str, repo: &str, again: bool) -> Result<Option<bool>> {
    let name = format!("{owner}/{repo}");
    let Some(job) = app.jobs.start(&name)? else {
        return Ok(Some(false));
    };
    let queue = async {
        let Some(installation) = store(app)?.show_indexing(owner, repo).await? else {
            return Ok(None);
        };
        let update = Update {
            repo: name,
            branch: None,
            installation: u64::try_from(installation).ok().filter(|id| *id != 0),
            changed: BTreeSet::new(),
            all: true,
            again,
        };
        let command = Command::Update(Box::new(update), job.clone());
        let sent = app.tx.send(command).await;
        sent.map(|()| Some(true)).map_err(|_| "server is stopping")
    };
    let queued = queue.await;
    if !matches!(queued, Ok(Some(_))) {
        job.finish("failed", "Could not start".into());
    }
    queued
}

#[derive(Deserialize)]
pub(crate) struct Extent {
    #[serde(default)]
    pub full: bool,
}

/// The owner and repository in the path of an index request.
pub(crate) fn split(path: &str) -> Option<(&str, &str)> {
    path.strip_suffix("/index")?.rsplit_once('/')
}

pub(crate) async fn index(app: &App, owner: &str, repo: &str, full: bool) -> Reply {
    // A read-only trial leaves the index to Python.
    if !app.publish {
        return Err(missing().await);
    }
    if registered(store(app)?, owner, repo).await?.is_none() {
        return not_found(format!("Repo {owner}/{repo} not found"));
    }
    let body = match start(app, owner, repo, full).await? {
        None => return Err(missing().await), // It is on another platform.
        Some(false) => json!({"status":"already_indexing"}),
        Some(true) => json!({"status":"indexing","full":full}),
    };
    Ok(Json(body).into_response())
}

pub(crate) fn cancel(app: &App, owner: &str, repo: &str) -> Reply {
    let found = app.jobs.cancel(&format!("{owner}/{repo}"));
    let status = if found { "cancelling" } else { "not_indexing" };
    Ok(Json(json!({"status":status})).into_response())
}

async fn status(State(app): State<App>) -> Json<Value> {
    Json(app.jobs.list().into())
}

/// Python's formula: files in groups of five, then their folders.
fn estimate(files: i64, model: &str) -> Value {
    let known = MODELS.get(model);
    let price = |key: &str, other| known.and_then(|m| m[key].as_f64()).unwrap_or(other);
    let folders = if files == 0 { 0 } else { (files / 10).max(1) };
    let input = files * 800 + (files + 4) / 5 * 500 + folders * 1500;
    let output = files * 400 + folders * 300;
    let cost = input as f64 / 1e6 * price("input_cost_per_1m", 3.0)
        + output as f64 / 1e6 * price("output_cost_per_1m", 15.0);
    json!({"estimated_usd":rounded(cost, 2),"input_tokens":input,"output_tokens":output,
        "model":model,"file_count":files})
}

/// For the repositories the page offers to index. The page does not offer
/// anything if this fails.
async fn cost(State(app): State<App>) -> Reply {
    if !app.publish {
        return Err(missing().await);
    }
    let query = sqlx::query_scalar(
        "SELECT coalesce(sum(file_count_estimate), 0) FROM repos \
         WHERE status='pending' AND index_mode<>'none'",
    );
    let files = read(query.fetch_one(&store(&app)?.pool)).await?;
    let model = app.settings("").await.model.indexing();
    Ok(Json(estimate(files, model.name())).into_response())
}

fn github() -> String {
    PLATFORM.into()
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct Choice {
    owner: String,
    repo: String,
    #[serde(default = "github")]
    platform: String,
    #[serde(default = "yes")]
    enabled: bool,
}

#[derive(Deserialize)]
struct Setup {
    repos: Vec<Choice>,
    index_mode: String,
}

/// The answer to the prompt for new repositories.
async fn setup(State(app): State<App>, Body(body): Body<Setup>) -> Reply {
    if !app.publish {
        return Err(missing().await);
    }
    let store = store(&app)?;
    let mut started = 0;
    for choice in &body.repos {
        // Other platforms are not ported. Leave theirs pending, as Python does
        // without a token.
        if choice.enabled && choice.platform != PLATFORM {
            continue;
        }
        let mode = if choice.enabled {
            &body.index_mode
        } else {
            "none"
        };
        let query = sqlx::query(
            "UPDATE repos SET index_mode=$4 WHERE platform=$1 AND owner=$2 AND repo=$3",
        )
        .bind(&choice.platform)
        .bind(&choice.owner)
        .bind(&choice.repo)
        .bind(crate::store::text(mode));
        read(query.execute(&store.pool)).await?;
        if choice.enabled && start(&app, &choice.owner, &choice.repo, false).await? == Some(true) {
            started += 1;
        }
    }
    save(store, &[("setup_complete", "true".into())]).await?;
    let status = if started > 0 { "indexing" } else { "skipped" };
    Ok::<_, Failure>(Json(json!({"status":status,"repos":started})).into_response())
}

pub(crate) fn admin_routes() -> Router<App> {
    Router::new().route("/api/setup/complete", post(setup))
}

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/indexing/status", get(status))
        .route("/api/indexing/estimate", get(cost))
}
