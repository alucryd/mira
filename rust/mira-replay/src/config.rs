//! Project only the settings used in the first migration slice. Never print
//! the original document, which may contain model credentials.
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(default)]
pub struct ReviewPolicy {
    pub max_concurrent_reviews: usize,
    pub max_concurrent_chunks: u8,
    pub min_merge_confidence: u8,
    pub review_on_synchronize: bool,
}

impl Default for ReviewPolicy {
    fn default() -> Self {
        Self {
            max_concurrent_reviews: 0,
            max_concurrent_chunks: 5,
            min_merge_confidence: 0,
            review_on_synchronize: true,
        }
    }
}

fn layer(path: Option<&Path>) -> Result<Value, String> {
    let Some(path) = path else {
        return Ok(Value::Null);
    };
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    yaml_serde::from_slice(&bytes).map_err(|_| format!("{}: invalid YAML", path.display()))
}

pub fn load(
    deployment: Option<&Path>,
    dashboard: Option<&Path>,
    repo: Option<&Path>,
) -> Result<ReviewPolicy, String> {
    project(layer(deployment)?, layer(dashboard)?, layer(repo)?).map_err(String::from)
}

fn project(deployment: Value, dashboard: Value, repo: Value) -> Result<ReviewPolicy, &'static str> {
    let mut fields = Map::new();
    for (layer, trusted) in [(deployment, true), (dashboard, true), (repo, false)] {
        if layer.is_null() {
            continue;
        }
        let root = layer
            .as_object()
            .ok_or("expected a configuration mapping")?;
        let Some(review) = root.get("review") else {
            continue;
        };
        for (key, value) in review
            .as_object()
            .ok_or("expected review to be a mapping")?
        {
            // Allowlist per-repository keys so adding a new operator setting
            // cannot inadvertently give an untrusted repository control of it.
            let supported = match key.as_str() {
                "max_concurrent_chunks" | "review_on_synchronize" => true,
                "max_concurrent_reviews" | "min_merge_confidence" => trusted,
                _ => false,
            };
            if supported {
                fields.insert(key.clone(), value.clone());
            }
        }
    }
    let policy: ReviewPolicy = serde_json::from_value(Value::Object(fields))
        .map_err(|_| "expected unsigned integer limits and a boolean review_on_synchronize")?;
    if !(1..=20).contains(&policy.max_concurrent_chunks) {
        return Err("review.max_concurrent_chunks must be 1–20");
    }
    if policy.min_merge_confidence > 5 {
        return Err("review.min_merge_confidence must be 0–5");
    }
    Ok(policy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repository_cannot_lift_the_limit_or_lower_the_gate() {
        let config = project(
            json!({"review":{"max_concurrent_reviews":2,"min_merge_confidence":4}}),
            json!({"review":{"max_concurrent_reviews":1}}),
            json!({"review":{"max_concurrent_reviews":0,"min_merge_confidence":0,
                "max_concurrent_chunks":2,"review_on_synchronize":false}}),
        )
        .unwrap();
        assert_eq!(
            config,
            ReviewPolicy {
                max_concurrent_reviews: 1,
                min_merge_confidence: 4,
                max_concurrent_chunks: 2,
                review_on_synchronize: false,
            }
        );
    }

    #[test]
    fn invalid_limits_are_rejected() {
        for fields in [
            json!({"max_concurrent_chunks":0}),
            json!({"max_concurrent_chunks":21}),
            json!({"min_merge_confidence":6}),
            json!({"max_concurrent_reviews":-1}),
        ] {
            assert!(project(json!({"review":fields}), Value::Null, Value::Null).is_err());
        }
    }
}
