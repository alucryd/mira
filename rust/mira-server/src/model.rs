//! OpenAI-compatible Chat Completions. No implicit network endpoint.
use crate::{Result, base_url, limited_body};
use mira_core::confidence::Score;
use mira_core::review::{Message, Outcome, Plan, review_object};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

#[derive(Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    base_url: String,
    model: String,
    review_model: Option<String>,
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

pub(crate) struct Model {
    settings: Settings,
    url: String,
    key: Option<String>,
    http: Client,
}

#[derive(Default, Serialize)]
pub(crate) struct Usage {
    prompt_tokens: AtomicU64,
    completion_tokens: AtomicU64,
    attempts: AtomicU64,
}

pub(crate) struct Report {
    pub outcome: Outcome,
    pub usage: Usage,
    pub errors: Vec<Value>,
    pub chunk_paths: Vec<Vec<String>>,
    pub summary: Option<String>,
    pub score: Option<Score>,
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
        Ok(Self {
            settings,
            url,
            key,
            http,
        })
    }

    pub fn name(&self) -> &str {
        &self.settings.model
    }

    pub async fn review(&self, plan: Plan, walkthrough: bool, usage: Usage) -> Result<Report> {
        let prompt = if walkthrough && plan.requests().len() > 0 {
            Some(plan.walkthrough_messages()?)
        } else {
            None
        };
        let chunk_paths = plan.chunk_paths();
        let failures: Vec<OnceLock<String>> = (0..plan.requests().len())
            .map(|_| OnceLock::new())
            .collect();
        let outcome = plan
            .execute(
                |index, messages| {
                    let call = self.chunk(messages, &usage);
                    let failure = &failures[index];
                    async move {
                        match call.await {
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
        let mut errors: Vec<Value> = failures
            .into_iter()
            .enumerate()
            .filter_map(|(i, failure)| {
                failure
                    .into_inner()
                    .map(|reason| json!({"chunk":i+1, "reason":reason}))
            })
            .collect();
        // Do not exceed the per-review chunk limit by running an extra request
        // alongside the chunk pass. A fully failed review needs no walkthrough.
        let mut summary = None;
        let mut score = None;
        if let Some(messages) = prompt
            && outcome.failed_chunks < outcome.total_chunks
        {
            match self
                .complete(messages, &usage, self.settings.temperature)
                .await
            {
                Ok(content) => {
                    let data = review_object(&content).unwrap_or_default();
                    summary = data["summary"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.chars().take(2000).collect());
                    score = serde_json::from_value(data["confidence_score"]["score"].clone()).ok();
                    if score.is_none() {
                        errors.push(
                            json!({"stage":"walkthrough","reason":"missing or invalid score"}),
                        );
                    }
                }
                Err(reason) => errors.push(json!({"stage":"walkthrough","reason":reason})),
            }
        }
        Ok(Report {
            outcome,
            usage,
            errors,
            chunk_paths,
            summary,
            score,
        })
    }

    /// A deterministic yes or no question about earlier findings.
    pub async fn verify(
        &self,
        messages: &[Message],
        usage: &Usage,
    ) -> std::result::Result<String, String> {
        self.complete(messages.to_vec(), usage, 0.0).await
    }

    async fn chunk(
        &self,
        mut messages: Vec<Message>,
        usage: &Usage,
    ) -> std::result::Result<String, String> {
        if let Some(first) = messages.first_mut() {
            first.content=first.content.replacen(
                "Use the `submit_review` tool to submit your findings. The tool schema defines the required structure.",
                "Return a JSON object with summary and a comments array. Each comment needs path, line, severity, category, title, body, confidence (0 to 1), existing_code and optional end_line and suggestion.",1);
        }
        let content = self
            .complete(messages, usage, self.settings.temperature)
            .await?;
        let parsed = review_object(&content).ok_or("invalid structured output")?;
        if !parsed["comments"].is_array() {
            return Err("missing comments array".into());
        }
        Ok(content)
    }

    // Only return locally constructed failure codes. Never log upstream bodies.
    async fn complete(
        &self,
        mut messages: Vec<Message>,
        usage: &Usage,
        temperature: f64,
    ) -> std::result::Result<String, String> {
        let settings = &self.settings;
        if let Some(last) = messages.last_mut()
            && !last.content.to_lowercase().contains("json")
        {
            last.content
                .push_str("\n\nRespond with a JSON object only. No markdown fences, no prose.");
        }
        let body = json!({"model":settings.model,"messages":messages,
            "temperature":temperature,"max_tokens":settings.max_tokens,
            "response_format":{"type":"json_object"}});
        let mut wait = settings.retry_min_wait.min(settings.retry_max_wait);
        for attempt in 0..settings.max_retries {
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
                    if matches!(
                        choice["finish_reason"].as_str(),
                        Some("length" | "content_filter")
                    ) {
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
            if attempt + 1 == settings.max_retries {
                return Err(failure);
            }
            tokio::time::sleep(Duration::from_secs(delay)).await;
            wait = wait.saturating_mul(2).min(settings.retry_max_wait);
        }
        Err("no model attempts configured".into())
    }
}
