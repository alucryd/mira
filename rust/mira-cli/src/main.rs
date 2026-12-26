//! Offline compatibility driver and read-only GitHub server.
use clap::{Parser, Subcommand, ValueEnum};
use mira_core::review::{Config, Plan};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "mira", about = "Mira Rust preview")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

// Parsed once, so its size does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Command {
    /// Run live reviews from GitHub webhooks. Read-only unless --publish is set.
    Serve {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, env = "PORT", default_value_t = 8000)]
        port: u16,
        #[arg(long, env = "MIRA_CONFIG")]
        config: PathBuf,
        #[arg(long, env = "MIRA_GITHUB_APP_ID")]
        app_id: Option<u64>,
        #[arg(long, env = "MIRA_GITHUB_PRIVATE_KEY", hide_env_values = true)]
        private_key: Option<String>,
        #[arg(long, env = "MIRA_GIT_TOKEN", hide_env_values = true)]
        token: Option<String>,
        #[arg(long, env = "MIRA_WEBHOOK_SECRET", hide_env_values = true)]
        webhook_secret: String,
        #[arg(long, env = "MIRA_BOT_NAME", default_value = "miracodeai")]
        bot_name: String,
        #[arg(long, default_value = "https://api.github.com")]
        github_api_url: String,
        #[arg(long, default_value = "https://api.osv.dev")]
        osv_api_url: String,
        /// Seconds between vulnerability scans of all indexed packages, or 0 for none.
        /// They need --publish and DATABASE_URL.
        #[arg(long, env = "MIRA_VULN_POLL_INTERVAL", default_value_t = 3600)]
        scan_interval: u64,
        /// Internal hosts that outgoing webhooks may reach, separated by commas.
        #[arg(long, env = "MIRA_WEBHOOK_ALLOWED_HOSTS", value_delimiter = ',')]
        webhook_allowed_hosts: Vec<String>,
        /// Include private review text in the local JSON output.
        #[arg(long)]
        show_findings: bool,
        /// Publish GitHub checks and comment-only reviews on the reviewed commit.
        #[arg(long)]
        publish: bool,
        /// PostgreSQL database shared with the Python server. Written only with --publish.
        #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
        database_url: Option<String>,
        /// Directory of the built dashboard. Serves it with its accounts.
        #[arg(long, env = "MIRA_UI_DIST")]
        ui_dist: Option<PathBuf>,
        /// Serve tools for coding agents at /mcp. Needs DATABASE_URL.
        #[arg(long, env = "MIRA_MCP", default_value = "off",
            value_parser = ["off", "read-only", "read-write"])]
        mcp: String,
    },
    /// Review a unified diff using recorded model responses. No network access.
    Review {
        #[arg(long, required = true)]
        stdin: bool,
        #[arg(long, value_enum, default_value = "json")]
        output: Format,
        /// Synthetic JSON recording. Required if the diff has reviewable files.
        #[arg(long)]
        recording: Option<PathBuf>,
        /// Read only the first-pass review and filter settings from this YAML.
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        max_comments: Option<usize>,
        #[arg(long)]
        confidence: Option<f64>,
        /// Walkthroughs are always disabled in this preview.
        #[arg(long)]
        no_walkthrough: bool,
    },
}

#[derive(Clone, ValueEnum)]
enum Format {
    Json,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Recording {
    replies: Vec<Option<String>>,
    summary: Option<String>,
    token_usage: std::collections::BTreeMap<String, u64>,
    // Optional parity assertion. Never dump a mismatched request to stderr.
    expected_requests: Option<Vec<Value>>,
}

fn run(command: Command) -> Result<ExitCode, &'static str> {
    let (recording, config, max_comments, confidence) = match command {
        Command::Serve {
            host,
            port,
            config,
            app_id,
            private_key,
            token,
            webhook_secret,
            bot_name,
            github_api_url,
            osv_api_url,
            scan_interval,
            webhook_allowed_hosts,
            show_findings,
            publish,
            database_url,
            ui_dist,
            mcp,
        } => {
            mira_server::serve(mira_server::Options {
                host,
                port,
                config,
                app_id,
                private_key,
                token,
                webhook_secret,
                bot_name,
                github_api_url,
                osv_api_url,
                scan_interval,
                webhook_hosts: webhook_allowed_hosts,
                show_findings,
                publish,
                database_url,
                ui_dist,
                mcp: (mcp != "off").then(|| mcp == "read-write"),
            })?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Review {
            recording,
            config,
            max_comments,
            confidence,
            ..
        } => (recording, config, max_comments, confidence),
    };
    let mut settings = if let Some(path) = config {
        let bytes = std::fs::read(path).map_err(|_| "could not read configuration")?;
        yaml_serde::from_slice::<Config>(&bytes).map_err(|_| "invalid configuration")?
    } else {
        Config::default()
    };
    settings.review.security_pass = false;
    settings.review.dependency_overlap = false;
    if let Some(max) = max_comments {
        settings.filter.max_comments = max
    }
    if let Some(floor) = confidence {
        settings.filter.confidence_threshold = floor
    }
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .map_err(|_| "could not read UTF-8 diff")?;
    let plan = Plan::prepare(&text, settings, |s| s.chars().count() / 4)?;
    let recording = if let Some(path) = recording {
        let bytes = std::fs::read(path).map_err(|_| "could not read recording")?;
        serde_json::from_slice::<Recording>(&bytes).map_err(|_| "invalid recording")?
    } else if plan.requests().len() == 0 {
        Recording::default()
    } else {
        return Err("this offline preview requires --recording for reviewable diffs");
    };
    if let Some(expected) = &recording.expected_requests
        && expected.len() != plan.requests().len()
    {
        return Err("unexpected number of model requests");
    }
    if recording.replies.len() != plan.requests().len() {
        return Err("reply count does not match review chunks");
    }
    let mut replies = recording.replies;
    let outcome = futures_executor::block_on(plan.execute(
        |index, messages| {
            let reply = if let Some(expected) = &recording.expected_requests
                && expected[index] != json!(messages)
            {
                Err("model request does not match recording")
            } else {
                Ok(replies[index].take())
            };
            std::future::ready(reply)
        },
        recording.summary.as_deref(),
    ))?;
    let result = json!({
        "summary":outcome.summary,
        "walkthrough":null,
        "comments":outcome.comments,
        "reviewed_files":outcome.reviewed_paths.len(),
        "token_usage":if outcome.skip_reason.is_some(){json!({})}else{json!(recording.token_usage)},
    });
    let mut output = io::stdout().lock();
    serde_json::to_writer_pretty(&mut output, &result).map_err(|_| "cannot write JSON")?;
    writeln!(output).map_err(|_| "cannot write JSON")?;
    Ok(if outcome.has_blocker() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("Error: {message}");
            ExitCode::FAILURE
        }
    }
}
