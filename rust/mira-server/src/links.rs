//! Links between repositories: the Relationships page, the blast radius, and
//! what a review says about other repositories.
use crate::{
    Shared,
    dashboard::{App, Body, Failure, Reply, done, store},
    pages::{read, stored_owner},
    rules::admin,
    store::{PLATFORM, Store, User, failed, now, text},
};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get},
};
use mira_core::{
    links::{Edge, Reference, edges, groups},
    scheduler::PullRequest,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{query, query_as, query_scalar};
use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};

/// Indexed repositories, and the owner their rows are stored under.
macro_rules! ready {
    () => {
        concat!(
            "WITH ready AS (SELECT owner||'/'||repo AS name, repo, ",
            stored_owner!(),
            " AS stored FROM repos WHERE status='ready') "
        )
    };
}

/// No rows if no admin has edited a link yet, as the first edit creates the tables.
fn edited<T>(rows: sqlx::Result<Vec<T>>) -> sqlx::Result<Vec<T>> {
    match rows {
        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("42P01") => Ok(vec![]),
        rows => rows,
    }
}

impl Store {
    /// The indexed repositories and the links between them, or only the links to
    /// one repository.
    ///
    /// shortcut: resolves every reference again each time. Store the links if
    /// organizations with very many references make pages slow.
    async fn links(&self, to: Option<&str>) -> sqlx::Result<(BTreeSet<String>, Vec<Edge>)> {
        let pool = &self.pool;
        let repos: Vec<String> = query_scalar(concat!(ready!(), "SELECT DISTINCT name FROM ready"))
            .fetch_all(pool)
            .await?;
        let repos = repos.into_iter().collect();
        // Whatever links to a repository contains its short name.
        let name = to.and_then(|to| to.rsplit('/').next());
        let refs: Vec<(String, String, String, String, String)> = query_as(concat!(
            ready!(),
            "SELECT name, file_path, kind, target, description FROM external_refs x \
             JOIN ready ON x.owner=stored AND x.repo=ready.repo \
             WHERE $1::text IS NULL OR strpos(target, $1) > 0"
        ))
        .bind(name)
        .fetch_all(pool)
        .await?;
        let refs = refs
            .into_iter()
            .map(|(repo, path, kind, target, description)| {
                let reference = Reference {
                    path,
                    kind,
                    target,
                    description,
                };
                (repo, reference)
            });
        let custom = query_as("SELECT source_repo, target_repo FROM custom_edges");
        let custom = edited(custom.fetch_all(pool).await)?;
        let denied = query_as(
            "SELECT source_repo, target_repo FROM relationship_overrides WHERE status='denied'",
        );
        let denied = edited(denied.fetch_all(pool).await)?;
        let denied = denied.into_iter().collect();
        let mut edges = edges(&repos, refs.collect(), custom, &denied);
        edges.retain(|edge| to.is_none_or(|to| edge.target == to));
        Ok((repos, edges))
    }

    pub async fn link_count(&self) -> sqlx::Result<usize> {
        Ok(self.links(None).await?.1.len())
    }

    /// Repositories known to be public on every platform that has them.
    async fn public(&self) -> sqlx::Result<BTreeSet<String>> {
        let names: Vec<String> = query_scalar(
            "SELECT owner||'/'||repo FROM repos GROUP BY 1 HAVING bool_and(private IS FALSE)",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(names.into_iter().collect())
    }

    /// The words in each repository's summaries and symbol names.
    async fn words(&self) -> sqlx::Result<Vec<(String, Vec<String>)>> {
        query_as(concat!(
            ready!(),
            ", described AS (SELECT name, f.* FROM files f \
             JOIN ready ON f.owner=stored AND f.repo=ready.repo WHERE summary<>''), \
             texts AS (SELECT name, lower(summary COLLATE \"C\") AS content FROM described \
             UNION ALL SELECT d.name, \
             lower(regexp_replace(s.name COLLATE \"C\", '([A-Z])', ' \\1', 'g')) \
             FROM described d JOIN symbols s \
             ON s.owner=d.owner AND s.repo=d.repo AND s.file_path=d.path) \
             SELECT name, array_agg(DISTINCT word[1]) \
             FROM texts, regexp_matches(content, '[a-z]{4,}', 'g') AS word GROUP BY name"
        ))
        .fetch_all(&self.pool)
        .await
    }

    /// Python keeps these in a SQLite file, which Rust does not read. The lock is
    /// there because simultaneous attempts fail.
    async fn create_link_tables(&self) -> sqlx::Result<()> {
        let mut tx = self.pool.begin().await?;
        for statement in [
            "SELECT pg_advisory_xact_lock(hashtext('mira.links'), 371)",
            "CREATE TABLE IF NOT EXISTS relationship_overrides (source_repo TEXT NOT NULL, \
             target_repo TEXT NOT NULL, status TEXT NOT NULL, \
             created_at DOUBLE PRECISION NOT NULL, PRIMARY KEY (source_repo, target_repo))",
            "CREATE TABLE IF NOT EXISTS custom_edges (id SERIAL PRIMARY KEY, \
             source_repo TEXT NOT NULL, target_repo TEXT NOT NULL, reason TEXT NOT NULL, \
             created_at DOUBLE PRECISION NOT NULL)",
        ] {
            query(statement).execute(&mut *tx).await?;
        }
        tx.commit().await
    }
}

/// Links from repositories that a review of this one may name. Everyone can read
/// the review of a public repository, so it only names public ones.
pub(crate) async fn dependents(
    shared: &Shared,
    pr: &PullRequest,
    private: Option<bool>,
) -> Vec<Edge> {
    let Some(store) = &shared.store else {
        return vec![];
    };
    let load = async {
        // As in Python, reviews keep this current for the repositories they are about.
        if let (Some(private), true) = (private, shared.publish) {
            query("UPDATE repos SET private=$3 WHERE platform=$1 AND owner||'/'||repo=$2")
                .bind(PLATFORM)
                .bind(&pr.repo)
                .bind(private)
                .execute(&store.pool)
                .await?;
        }
        let (_, mut edges) = store.links(Some(&pr.repo)).await?;
        if private != Some(true) && !edges.is_empty() {
            let public = store.public().await?;
            edges.retain(|edge| public.contains(&edge.source));
        }
        Ok(edges)
    };
    let loaded = tokio::time::timeout(Duration::from_secs(20), load).await;
    let loaded = loaded.map_or(Err("database timed out"), |found| found.map_err(failed));
    loaded.unwrap_or_else(|reason| {
        eprintln!(
            "Mira dependent repositories not loaded for {}#{}: {reason}",
            pr.repo, pr.number
        );
        vec![]
    })
}

/// The most used files and the repositories that depend on this one.
pub(crate) async fn blast_radius(
    store: &Store,
    key: &str,
    owner: &str,
    repo: &str,
) -> crate::Result<Value> {
    let files = query_as::<_, (String, String, Vec<String>, i64)>(
        "SELECT f.path, f.summary, array_agg(DISTINCT s.name), \
         count(DISTINCT (r.source_path, r.source_symbol)) FROM files f \
         JOIN symbols s ON s.owner=f.owner AND s.repo=f.repo AND s.file_path=f.path \
         JOIN symbol_refs r ON r.owner=f.owner AND r.repo=f.repo \
         AND r.target_path=f.path AND r.target_symbol=s.name AND r.source_path<>f.path \
         WHERE f.owner=$1 AND f.repo=$2 GROUP BY f.path, f.summary \
         ORDER BY 4 DESC, f.path COLLATE \"C\"",
    );
    let files = read(files.bind(key).bind(repo).fetch_all(&store.pool)).await?;
    let internal = files
        .into_iter()
        .map(|(path, summary, mut symbols, users)| {
            // Not in SQL, where the order depends on the database's locale.
            symbols.sort();
            let users = format!("{users} dependent{}", if users == 1 { "" } else { "s" });
            json!({"path":path,"summary":format!("{summary} — {users}"),
            "affected_symbols":symbols,"depth":1})
        });
    let internal: Vec<_> = internal.collect();
    let (_, edges) = read(store.links(Some(&format!("{owner}/{repo}")))).await?;
    let others = edges
        .iter()
        .map(|edge| json!({"repo":edge.source,"files":edge.refs,"edge_kind":kind(edge)}));
    Ok(json!({"internal":internal,"cross_repo":others.collect::<Vec<_>>()}))
}

fn kind(edge: &Edge) -> &'static str {
    if edge.custom {
        "custom"
    } else {
        "external_ref"
    }
}

async fn relationships(State(app): State<App>) -> Reply {
    let store = store(&app)?;
    let (repos, edges) = read(store.links(None)).await?;
    let words = read(store.words()).await?;
    let words: HashMap<_, _> = words
        .into_iter()
        .map(|(repo, words)| (repo, words.into_iter().collect()))
        .collect();
    let compare = move || {
        let groups = groups(&repos, &edges, words);
        (edges, groups)
    };
    let (edges, groups) = tokio::task::spawn_blocking(compare)
        .await
        .map_err(|_| "groups not compared")?;
    let edges = edges.iter().map(|edge| {
        json!({"source_repo":edge.source,"target_repo":edge.target,"kind":kind(edge),
            "ref_count":edge.refs.len()})
    });
    let edges: Vec<_> = edges.collect();
    Ok(Json(json!({"edges":edges,"groups":groups})).into_response())
}

#[derive(Deserialize)]
struct Link {
    source_repo: String,
    target_repo: String,
}

#[derive(Deserialize)]
struct Override {
    source_repo: String,
    target_repo: String,
    status: String,
}

#[derive(Deserialize)]
struct Custom {
    source_repo: String,
    target_repo: String,
    reason: String,
}

async fn overrides(State(app): State<App>) -> Reply {
    let store = store(&app)?;
    let rows = query_scalar::<_, Value>(
        "SELECT to_jsonb(o) FROM relationship_overrides o ORDER BY created_at",
    );
    let rows = read(async { edited(rows.fetch_all(&store.pool).await) }).await?;
    Ok(Json(rows).into_response())
}

async fn set_override(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Body(link): Body<Override>,
) -> Reply {
    admin(&user)?;
    if !matches!(&*link.status, "confirmed" | "denied") {
        let message = "Status must be 'confirmed' or 'denied'".into();
        return Err(Failure(StatusCode::BAD_REQUEST, "detail", message));
    }
    let store = store(&app)?;
    read(store.create_link_tables()).await?;
    let row = query_scalar::<_, Value>(
        "INSERT INTO relationship_overrides AS o VALUES ($1, $2, $3, $4) \
         ON CONFLICT (source_repo, target_repo) DO UPDATE SET status=EXCLUDED.status, \
         created_at=EXCLUDED.created_at RETURNING to_jsonb(o)",
    )
    .bind(text(&link.source_repo))
    .bind(text(&link.target_repo))
    .bind(link.status)
    .bind(now()?);
    Ok(Json(read(row.fetch_one(&store.pool)).await?).into_response())
}

async fn remove_override(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Query(link): Query<Link>,
) -> Reply {
    admin(&user)?;
    let store = store(&app)?;
    read(store.create_link_tables()).await?;
    let row = query("DELETE FROM relationship_overrides WHERE source_repo=$1 AND target_repo=$2")
        .bind(text(&link.source_repo))
        .bind(text(&link.target_repo));
    read(row.execute(&store.pool)).await?;
    done()
}

async fn customs(State(app): State<App>) -> Reply {
    let store = store(&app)?;
    let rows = query_scalar::<_, Value>("SELECT to_jsonb(c) FROM custom_edges c ORDER BY id");
    let rows = read(async { edited(rows.fetch_all(&store.pool).await) }).await?;
    Ok(Json(rows).into_response())
}

async fn add_custom(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Body(link): Body<Custom>,
) -> Reply {
    admin(&user)?;
    let store = store(&app)?;
    read(store.create_link_tables()).await?;
    let row = query_scalar::<_, Value>(
        "INSERT INTO custom_edges AS c (source_repo, target_repo, reason, created_at) \
         VALUES ($1, $2, $3, $4) RETURNING to_jsonb(c)",
    )
    .bind(text(&link.source_repo))
    .bind(text(&link.target_repo))
    .bind(text(&link.reason))
    .bind(now()?);
    Ok(Json(read(row.fetch_one(&store.pool)).await?).into_response())
}

async fn remove_custom(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Path(id): Path<i32>,
) -> Reply {
    admin(&user)?;
    let store = store(&app)?;
    read(store.create_link_tables()).await?;
    let row = query("DELETE FROM custom_edges WHERE id=$1").bind(id);
    read(row.execute(&store.pool)).await?;
    done()
}

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/relationships", get(relationships))
        .route(
            "/api/relationships/overrides",
            get(overrides).post(set_override).delete(remove_override),
        )
        .route("/api/relationships/custom", get(customs).post(add_custom))
        .route("/api/relationships/custom/{id}", delete(remove_custom))
}
