//! The dashboard's read-only pages: repositories, reviews, activity and
//! statistics. They only show repositories in the registry, like Python.
use crate::{
    Result,
    dashboard::{App, Failure, Reply, missing, store},
    links, rules,
    store::{Store, User, failed, now},
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
};
use mira_core::review::is_lockfile;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{query_as, query_scalar};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};
use tokio::sync::Semaphore;

/// Leaves half of the database connections to webhooks and reviews.
static READING: Semaphore = Semaphore::const_new(2);

const DAY: f64 = 86400.0;

/// What of a review is shown. `outcome_json` also holds private diagnostics.
const REVIEW: [&str; 14] = [
    "id",
    "pr_number",
    "pr_title",
    "pr_url",
    "comments_posted",
    "blockers",
    "warnings",
    "suggestions",
    "files_reviewed",
    "lines_changed",
    "tokens_used",
    "duration_ms",
    "categories",
    "created_at",
];

/// The owner that rows of a repository are stored under. Only GitHub's is as is.
macro_rules! stored_owner {
    () => {
        "CASE platform WHEN 'github' THEN owner ELSE '_' || platform || '/' || owner END"
    };
}
pub(crate) use stored_owner;

/// Every review `e` of a registered repository `r`.
macro_rules! reviews {
    () => {
        concat!(
            "FROM (SELECT owner, repo, ",
            stored_owner!(),
            " AS stored FROM repos) r JOIN review_events e ON e.owner=r.stored AND e.repo=r.repo "
        )
    };
}

/// Totals per period, whose format is $1.
const TOTALS: &str = concat!(
    "WITH e AS (SELECT to_char(to_timestamp(created_at) AT TIME ZONE 'UTC', $1) AS date, e.* ",
    reviews!(),
    "WHERE $2::float8 IS NULL OR created_at >= $2), \
     c AS (SELECT date, btrim(name) AS name, count(*) AS n \
      FROM e, unnest(string_to_array(categories, ',')) name WHERE btrim(name) <> '' GROUP BY 1, 2) \
     SELECT jsonb_build_object('date', date, 'reviews', count(*), 'comments', sum(comments_posted), \
     'blockers', sum(blockers), 'warnings', sum(warnings), 'suggestions', sum(suggestions), \
     'lines_changed', sum(lines_changed), 'tokens_used', sum(tokens_used), \
     'files_reviewed', sum(files_reviewed), 'duration_ms', sum(duration_ms::bigint), 'categories', \
     coalesce((SELECT jsonb_object_agg(name, n) FROM c WHERE c.date = e.date), '{}')) \
     FROM e GROUP BY date ORDER BY date COLLATE \"C\""
);

pub(crate) async fn read<T>(query: impl Future<Output = sqlx::Result<T>>) -> Result<T> {
    let query = async {
        let _permit = READING.acquire().await;
        query.await
    };
    tokio::time::timeout(Duration::from_secs(20), query)
        .await
        .map_err(|_| "database timed out")?
        .map_err(failed)
}

/// Rounds to this many decimals the way Python does.
pub(crate) fn rounded(n: f64, decimals: usize) -> f64 {
    format!("{n:.decimals$}").parse().unwrap_or_default()
}

pub(crate) fn not_found<T>(what: String) -> std::result::Result<T, Failure> {
    Err(Failure(StatusCode::NOT_FOUND, "detail", what))
}

/// What was delivered, or null if the stored text does not prove it.
fn outcome(stored: &str) -> Option<Value> {
    let data: Value = serde_json::from_str(stored).ok()?;
    let count = |key| data.get(key)?.as_u64();
    let (retained, delivered) = (count("retained")?, count("delivered")?);
    let (failed, unknown) = (count("failed")?, count("unknown")?);
    let drafted = data.get("drafted")?;
    let status = data["status"].as_str()?;
    let expected = match (delivered, unknown) {
        (d, _) if d == retained => "complete",
        (1.., _) => "partial",
        (0, 1..) => "unknown",
        (0, 0) => "failed",
    };
    let consistent = if status == "not_attempted" {
        delivered == 0 && failed == 0 && unknown == 0
    } else {
        delivered.checked_add(failed)?.checked_add(unknown)? == retained && status == expected
    };
    let valid = data["version"].as_u64() == Some(1)
        && consistent
        && (drafted.is_null() || drafted.as_u64()? >= retained)
        && matches!(
            data["coverage"].as_str()?,
            "complete" | "incomplete" | "failed" | "skipped"
        );
    let error = data["delivery_error"].as_bool()?;
    valid.then(|| {
        json!({"drafted":drafted,"retained":retained,"delivered":delivered,"failed":failed,
            "unknown":unknown,"status":status,"coverage":data["coverage"],"delivery_error":error})
    })
}

fn review(row: &Value) -> Map<String, Value> {
    let mut shown: Map<_, _> = REVIEW
        .iter()
        .map(|&key| (key.into(), row[key].clone()))
        .collect();
    let outcome = outcome(row["outcome_json"].as_str().unwrap_or_default());
    shown.insert("outcome".into(), outcome.into());
    shown
}

/// Null if the stored text is damaged.
fn parsed(stored: &str) -> Value {
    serde_json::from_str(stored).unwrap_or_default()
}

/// A branch policy, or nothing if it is unset or damaged.
pub(crate) fn policy(data: &Value) -> Option<Value> {
    let mode = data["mode"].as_str()?;
    let branches = match mode {
        "override" => data["branches"]
            .as_array()?
            .iter()
            .map(|b| b.as_str().map(str::trim).filter(|b| !b.is_empty()))
            .collect::<Option<Vec<_>>>()?,
        "inherit" | "disable" => vec![],
        _ => return None,
    };
    Some(json!({"mode":mode,"branches":branches}))
}

async fn repos(State(app): State<App>) -> Reply {
    let query = query_scalar::<_, Value>(
        "SELECT jsonb_build_object('owner', owner, 'repo', repo, 'platform', platform, \
         'status', status, 'index_mode', index_mode, 'file_count', files_indexed, \
         'file_count_estimate', file_count_estimate, 'installation_id', installation_id, \
         'error', error, 'last_indexed', \
         to_char(last_indexed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"')) \
         FROM repos ORDER BY owner, repo",
    );
    Ok(Json(read(query.fetch_all(&store(&app)?.pool)).await?).into_response())
}

/// The storage owner, branch policy and last indexing of a repository.
pub(crate) type Registered = (String, String, Option<String>);

pub(crate) async fn registered(
    store: &Store,
    owner: &str,
    repo: &str,
) -> Result<Option<Registered>> {
    // The same name can exist on several platforms.
    let query = query_as(concat!(
        "SELECT ",
        stored_owner!(),
        ", base_branch_policy, \
         to_char(last_indexed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"+00:00\"') \
         FROM repos WHERE owner=$1 AND repo=$2 ORDER BY \
         array_position(ARRAY['github','gitlab','forgejo','bitbucket'], platform) LIMIT 1"
    ));
    read(query.bind(owner).bind(repo).fetch_optional(&store.pool)).await
}

#[derive(Deserialize)]
struct Page {
    limit: Option<i64>,
    pr_number: Option<i32>,
    failures_only: Option<bool>,
    changed_paths: Option<String>,
}

/// Owner, repository and view. GitLab owners can contain slashes, so this
/// cannot be a route.
fn split(path: &str) -> Option<(&str, &str, &str)> {
    let (rest, last) = path.rsplit_once('/')?;
    let view = matches!(
        last,
        "reviews"
            | "packages"
            | "vulnerabilities"
            | "context"
            | "rules"
            | "branch-policy"
            | "review-logs"
            | "blast-radius"
            // Not ported yet.
            | "blast-radius.svg"
            | "dependencies"
            | "external-refs"
            | "files"
            | "learned-rules"
    );
    match rest.rsplit_once('/') {
        Some((owner, repo)) if view => Some((owner, repo, last)),
        _ => Some((rest, last, "")),
    }
}

/// Why parts of a review failed. Anything else that is stored stays private.
#[derive(Deserialize, Serialize)]
struct Diagnostics {
    review_model: String,
    fallback_model: Option<String>,
    api_style: String,
    total_chunks: i64,
    failure_count: i64,
    failures: Vec<FailedChunk>,
}

#[derive(Deserialize, Serialize)]
struct FailedChunk {
    stage: Stage,
    chunk: i64,
    paths: Vec<String>,
    reason: String,
    hops: Option<i64>,
    diagnostics: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Review,
    Security,
    Dependency,
}

/// Reviews for diagnosis, from the last 200 or from one pull request.
async fn review_logs(
    store: &Store,
    key: &str,
    repo: &str,
    page: &Page,
) -> std::result::Result<Vec<Value>, Failure> {
    let limit = page.limit.unwrap_or(10);
    if !(1..=50).contains(&limit) || page.pr_number.is_some_and(|n| n < 1) {
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        return Err(Failure(status, "detail", "Invalid limit or number".into()));
    }
    let query = query_as::<_, (Value, String)>(
        "SELECT jsonb_build_object('review_id', id, 'pr_number', pr_number, \
         'created_at', created_at, 'duration_ms', duration_ms, 'tokens_used', tokens_used), \
         outcome_json FROM review_events WHERE owner=$1 AND repo=$2 \
         AND ($3::int IS NULL OR pr_number=$3) ORDER BY created_at DESC, id \
         LIMIT CASE WHEN $3::int IS NULL THEN 200 END",
    )
    .bind(key)
    .bind(repo)
    .bind(page.pr_number);
    let mut logs = vec![];
    for (mut log, stored) in read(query.fetch_all(&store.pool)).await? {
        let outcome = outcome(&stored);
        let diagnostics = serde_json::from_value(parsed(&stored)["diagnostics"].clone());
        let diagnostics: Option<Diagnostics> = diagnostics.ok();
        let failed = diagnostics.as_ref().is_some_and(|d| d.failure_count != 0)
            || outcome.as_ref().is_some_and(|o| {
                matches!(o["coverage"].as_str(), Some("incomplete" | "failed"))
                    || o["delivery_error"] == true
                    || o["failed"] != 0
                    || o["unknown"] != 0
            });
        if failed || page.failures_only == Some(false) {
            log["outcome"] = outcome.into();
            log["diagnostics"] = json!(diagnostics);
            logs.push(log);
        }
    }
    logs.truncate(usize::try_from(limit).unwrap_or_default());
    Ok(logs)
}

async fn repo(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(path): Path<String>,
    Query(page): Query<Page>,
) -> Reply {
    let Some((owner, repo, view)) = split(&path) else {
        return not_found(format!("Repo {path} not found"));
    };
    if view == "review-logs" {
        rules::admin(&user)?;
    }
    let store = store(&app)?;
    let found = registered(store, owner, repo).await?;
    if view == "branch-policy" {
        let policy = found.and_then(|(_, stored, _)| policy(&parsed(&stored)));
        let policy = policy.unwrap_or_else(|| json!({"mode":"inherit","branches":[]}));
        return Ok(Json(policy).into_response());
    }
    let Some((key, branches, indexed)) = found else {
        return not_found(format!("Repo {owner}/{repo} not found"));
    };
    let rows = match view {
        "" => {
            let (files, refs) = files(store, &key, repo).await?;
            let count = |key: &str| -> usize {
                let sizes = files.iter().filter_map(|f| f[key].as_array());
                sizes.map(Vec::len).sum()
            };
            let lines: u64 = files.iter().filter_map(|f| f["loc"].as_u64()).sum();
            let body = json!({"owner":owner,"repo":repo,"file_count":files.len(),
                "symbols_count":count("symbols"),"imports_count":count("imports"),
                "external_refs_count":refs,"lines_count":lines,"last_indexed":indexed,
                "base_branch_policy":policy(&parsed(&branches)),"files":files});
            return Ok(Json(body).into_response());
        }
        "reviews" => {
            let query = query_scalar::<_, Value>(
                "SELECT to_jsonb(e) FROM review_events e WHERE owner=$1 AND repo=$2 \
                 ORDER BY created_at DESC, id LIMIT $3",
            )
            .bind(&key)
            .bind(repo)
            .bind(page.limit.unwrap_or(50).clamp(0, 1000));
            let rows = read(query.fetch_all(&store.pool)).await?;
            rows.iter().map(|row| review(row).into()).collect()
        }
        "review-logs" => review_logs(store, &key, repo, &page).await?,
        "packages" => packages(store, &key, repo).await?,
        "vulnerabilities" => {
            let query = query_scalar(
                "SELECT jsonb_build_object('package_name', package_name, 'ecosystem', ecosystem, \
                 'package_version', package_version, 'cve_id', cve_id, 'summary', summary, \
                 'severity', severity, 'advisory_url', advisory_url, 'fixed_in', fixed_in, \
                 'last_seen_at', last_seen_at) FROM vulnerabilities WHERE owner=$1 AND repo=$2 \
                 ORDER BY coalesce(array_position(ARRAY['critical','high','moderate','low'], \
                 severity), 5), LOWER(package_name), id",
            );
            read(query.bind(&key).bind(repo).fetch_all(&store.pool)).await?
        }
        // No page asks about certain files.
        "blast-radius" if page.changed_paths.is_none() => {
            let found = links::blast_radius(store, &key, owner, repo).await?;
            return Ok(Json(found).into_response());
        }
        "context" | "rules" => {
            let query = query_scalar(
                "SELECT jsonb_build_object('id', id, 'title', title, 'content', content, \
                 'created_at', created_at, 'updated_at', updated_at) FROM review_context \
                 WHERE owner=$1 AND repo=$2 ORDER BY updated_at DESC",
            );
            let mut rows: Vec<Value> =
                read(query.bind(&key).bind(repo).fetch_all(&store.pool)).await?;
            if view == "rules" {
                rows.iter_mut().for_each(|row| row["enabled"] = json!(true));
            }
            rows
        }
        _ => return Err(missing().await),
    };
    Ok(Json(rows).into_response())
}

/// Indexed files and how many references they hold to other repositories.
async fn files(store: &Store, owner: &str, repo: &str) -> Result<(Vec<Value>, i64)> {
    let files = query_scalar(
        "SELECT jsonb_build_object('path', path, 'language', language, 'summary', summary, \
         'loc', loc, 'symbols', coalesce((SELECT jsonb_agg(jsonb_build_object('name', name, \
         'kind', kind, 'signature', signature)) FROM symbols s \
         WHERE s.owner=$1 AND s.repo=$2 AND s.file_path=f.path), '[]'), \
         'imports', coalesce((SELECT jsonb_agg(target_path) FROM imports i \
         WHERE i.owner=$1 AND i.repo=$2 AND i.source_path=f.path), '[]')) \
         FROM files f WHERE owner=$1 AND repo=$2 ORDER BY path COLLATE \"C\"",
    );
    let refs = query_scalar(
        "SELECT count(*) FROM external_refs x JOIN files f \
         ON f.owner=x.owner AND f.repo=x.repo AND f.path=x.file_path \
         WHERE x.owner=$1 AND x.repo=$2",
    );
    Ok((
        read(files.bind(owner).bind(repo).fetch_all(&store.pool)).await?,
        read(refs.bind(owner).bind(repo).fetch_one(&store.pool)).await?,
    ))
}

/// ID, name, kind, version, file and whether it is only for development.
type Row = (i32, String, String, String, String, bool);

/// One entry per package, with each version and the files that ask for it.
async fn packages(store: &Store, owner: &str, repo: &str) -> Result<Vec<Value>> {
    let query = query_as::<_, Row>(
        "SELECT id, name, kind, version, file_path, is_dev <> 0 FROM package_manifests \
         WHERE owner=$1 AND repo=$2 ORDER BY LOWER(name), id",
    );
    let rows = read(query.bind(owner).bind(repo).fetch_all(&store.pool)).await?;
    type Versions = BTreeMap<String, BTreeSet<(String, String, bool)>>;
    let mut found: BTreeMap<(String, String), (Row, Versions)> = BTreeMap::new();
    for row in rows {
        let (id, name, kind, version, path, dev) = &row;
        let (shown, versions) = found
            .entry((kind.clone(), name.to_lowercase()))
            .or_insert_with(|| (row.clone(), Versions::new()));
        versions
            .entry(version.clone())
            .or_default()
            .insert((path.clone(), name.clone(), *dev));
        // Lockfiles hold the resolved version. Of several in one npm lockfile,
        // the last one counts.
        if is_lockfile(path) && !is_lockfile(&shown.4)
            || kind == "npm" && *name == shown.1 && *path == shown.4 && *id > shown.0
        {
            *shown = row;
        }
    }
    let entries = found.into_values().map(|(shown, versions)| {
        let (_, name, kind, version, path, dev) = shown;
        let mut versions: Vec<_> = versions.into_iter().collect();
        versions.sort_by_key(|(v, _)| *v != version);
        let versions: Vec<_> = versions
            .into_iter()
            .map(|(version, sources)| {
                let sources: Vec<_> = sources
                    .into_iter()
                    .map(|(path, name, dev)| json!({"name":name,"file_path":path,"is_dev":dev}))
                    .collect();
                json!({"version":version,"sources":sources})
            })
            .collect();
        json!({"name":name,"kind":kind,"version":version,"file_path":path,"is_dev":dev,
            "versions":versions})
    });
    Ok(entries.collect())
}

#[derive(Deserialize)]
struct Search {
    limit: Option<usize>,
    #[serde(default)]
    repo: String,
    #[serde(default)]
    q: String,
}

async fn activity(State(app): State<App>, Query(search): Query<Search>) -> Reply {
    let pool = &store(&app)?.pool;
    let limit = search.limit.unwrap_or(200).min(1000);
    let words = search.q.to_lowercase();
    let words: Vec<_> = words.split_whitespace().collect();
    // shortcut: a search reads every title, because `lower` in SQL depends on
    // the database's locale. Add a search column if histories get huge.
    let query = query_as::<_, (i32, String)>(concat!(
        "SELECT e.id, concat(pr_title, ' #', pr_number, ' ', r.owner, '/', r.repo, ' ', categories) ",
        reviews!(),
        "WHERE $1 = '' OR concat(r.owner, '/', r.repo) = $1 \
         ORDER BY created_at DESC, e.id LIMIT $2"
    ))
    .bind(&search.repo)
    .bind(words.is_empty().then_some(limit as i64));
    let ids: Vec<i32> = read(query.fetch_all(pool))
        .await?
        .into_iter()
        .filter(|(_, text)| {
            let text = text.to_lowercase();
            words.iter().all(|word| text.contains(word))
        })
        .map(|(id, _)| id)
        .take(limit)
        .collect();
    let query = query_scalar::<_, Value>(concat!(
        "SELECT to_jsonb(e) || jsonb_build_object('owner', r.owner, 'repo', r.repo) ",
        reviews!(),
        "WHERE e.id = ANY($1) ORDER BY created_at DESC, e.id"
    ))
    .bind(ids);
    let events: Vec<_> = read(query.fetch_all(pool))
        .await?
        .iter()
        .map(|row| {
            let mut event = review(row);
            event.insert("owner".into(), row["owner"].clone());
            event.insert("repo".into(), row["repo"].clone());
            event.insert("author_username".into(), row["author"].clone());
            event.insert("author_avatar_url".into(), row["author_avatar_url"].clone());
            event
        })
        .collect();
    let query = query_scalar::<_, String>(
        "SELECT concat(owner, '/', repo) COLLATE \"C\" FROM repos ORDER BY 1",
    );
    let repos = read(query.fetch_all(pool)).await?;
    Ok(Json(json!({"events":events,"repos":repos})).into_response())
}

/// Every review of a pull request with its comments, and people's replies.
async fn pull_request(
    State(app): State<App>,
    Path((owner, repo, number)): Path<(String, String, i32)>,
) -> Reply {
    let store = store(&app)?;
    let Some((key, ..)) = registered(store, &owner, &repo).await? else {
        return not_found(format!("Repo {owner}/{repo} not found"));
    };
    let rows = async |sql: &'static str| -> Result<Vec<Value>> {
        let query = query_scalar(sql).bind(&key).bind(&repo).bind(number);
        read(query.fetch_all(&store.pool)).await
    };
    let events = rows(
        "SELECT to_jsonb(e) FROM review_events e WHERE owner=$1 AND repo=$2 AND pr_number=$3 \
         ORDER BY created_at DESC, id",
    )
    .await?;
    let Some(latest) = events.first() else {
        return not_found("No reviews for this PR".into());
    };
    let comments = rows(
        "SELECT jsonb_build_object('id', id, 'review_id', review_id, 'path', path, 'line', line, \
         'severity', severity, 'category', category, 'title', title, 'body', body, \
         'github_comment_id', github_comment_id, 'created_at', created_at) FROM review_comments \
         WHERE owner=$1 AND repo=$2 AND pr_number=$3 ORDER BY created_at, id",
    )
    .await?;
    let replies = rows(
        "SELECT jsonb_build_object('id', id, 'author', author, \
         'author_avatar_url', author_avatar_url, 'body', body, 'comment_path', comment_path, \
         'comment_line', comment_line, 'in_reply_to_id', in_reply_to_id, \
         'created_at', created_at) FROM pr_replies \
         WHERE owner=$1 AND repo=$2 AND pr_number=$3 ORDER BY created_at, id",
    )
    .await?;
    let mut by_review: HashMap<Option<i64>, Vec<Value>> = HashMap::new();
    for comment in comments {
        let review = comment["review_id"].as_i64();
        by_review.entry(review).or_default().push(comment);
    }
    let reviews: Vec<_> = events
        .iter()
        .map(|row| {
            let mut shown = review(row);
            let paths = row["reviewed_paths"].as_str().unwrap_or_default();
            let paths: Vec<String> = serde_json::from_str(paths).unwrap_or_default();
            shown.insert("reviewed_paths".into(), paths.into());
            let comments = by_review.remove(&row["id"].as_i64()).unwrap_or_default();
            shown.insert("comments".into(), comments.into());
            shown
        })
        .collect();
    let body = json!({"owner":owner,"repo":repo,"pr_number":number,"pr_title":latest["pr_title"],
        "pr_url":latest["pr_url"],"author_username":latest["author"],
        "author_avatar_url":latest["author_avatar_url"],"reviews":reviews,"replies":replies});
    Ok(Json(body).into_response())
}

async fn skipped(State(app): State<App>) -> Reply {
    let query = query_scalar::<_, Value>(
        "SELECT jsonb_build_object('created_at', created_at, 'platform', platform, \
         'repository', repository, 'pr_number', pr_number, 'event', event, \
         'filter_name', filter_name, 'reason', reason) \
         FROM webhook_skips ORDER BY created_at DESC, id DESC LIMIT 500",
    );
    Ok(Json(read(query.fetch_all(&store(&app)?.pool)).await?).into_response())
}

#[derive(Deserialize)]
pub(crate) struct Period {
    #[serde(default)]
    period: String,
}

impl Period {
    /// When the period began, or nothing for all time.
    pub fn since(&self) -> Result<Option<f64>> {
        let days = match &*self.period {
            "day" => 1.0,
            "week" => 7.0,
            "month" => 30.0,
            _ => return Ok(None),
        };
        Ok(Some(now()? - days * DAY))
    }
}

async fn totals(store: &Store, format: &str, since: Option<f64>) -> Result<Vec<Value>> {
    let query = query_scalar(TOTALS).bind(format).bind(since);
    read(query.fetch_all(&store.pool)).await
}

async fn stats(State(app): State<App>, Query(period): Query<Period>) -> Reply {
    let store = store(&app)?;
    // A fixed text as the format puts everything in one period.
    let all = totals(store, "\"all\"", period.since()?).await?.pop();
    let sum = |key: &str| all.as_ref().and_then(|t| t[key].as_u64()).unwrap_or(0);
    let reviews = sum("reviews");
    let average = sum("comments") as f64 / reviews.max(1) as f64;
    let categories = all.as_ref().map_or(json!({}), |t| t["categories"].clone());
    let query = query_as::<_, (i64, i64)>(concat!(
        "SELECT (SELECT count(*) FROM repos), (SELECT count(*) FROM files f JOIN (SELECT repo, ",
        stored_owner!(),
        " AS stored FROM repos) r ON f.owner=r.stored AND f.repo=r.repo)"
    ));
    let (repos, files) = read(query.fetch_one(&store.pool)).await?;
    let links = read(store.link_count()).await.ok();
    // No page shows the number of groups, which takes long to find.
    let body = json!({"total_repos":repos,"total_files":files,"total_edges":links,
    "total_groups":null,"review_stats":{"total_reviews":reviews,
    "total_comments":sum("comments"),"total_blockers":sum("blockers"),
    "total_warnings":sum("warnings"),"total_suggestions":sum("suggestions"),
    "total_files_reviewed":sum("files_reviewed"),"total_lines_changed":sum("lines_changed"),
    "total_tokens":sum("tokens_used"),"avg_duration_ms":sum("duration_ms") / reviews.max(1),
    "categories":categories,"avg_comments_per_pr":rounded(average, 1)}});
    Ok(Json(body).into_response())
}

async fn timeseries(State(app): State<App>, Query(period): Query<Period>) -> Reply {
    let format = match &*period.period {
        "month" => "YYYY-MM",
        "week" => "IYYY-\"W\"IW",
        _ => "YYYY-MM-DD",
    };
    Ok(Json(totals(store(&app)?, format, None).await?).into_response())
}

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/repos", get(repos))
        .route(
            "/api/repos/{*path}",
            get(repo)
                .post(rules::create)
                .put(rules::update)
                .delete(rules::remove)
                .fallback(missing),
        )
        .route("/api/activity", get(activity))
        .route("/api/activity/skipped-webhooks", get(skipped))
        .route("/api/activity/{owner}/{repo}/{number}", get(pull_request))
        .route("/api/stats", get(stats))
        .route("/api/stats/timeseries", get(timeseries))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_view_after_nested_owners() {
        assert_eq!(split("o"), None);
        assert_eq!(split("o/r"), Some(("o", "r", "")));
        assert_eq!(split("o/reviews"), Some(("o", "reviews", "")));
        assert_eq!(split("o/r/reviews"), Some(("o", "r", "reviews")));
        assert_eq!(split("a/b/r"), Some(("a/b", "r", "")));
        assert_eq!(split("a/b/r/files"), Some(("a/b", "r", "files")));
    }
}
