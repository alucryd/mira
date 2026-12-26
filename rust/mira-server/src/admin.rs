//! The Settings pages. Python loads what they store, so they accept only what
//! Python accepts.
use crate::{
    Result,
    dashboard::{App, Body, Failure, Reply, done, store},
    pages::read,
    settings::{Settings, merge},
    store::{Store, User},
};
use axum::{
    Extension, Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::get,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::query;
use std::{collections::HashMap, sync::LazyLock};

const OVERRIDES: &str = "global_review_overrides";

/// Python's defaults and limits. `test_dashboard.py` compares them.
static OPTIONS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("options.json")).expect("valid embedded options")
});

/// Models Python knows, with what they are recommended for.
// shortcut: ignores MIRA_MODELS_JSON_PATH. Read it if an operator has a list.
pub(crate) static MODELS: LazyLock<Map<String, Value>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../src/mira/llm/models.json"))
        .expect("valid embedded models")
});

const EFFORTS: [(&str, &str); 6] = [
    ("off", "Off"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "XHigh"),
    ("max", "Max"),
];
const STYLES: [(&str, &str); 2] = [("chat", "Chat Completions"), ("responses", "Responses API")];

/// The first value that breaks a limit, as its path and the reason.
fn problem(value: &Value, limits: &Value, path: &str) -> Option<(String, String)> {
    let bad = |reason: String| Some((path.to_owned(), reason));
    match limits["type"].as_str() {
        Some("integer") if !value.is_i64() => return bad("must be a whole number".into()),
        Some("number") if !value.is_number() => return bad("must be a number".into()),
        Some("boolean") if !value.is_boolean() => return bad("must be true or false".into()),
        Some("string") if !value.is_string() => return bad("must be text".into()),
        Some("array") if !value.is_array() => return bad("must be a list".into()),
        Some("object") if !value.is_object() => return bad("must be a section".into()),
        _ => {}
    }
    if let Some(n) = value.as_f64() {
        if limits["minimum"].as_f64().is_some_and(|min| n < min) {
            return bad(format!("must be ≥ {}", limits["minimum"]));
        }
        if limits["maximum"].as_f64().is_some_and(|max| n > max) {
            return bad(format!("must be ≤ {}", limits["maximum"]));
        }
    }
    if let (Some(text), Some(max)) = (value.as_str(), limits["maxLength"].as_u64())
        && text.trim().chars().count() as u64 > max
    {
        return bad(format!("must have at most {max} characters"));
    }
    if let Some(allowed) = limits["enum"].as_array().filter(|all| !all.contains(value)) {
        let allowed: Vec<_> = allowed.iter().filter_map(Value::as_str).collect();
        return bad(format!("must be one of: {}", allowed.join(", ")));
    }
    let items = value.as_array().into_iter().flatten();
    if let Some(found) = items
        .enumerate()
        .find_map(|(i, item)| problem(item, &limits["items"], &format!("{path}.{i}")))
    {
        return Some(found);
    }
    // Python ignores names it does not know.
    value.as_object()?.iter().find_map(|(key, value)| {
        let limits = limits["fields"].get(key).unwrap_or(&limits["values"]);
        problem(value, limits, &format!("{path}.{key}"))
    })
}

/// The review settings in effect, before the checks.
fn effective(document: &Value, overrides: &Value) -> Value {
    let mut all = OPTIONS["defaults"].clone();
    for source in [document, overrides] {
        for section in ["filter", "review"] {
            if let Some(values) = source.get(section).filter(|v| !v.is_null()) {
                merge(&mut all[section], values.clone());
            }
        }
    }
    all
}

async fn overrides(store: &Store) -> Result<Value> {
    let stored = store.setting(OVERRIDES).await?.unwrap_or_default();
    let stored: Option<Value> = serde_json::from_str(&stored).ok();
    Ok(stored.filter(Value::is_object).unwrap_or(json!({})))
}

async fn settings(State(app): State<App>) -> Reply {
    let overrides = overrides(store(&app)?).await?;
    let effective = effective(&app.document, &overrides);
    Ok(Json(json!({"overrides":overrides,"effective":effective})).into_response())
}

/// Python explains these inline, next to the field.
fn explain(detail: Value) -> Reply {
    Ok((StatusCode::BAD_REQUEST, Json(json!({"detail":detail}))).into_response())
}

/// What Python checks beyond the type of a value.
fn repository_names(overrides: &Value) -> Option<String> {
    let names = overrides["filter"]["allowed_base_branch_overrides"].as_object()?;
    names
        .keys()
        .find(|name| {
            let bad = |part: &str| part.is_empty() || part.contains(char::is_whitespace);
            !name.contains('/') || name.split('/').any(bad)
        })
        .cloned()
}

#[derive(Deserialize)]
struct Overrides {
    overrides: Map<String, Value>,
}

async fn save_settings(State(app): State<App>, Body(body): Body<Overrides>) -> Reply {
    let other: Vec<_> = body
        .overrides
        .keys()
        .filter(|key| !matches!(&***key, "filter" | "review"))
        .collect();
    if !other.is_empty() {
        return explain(json!(format!(
            "Override sections not allowed: {other:?}. Permitted: filter, review."
        )));
    }
    let overrides = Value::Object(body.overrides);
    let merged = effective(&app.document, &overrides);
    for section in ["filter", "review"] {
        // Python fails on these, but merging would hide them.
        let null = overrides.get(section).is_some_and(Value::is_null);
        let value = if null { &Value::Null } else { &merged[section] };
        if let Some((field, message)) = problem(value, &OPTIONS["limits"][section], section) {
            return explain(json!({"field":field,"message":message}));
        }
    }
    if let Some(name) = repository_names(&merged) {
        return explain(json!({"field":"filter.allowed_base_branch_overrides",
            "message":format!("{name:?} must be owner/repo")}));
    }
    // Reviews here must be able to use them too.
    let mut document = app.document.clone();
    document["filter"] = merged["filter"].clone();
    document["review"] = merged["review"].clone();
    if let Err(reason) = Settings::new(&document, app.model.clone(), app.publish) {
        return explain(json!({"message":reason}));
    }
    save(store(&app)?, &[(OVERRIDES, overrides.to_string())]).await?;
    app.settings("").await;
    done()
}

pub(crate) async fn save(store: &Store, values: &[(&str, String)]) -> Result<()> {
    let (keys, values): (Vec<_>, Vec<_>) = values
        .iter()
        // PostgreSQL text cannot hold NUL.
        .map(|(key, value)| (key.to_string(), crate::store::text(value)))
        .unzip();
    let query = query(
        "INSERT INTO settings (key, value) SELECT * FROM unnest($1::text[], $2::text[]) \
         ON CONFLICT (key) DO UPDATE SET value=EXCLUDED.value",
    );
    let query = query.bind(keys).bind(values);
    read(query.execute(&store.pool)).await.map(|_| ())
}

/// OpenRouter treats `a-4-5` and `a-4.5` as the same model.
fn same(name: &str) -> String {
    name.to_lowercase().replace('.', "-")
}

/// The choices for a purpose, the recommended ones first.
fn choices(openrouter: bool, listed: Option<&[(String, String)]>, purpose: &str) -> Vec<Value> {
    let contains = |list: &Value| {
        list.as_array()
            .is_some_and(|l| l.iter().any(|p| p == purpose))
    };
    let mut found: Vec<(bool, String, String)> = vec![];
    // The names in Python's table are OpenRouter's. Others list their own.
    if openrouter || listed.is_none() {
        for (name, model) in MODELS.iter() {
            let elsewhere = matches!(model["provider"].as_str(), Some("bedrock" | "codex-cli"));
            if !name.starts_with('_') && !elsewhere && contains(&model["purposes"]) {
                let label = model["label"].as_str().unwrap_or(name);
                found.push((
                    contains(&model["recommended_for"]),
                    label.into(),
                    name.clone(),
                ));
            }
        }
    }
    let known: Vec<_> = found.iter().map(|(_, _, name)| same(name)).collect();
    for (name, label) in listed.into_iter().flatten() {
        if !known.contains(&same(name)) {
            found.push((false, label.clone(), name.clone()));
        }
    }
    found.sort_by_key(|(recommended, label, _)| (!recommended, label.to_lowercase()));
    found
        .into_iter()
        .map(|(recommended, label, name)| {
            json!({"value":name,"label":label,"recommended":recommended})
        })
        .collect()
}

/// A temperature the indexer accepts: a number from zero, or `omit`.
pub(crate) fn temperature(value: &Value) -> Option<Value> {
    match value.as_f64() {
        Some(n) if n >= 0.0 => Some(json!(n)),
        _ if value == "omit" => Some(value.clone()),
        _ => None,
    }
}

async fn models(State(app): State<App>) -> Reply {
    let store = store(&app)?;
    let mut stored = HashMap::new();
    for key in [
        "indexing_model",
        "review_model",
        "security_model",
        "indexing_temperature",
        "review_thinking_mode",
        "api_style",
    ] {
        let value = store.setting(key).await?.unwrap_or_default();
        stored.insert(key, value);
    }
    let llm = &app.document["llm"];
    let config = |key: &str| llm[key].as_str().filter(|s| !s.is_empty());
    let model = config("model").unwrap_or_default();
    let first = |keys: &[Option<&str>]| -> String {
        let found = keys.iter().flatten().find(|s| !s.is_empty());
        found.copied().unwrap_or(model).to_owned()
    };
    let set = |key: &str| Some(&*stored[key]);
    let source = |key: &str| {
        if stored[key].is_empty() {
            "config"
        } else {
            "dashboard"
        }
    };
    let (indexing, review) = (config("indexing_model"), config("review_model"));
    let security = config("security_model");
    let saved = serde_json::from_str(&stored["indexing_temperature"])
        .ok()
        .and_then(|value: Value| temperature(&value));
    let deployed = temperature(&llm["indexing_temperature"]).unwrap_or(json!(0.0));
    let style = Some(&*stored["api_style"]).filter(|s| STYLES.iter().any(|(value, _)| value == s));
    let openrouter = app.model.is_openrouter();
    let listed = app.model.catalog().await;
    let choices = |purpose| choices(openrouter, listed.as_deref(), purpose);
    let options = |all: &[(&str, &str)]| -> Vec<Value> {
        all.iter()
            .map(|(value, label)| json!({"value":value,"label":label,"recommended":false}))
            .collect()
    };
    let effort = first(&[
        set("review_thinking_mode"),
        config("review_reasoning_effort"),
        Some("medium"),
    ]);
    let body = json!({
        "indexing_model": first(&[set("indexing_model"), indexing]),
        "review_model": first(&[set("review_model"), review]),
        "security_model": first(&[set("security_model"), security, set("review_model"), review]),
        "indexing_source": source("indexing_model"),
        "review_source": source("review_model"),
        "security_source": source("security_model"),
        "config_indexing_model": first(&[indexing]),
        "config_review_model": first(&[review]),
        "config_security_model": first(&[security, review]),
        "indexing_temperature_source": if saved.is_some() { "dashboard" } else { "config" },
        "indexing_temperature": saved.unwrap_or(deployed.clone()),
        "config_indexing_temperature": deployed,
        "backend": if openrouter { "openrouter" } else { "openai-compatible" },
        "indexing_options": choices("indexing"),
        "review_options": choices("review"),
        "security_options": choices("review"),
        "review_thinking_mode": effort,
        "thinking_options": options(&EFFORTS),
        "api_style": style.unwrap_or("chat"),
        "api_style_options": options(&STYLES),
    });
    Ok(Json(body).into_response())
}

fn off() -> String {
    "off".into()
}

fn chat() -> String {
    "chat".into()
}

#[derive(Deserialize)]
struct Models {
    indexing_model: String,
    review_model: String,
    #[serde(default)]
    security_model: String,
    #[serde(default = "off")]
    review_thinking_mode: String,
    #[serde(default = "chat")]
    api_style: String,
    /// Tells a temperature that is null from one that was not sent.
    #[serde(flatten)]
    rest: HashMap<String, Value>,
}

async fn save_models(
    State(app): State<App>,
    Extension(user): Extension<User>,
    Body(body): Body<Models>,
) -> Reply {
    let fail = |status, reason: String| Err(Failure(status, "detail", reason));
    if !user.admin {
        return fail(StatusCode::FORBIDDEN, "Admin access required".into());
    }
    let (effort, style) = (body.review_thinking_mode, body.api_style);
    if !EFFORTS.iter().any(|(value, _)| *value == effort) {
        let reason = format!("{effort:?} is not a valid thinking mode.");
        return fail(StatusCode::BAD_REQUEST, reason);
    }
    if !STYLES.iter().any(|(value, _)| *value == style) {
        let reason = format!("{style:?} is not a valid API style.");
        return fail(StatusCode::BAD_REQUEST, reason);
    }
    // Empty clears a choice, so the deployment's applies again.
    let style = if style == "chat" {
        String::new()
    } else {
        style
    };
    let mut values = vec![
        ("indexing_model", body.indexing_model.trim().into()),
        ("review_model", body.review_model.trim().into()),
        ("security_model", body.security_model.trim().into()),
        ("review_thinking_mode", effort),
        ("api_style", style),
        ("setup_complete", "true".into()),
    ];
    match body.rest.get("indexing_temperature") {
        None => {}
        Some(Value::Null) => values.push(("indexing_temperature", String::new())),
        Some(value) => match temperature(value) {
            Some(value) => values.push(("indexing_temperature", value.to_string())),
            None => {
                let reason = "indexing_temperature must be a number from 0, or \"omit\"";
                return fail(StatusCode::UNPROCESSABLE_ENTITY, reason.into());
            }
        },
    }
    save(store(&app)?, &values).await?;
    app.settings("").await;
    done()
}

/// Only for admins.
pub(crate) fn routes() -> Router<App> {
    Router::new().route("/api/admin/settings", get(settings).put(save_settings))
}

pub(crate) fn model_routes() -> Router<App> {
    Router::new().route("/api/settings/models", get(models).put(save_models))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_breaks_a_limit() {
        let check = |overrides: Value| {
            let all = effective(&Value::Null, &overrides);
            ["filter", "review"]
                .iter()
                .find_map(|s| problem(&all[s], &OPTIONS["limits"][s], s))
                .map(|(field, _)| field)
        };
        assert_eq!(check(json!({})), None);
        assert_eq!(check(json!({"filter":{"unknown":[1]}})), None);
        for (overrides, field) in [
            (json!({"filter":3}), "filter"),
            (json!({"filter":{"max_comments":0}}), "filter.max_comments"),
            (
                json!({"filter":{"max_comments":1.5}}),
                "filter.max_comments",
            ),
            (
                json!({"filter":{"blocked_authors":["a",1]}}),
                "filter.blocked_authors.1",
            ),
            (
                json!({"filter":{"category_confidence_thresholds":{"bug":"x"}}}),
                "filter.category_confidence_thresholds.bug",
            ),
            (json!({"review":{"pr_summary":"no"}}), "review.pr_summary"),
            (
                json!({"review":{"overlap":{"max_candidates":0}}}),
                "review.overlap.max_candidates",
            ),
            (
                json!({"review":{"custom_instructions":"é".repeat(4001)}}),
                "review.custom_instructions",
            ),
        ] {
            assert_eq!(check(overrides).as_deref(), Some(field));
        }
    }

    #[test]
    fn an_endpoint_lists_its_own_models() {
        let listed = [("b".into(), "B".into()), ("a".into(), "a".into())];
        let names = |found: Vec<Value>| -> Vec<String> {
            let names = found.iter().filter_map(|m| m["value"].as_str());
            names.map(Into::into).collect()
        };
        assert_eq!(names(choices(false, Some(&listed), "review")), ["a", "b"]);
        let known = names(choices(false, None, "review"));
        assert!(!known.is_empty());
        let same = [(known[0].replace('.', "-"), "Copy".into())];
        assert_eq!(names(choices(true, Some(&same), "review")), known);
    }
}
