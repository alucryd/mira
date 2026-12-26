//! Tell a review what the code index knows about the files it changes.
use crate::{
    Result, Shared,
    github::Target,
    push::READS,
    store::{PLATFORM, Store, coordinates, failed},
};
use futures_util::future::join_all;
use mira_core::{
    index::folder,
    links::Edge,
    review::{Dependent, Entry, Nearby, Plan},
    scheduler::PullRequest,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// A failure is logged and never stops the review.
pub(crate) async fn add(
    shared: &Shared,
    target: &Target<'_>,
    plan: &mut Plan,
    dependents: &[Edge],
) {
    let (Some(store), changed) = (&shared.store, plan.changed()) else {
        return;
    };
    if changed.is_empty() {
        return;
    }
    let load = tokio::time::timeout(Duration::from_secs(20), store.nearby(target.pr, changed));
    let mut nearby = match load.await.unwrap_or(Err("database timed out")) {
        Ok(nearby) => nearby,
        Err(reason) => {
            eprintln!(
                "Mira index not used for {}#{}: {reason}",
                target.pr.repo, target.pr.number
            );
            return;
        }
    };
    nearby.repos = dependents.to_vec();
    if nearby.is_empty() {
        return;
    }
    let mut sources = vec![];
    for paths in nearby.sources().chunks(READS) {
        let contents = join_all(paths.iter().map(|path| target.file(path))).await;
        // Deleted files are among them, and the summaries remain for the others.
        let found = paths.iter().cloned().zip(contents);
        sources.extend(found.filter_map(|(path, content)| Some((path, content.ok()?))));
    }
    plan.set_context(&nearby, &sources);
}

impl Store {
    /// The repository's documented conventions, or empty.
    pub async fn conventions(&self, pr: &PullRequest) -> Result<String> {
        let (owner, repo, _) = coordinates(pr)?;
        let query = sqlx::query_scalar(
            "SELECT conventions FROM repos WHERE platform=$1 AND owner=$2 AND repo=$3",
        )
        .bind(PLATFORM)
        .bind(owner)
        .bind(repo)
        .fetch_optional(&self.pool);
        let found: Option<String> = tokio::time::timeout(Duration::from_secs(20), query)
            .await
            .map_err(|_| "database timed out")?
            .map_err(failed)?;
        Ok(found.unwrap_or_default())
    }

    async fn nearby(&self, pr: &PullRequest, changed: &[String]) -> Result<Nearby> {
        let (owner, repo, _) = coordinates(pr)?;
        macro_rules! rows {
            ($query:expr $(, $value:expr)*) => {
                sqlx::query_as($query).bind(owner).bind(repo)$(.bind($value))*
                    .fetch_all(&self.pool).await.map_err(failed)?
            };
        }
        let uses: Vec<(String, i64)> = rows!(
            "SELECT path, SUM(uses)::bigint FROM (\
             SELECT target_path AS path, COUNT(*) AS uses FROM imports \
             WHERE owner=$1 AND repo=$2 AND target_path=ANY($3) GROUP BY 1 UNION ALL \
             SELECT target_path, COUNT(DISTINCT source_path) FROM symbol_refs \
             WHERE owner=$1 AND repo=$2 AND target_path=ANY($3) GROUP BY 1) AS used GROUP BY 1",
            changed
        );
        let uses: BTreeMap<_, _> = uses.into_iter().collect();
        let mut ranked = changed.to_vec();
        ranked.sort_by_key(|path| std::cmp::Reverse(uses.get(path).copied().unwrap_or(0)));

        let imports: Vec<(String, String)> = rows!(
            "SELECT source_path, target_path FROM imports \
             WHERE owner=$1 AND repo=$2 AND source_path=ANY($3) ORDER BY 1, 2",
            changed
        );
        let mut paths = changed.to_vec();
        paths.extend(imports.iter().map(|(_, to)| to.clone()));
        let files: Vec<(String, String)> = rows!(
            "SELECT path, summary FROM files WHERE owner=$1 AND repo=$2 AND path=ANY($3)",
            &paths
        );
        let mut files: BTreeMap<String, Entry> = files
            .into_iter()
            .map(|(path, summary)| {
                let entry = Entry {
                    summary,
                    ..Entry::default()
                };
                (path, entry)
            })
            .collect();
        let symbols: Vec<(String, String, String)> = rows!(
            "SELECT file_path, COALESCE(NULLIF(signature, ''), name), description FROM symbols \
             WHERE owner=$1 AND repo=$2 AND file_path=ANY($3) ORDER BY file_path, name",
            &paths
        );
        for (path, signature, description) in symbols {
            if let Some(entry) = files.get_mut(&path) {
                entry.symbols.push((signature, description));
            }
        }
        for (from, to) in imports {
            if let Some(entry) = files.get_mut(&from) {
                entry.imports.push(to);
            }
        }

        let parents: BTreeSet<_> = changed.iter().map(|path| folder(path)).collect();
        let parents: Vec<_> = parents
            .into_iter()
            .filter(|path| !path.is_empty())
            .collect();
        let mut folders: Vec<(String, String, i32)> = rows!(
            "SELECT path, summary, file_count FROM directories \
             WHERE owner=$1 AND repo=$2 AND path=ANY($3)",
            &parents
        );
        // Not in SQL, where the order depends on the database's locale.
        folders.sort();

        let direct: Vec<(String, String)> = rows!(
            "SELECT DISTINCT r.source_path, r.source_symbol FROM symbol_refs r \
             JOIN symbols s ON s.owner=r.owner AND s.repo=r.repo \
             AND s.file_path=r.target_path AND s.name=r.target_symbol \
             WHERE r.owner=$1 AND r.repo=$2 AND r.target_path=ANY($3) \
             AND r.source_path<>ALL($3)",
            changed
        );
        let (near, names): (Vec<_>, Vec<_>) = direct.iter().cloned().unzip();
        let indirect: Vec<(String, String)> = rows!(
            "SELECT DISTINCT r.source_path, r.source_symbol FROM symbol_refs r \
             JOIN UNNEST($3::text[], $4::text[]) AS near (path, name) \
             ON r.target_path=near.path AND r.target_symbol=near.name \
             WHERE r.owner=$1 AND r.repo=$2 \
             AND r.source_path<>ALL($3) AND r.source_path<>ALL($5)",
            &near,
            &names,
            changed
        );
        let mut dependents = vec![];
        for (depth, found) in [(1, direct), (2, indirect)] {
            let mut symbols: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for (path, symbol) in found {
                symbols.entry(path).or_default().insert(symbol);
            }
            dependents.extend(symbols.into_iter().map(|(path, symbols)| Dependent {
                path,
                symbols: symbols.into_iter().collect(),
                depth,
            }));
        }
        Ok(Nearby {
            changed: ranked,
            files,
            folders,
            dependents,
            repos: vec![],
        })
    }
}
