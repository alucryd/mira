//! Settings an admin can change while the server runs. The dashboard's values
//! replace the deployment YAML's, as in Python.
use crate::{Result, local::Local, model::Model, walkthrough::Mode, webhook::Policy};
use mira_core::{
    confidence::Score,
    review::{Config, Plan},
};
use serde::Deserialize;
use serde_json::Value;

/// What the dashboard stores for a repository.
pub(crate) struct Dashboard {
    /// The Settings page, with the structure of the YAML.
    pub overrides: Option<String>,
    pub model: Option<String>,
    pub security: Option<String>,
    pub thinking: Option<String>,
    pub indexing: Option<String>,
    /// For indexing, as JSON.
    pub temperature: Option<String>,
    /// The repository's Review Policy tab.
    pub branches: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Review {
    max_concurrent_reviews: usize,
    review_on_synchronize: Option<bool>,
    min_merge_confidence: u8,
    walkthrough: Option<bool>,
    pr_summary: Mode,
    auto_resolve_conversations: Option<bool>,
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub(crate) struct Index {
    pub llm_concurrency: usize,
    /// In bytes. Zero means no limit.
    pub max_file_size: usize,
}

impl Default for Index {
    fn default() -> Self {
        Self {
            llm_concurrency: 8,
            max_file_size: 1024 * 1024,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Settings {
    pub config: Config,
    pub policy: Policy,
    pub model: Model,
    pub index: Index,
    /// Reviews running at once, or zero for no limit.
    pub limit: usize,
    pub on_sync: bool,
    pub minimum: Option<Score>,
    pub walkthrough: bool,
    pub pr_summary: Mode,
    pub auto_resolve: bool,
}

/// Maps merge key by key. Anything else is replaced.
pub(crate) fn merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                merge(base.entry(key).or_insert(Value::Null), value);
            }
        }
        (base, over) => *base = over,
    }
}

impl Settings {
    pub fn new(document: &Value, model: Model, publish: bool) -> Result<Self> {
        fn read<T: Default + for<'a> Deserialize<'a>>(section: &Value) -> Result<T> {
            if section.is_null() {
                return Ok(T::default());
            }
            T::deserialize(section).map_err(|_| "invalid filter, review or index settings")
        }
        let review: Review = read(&document["review"])?;
        let config: Config = read(document)?;
        Plan::prepare("", config.clone(), |_| 0)?;
        let index: Index = read(&document["index"])?;
        if !(1..=32).contains(&index.llm_concurrency) {
            return Err("index.llm_concurrency must be 1–32");
        }
        let minimum = match review.min_merge_confidence {
            0 => None,
            n => Some(Score::try_from(n).map_err(|_| "review.min_merge_confidence must be 0–5")?),
        };
        Ok(Self {
            config,
            policy: Policy::new(read(&document["filter"])?)?,
            model,
            index,
            limit: review.max_concurrent_reviews,
            on_sync: review.review_on_synchronize.unwrap_or(true),
            minimum,
            walkthrough: review.walkthrough.unwrap_or(publish || minimum.is_some()),
            pr_summary: review.pr_summary,
            auto_resolve: review.auto_resolve_conversations.unwrap_or(true),
        })
    }

    /// The deployment's settings with the dashboard's on top. On the command line,
    /// its file and options are on top, as in Python.
    pub fn layered(
        mut document: Value,
        dashboard: &Dashboard,
        model: Model,
        publish: bool,
        local: Option<&Local>,
    ) -> Result<Self> {
        if let Some(raw) = dashboard.overrides.as_deref().filter(|s| !s.is_empty()) {
            let mut overrides: Value =
                serde_json::from_str(raw).map_err(|_| "invalid stored settings")?;
            // Credentials, endpoints and command permissions stay in the file.
            for section in ["filter", "review"] {
                if let Some(value) = overrides.get_mut(section) {
                    let (mut base, mut over) = (document[section].take(), value.take());
                    if local.is_some() && !base.is_null() {
                        std::mem::swap(&mut base, &mut over);
                    }
                    merge(&mut base, over);
                    document[section] = base;
                }
            }
        }
        let set = |value: &Option<String>| value.as_deref().unwrap_or_default().trim().to_owned();
        let model = model.with(
            &set(&dashboard.model),
            &set(&dashboard.security),
            &set(&dashboard.thinking),
        );
        let model = model.with_indexing(&set(&dashboard.indexing), &set(&dashboard.temperature));
        let model = match local {
            Some(local) => model.with(&local.model, "", ""),
            None => model,
        };
        Self::new(&document, model, publish || local.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_merge_and_lists_are_replaced() {
        let mut base = json!({"a":{"b":1,"c":[1,2]},"d":null});
        merge(&mut base, json!({"a":{"c":[3],"e":true},"d":{"f":1}}));
        assert_eq!(base, json!({"a":{"b":1,"c":[3],"e":true},"d":{"f":1}}));
    }
}
