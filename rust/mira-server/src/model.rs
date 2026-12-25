//! OpenAI-compatible Chat Completions. No implicit network endpoint.
use crate::{Result, base_url, limited_body};
use mira_core::confidence::Score;
use mira_core::review::{Message, Outcome, Pass, Plan, review_object};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

/// Output budget for one more try after a reply was cut off.
const RETRY_TOKENS: u32 = 16384;
/// As in Python.
const WALKTHROUGH_ATTEMPTS: u32 = 3;

/// Python's table of provider quirks, matched by endpoint.
// shortcut: only the thinking fields are used. Port the headers, model prefixes
// and token field too when hosted providers need to work.
static PROVIDERS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../src/mira/llm/providers.json"))
        .expect("valid embedded providers")
});

#[derive(Clone, Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    base_url: String,
    model: String,
    review_model: Option<String>,
    security_model: Option<String>,
    review_reasoning_effort: Option<String>,
    api_key_env: String,
    temperature: f64,
    max_tokens: u32,
    request_timeout: u64,
    max_retries: u32,
    retry_min_wait: u64,
    retry_max_wait: u64,
    provider: String,
    api_style: String,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            model: String::new(),
            review_model: None,
            security_model: None,
            review_reasoning_effort: None,
            api_key_env: String::new(),
            temperature: 0.2,
            max_tokens: 16384,
            request_timeout: 120,
            max_retries: 3,
            retry_min_wait: 2,
            retry_max_wait: 30,
            provider: "openai".into(),
            api_style: "chat".into(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Model {
    settings: Settings,
    url: String,
    key: Option<String>,
    http: Client,
    provider: &'static Value,
    /// Models and efforts the endpoint refused, so each is only tried once.
    refused: Arc<Mutex<HashSet<(String, String)>>>,
}

#[derive(Default, Serialize)]
pub(crate) struct Usage {
    prompt_tokens: AtomicU64,
    completion_tokens: AtomicU64,
    attempts: AtomicU64,
}

/// A model request of the review without a usable reply.
pub(crate) struct Failure {
    pub stage: &'static str,
    /// Counted from one within the stage.
    pub chunk: usize,
    pub paths: Vec<String>,
    pub reason: String,
}

pub(crate) struct Report {
    pub outcome: Outcome,
    pub usage: Usage,
    pub errors: Vec<Value>,
    pub failures: Vec<Failure>,
    pub described: Description,
}

/// What the pull request does, and how safe the model thinks it is.
#[derive(Default)]
pub(crate) struct Description {
    pub summary: Option<String>,
    pub score: Option<Score>,
    pub label: String,
    pub reason: String,
}

impl Description {
    fn parse(content: &str) -> Self {
        let data = review_object(content).unwrap_or_default();
        let score = &data["confidence_score"];
        // One line each, to stay inside their markup.
        let text = |key: &str| {
            let text = score[key].as_str().unwrap_or_default();
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            text.chars().take(500).collect()
        };
        Self {
            summary: data["summary"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(2000).collect()),
            score: serde_json::from_value(score["score"].clone()).ok(),
            label: text("label"),
            reason: text("reason"),
        }
    }
}

fn extend(body: &mut Value, extra: &Value) {
    for (key, value) in extra.as_object().into_iter().flatten() {
        body[key] = value.clone();
    }
}

impl Usage {
    pub fn tokens(&self) -> u64 {
        self.prompt_tokens.load(Relaxed) + self.completion_tokens.load(Relaxed)
    }
}

impl Model {
    pub fn new(mut settings: Settings, http: Client) -> Result<Self> {
        if settings.provider != "openai" || settings.api_style != "chat" {
            return Err("this preview requires llm.provider=openai and llm.api_style=chat");
        }
        let url = format!("{}/chat/completions", base_url(&settings.base_url)?);
        if let Some(model) = settings
            .review_model
            .take()
            .filter(|s| !s.trim().is_empty())
        {
            settings.model = model;
        }
        if settings.model.trim().is_empty() {
            return Err("set llm.model or llm.review_model");
        }
        if settings.request_timeout == 0
            || settings.max_retries == 0
            || settings.max_tokens == 0
            || !settings.temperature.is_finite()
        {
            return Err("invalid model settings");
        }
        let key = if settings.api_key_env.is_empty() {
            None
        } else {
            Some(
                std::env::var(&settings.api_key_env)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .ok_or("missing model API key")?,
            )
        };
        let endpoint = settings.base_url.trim_end_matches('/');
        let provider = PROVIDERS
            .as_object()
            .and_then(|all| all.values().find(|p| p["base_url"] == endpoint))
            .unwrap_or(&Value::Null);
        Ok(Self {
            settings,
            url,
            key,
            http,
            provider,
            refused: Arc::default(),
        })
    }

    /// Apply the dashboard's choices. Empty means unset.
    pub fn with(mut self, name: &str, security: &str, effort: &str) -> Self {
        if !name.is_empty() {
            self.settings.model = name.into();
        }
        if !security.is_empty() {
            self.settings.security_model = Some(security.into());
        }
        if !effort.is_empty() {
            self.settings.review_reasoning_effort = Some(effort.into());
        }
        self
    }

    /// How hard to think. Defaults to medium, as in Python.
    fn effort(&self) -> Option<&str> {
        let effort = self.settings.review_reasoning_effort.as_deref();
        let effort = effort.filter(|s| !s.is_empty()).unwrap_or("medium");
        (effort != "off").then_some(effort)
    }

    /// The request without thinking, using the provider's switch if it has one.
    fn plain(&self, body: &Value) -> Value {
        let mut body = body.clone();
        // A refusal covers the switch too, unless it is a separate field.
        let model = &self.settings.model;
        if self.provider["reasoning_on_payload"].is_object()
            || !self.refused.lock().unwrap().iter().any(|(m, _)| m == model)
        {
            extend(&mut body, &self.provider["reasoning_off_payload"]);
        }
        body
    }

    fn thinking(&self, body: &Value, effort: &str) -> Value {
        let mut body = body.clone();
        let mapped = self.provider["reasoning_effort_map"][effort].as_str();
        body["reasoning_effort"] = json!(mapped.unwrap_or(effort));
        extend(&mut body, &self.provider["reasoning_on_payload"]);
        // Some models refuse a custom temperature while thinking.
        body.as_object_mut().unwrap().remove("temperature");
        body
    }

    pub fn name(&self) -> &str {
        &self.settings.model
    }

    /// The model for the security pass, and the review model to fall back to if
    /// they differ. Neither uses the configured temperature.
    fn security(&self) -> (Self, Option<Self>) {
        let mut review = self.clone();
        review.settings.temperature = 0.0;
        let name = self.settings.security_model.as_deref().unwrap_or_default();
        if name.trim().is_empty() || name == self.name() {
            return (review, None);
        }
        let mut model = review.clone();
        model.settings.model = name.into();
        (model, Some(review))
    }

    /// `gated` means that a review without a score fails its check.
    pub async fn review(
        &self,
        plan: Plan,
        walkthrough: bool,
        gated: bool,
        usage: Usage,
    ) -> Result<Report> {
        let prompt = if walkthrough && plan.requests().len() > 0 {
            Some(plan.walkthrough_messages()?)
        } else {
            None
        };
        let critic = plan.critic();
        let passes = plan.passes();
        let (security, fallback) = self.security();
        let reasons: Vec<OnceLock<String>> = passes.iter().map(|_| OnceLock::new()).collect();
        let mut outcome = plan
            .execute(
                |index, messages| {
                    let (failure, usage) = (&reasons[index], &usage);
                    let pass = passes[index].0;
                    let (security, fallback) = (&security, &fallback);
                    async move {
                        let reply = match (pass, fallback) {
                            (Pass::Review, _) => self.chunk(messages, usage, None).await,
                            (Pass::Dependency, _) => self.chunk(messages, usage, Some(0.0)).await,
                            (Pass::Security, None) => security.chunk(messages, usage, None).await,
                            (Pass::Security, Some(fallback)) => {
                                match security.chunk(messages.clone(), usage, None).await {
                                    Err(_) => fallback.chunk(messages, usage, None).await,
                                    reply => reply,
                                }
                            }
                        };
                        match reply {
                            Ok(content) => Ok(Some(content)),
                            Err(reason) => {
                                failure.get_or_init(|| reason);
                                Ok(None)
                            }
                        }
                    }
                },
                None,
            )
            .await?;
        let mut failures = vec![];
        let mut previous = None;
        let mut chunk = 0;
        for ((pass, paths), reason) in passes.into_iter().zip(reasons) {
            chunk = if previous == Some(pass) { chunk + 1 } else { 1 };
            previous = Some(pass);
            if let Some(reason) = reason.into_inner() {
                failures.push(Failure {
                    stage: match pass {
                        Pass::Review => "review",
                        Pass::Security => "security",
                        Pass::Dependency => "dependency",
                    },
                    chunk,
                    paths,
                    reason,
                });
            }
        }
        let mut errors: Vec<Value> = failures
            .iter()
            .map(|f| json!({"stage":f.stage,"chunk":f.chunk,"reason":f.reason}))
            .collect();
        // Do not exceed the per-review chunk limit by running an extra request
        // alongside the chunk pass.
        // shortcut: also grades findings already open on GitHub, which are only
        // dropped later. Load the threads first if repeat reviews cost too much.
        if let Some(critic) = critic
            && let Some(messages) = critic.messages(&outcome.comments)
        {
            let reply = self.complete(messages, &usage, Some(0.0), true).await;
            // A failed check says nothing about the findings, so keep them all.
            if let Err(reason) =
                reply.and_then(|s| critic.apply(&s, &mut outcome).map_err(Into::into))
            {
                errors.push(json!({"stage":"self_critique","reason":reason}));
            }
        }
        // A fully failed review needs no walkthrough.
        let mut described = Description::default();
        if let Some(messages) = prompt
            && outcome.failed_chunks < outcome.total_chunks
        {
            let (found, error) = self.describe(messages, &usage, gated).await;
            described = found;
            if let Some(reason) = error {
                errors.push(json!({"stage":"walkthrough","reason":reason}));
            }
        }
        Ok(Report {
            outcome,
            usage,
            errors,
            failures,
            described,
        })
    }

    /// Models sometimes leave out a field, so ask again and say what is wrong.
    /// A missing score is only worth it if it fails the check. The last reply
    /// counts even if it is incomplete.
    async fn describe(
        &self,
        messages: Vec<Message>,
        usage: &Usage,
        gated: bool,
    ) -> (Description, Option<String>) {
        let mut wrong = None;
        for attempt in 1.. {
            let mut messages = messages.clone();
            if let Some(wrong) = wrong {
                messages.push(Message {
                    role: "user",
                    content: format!(
                        "The previous walkthrough response was invalid: {wrong}. Return the JSON object again with every field filled: a non-empty `summary` (2-4 sentences), `change_groups`, `confidence_score` and `effort`."
                    ),
                });
            }
            let content = match self.complete(messages, usage, None, true).await {
                Ok(content) => content,
                Err(reason) => return (Description::default(), Some(reason)),
            };
            let found = Description::parse(&content);
            let problem = if found.summary.is_none() {
                "missing summary"
            } else if found.score.is_none() {
                "missing or invalid score"
            } else {
                return (found, None);
            };
            if attempt == WALKTHROUGH_ATTEMPTS || (found.summary.is_some() && !gated) {
                return (found, Some(problem.into()));
            }
            wrong = Some(problem);
        }
        unreachable!()
    }

    async fn chunk(
        &self,
        mut messages: Vec<Message>,
        usage: &Usage,
        temperature: Option<f64>,
    ) -> std::result::Result<String, String> {
        if let Some(first) = messages.first_mut() {
            const OUTPUT: &str = "Return a JSON object with summary and a comments array. Each comment needs path, line, severity, category, title, body, confidence (0 to 1), existing_code and optional end_line and suggestion.";
            // The first system message is fixed text, with nothing from the PR.
            for tool in [
                "Use the `submit_review` tool to submit your findings. The tool schema defines the required structure.",
                "Use the `submit_review` tool.",
            ] {
                first.content = first.content.replacen(tool, OUTPUT, 1);
            }
        }
        let content = self.complete(messages, usage, temperature, true).await?;
        let parsed = review_object(&content).ok_or("invalid structured output")?;
        if !parsed["comments"].is_array() {
            return Err("missing comments array".into());
        }
        Ok(content)
    }

    // Only return locally constructed failure codes. Never log upstream bodies.
    /// Without a temperature this uses the review settings, including thinking.
    pub async fn complete(
        &self,
        mut messages: Vec<Message>,
        usage: &Usage,
        temperature: Option<f64>,
        json_mode: bool,
    ) -> std::result::Result<String, String> {
        let settings = &self.settings;
        if json_mode
            && let Some(last) = messages.last_mut()
            && !last.content.to_lowercase().contains("json")
        {
            last.content
                .push_str("\n\nRespond with a JSON object only. No markdown fences, no prose.");
        }
        let mut base = json!({"model":settings.model,"messages":messages,
            "temperature":temperature.unwrap_or(settings.temperature),"max_tokens":settings.max_tokens});
        if json_mode {
            base["response_format"] = json!({"type":"json_object"});
        }
        let key = |effort: &str| (settings.model.clone(), effort.to_owned());
        let mut effort = self
            .effort()
            .filter(|e| temperature.is_none() && !self.refused.lock().unwrap().contains(&key(e)));
        let mut body = match effort {
            Some(effort) => self.thinking(&base, effort),
            None => self.plain(&base),
        };
        let mut cut_off = false;
        let mut attempt = 0;
        let mut wait = settings.retry_min_wait.min(settings.retry_max_wait);
        loop {
            usage.attempts.fetch_add(1, Relaxed);
            let mut request = self
                .http
                .post(&self.url)
                .json(&body)
                .timeout(Duration::from_secs(settings.request_timeout));
            if let Some(key) = &self.key {
                request = request.bearer_auth(key)
            }
            let mut delay = wait;
            let failure;
            match request.send().await {
                Ok(response) if response.status().is_success() => {
                    let bytes = limited_body(response, 4 * 1024 * 1024).await?;
                    let Ok(data) = serde_json::from_slice::<Value>(&bytes) else {
                        return Err("invalid model response".into());
                    };
                    usage.prompt_tokens.fetch_add(
                        data["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
                        Relaxed,
                    );
                    usage.completion_tokens.fetch_add(
                        data["usage"]["completion_tokens"].as_u64().unwrap_or(0),
                        Relaxed,
                    );
                    let choice = &data["choices"][0];
                    let reason = choice["finish_reason"].as_str();
                    if reason == Some("length") && !cut_off {
                        cut_off = true;
                        // Thinking counts against the output budget. If it used
                        // nearly all of it, more room does not help.
                        let used = &data["usage"];
                        let thought = used["completion_tokens_details"]["reasoning_tokens"]
                            .as_u64()
                            .unwrap_or(0);
                        let total = used["completion_tokens"].as_u64().unwrap_or(0);
                        let stop = effort.is_some()
                            && thought > 0
                            && thought.saturating_mul(10) >= total.saturating_mul(9)
                            && self.provider["reasoning_off_payload"].is_object();
                        let raise = settings.max_tokens < RETRY_TOKENS;
                        if stop {
                            body = self.plain(&base);
                        }
                        if raise {
                            body["max_tokens"] = json!(RETRY_TOKENS);
                        }
                        if stop || raise {
                            continue;
                        }
                    }
                    if matches!(reason, Some("length" | "content_filter")) {
                        return Err("truncated or filtered model response".into());
                    }
                    let content = choice["message"]["content"]
                        .as_str()
                        .ok_or("missing model content")?;
                    return Ok(content.to_owned());
                }
                Ok(response) => {
                    let status = response.status();
                    failure = format!("model HTTP {}", status.as_u16());
                    if status == StatusCode::BAD_REQUEST
                        && let Some(refused) = effort
                    {
                        let bytes = limited_body(response, 1024 * 1024).await?;
                        let text = String::from_utf8_lossy(&bytes).to_lowercase();
                        if !text.contains("reasoning") {
                            return Err(failure);
                        }
                        eprintln!("Mira model refused thinking mode, continuing without it");
                        self.refused.lock().unwrap().insert(key(refused));
                        effort = None;
                        body = self.plain(&base);
                        continue;
                    }
                    if !status.is_server_error()
                        && !matches!(
                            status,
                            StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                        )
                    {
                        return Err(failure);
                    }
                    if let Some(retry) = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        if retry > settings.retry_max_wait {
                            return Err(failure);
                        }
                        delay = delay.max(retry);
                    }
                }
                Err(error) if error.is_connect() || error.is_timeout() => {
                    failure = if error.is_timeout() {
                        "model timeout"
                    } else {
                        "model connection failed"
                    }
                    .into();
                }
                Err(_) => return Err("model request failed".into()),
            }
            attempt += 1;
            if attempt == settings.max_retries {
                return Err(failure);
            }
            tokio::time::sleep(Duration::from_secs(delay)).await;
            wait = wait.saturating_mul(2).min(settings.retry_max_wait);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(base_url: &str, effort: &str) -> Model {
        let settings = Settings {
            base_url: base_url.into(),
            model: "m".into(),
            ..Settings::default()
        };
        Model::new(settings, Client::new())
            .unwrap()
            .with("", "", effort)
    }

    #[test]
    fn thinking_follows_the_provider() {
        let base = json!({"temperature":0.2});
        let send = |url: &str, effort: &str| {
            let model = model(url, effort);
            match model.effort() {
                Some(effort) => model.thinking(&base, effort),
                None => model.plain(&base),
            }
        };
        let local = "http://localhost:1/v1";
        assert_eq!(send(local, ""), json!({"reasoning_effort":"medium"}));
        assert_eq!(send(local, "max"), json!({"reasoning_effort":"max"}));
        assert_eq!(send(local, "off"), base);
        let router = "https://openrouter.ai/api/v1/";
        assert_eq!(send(router, "max"), json!({"reasoning_effort":"xhigh"}));
        assert_eq!(
            send(router, "off"),
            json!({"temperature":0.2,"reasoning":{"enabled":false}})
        );
        assert_eq!(
            send("https://api.deepseek.com", "medium"),
            json!({"reasoning_effort":"high","thinking":{"type":"enabled"}})
        );
    }

    #[test]
    fn a_refusal_covers_a_shared_switch() {
        for (url, expected) in [
            ("https://openrouter.ai/api/v1", json!({})),
            (
                "https://api.deepseek.com",
                json!({"thinking":{"type":"disabled"}}),
            ),
        ] {
            let model = model(url, "");
            let refused = ("m".into(), "medium".into());
            model.refused.lock().unwrap().insert(refused);
            assert_eq!(model.plain(&json!({})), expected);
        }
    }
}
