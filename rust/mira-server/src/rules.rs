//! The rules admins write, what Mira learned, and the review settings of one
//! repository. Everyone can read them, and admins change them.
use crate::{
    Result,
    dashboard::{App, Body, Failure, Reply, done, missing, store},
    indexing::{self, Extent},
    pages::{not_found, policy, read, registered},
    store::{Store, User, now, text},
    webhook::patterns,
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, patch, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{query, query_scalar};

/// A global rule. Its times are timestamps, unlike other tables.
macro_rules! global {
    () => {
        "jsonb_build_object('id', id, 'title', title, 'content', content, 'enabled', enabled, \
         'created_at', coalesce(extract(epoch FROM created_at), 0)::float8, \
         'updated_at', coalesce(extract(epoch FROM updated_at), 0)::float8)"
    };
}

/// A learned rule, without the names it is stored under.
macro_rules! learned {
    () => {
        "jsonb_build_object('id', id, 'rule_text', rule_text, 'source_signal', source_signal, \
         'category', category, 'path_pattern', path_pattern, 'sample_count', sample_count, \
         'active', active<>0, 'status', status, 'created_by', created_by, \
         'updated_at', updated_at)"
    };
}

type Checked<T> = std::result::Result<T, Failure>;

pub(crate) fn admin(user: &User) -> Checked<()> {
    if user.admin {
        return Ok(());
    }
    let message = "Admin access required".into();
    Err(Failure(StatusCode::FORBIDDEN, "detail", message))
}

fn number(id: &str) -> Checked<i32> {
    id.parse()
        .or_else(|_| not_found("There is nothing with this ID".into()))
}

/// The owner that rows of this repository are stored under.
async fn owner_key(store: &Store, owner: &str, repo: &str) -> Checked<String> {
    match registered(store, owner, repo).await? {
        Some((key, ..)) => Ok(key),
        None => not_found(format!("Repo {owner}/{repo} not found")),
    }
}

#[derive(Deserialize)]
pub(crate) struct Rule {
    title: String,
    content: String,
}

/// A repository's rules and its review context are the same rows.
fn shown(mut row: Value, kind: &str) -> Reply {
    if kind == "rules" {
        row["enabled"] = json!(true);
    }
    Ok(Json(row).into_response())
}

pub(crate) async fn create(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(path): Path<String>,
    Query(extent): Query<Extent>,
    body: Checked<Body<Rule>>,
) -> Reply {
    if let Some((owner, repo)) = indexing::split(&path) {
        admin(&user)?;
        return indexing::index(&app, owner, repo, extent.full).await;
    }
    let parts: Vec<_> = path.rsplitn(3, '/').collect();
    let [kind @ ("context" | "rules"), repo, owner] = parts[..] else {
        return Err(missing().await);
    };
    admin(&user)?;
    let Body(rule) = body?;
    let store = store(&app)?;
    let key = owner_key(store, owner, repo).await?;
    let query = query_scalar(
        "INSERT INTO review_context (owner, repo, title, content, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $5) RETURNING jsonb_build_object('id', id, 'title', title, \
         'content', content, 'created_at', created_at, 'updated_at', updated_at)",
    )
    .bind(key)
    .bind(repo)
    .bind(text(&rule.title))
    .bind(text(&rule.content))
    .bind(now()?);
    shown(read(query.fetch_one(&store.pool)).await?, kind)
}

fn parse<T: for<'a> Deserialize<'a>>(body: Value) -> Checked<T> {
    serde_json::from_value(body).map_err(|_| {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        Failure(status, "detail", "Invalid request body".into())
    })
}

pub(crate) async fn update(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(path): Path<String>,
    body: Checked<Body<Value>>,
) -> Reply {
    if let Some((path, "branch-policy")) = path.rsplit_once('/')
        && let Some((owner, repo)) = path.rsplit_once('/')
    {
        admin(&user)?;
        return set_policy(store(&app)?, owner, repo, &body?.0).await;
    }
    let parts: Vec<_> = path.rsplitn(4, '/').collect();
    let [id, kind @ ("context" | "rules"), repo, owner] = parts[..] else {
        return Err(missing().await);
    };
    admin(&user)?;
    let id = number(id)?;
    let rule: Rule = parse(body?.0)?;
    let store = store(&app)?;
    let key = owner_key(store, owner, repo).await?;
    let query = query_scalar(
        "UPDATE review_context SET title=$4, content=$5, updated_at=$6 \
         WHERE owner=$1 AND repo=$2 AND id=$3 RETURNING jsonb_build_object('id', id, \
         'title', title, 'content', content, 'created_at', created_at, 'updated_at', updated_at)",
    )
    .bind(key)
    .bind(repo)
    .bind(id)
    .bind(text(&rule.title))
    .bind(text(&rule.content))
    .bind(now()?);
    match read(query.fetch_optional(&store.pool)).await? {
        Some(row) => shown(row, kind),
        None if kind == "rules" => not_found("Rule not found".into()),
        None => not_found("Context not found".into()),
    }
}

pub(crate) async fn remove(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(path): Path<String>,
) -> Reply {
    if let Some((owner, repo)) = indexing::split(&path) {
        admin(&user)?;
        return indexing::cancel(&app, owner, repo);
    }
    let parts: Vec<_> = path.rsplitn(4, '/').collect();
    let [id, "context" | "rules", repo, owner] = parts[..] else {
        return Err(missing().await);
    };
    admin(&user)?;
    let store = store(&app)?;
    let key = owner_key(store, owner, repo).await?;
    let query = query("DELETE FROM review_context WHERE owner=$1 AND repo=$2 AND id=$3")
        .bind(key)
        .bind(repo)
        .bind(number(id)?);
    read(query.execute(&store.pool)).await?;
    done()
}

async fn set_policy(store: &Store, owner: &str, repo: &str, body: &Value) -> Reply {
    let refuse = |status, reason: &str| Err(Failure(status, "detail", reason.into()));
    let bad = StatusCode::BAD_REQUEST;
    let mut policy = match (policy(body), body["mode"].as_str()) {
        (Some(policy), _) => policy,
        (None, Some("override")) if body["branches"].is_null() => {
            return refuse(bad, "An override needs at least one branch pattern");
        }
        (None, Some("override")) => {
            return refuse(bad, "Branch patterns must be a list of non-empty strings");
        }
        _ => return refuse(StatusCode::UNPROCESSABLE_ENTITY, "Invalid request body"),
    };
    let branches: Vec<String> = parse(policy["branches"].take())?;
    if policy["mode"] == "override" && branches.is_empty() {
        return refuse(bad, "An override needs at least one branch pattern");
    }
    // Python takes any text. Reviews here would ignore the whole policy.
    if let Err(reason) = patterns(&branches) {
        return refuse(bad, reason);
    }
    policy["branches"] = json!(branches);
    let query = query(
        "UPDATE repos SET base_branch_policy=$3 WHERE owner=$1 AND repo=$2 AND platform=\
         (SELECT platform FROM repos WHERE owner=$1 AND repo=$2 ORDER BY \
         array_position(ARRAY['github','gitlab','forgejo','bitbucket'], platform) LIMIT 1)",
    )
    .bind(owner)
    .bind(repo)
    .bind(text(&policy.to_string()));
    if read(query.execute(&store.pool)).await?.rows_affected() == 0 {
        return not_found("Repository not registered with this Mira instance".into());
    }
    Ok(Json(policy).into_response())
}

async fn global_rules(State(app): State<App>) -> Reply {
    let query = query_scalar::<_, Value>(concat!(
        "SELECT ",
        global!(),
        " FROM global_rules ORDER BY updated_at DESC, id DESC"
    ));
    Ok(Json(read(query.fetch_all(&store(&app)?.pool)).await?).into_response())
}

async fn create_global(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Body(rule): Body<Rule>,
) -> Reply {
    admin(&user)?;
    let query = query_scalar::<_, Value>(concat!(
        "INSERT INTO global_rules (title, content, enabled) VALUES ($1, $2, TRUE) RETURNING ",
        global!()
    ))
    .bind(text(&rule.title))
    .bind(text(&rule.content));
    Ok(Json(read(query.fetch_one(&store(&app)?.pool)).await?).into_response())
}

fn found(row: Option<Value>) -> Reply {
    match row {
        Some(row) => Ok(Json(row).into_response()),
        None => not_found("Rule not found".into()),
    }
}

async fn update_global(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i32>,
    Body(rule): Body<Rule>,
) -> Reply {
    admin(&user)?;
    let query = query_scalar(concat!(
        "UPDATE global_rules SET title=$2, content=$3, updated_at=now() WHERE id=$1 RETURNING ",
        global!()
    ))
    .bind(id)
    .bind(text(&rule.title))
    .bind(text(&rule.content));
    found(read(query.fetch_optional(&store(&app)?.pool)).await?)
}

async fn toggle_global(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i32>,
) -> Reply {
    admin(&user)?;
    let query = query_scalar(concat!(
        "UPDATE global_rules SET enabled=NOT enabled, updated_at=now() WHERE id=$1 RETURNING ",
        global!()
    ));
    found(read(query.bind(id).fetch_optional(&store(&app)?.pool)).await?)
}

async fn delete_global(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i32>,
) -> Reply {
    admin(&user)?;
    let query = query("DELETE FROM global_rules WHERE id=$1").bind(id);
    read(query.execute(&store(&app)?.pool)).await?;
    done()
}

#[derive(Deserialize)]
struct Filter {
    limit: Option<i64>,
    #[serde(default)]
    status: String,
}

async fn learnings(State(app): State<App>, Query(filter): Query<Filter>) -> Reply {
    let query = query_scalar::<_, Value>(concat!(
        "SELECT ",
        learned!(),
        " || jsonb_build_object('owner', \
         regexp_replace(owner, '^_(gitlab|forgejo|bitbucket)/', ''), 'repo', repo) \
         FROM learned_rules WHERE $1='' OR status=$1 ORDER BY updated_at DESC, id DESC LIMIT $2"
    ))
    .bind(filter.status)
    .bind(filter.limit.unwrap_or(500).clamp(1, 2000));
    Ok(Json(read(query.fetch_all(&store(&app)?.pool)).await?).into_response())
}

/// The learning at `owner/repo/id`, with its repository.
struct Learning<'a> {
    store: &'a Store,
    key: String,
    repo: &'a str,
    id: i32,
}

impl<'a> Learning<'a> {
    async fn at(app: &'a App, path: &'a str) -> Checked<(&'a str, Self)> {
        let parts: Vec<_> = path.rsplitn(3, '/').collect();
        let [id, repo, owner] = parts[..] else {
            return not_found("Learning not found".into());
        };
        let (id, store) = (number(id)?, store(app)?);
        let key = owner_key(store, owner, repo).await?;
        let learning = Self {
            store,
            key,
            repo,
            id,
        };
        Ok((owner, learning))
    }

    async fn load(&self) -> Checked<Value> {
        let query = query_scalar::<_, Value>(concat!(
            "SELECT ",
            learned!(),
            " FROM learned_rules WHERE owner=$1 AND repo=$2 AND id=$3"
        ));
        let query = query.bind(&self.key).bind(self.repo).bind(self.id);
        match read(query.fetch_optional(&self.store.pool)).await? {
            Some(row) => Ok(row),
            None => not_found("Learning not found".into()),
        }
    }

    /// Like Python, this succeeds if the learning is gone.
    async fn set(&self, status: Option<&str>, active: Option<bool>) -> Result<()> {
        let query = query(
            "UPDATE learned_rules SET status=coalesce($4, status), active=coalesce($5, active), \
             updated_at=$6 WHERE owner=$1 AND repo=$2 AND id=$3",
        )
        .bind(&self.key)
        .bind(self.repo)
        .bind(self.id)
        .bind(status)
        .bind(active.map(i32::from))
        .bind(now()?);
        read(query.execute(&self.store.pool)).await.map(|_| ())
    }
}

async fn learning(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(path): Path<String>,
) -> Reply {
    let (owner, learning) = Learning::at(&app, &path).await?;
    let mut row = learning.load().await?;
    if row["status"] != "approved" && !user.admin && row["created_by"] != user.name {
        let message = "Not allowed to view this learning".into();
        return Err(Failure(StatusCode::FORBIDDEN, "detail", message));
    }
    row["owner"] = json!(owner);
    row["repo"] = json!(learning.repo);
    Ok(Json(row).into_response())
}

fn other() -> String {
    "other".into()
}

#[derive(Deserialize)]
struct Learned {
    rule_text: String,
    #[serde(default = "other")]
    category: String,
    #[serde(default)]
    path_pattern: String,
}

#[derive(Deserialize)]
struct Active {
    active: bool,
}

/// Approve or reject `owner/repo/id`.
async fn decide(app: &App, user: &User, path: &str, status: &str) -> Reply {
    admin(user)?;
    let (_, learning) = Learning::at(app, path).await?;
    learning.set(Some(status), None).await?;
    done()
}

/// Write a learning for `owner/repo`, or decide on an existing one. The pages
/// send a body only for the former.
async fn post_learning(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(path): Path<String>,
    body: Checked<Body<Learned>>,
) -> Reply {
    match path.rsplit_once('/') {
        Some((path, "approve")) if path.matches('/').count() > 1 => {
            return decide(&app, &user, path, "approved").await;
        }
        Some((path, "reject")) if path.matches('/').count() > 1 => {
            return decide(&app, &user, path, "rejected").await;
        }
        _ => {}
    }
    let Body(body) = body?;
    let Some((owner, repo)) = path.rsplit_once('/') else {
        return not_found(format!("Repo {path} not found"));
    };
    let store = store(&app)?;
    let key = owner_key(store, owner, repo).await?;
    // Others may suggest a learning. It has no effect until an admin approves it.
    let status = if user.admin { "approved" } else { "pending" };
    let query = query_scalar::<_, Value>(concat!(
        "INSERT INTO learned_rules (owner, repo, rule_text, source_signal, category, \
         path_pattern, sample_count, active, status, created_by, created_at, updated_at) \
         VALUES ($1, $2, $3, 'manual', $4, $5, 0, 1, $6, $7, $8, $8) RETURNING ",
        learned!()
    ))
    .bind(key)
    .bind(repo)
    .bind(text(&body.rule_text))
    .bind(text(&body.category))
    .bind(text(&body.path_pattern))
    .bind(status)
    .bind(&user.name)
    .bind(now()?);
    Ok(Json(read(query.fetch_one(&store.pool)).await?).into_response())
}

async fn switch_learning(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(path): Path<String>,
    Body(body): Body<Active>,
) -> Reply {
    let Some(path) = path.strip_suffix("/active") else {
        return Err(missing().await);
    };
    admin(&user)?;
    let (_, learning) = Learning::at(&app, path).await?;
    learning.set(None, Some(body.active)).await?;
    done()
}

async fn edit_learning(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(path): Path<String>,
    Body(body): Body<Learned>,
) -> Reply {
    let (_, learning) = Learning::at(&app, &path).await?;
    // One statement, so nobody can edit their rule just after it was approved.
    let query = query(
        "UPDATE learned_rules SET rule_text=$4, category=$5, path_pattern=$6, updated_at=$7 \
         WHERE owner=$1 AND repo=$2 AND id=$3 AND ($8 OR (created_by=$9 AND status='pending'))",
    )
    .bind(&learning.key)
    .bind(learning.repo)
    .bind(learning.id)
    .bind(text(&body.rule_text))
    .bind(text(&body.category))
    .bind(text(&body.path_pattern))
    .bind(now()?)
    .bind(user.admin)
    .bind(&user.name);
    if read(query.execute(&learning.store.pool))
        .await?
        .rows_affected()
        == 0
    {
        learning.load().await?;
        let message = "Not allowed to edit this learning".into();
        return Err(Failure(StatusCode::FORBIDDEN, "detail", message));
    }
    done()
}

async fn delete_learning(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(path): Path<String>,
) -> Reply {
    admin(&user)?;
    let (_, learning) = Learning::at(&app, &path).await?;
    let query = query("DELETE FROM learned_rules WHERE owner=$1 AND repo=$2 AND id=$3")
        .bind(&learning.key)
        .bind(learning.repo)
        .bind(learning.id);
    read(query.execute(&learning.store.pool)).await?;
    done()
}

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/rules/global", get(global_rules).post(create_global))
        .route(
            "/api/rules/global/{id}",
            put(update_global).delete(delete_global),
        )
        .route("/api/rules/global/{id}/toggle", patch(toggle_global))
        .route("/api/learned-rules", get(learnings))
        // GitLab owners can contain slashes, so the handlers split the path.
        .route(
            "/api/learned-rules/{*path}",
            get(learning)
                .post(post_learning)
                .patch(switch_learning)
                .put(edit_learning)
                .delete(delete_learning),
        )
}
