//! Server preview. Only an explicit command-line flag enables GitHub writes.
mod command;
mod delivery;
mod dispatch;
mod github;
mod learn;
mod model;
mod resolve;
mod store;
mod webhook;

use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};
use mira_core::confidence::Score;
use mira_core::review::{Config, Plan};
use mira_core::scheduler::PullRequest;
use reqwest::{Client, Url, redirect};
use serde::Deserialize;
use serde_json::json;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::{Semaphore, mpsc, oneshot};

type Result<T> = std::result::Result<T, &'static str>;

pub struct Options {
    pub host: String,
    pub port: u16,
    pub config: PathBuf,
    pub app_id: Option<u64>,
    pub private_key: Option<String>,
    pub token: Option<String>,
    pub webhook_secret: String,
    pub bot_name: String,
    pub github_api_url: String,
    pub show_findings: bool,
    pub publish: bool,
    pub database_url: Option<String>,
}

#[derive(Deserialize)]
struct Deployment {
    llm: model::Settings,
    #[serde(default)]
    filter: webhook::Filters,
    #[serde(default)]
    review: Scheduling,
    #[serde(default)]
    commands: command::Access,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Scheduling {
    max_concurrent_reviews: usize,
    review_on_synchronize: Option<bool>,
    min_merge_confidence: u8,
    walkthrough: Option<bool>,
    auto_resolve_conversations: Option<bool>,
}

struct Shared {
    limit: usize,
    on_sync: bool,
    config: Config,
    policy: webhook::Policy,
    access: command::Access,
    bot: String,
    store: Option<store::Store>,
    /// Answers comments one at a time, so they add one model request at most.
    answering: Semaphore,
    github: github::Github,
    model: model::Model,
    show_findings: bool,
    publish: bool,
    minimum: Option<Score>,
    walkthrough: bool,
    auto_resolve: bool,
}

impl Shared {
    /// The deployment config with the dashboard's rules and instructions.
    /// Like Python, review without them if the database is unavailable.
    async fn configured(&self, pr: &PullRequest) -> Config {
        let mut config = self.config.clone();
        if let Some(store) = &self.store
            && let Err(reason) = store.configure(pr, &mut config).await
        {
            eprintln!(
                "Mira rules and instructions not loaded for {}#{}: {reason}",
                pr.repo, pr.number
            );
        }
        config
    }

    /// Handles that address the bot: the configured name and the App's slug.
    /// Text without a mention needs no lookup.
    async fn names(&self, text: &str) -> Vec<&str> {
        let mut names = vec![self.bot.as_str()];
        if text.contains('@')
            && let Some(slug) = self.github.slug().await
        {
            names.push(slug);
        }
        names
    }
}

fn base_url(raw: &str) -> Result<String> {
    let url = Url::parse(raw).map_err(|_| "invalid API base URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("invalid API base URL");
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

async fn limited_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "response read failed")? {
        if chunk.len() > limit - bytes.len() {
            return Err("response too large");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub fn serve(options: Options) -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|_| "could not start runtime")?
        .block_on(listen(options))
}

async fn listen(options: Options) -> Result<()> {
    if options.webhook_secret.trim().is_empty() {
        return Err("empty webhook secret");
    }
    let yaml = std::fs::read(options.config).map_err(|_| "could not read deployment config")?;
    let deployment: Deployment =
        yaml_serde::from_slice(&yaml).map_err(|_| "invalid deployment config")?;
    let config: Config = yaml_serde::from_slice(&yaml).map_err(|_| "invalid review config")?;
    Plan::prepare("", config.clone(), |_| 0)?;
    let http = Client::builder()
        .user_agent("mira-rust-preview")
        .redirect(redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| "could not create HTTP client")?;
    let minimum = match deployment.review.min_merge_confidence {
        0 => None,
        n => Some(Score::try_from(n).map_err(|_| "review.min_merge_confidence must be 0–5")?),
    };
    let store = match options.database_url.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(url) => Some(store::Store::open(url).await?),
    };
    let shared = Arc::new(Shared {
        store,
        answering: Semaphore::new(1),
        minimum,
        publish: options.publish,
        walkthrough: deployment
            .review
            .walkthrough
            .unwrap_or(options.publish || minimum.is_some()),
        auto_resolve: deployment.review.auto_resolve_conversations.unwrap_or(true),
        limit: deployment.review.max_concurrent_reviews,
        on_sync: deployment.review.review_on_synchronize.unwrap_or(true),
        model: model::Model::new(deployment.llm, http.clone())?,
        github: github::Github::new(
            http,
            &options.github_api_url,
            options.app_id,
            options.private_key,
            options.token,
        )?,
        policy: webhook::Policy::new(deployment.filter, &options.bot_name)?,
        access: deployment.commands,
        bot: options.bot_name,
        config,
        show_findings: options.show_findings,
    });
    let (tx, rx) = mpsc::channel(256);
    let endpoint = webhook::Endpoint {
        shared: shared.clone(),
        tx: tx.clone(),
        secret: options.webhook_secret.into(),
    };
    let app = Router::new()
        .route("/health", get(|| async { Json(json!({"status":"ok"})) }))
        .route("/webhook", post(webhook::receive))
        .route("/github/webhook", post(webhook::receive))
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .with_state(endpoint);
    let listener = tokio::net::TcpListener::bind((options.host.as_str(), options.port))
        .await
        .map_err(|_| "cannot bind server")?;
    eprintln!(
        "Mira {} preview listening on {}",
        if options.publish {
            "publishing"
        } else {
            "read-only"
        },
        listener
            .local_addr()
            .map_err(|_| "invalid listen address")?
    );
    let (stop, shutdown) = oneshot::channel();
    let dispatcher = tokio::spawn(dispatch::serve(shared, tx, rx, shutdown));
    // Cancel reviews as soon as shutdown starts. Waiting for HTTP to drain first
    // would let one stalled client keep checks open until the process is killed.
    let server = axum::serve(listener, app).with_graceful_shutdown(async {
        shutdown_signal().await;
        let _ = stop.send(());
    });
    let server = tokio::spawn(server.into_future());
    dispatcher.await.map_err(|_| "review dispatcher failed")?;
    match tokio::time::timeout(Duration::from_secs(2), server).await {
        Ok(Ok(Ok(()))) | Err(_) => Ok(()),
        _ => Err("HTTP server failed"),
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! { _=term.recv()=>{}, _=tokio::signal::ctrl_c()=>{} }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
