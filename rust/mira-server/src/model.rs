//! OpenAI-compatible Chat Completions. No implicit network endpoint.
use crate::{
    Result,
    admin::{MODELS, temperature},
    base_url, limited_body,
};
use mira_core::confidence::Score;
use mira_core::review::{ChangedFile, Message, Outcome, Pass, Plan, diagram, review_object};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Output budget for one more try after a reply was cut off.
const RETRY_TOKENS: u32 = 16384;
/// Output budget if an endpoint refuses ours without naming a usable limit.
const FLOOR_TOKENS: u32 = 4096;
/// As in Python.
const WALKTHROUGH_ATTEMPTS: u32 = 3;

/// Python's table of provider quirks, matched by endpoint.
// shortcut: ignores MIRA_PROVIDERS_JSON_PATH and the table's key variables. Read
// the former if an operator needs their own table.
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
    indexing_model: Option<String>,
    /// A number, or "omit" for models that refuse one.
    indexing_temperature: Value,
    #[serde(skip)]
    omit_temperature: bool,
    fallback_model: Option<String>,
    prompt_caching: bool,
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
            indexing_model: None,
            indexing_temperature: json!(0.0),
            omit_temperature: false,
            fallback_model: None,
            prompt_caching: true,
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
    /// Lower output budgets that endpoints asked for, by model.
    budgets: Arc<Mutex<HashMap<String, u32>>>,
    /// Models the endpoint offers and when we asked, for the dashboard.
    catalog: Arc<tokio::sync::Mutex<Option<(Instant, Catalog)>>>,
}

/// Names and labels, or nothing if the endpoint did not say.
type Catalog = Option<Arc<[(String, String)]>>;

/// Why a request failed. Only locally constructed reasons, never upstream text.
struct Refusal {
    reason: String,
    /// The endpoint refused the request itself, so another model will not help.
    definitive: bool,
}

impl<T: Into<String>> From<T> for Refusal {
    fn from(reason: T) -> Self {
        Self {
            reason: reason.into(),
            definitive: false,
        }
    }
}

/// The budget an endpoint's error names: its largest number below ours. An
/// error about the context names the whole window, so take off the prompt.
fn named_budget(error: &str, prompt: usize, current: u32) -> Option<u32> {
    let error = error.replace(',', "").to_lowercase();
    let mut limit = error
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter_map(|word| word.parse::<u32>().ok())
        .filter(|n| *n < current)
        .max()?;
    if error.contains("context") || error.contains("input") {
        limit = limit.saturating_sub(u32::try_from(prompt / 3).ok()?);
    }
    (limit >= FLOOR_TOKENS).then_some(limit)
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
    /// Checked, so that GitHub can show it.
    pub diagram: Option<String>,
    pub changes: Vec<ChangedFile>,
    /// Level, label and minutes, only for the command line.
    pub effort: Value,
}

/// One line, to stay inside the surrounding markup.
fn line(value: &Value) -> String {
    let text = value.as_str().unwrap_or_default();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text.chars().take(500).collect()
}

fn changes(groups: &Value) -> Vec<ChangedFile> {
    let mut changes = vec![];
    for group in groups.as_array().into_iter().flatten() {
        let label = line(&group["label"]);
        for file in group["files"].as_array().into_iter().flatten() {
            let path = line(&file["path"]);
            if path.is_empty() {
                continue;
            }
            let kind = line(&file["change_type"]).to_uppercase();
            changes.push(ChangedFile {
                group: if label.is_empty() {
                    "General".into()
                } else {
                    label.clone()
                },
                path,
                kind: match &*kind {
                    "ADDED" | "DELETED" | "RENAMED" => kind,
                    _ => "MODIFIED".into(),
                },
                description: line(&file["description"]),
            });
        }
    }
    changes
}

impl Description {
    /// As Python's command line prints it.
    pub fn json(&self) -> Value {
        let Some(summary) = &self.summary else {
            return Value::Null;
        };
        let mut groups: Vec<(&str, Vec<Value>)> = vec![];
        for file in &self.changes {
            let entry = json!({"path":file.path,"change_type":file.kind.to_lowercase(),
                "description":file.description});
            match groups.iter_mut().find(|(label, _)| *label == file.group) {
                Some((_, files)) => files.push(entry),
                None => groups.push((&file.group, vec![entry])),
            }
        }
        let groups = groups
            .iter()
            .map(|(label, files)| json!({"label":label,"files":files}));
        json!({"summary":summary,"change_groups":groups.collect::<Vec<_>>(),
            "effort":self.effort,"sequence_diagram":self.diagram})
    }

    fn parse(content: &str) -> Self {
        let data = review_object(content).unwrap_or_default();
        let score = &data["confidence_score"];
        Self {
            summary: data["summary"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(2000).collect()),
            score: serde_json::from_value(score["score"].clone()).ok(),
            label: line(&score["label"]),
            reason: line(&score["reason"]),
            diagram: data["sequence_diagram"].as_str().and_then(diagram),
            changes: changes(&data["change_groups"]),
            effort: match &data["effort"] {
                Value::Object(effort) => json!({
                    "level":effort.get("level").and_then(Value::as_i64).unwrap_or(3),
                    "label":effort.get("label").map_or("Moderate".into(), line),
                    "minutes":effort.get("minutes").and_then(Value::as_i64).unwrap_or(15),
                }),
                _ => Value::Null,
            },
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
        // Without its own model, indexing uses the general one.
        if settings
            .indexing_model
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            settings.indexing_model = Some(settings.model.clone());
        }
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
            || temperature(&settings.indexing_temperature).is_none()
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
            budgets: Arc::default(),
            catalog: Arc::default(),
        })
    }

    /// OpenRouter routes on the vendor in a model's name.
    pub fn is_openrouter(&self) -> bool {
        self.provider["model_prefix"] == "keep"
    }

    /// The endpoint's models. Asks again after an hour, or a minute if it failed.
    pub async fn catalog(&self) -> Catalog {
        let mut cached = self.catalog.lock().await;
        if let Some((asked, models)) = &*cached {
            let keep = if models.is_some() { 3600 } else { 60 };
            if asked.elapsed() < Duration::from_secs(keep) {
                return models.clone();
            }
        }
        let models = match self.list().await {
            Ok(models) => Some(models.into()),
            Err(reason) => {
                eprintln!("Mira could not list the models: {reason}");
                None
            }
        };
        *cached = Some((Instant::now(), models.clone()));
        models
    }

    async fn list(&self) -> Result<Vec<(String, String)>> {
        let url = format!("{}/models", self.settings.base_url.trim_end_matches('/'));
        let mut request = self.http.get(url).timeout(Duration::from_secs(10));
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.map_err(|_| "request failed")?;
        if !response.status().is_success() {
            return Err("the endpoint refused");
        }
        let body = limited_body(response, 16 * 1024 * 1024).await?;
        let body: Value = serde_json::from_slice(&body).map_err(|_| "invalid reply")?;
        let models = body["data"].as_array().ok_or("invalid reply")?;
        // Reviews need tools. Only OpenRouter says which models have them.
        let usable = |m: &&Value| {
            let tools = m["supported_parameters"].as_array();
            !self.is_openrouter() || tools.is_some_and(|t| t.iter().any(|p| p == "tools"))
        };
        let models = models.iter().filter(usable).filter_map(|m| {
            let name = m["id"].as_str()?;
            let label = m["name"].as_str().filter(|s| !s.is_empty());
            Some((name.to_owned(), label.unwrap_or(name).to_owned()))
        });
        Ok(models.collect())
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

    pub fn with_indexing(mut self, name: &str, stored: &str) -> Self {
        if !name.is_empty() {
            self.settings.indexing_model = Some(name.into());
        }
        let stored = serde_json::from_str(stored).ok();
        if let Some(value) = stored.and_then(|value| temperature(&value)) {
            self.settings.indexing_temperature = value;
        }
        self
    }

    /// The model for the code index. It does not think, and has room to
    /// describe several files.
    pub fn indexing(&self) -> Self {
        let mut model = self.clone();
        let settings = &mut model.settings;
        let name = settings.indexing_model.take();
        if let Some(name) = name.filter(|s| !s.trim().is_empty()) {
            settings.model = name;
        }
        settings.review_reasoning_effort = Some("off".into());
        settings.temperature = settings.indexing_temperature.as_f64().unwrap_or_default();
        settings.omit_temperature = settings.indexing_temperature == "omit";
        let known = MODELS.get(&settings.model);
        let most = known.and_then(|m| m["max_output_tokens"].as_u64());
        settings.max_tokens = most.map_or(16384, |n| u32::try_from(n).unwrap_or(32768).min(32768));
        model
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

    pub fn fallback(&self) -> Option<&str> {
        let name = self.settings.fallback_model.as_deref();
        name.filter(|s| !s.trim().is_empty())
    }

    /// The name the endpoint knows. Like Python, drop the vendor in front of it
    /// unless the provider routes on that.
    fn api_name(&self) -> &str {
        let name = self.name();
        if self.provider["model_prefix"] == "keep" {
            // OpenRouter is the only such provider.
            name.strip_prefix("openrouter/").unwrap_or(name)
        } else {
            name.split_once('/').map_or(name, |(_, name)| name)
        }
    }

    fn budget_field(&self) -> &'static str {
        self.provider["max_tokens_field"]
            .as_str()
            .unwrap_or("max_tokens")
    }

    /// The most output this model accepts, as far as we know.
    fn budget_cap(&self) -> u32 {
        let budgets = self.budgets.lock().unwrap();
        budgets.get(self.name()).copied().unwrap_or(u32::MAX)
    }

    /// A smaller output budget if that is what the endpoint refused.
    fn lower_budget(&self, body: &Value, error: &str) -> Option<u32> {
        let text = error.to_lowercase();
        let about_budget = [
            "max_tokens",
            "max_completion_tokens",
            "context length",
            "output tokens",
        ];
        if !about_budget.iter().any(|s| text.contains(s)) {
            return None;
        }
        let current = body[self.budget_field()].as_u64()?.try_into().ok()?;
        let budget = named_budget(error, body.to_string().len(), current).unwrap_or(FLOOR_TOKENS);
        if budget >= current {
            return None;
        }
        let name = self.name().to_owned();
        self.budgets.lock().unwrap().insert(name, budget);
        Some(budget)
    }

    /// The request without anything about thinking.
    fn body(&self, messages: &[Message], temperature: f64, json_mode: bool) -> Value {
        let mut body =
            json!({"model":self.api_name(),"messages":messages,"temperature":temperature});
        if self.settings.omit_temperature {
            body.as_object_mut().unwrap().remove("temperature");
        }
        body[self.budget_field()] = json!(self.settings.max_tokens.min(self.budget_cap()));
        if json_mode {
            body["response_format"] = json!({"type":"json_object"});
        }
        // Anthropic caches up to a mark. Only a split prompt starts with a part
        // that is the same for every pull request.
        let split = messages.iter().filter(|m| m.role == "system").count() >= 2;
        if split
            && self.settings.prompt_caching
            && self.provider["prompt_caching"] == "anthropic"
            && self.api_name().to_lowercase().starts_with("anthropic/")
            && let Some(first) = messages.iter().position(|m| m.role == "system")
        {
            body["messages"][first]["content"] = json!([{"type":"text",
                "text":messages[first].content,"cache_control":{"type":"ephemeral"}}]);
        }
        body
    }

    fn request(&self, body: &Value) -> RequestBuilder {
        let mut request = self
            .http
            .post(&self.url)
            .json(body)
            .timeout(Duration::from_secs(self.settings.request_timeout));
        if let Some(key) = &self.key {
            request = request.bearer_auth(key)
        }
        let headers = self.provider["extra_headers"].as_object();
        for (name, value) in headers.into_iter().flatten() {
            request = request.header(name, value.as_str().unwrap_or_default());
        }
        request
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
            const OUTPUT: &str = "Return a JSON object with summary and a comments array. Each comment needs path, line, severity, category, title, body, confidence (0 to 1), existing_code and optional end_line and suggestion. Add a key_issues array, empty if nothing is critical. Each key issue needs issue, path and line.";
            // The first system message is fixed text, with nothing from the PR.
            for tool in [
                "Use the `submit_review` tool to submit your findings. The tool schema defines the required structure.",
                "Use the `submit_review` tool.",
            ] {
                first.content = first.content.replacen(tool, OUTPUT, 1);
            }
        }
        self.checked(messages, usage, temperature, true, |content| {
            let parsed = review_object(content).ok_or("invalid structured output")?;
            if parsed["comments"].is_array() {
                Ok(())
            } else {
                Err("missing comments array")
            }
        })
        .await
    }

    /// Without a temperature this uses the review settings, including thinking.
    pub async fn complete(
        &self,
        messages: Vec<Message>,
        usage: &Usage,
        temperature: Option<f64>,
        json_mode: bool,
    ) -> std::result::Result<String, String> {
        self.checked(messages, usage, temperature, json_mode, |_| Ok(()))
            .await
    }

    /// Ask the fallback model if there is one and this one has no usable reply.
    async fn checked(
        &self,
        messages: Vec<Message>,
        usage: &Usage,
        temperature: Option<f64>,
        json_mode: bool,
        check: impl Fn(&str) -> Result<()>,
    ) -> std::result::Result<String, String> {
        let ask = async |model: &Self, messages| {
            let content = model.send(messages, usage, temperature, json_mode).await?;
            check(&content)?;
            Ok::<_, Refusal>(content)
        };
        let Some(name) = self.fallback() else {
            return ask(self, messages).await.map_err(|e| e.reason);
        };
        let first = match ask(self, messages.clone()).await {
            Err(refusal) if !refusal.definitive => refusal.reason,
            reply => return reply.map_err(|e| e.reason),
        };
        eprintln!("Mira model failed ({first}), trying the fallback");
        let mut other = self.clone();
        other.settings.model = name.to_owned();
        let reply = ask(&other, messages).await;
        reply.map_err(|e| format!("{first}, fallback: {}", e.reason))
    }

    async fn send(
        &self,
        mut messages: Vec<Message>,
        usage: &Usage,
        temperature: Option<f64>,
        json_mode: bool,
    ) -> std::result::Result<String, Refusal> {
        let settings = &self.settings;
        if json_mode
            && let Some(last) = messages.last_mut()
            && !last.content.to_lowercase().contains("json")
        {
            last.content
                .push_str("\n\nRespond with a JSON object only. No markdown fences, no prose.");
        }
        let field = self.budget_field();
        let mut base = self.body(
            &messages,
            temperature.unwrap_or(settings.temperature),
            json_mode,
        );
        let key = |effort: &str| (settings.model.clone(), effort.to_owned());
        let mut effort = self
            .effort()
            .filter(|e| temperature.is_none() && !self.refused.lock().unwrap().contains(&key(e)));
        let mut body = match effort {
            Some(effort) => self.thinking(&base, effort),
            None => self.plain(&base),
        };
        let mut cut_off = false;
        let mut lowered = 0;
        let mut attempt = 0;
        let mut wait = settings.retry_min_wait.min(settings.retry_max_wait);
        loop {
            usage.attempts.fetch_add(1, Relaxed);
            let mut delay = wait;
            let failure;
            match self.request(&body).send().await {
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
                        let larger = RETRY_TOKENS.min(self.budget_cap());
                        let raise = body[field].as_u64() < Some(larger.into());
                        if stop {
                            body = self.plain(&base);
                        }
                        if raise {
                            body[field] = json!(larger);
                        }
                        if stop || raise {
                            continue;
                        }
                    }
                    if matches!(reason, Some("length" | "content_filter")) {
                        return Err(Refusal {
                            reason: "truncated or filtered model response".into(),
                            definitive: reason == Some("content_filter"),
                        });
                    }
                    let content = choice["message"]["content"]
                        .as_str()
                        .ok_or("missing model content")?;
                    if content.trim().is_empty() {
                        return Err("empty model response".into());
                    }
                    return Ok(content.to_owned());
                }
                Ok(response) => {
                    let status = response.status();
                    failure = format!("model HTTP {}", status.as_u16());
                    let refusal = |reason| Refusal {
                        reason,
                        definitive: true,
                    };
                    if status == StatusCode::BAD_REQUEST {
                        let bytes = limited_body(response, 1024 * 1024).await?;
                        let text = String::from_utf8_lossy(&bytes);
                        if let Some(refused) = effort
                            && text.to_lowercase().contains("reasoning")
                        {
                            eprintln!("Mira model refused thinking mode, continuing without it");
                            self.refused.lock().unwrap().insert(key(refused));
                            effort = None;
                            body = self.plain(&base);
                            continue;
                        }
                        // First the limit the error names, then the floor.
                        if lowered < 2
                            && let Some(budget) = self.lower_budget(&body, &text)
                        {
                            eprintln!(
                                "Mira model refused the output budget, using {budget} tokens"
                            );
                            lowered += 1;
                            base[field] = json!(budget);
                            body[field] = json!(budget);
                            continue;
                        }
                        return Err(refusal(failure));
                    }
                    if !status.is_server_error()
                        && !matches!(
                            status,
                            StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                        )
                    {
                        return Err(refusal(failure));
                    }
                    if let Some(retry) = response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        if retry > settings.retry_max_wait {
                            return Err(failure.into());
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
                return Err(failure.into());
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
    fn requests_follow_the_provider() {
        let message = |role| Message {
            role,
            content: "text".into(),
        };
        let messages = [message("system"), message("system"), message("user")];
        let send = |url: &str, name: &str| {
            let model = model(url, "").with(name, "", "");
            let request = model.request(&json!({})).build().unwrap();
            let title = request.headers().get("x-title").is_some();
            (model.body(&messages, 0.0, false), title)
        };
        let (body, title) = send(
            "https://openrouter.ai/api/v1",
            "openrouter/anthropic/claude",
        );
        assert_eq!(body["model"], "anthropic/claude");
        assert_eq!(body["max_tokens"], 16384);
        let marked = json!([{"type":"text","text":"text","cache_control":{"type":"ephemeral"}}]);
        assert_eq!(body["messages"][0]["content"], marked);
        assert_eq!(body["messages"][1]["content"], "text");
        assert!(title);

        let (body, title) = send("https://api.openai.com/v1", "openai/gpt");
        assert_eq!(body["model"], "gpt");
        assert_eq!(body["max_completion_tokens"], 16384);
        assert!(body.get("max_tokens").is_none() && !title);

        let (body, _) = send("http://localhost:1/v1", "anthropic/claude");
        assert_eq!(body["model"], "claude");
        assert_eq!(body["messages"][0]["content"], "text");
    }

    #[test]
    fn budget_errors_name_the_limit() {
        let named = |error| named_budget(error, 3000, 16384);
        assert_eq!(
            named("max_tokens 16384 is over 8,192 output tokens"),
            Some(8192)
        );
        assert_eq!(named("maximum context length is 10000"), Some(9000));
        assert_eq!(named("maximum context length is 4500"), None);
        assert_eq!(named("max_tokens is too large"), None);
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
