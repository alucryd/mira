//! Look up packages on OSV.dev: those a pull request adds, and regularly all that
//! indexed repositories use. Sends names and versions. Also finds who uses a package.
use crate::{
    Result, Shared, base_url,
    dashboard::{App, Reply, store},
    github::Target,
    index::columns,
    limited_body,
    pages::{read, stored_owner},
    store::{Store, failed, now, text},
};
use axum::{
    Json, Router,
    extract::{Query, State},
    response::IntoResponse,
    routing::get,
};
use mira_core::{
    alerts::{Alert, Listed, installed},
    review::{Plan, lockfiles},
};
use reqwest::{Client, RequestBuilder, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{query, query_as, query_scalar};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::JoinSet,
    time::{MissedTickBehavior, interval, timeout},
};

pub(crate) struct Osv {
    http: Client,
    base: String,
}

async fn fetch(request: RequestBuilder) -> Result<Value> {
    let response = request
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|_| "OSV.dev request failed")?;
    let bytes = limited_body(response, 4 * 1024 * 1024).await?;
    serde_json::from_slice(&bytes).map_err(|_| "invalid OSV.dev response")
}

fn ids(result: &Value) -> impl Iterator<Item = &str> {
    let found = result["vulns"].as_array().into_iter().flatten();
    found.filter_map(|v| v["id"].as_str().filter(|id| !id.is_empty()))
}

impl Osv {
    pub fn new(http: Client, base: &str) -> Result<Self> {
        Ok(Self {
            http,
            base: base_url(base)?,
        })
    }

    /// Advisories for each package, in the same order. A package is its ecosystem,
    /// name and version.
    async fn advisories(&self, packages: &[(&str, &str, &str)]) -> Result<Vec<Vec<Value>>> {
        let url = format!("{}/v1/querybatch", self.base);
        let queries = packages.iter().map(|(ecosystem, name, version)| {
            json!({"package":{"ecosystem":ecosystem,"name":name},"version":version})
        });
        let mut queries: Vec<_> = queries.enumerate().collect();
        let mut found: Vec<Vec<String>> = vec![vec![]; packages.len()];
        while !queries.is_empty() {
            let batch: Vec<_> = queries.iter().map(|(_, query)| query).collect();
            let data = fetch(self.http.post(&url).json(&json!({"queries":batch}))).await?;
            let results = data["results"]
                .as_array()
                .filter(|r| r.len() == queries.len())
                .ok_or("invalid OSV.dev response")?;
            let mut more = vec![];
            for ((i, mut query), result) in queries.into_iter().zip(results) {
                for id in ids(result) {
                    if !found[i].iter().any(|known| known == id) {
                        found[i].push(id.to_owned());
                    }
                }
                // Long lists come in pages.
                let token = result["next_page_token"].as_str();
                if let Some(token) = token.filter(|token| !token.is_empty()) {
                    query["page_token"] = token.into();
                    more.push((i, query));
                }
            }
            queries = more;
        }
        // The batch only has identifiers.
        let wanted: BTreeSet<_> = found.iter().flatten().collect();
        let wanted: Vec<_> = wanted.into_iter().collect();
        let mut details = HashMap::new();
        for group in wanted.chunks(8) {
            let mut requests = JoinSet::new();
            for id in group {
                let mut url = Url::parse(&format!("{}/v1/vulns", self.base))
                    .map_err(|_| "invalid OSV.dev URL")?;
                url.path_segments_mut()
                    .map_err(|()| "invalid OSV.dev URL")?
                    .push(id);
                let (request, id) = (self.http.get(url), (*id).clone());
                requests.spawn(async move { (id, fetch(request).await) });
            }
            while let Some(reply) = requests.join_next().await {
                if let Ok((id, Ok(mut advisory))) = reply
                    && advisory.is_object()
                {
                    advisory["id"] = json!(id);
                    details.insert(id, advisory);
                }
            }
        }
        // An advisory without details is still worth reporting.
        let advisory = |id: &String| details.get(id).cloned().unwrap_or(json!({"id":id}));
        let found = found.iter().map(|ids| ids.iter().map(advisory).collect());
        Ok(found.collect())
    }
}

/// A failure is logged and never stops the review.
pub(crate) async fn check(shared: &Shared, target: &Target<'_>, plan: &mut Plan) {
    let warn = |reason: &str| {
        eprintln!(
            "Mira vulnerability lookup failed for {}#{}: {reason}",
            target.pr.repo, target.pr.number
        );
    };
    let mut contents = vec![];
    for path in plan.manifests() {
        match target.file(path).await {
            Ok(content) => contents.push((path.to_owned(), content)),
            Err(reason) => warn(reason),
        }
    }
    let packages = plan.added_packages(&contents);
    if packages.is_empty() {
        return;
    }
    let queries = packages
        .iter()
        .map(|p| (p.ecosystem, &*p.name, &*p.version));
    let queries: Vec<_> = queries.collect();
    let lookup = tokio::time::timeout(Duration::from_secs(20), shared.osv.advisories(&queries));
    match lookup.await.unwrap_or(Err("OSV.dev timed out")) {
        Ok(found) => {
            for (package, advisories) in packages.iter().zip(found) {
                plan.report(package, &advisories);
            }
        }
        Err(reason) => warn(reason),
    }
}

/// Packages in one request. Small, to hold few advisories in memory at once.
const BATCH: usize = 200;

/// Scan everything now and then, and a repository after its index changed. One
/// scan at a time, until the server stops.
pub(crate) async fn watch(
    shared: Arc<Shared>,
    mut indexed: mpsc::UnboundedReceiver<String>,
    every: Duration,
) {
    let Some(store) = &shared.store else {
        return;
    };
    let mut clock = interval(every);
    clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let repo = tokio::select! {
            _ = clock.tick() => None,
            Some(repo) = indexed.recv() => Some(repo),
        };
        if let Err(reason) = scan(&shared.osv, store, repo.as_deref()).await {
            // The alerts of packages without an answer stay as they are.
            eprintln!("Mira vulnerability scan incomplete: {reason}");
        }
    }
}

/// Look up the packages of one repository, or of all.
async fn scan(osv: &Osv, store: &Store, repo: Option<&str>) -> Result<()> {
    let wait = Duration::from_secs(60);
    let listed = timeout(wait, store.listed(repo)).await;
    let listed = listed.map_err(|_| "database timed out")?.map_err(failed)?;
    let (used, skipped) = installed(listed);
    // One that cannot be looked up tells nothing about its earlier alerts.
    let unknown = skipped.iter().filter(|p| !p.scan);
    let current: Vec<_> = used.iter().chain(unknown).collect();
    let pruned = timeout(wait, store.prune(repo, &current)).await;
    pruned.map_err(|_| "database timed out")?.map_err(failed)?;

    // Many repositories use the same version.
    let mut users: BTreeMap<_, Vec<&Listed>> = BTreeMap::new();
    for package in &used {
        if let Some((ecosystem, version)) = package.query() {
            let query = (ecosystem, &*package.name, version);
            users.entry(query).or_default().push(package);
        }
    }
    let queries: Vec<_> = users.keys().copied().collect();
    let mut result = Ok(());
    for batch in queries.chunks(BATCH) {
        let lookup = timeout(Duration::from_secs(300), osv.advisories(batch)).await;
        let saved = async {
            let found = lookup.map_err(|_| "OSV.dev timed out")??;
            let mut alerts = vec![];
            for (query, advisories) in batch.iter().zip(&found) {
                let advisories: Vec<_> = advisories.iter().map(Alert::new).collect();
                alerts.push((&*users[query], advisories));
            }
            let save = timeout(wait, store.save_alerts(&alerts, now()?)).await;
            save.map_err(|_| "database timed out")?.map_err(failed)
        };
        if let Err(reason) = saved.await {
            result = Err(reason);
        }
    }
    result
}

/// Repositories on the dashboard's list, and the owner their rows are stored under.
macro_rules! registered {
    () => {
        concat!(
            "WITH registered AS (SELECT owner AS shown, repo AS name, ",
            stored_owner!(),
            " AS stored FROM repos) "
        )
    };
}

impl Store {
    /// The packages of one repository, or of all.
    async fn listed(&self, repo: Option<&str>) -> sqlx::Result<Vec<Listed>> {
        type Row = (String, String, String, String, String, String, bool);
        let rows: Vec<Row> = query_as(concat!(
            registered!(),
            "SELECT DISTINCT owner, repo, kind, file_path, p.name, version, scan_eligible<>0 \
             FROM package_manifests p JOIN registered r ON owner=stored AND repo=r.name \
             WHERE kind IN ('npm', 'pip', 'go', 'rust', 'composer') AND version<>'' \
             AND ($1::text IS NULL OR owner||'/'||repo=$1)"
        ))
        .bind(repo)
        .fetch_all(&self.pool)
        .await?;
        let rows = rows.into_iter();
        let rows = rows.map(|(owner, repo, kind, path, name, version, scan)| Listed {
            owner,
            repo,
            kind,
            path,
            name,
            version,
            scan,
        });
        Ok(rows.collect())
    }

    /// Remove alerts about versions that are no longer in use.
    async fn prune(&self, repo: Option<&str>, current: &[&Listed]) -> sqlx::Result<()> {
        let [owners, repos, names, kinds, versions] = columns(
            current
                .iter()
                .map(|p| [&p.owner, &p.repo, &p.name, &p.kind, &p.version].map(Clone::clone)),
        );
        query(concat!(
            registered!(),
            "DELETE FROM vulnerabilities v USING registered r \
             WHERE v.owner=stored AND v.repo=r.name AND ($1::text IS NULL OR v.owner||'/'||v.repo=$1) \
             AND NOT EXISTS (SELECT 1 FROM UNNEST($2::text[], $3::text[], $4::text[], $5::text[], \
             $6::text[]) AS used (owner, repo, name, kind, version) WHERE used.owner=v.owner \
             AND used.repo=v.repo AND used.name=package_name AND kind=ecosystem \
             AND version=package_version)"
        ))
        .bind(repo)
        .bind(owners)
        .bind(repos)
        .bind(names)
        .bind(kinds)
        .bind(versions)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Replace the alerts of packages. Each comes with everything that uses it.
    async fn save_alerts(&self, alerts: &[(&[&Listed], Vec<Alert>)], now: f64) -> sqlx::Result<()> {
        let used = alerts.iter().flat_map(|(users, _)| users.iter());
        let [owners, repos, names, kinds, versions] = columns(
            used.map(|p| [&p.owner, &p.repo, &p.name, &p.kind, &p.version].map(Clone::clone)),
        );
        let rows = alerts.iter().flat_map(|(users, alerts)| {
            users.iter().flat_map(move |p| {
                alerts.iter().map(move |a| {
                    [
                        &p.owner,
                        &p.repo,
                        &p.name,
                        &p.kind,
                        &p.version,
                        &a.id,
                        &a.summary,
                        &a.severity,
                        &a.url,
                        &a.fixed,
                    ]
                    .map(|s| text(s))
                })
            })
        });
        let rows = columns(rows);
        let mut tx = self.pool.begin().await?;
        let mut old = query(
            "DELETE FROM vulnerabilities v USING UNNEST($1::text[], $2::text[], $3::text[], \
             $4::text[], $5::text[]) AS used (owner, repo, name, kind, version) \
             WHERE used.owner=v.owner AND used.repo=v.repo AND used.name=package_name \
             AND kind=ecosystem AND version=package_version AND NOT EXISTS (SELECT 1 FROM \
             UNNEST($6::text[], $7::text[], $8::text[], $9::text[], $10::text[], $11::text[]) \
             AS found (owner, repo, name, kind, version, id) WHERE found.owner=v.owner \
             AND found.repo=v.repo AND found.name=package_name AND found.kind=ecosystem \
             AND found.version=package_version AND id=cve_id)",
        )
        .bind(owners)
        .bind(repos)
        .bind(names)
        .bind(kinds)
        .bind(versions);
        for column in &rows[..6] {
            old = old.bind(column);
        }
        old.execute(&mut *tx).await?;
        // Without its details, an advisory keeps what an earlier scan knew.
        let mut new = query(
            "INSERT INTO vulnerabilities AS v (owner, repo, package_name, ecosystem, \
             package_version, cve_id, summary, severity, advisory_url, fixed_in, first_seen_at, \
             last_seen_at) SELECT f.*, $11, $11 FROM UNNEST($1::text[], $2::text[], $3::text[], \
             $4::text[], $5::text[], $6::text[], $7::text[], $8::text[], $9::text[], $10::text[]) \
             AS f (owner, repo, name, kind, version, id, summary, severity, url, fixed) \
             ON CONFLICT (owner, repo, package_name, ecosystem, package_version, cve_id) \
             DO UPDATE SET summary=coalesce(nullif(EXCLUDED.summary, ''), v.summary), \
             severity=coalesce(nullif(EXCLUDED.severity, 'unknown'), v.severity), \
             advisory_url=EXCLUDED.advisory_url, \
             fixed_in=coalesce(nullif(EXCLUDED.fixed_in, ''), v.fixed_in), \
             last_seen_at=EXCLUDED.last_seen_at",
        );
        for column in &rows {
            new = new.bind(column);
        }
        new.bind(now).execute(&mut *tx).await?;
        tx.commit().await
    }
}

#[derive(Deserialize)]
struct Limit {
    limit: Option<i64>,
}

async fn list(State(app): State<App>, Query(page): Query<Limit>) -> Reply {
    let rows = query_scalar::<_, Value>(concat!(
        registered!(),
        "SELECT jsonb_build_object('owner', shown, 'repo', repo, 'package_name', package_name, \
         'ecosystem', ecosystem, 'package_version', package_version, 'cve_id', cve_id, \
         'summary', summary, 'severity', severity, 'advisory_url', advisory_url, \
         'fixed_in', fixed_in, 'last_seen_at', last_seen_at) \
         FROM vulnerabilities JOIN registered r ON owner=stored AND repo=r.name \
         ORDER BY coalesce(array_position(ARRAY['critical','high','moderate','low'], severity), 5), \
         LOWER(package_name), id LIMIT $1"
    ))
    .bind(page.limit.unwrap_or(1000).clamp(1, 5000));
    let rows = read(rows.fetch_all(&store(&app)?.pool)).await?;
    Ok(Json(rows).into_response())
}

async fn summary(State(app): State<App>) -> Reply {
    let counts = query_as::<_, (String, i64)>(concat!(
        registered!(),
        "SELECT severity, count(*) FROM vulnerabilities \
         JOIN registered r ON owner=stored AND repo=r.name GROUP BY severity"
    ));
    let counts = read(counts.fetch_all(&store(&app)?.pool)).await?;
    let mut found = json!({"total":counts.iter().map(|(_, n)| n).sum::<i64>(),
        "critical":0,"high":0,"moderate":0,"low":0,"unknown":0});
    for (severity, n) in counts {
        if let Some(count) = found.get_mut(&severity).filter(|_| severity != "total") {
            *count = n.into();
        }
    }
    Ok(Json(found).into_response())
}

#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    kind: String,
    is_dev: Option<bool>,
    limit: Option<i64>,
}

/// One row for each package of a repository, from a lockfile if one matches.
async fn search(State(app): State<App>, Query(wanted): Query<Search>) -> Reply {
    let rows = query_scalar::<_, Value>(concat!(
        registered!(),
        "SELECT jsonb_build_object('owner', shown, 'repo', repo, 'name', name, 'kind', kind, \
         'version', version, 'file_path', file_path, 'is_dev', is_dev<>0) FROM (\
         SELECT DISTINCT ON (shown, repo, kind, LOWER(p.name)) shown, p.* \
         FROM package_manifests p JOIN registered r ON owner=stored AND repo=r.name \
         WHERE strpos(LOWER(p.name), LOWER($1)) > 0 AND strpos(LOWER(version), LOWER($2)) > 0 \
         AND ($3='' OR kind=$3) AND ($4::bool IS NULL OR (is_dev<>0)=$4) \
         ORDER BY shown, repo, kind, LOWER(p.name), file_path ~ $5 DESC, id) found \
         ORDER BY LOWER(name), owner, repo, kind LIMIT $6"
    ))
    .bind(text(&wanted.name))
    .bind(text(&wanted.version))
    .bind(text(&wanted.kind))
    .bind(wanted.is_dev)
    .bind(lockfiles())
    .bind(wanted.limit.unwrap_or(500).clamp(1, 2000));
    let rows = read(rows.fetch_all(&store(&app)?.pool)).await?;
    Ok(Json(rows).into_response())
}

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/vulnerabilities", get(list))
        .route("/api/vulnerabilities/summary", get(summary))
        .route("/api/packages/search", get(search))
}
