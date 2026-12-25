//! Look up packages a pull request adds on OSV.dev. Sends names and versions.
use crate::{Result, Shared, base_url, github::Target, limited_body};
use mira_core::review::{Package, Plan};
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;
use tokio::task::JoinSet;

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

    /// Advisories for each package, in the same order.
    async fn advisories(&self, packages: &[Package]) -> Result<Vec<Vec<Value>>> {
        let queries: Vec<_> = packages
            .iter()
            .map(|p| json!({"package":{"ecosystem":p.ecosystem,"name":p.name},"version":p.version}))
            .collect();
        let url = format!("{}/v1/querybatch", self.base);
        let data = fetch(self.http.post(url).json(&json!({"queries":queries}))).await?;
        let results = data["results"]
            .as_array()
            .filter(|r| r.len() == packages.len())
            .ok_or("invalid OSV.dev response")?;
        // The batch only has identifiers.
        let wanted: BTreeSet<_> = results.iter().flat_map(ids).collect();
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
                let (request, id) = (self.http.get(url), (*id).to_owned());
                requests.spawn(async move { (id, fetch(request).await) });
            }
            while let Some(reply) = requests.join_next().await {
                if let Ok((id, Ok(advisory))) = reply {
                    details.insert(id, advisory);
                }
            }
        }
        // An advisory without details is still worth reporting.
        let advisory = |id: &str| details.get(id).cloned().unwrap_or(json!({"id":id}));
        Ok(results
            .iter()
            .map(|result| ids(result).map(advisory).collect())
            .collect())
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
    let lookup = tokio::time::timeout(Duration::from_secs(20), shared.osv.advisories(&packages));
    match lookup.await.unwrap_or(Err("OSV.dev timed out")) {
        Ok(found) => {
            for (package, advisories) in packages.iter().zip(found) {
                plan.report(package, &advisories);
            }
        }
        Err(reason) => warn(reason),
    }
}
