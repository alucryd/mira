//! Who reviews, how fast, and what a contributor did. Only for admins.
use crate::{
    Result,
    dashboard::{App, Reply, missing, store},
    pages::{Period, not_found, read, rounded},
    store::{Store, now},
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    response::IntoResponse,
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{query_as, query_scalar};
use std::collections::{BTreeMap, HashMap};

const DAY: f64 = 86400.0;

#[derive(Deserialize)]
struct Window {
    days: Option<u32>,
    stale_days: Option<u32>,
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    let upper = *values.get(mid)?;
    Some(if values.len() % 2 == 1 {
        upper
    } else {
        (values[mid - 1] + upper) / 2.0
    })
}

fn duration(seconds: f64) -> String {
    let (unit, name) = match seconds {
        s if s < 3600.0 => (60.0, "m"),
        s if s < DAY => (3600.0, "h"),
        _ => (DAY, "d"),
    };
    format!("{}{name}", (seconds / unit).floor())
}

/// A request to review, and the answer. Zero means it did not happen.
struct Request {
    reviewer: String,
    requested: f64,
    responded: f64,
    open: bool,
    approved: bool,
    bare: bool,
}

// Python's tables hold these times as `real`, which is only exact to about two
// minutes. Through text they round the same way as in Python.
async fn requests(store: &Store) -> Result<Vec<Request>> {
    let query = query_as::<_, (String, f64, f64, bool, bool, bool)>(
        "SELECT r.reviewer, r.requested_at::text::float8, r.responded_at::text::float8, \
         p.state='open', r.state='approved', r.bare_approval<>0 FROM pr_reviewers r \
         JOIN pull_requests p ON p.owner=r.owner AND p.repo=r.repo AND p.number=r.pr_number",
    );
    let rows = read(query.fetch_all(&store.pool)).await?.into_iter();
    let rows = rows.map(
        |(reviewer, requested, responded, open, approved, bare)| Request {
            reviewer,
            requested,
            responded,
            open,
            approved,
            bare,
        },
    );
    Ok(rows.collect())
}

async fn summary(State(app): State<App>, Query(window): Query<Window>) -> Reply {
    let store = store(&app)?;
    let days = window.days.unwrap_or(7).clamp(1, 365);
    let stale_after = f64::from(window.stale_days.unwrap_or(3)) * DAY;
    let now = now()?;
    let start = now - f64::from(days) * DAY;

    // Creation, first review and merge.
    let query = query_as::<_, (f64, f64, f64)>(
        "SELECT created_at::text::float8, first_review_at::text::float8, merged_at::text::float8 \
         FROM pull_requests WHERE created_at > 0",
    );
    let times = read(query.fetch_all(&store.pool)).await?;
    let throughput = |from: f64, to: f64| {
        let took = |end: fn(&(f64, f64, f64)) -> f64| -> Vec<f64> {
            times
                .iter()
                .map(|t| (t.0, end(t)))
                .filter(|&(created, end)| (from..to).contains(&end) && end >= created)
                .map(|(created, end)| end - created)
                .collect()
        };
        let (reviews, merges) = (took(|t| t.1), took(|t| t.2));
        let (reviewed, merged) = (reviews.len(), merges.len());
        let first = median(reviews);
        let body = json!({"time_to_first_review_secs":first,
            "time_to_first_review_count":reviewed,"time_to_merge_secs":median(merges),
            "time_to_merge_count":merged});
        (first, body)
    };
    let (first, current) = throughput(start, now);
    let (_, previous) = throughput(2.0 * start - now, start);

    let query = query_as::<_, (i64, i64, i64)>(
        "SELECT count(*), count(*) FILTER (WHERE $1 - updated_at::text::float8 > $2), \
         count(*) FILTER (WHERE first_review_at = 0) \
         FROM pull_requests WHERE state='open' AND draft=0",
    )
    .bind(now)
    .bind(stale_after);
    let (open, stale, awaiting) = read(query.fetch_one(&store.pool)).await?;
    let query = query_as::<_, (i64, i64)>(
        "SELECT count(*), count(*) FILTER (WHERE EXISTS (SELECT 1 FROM pr_reviewers r \
         WHERE r.owner=p.owner AND r.repo=p.repo AND r.pr_number=p.number \
         AND r.state='approved')) FROM pull_requests p WHERE merged_at >= $1 AND merged_at < $2",
    )
    .bind(start)
    .bind(now);
    let (merged, approved) = read(query.fetch_one(&store.pool)).await?;

    // Weight, key, label, score and detail.
    let mut health = Vec::new();
    if merged > 0 {
        health.push((
            0.4,
            "approvals",
            "Merges approved by a human",
            approved as f64 / merged as f64,
            format!("{approved} of {merged} merged PRs had an approval"),
        ));
    }
    if let Some(first) = first.filter(|&s| s > 0.0) {
        health.push((
            0.3,
            "responsiveness",
            "Reviews start promptly",
            (DAY / first).min(1.0),
            format!("median first review in {} (target 24h)", duration(first)),
        ));
    }
    let (backlog, detail) = if open > 0 {
        let score = 1.0 - stale as f64 / open as f64;
        (score, format!("{stale} of {open} open PRs are stale"))
    } else {
        (1.0, "no open PRs".into())
    };
    let label = "Open PRs aren't going stale";
    health.push((0.3, "backlog", label, backlog, detail));
    let weights: f64 = health.iter().map(|h| h.0).sum();
    let score: f64 = health.iter().map(|h| h.0 * h.3).sum();
    let score = (100.0 * score / weights).round_ties_even() as i64;
    let health: Vec<_> = health
        .into_iter()
        .map(|(_, key, label, score, detail)| {
            json!({"key":key,"label":label,"score":score,"detail":detail})
        })
        .collect();

    let mut approvals = requests(store).await?;
    approvals.retain(|r| r.approved && r.responded >= start);
    let bare = approvals.iter().filter(|r| r.bare).count();
    Ok(Json(
        json!({"days":days,"open_prs":open,"stale_prs":stale,"awaiting_review":awaiting,
        "merged":merged,"approved_merged":approved,"approvals":approvals.len(),
        "rubber_stamps":bare,"health_score":score,"health":health,"current":current,
        "previous":previous}),
    )
    .into_response())
}

#[derive(Default)]
struct Reviewer {
    pending: u32,
    reviews: u32,
    approvals: u32,
    bare: u32,
    waits: Vec<f64>,
}

async fn reviewers(State(app): State<App>, Query(window): Query<Window>) -> Reply {
    let store = store(&app)?;
    let since = now()? - f64::from(window.days.unwrap_or(30).max(1)) * DAY;
    let mut found: BTreeMap<String, Reviewer> = BTreeMap::new();
    for r in requests(store).await? {
        let pending = r.requested > 0.0 && r.responded == 0.0 && r.open;
        let reviewed = r.responded > 0.0 && r.responded >= since;
        if !pending && !reviewed {
            continue;
        }
        let who = found.entry(r.reviewer).or_default();
        who.pending += u32::from(pending);
        who.reviews += u32::from(reviewed);
        if reviewed && r.requested > 0.0 && r.responded >= r.requested {
            who.waits.push(r.responded - r.requested);
        }
        who.approvals += u32::from(reviewed && r.approved);
        who.bare += u32::from(reviewed && r.approved && r.bare);
    }
    // GitHub's come last, so they win over another platform's.
    let query = query_as::<_, (String, String)>(
        "SELECT external_login, avatar_url FROM contributors ORDER BY provider='github'",
    );
    let avatars: HashMap<_, _> = read(query.fetch_all(&store.pool))
        .await?
        .into_iter()
        .collect();
    let mut found: Vec<_> = found
        .into_iter()
        .map(|(name, r)| (name, median(r.waits.clone()), r))
        .collect();
    // The longest queue first, then the slowest.
    found.sort_by(|(_, a, x), (_, b, y)| {
        let (a, b) = (a.unwrap_or(0.0), b.unwrap_or(0.0));
        y.pending.cmp(&x.pending).then(b.total_cmp(&a))
    });
    let found: Vec<_> = found
        .into_iter()
        .map(|(name, wait, r)| {
            let rate = f64::from(r.bare) / f64::from(r.approvals.max(1)) * 100.0;
            json!({"avatar_url":avatars.get(&name).map_or("", |a| a),"reviewer":name,
                "pending":r.pending,"reviews":r.reviews,"median_response_secs":wait,
                "approvals":r.approvals,"rubber_stamps":r.bare,
                "rubber_stamp_rate":rounded(rate, 1)})
        })
        .collect();
    Ok(Json(found).into_response())
}

async fn contributor(
    State(app): State<App>,
    Path(login): Path<String>,
    Query(period): Query<Period>,
) -> Reply {
    let pool = &store(&app)?.pool;
    let since = period.since()?;
    let query = query_as::<_, (i32, Value)>(
        "SELECT c.id, jsonb_build_object('id', c.id, 'provider', provider, \
         'login', external_login, 'display_name', display_name, 'avatar_url', avatar_url, \
         'is_bot', is_bot, 'last_active', max(event_at), \
         'repos_touched', count(DISTINCT owner || '/' || repo), \
         'commits', count(*) FILTER (WHERE kind='commit'), \
         'prs_opened', count(*) FILTER (WHERE kind='pr_opened'), \
         'prs_merged', count(*) FILTER (WHERE kind='pr_merged'), \
         'reviews', count(*) FILTER (WHERE kind='review'), \
         'additions', coalesce(sum(additions), 0), 'deletions', coalesce(sum(deletions), 0)) \
         FROM contributors c LEFT JOIN contributions o ON o.contributor_id=c.id \
         AND ($2::float8 IS NULL OR event_at >= $2) \
         WHERE provider='github' AND external_login=$1 GROUP BY c.id",
    );
    let found = read(query.bind(&login).bind(since).fetch_optional(pool)).await?;
    let Some((id, person)) = found else {
        return not_found(format!("Contributor {login} not found"));
    };
    let query = query_scalar::<_, Value>(
        "SELECT jsonb_build_object('day', day, 'total', total, 'commits', commits, \
         'prs_opened', prs_opened, 'prs_merged', prs_merged, 'reviews', reviews) \
         FROM contribution_days WHERE contributor_id=$1 \
         AND day::date BETWEEN (now() AT TIME ZONE 'UTC')::date - 364 \
         AND (now() AT TIME ZONE 'UTC')::date ORDER BY day",
    );
    let days = read(query.bind(id).fetch_all(pool)).await?;
    let query = query_scalar::<_, Value>(
        "SELECT jsonb_build_object('owner', owner, 'repo', repo, \
         'commits', count(*) FILTER (WHERE kind='commit'), \
         'prs_opened', count(*) FILTER (WHERE kind='pr_opened'), \
         'prs_merged', count(*) FILTER (WHERE kind='pr_merged'), \
         'reviews', count(*) FILTER (WHERE kind='review')) FROM contributions \
         WHERE contributor_id=$1 AND ($2::float8 IS NULL OR event_at >= $2) GROUP BY owner, repo \
         ORDER BY count(*) FILTER (WHERE kind='commit') DESC, \
         count(*) FILTER (WHERE kind='pr_merged') DESC, owner, repo",
    );
    let repos = read(query.bind(id).bind(since).fetch_all(pool)).await?;
    // What Mira found in this person's pull requests.
    let query = query_as::<_, (i64, i64, i64, i64)>(
        "SELECT count(*), coalesce(sum(blockers), 0), coalesce(sum(warnings), 0), \
         coalesce(sum(suggestions), 0) FROM review_events e JOIN repos r \
         ON r.platform='github' AND r.owner=e.owner AND r.repo=e.repo \
         WHERE author=$1 AND ($2::float8 IS NULL OR e.created_at >= $2)",
    );
    let (reviews, blockers, warnings, suggestions) =
        read(query.bind(&login).bind(since).fetch_one(pool)).await?;
    let query = query_as::<_, (i64, i64)>(
        "SELECT count(*) FILTER (WHERE signal='accepted'), \
         count(*) FILTER (WHERE signal='rejected') FROM feedback_events f JOIN repos r \
         ON r.platform='github' AND r.owner=f.owner AND r.repo=f.repo WHERE pr_author=$1",
    );
    let (accepted, rejected) = read(query.bind(&login).fetch_one(pool)).await?;
    let rate = accepted as f64 / (accepted + rejected).max(1) as f64;
    let quality = json!({"reviews":reviews,"blockers":blockers,"warnings":warnings,
        "suggestions":suggestions,"feedback_accepted":accepted,"feedback_rejected":rejected,
        "accept_rate":rounded(rate, 3)});
    let body = json!({"contributor":person,"heatmap":days,"repos":repos,"quality":quality});
    Ok(Json(body).into_response())
}

pub(crate) fn routes() -> Router<App> {
    // The leaderboard, its totals and the list of open pull requests are not
    // ported, because no page asks for them.
    Router::new()
        .route("/api/contributors/summary", get(missing))
        .route(
            "/api/contributors/{login}",
            get(contributor).fallback(missing),
        )
        .route("/api/review-insights/summary", get(summary))
        .route("/api/review-insights/reviewers", get(reviewers))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn medians_and_durations() {
        assert_eq!(median(vec![]), None);
        assert_eq!(median(vec![3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(vec![4.0, 1.0, 2.0, 3.0]), Some(2.5));
        assert_eq!(duration(59.0), "0m");
        assert_eq!(duration(3600.0), "1h");
        assert_eq!(duration(2.9 * DAY), "2d");
    }
}
