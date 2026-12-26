//! Reviews from the terminal, the GitHub server, tools for agents and an offline compatibility driver.
mod output;

use clap::{Parser, Subcommand};
use mira_core::review::{Config, Plan};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;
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
        /// Directory of the built dashboard. Serves it with its accounts. A binary that
        /// contains the pages serves those without this, if it has DATABASE_URL.
        #[arg(long, env = "MIRA_UI_DIST")]
        ui_dist: Option<PathBuf>,
        /// Serve tools for coding agents at /mcp. Needs DATABASE_URL.
        #[arg(long, env = "MIRA_MCP", default_value = "off",
            value_parser = ["off", "read-only", "read-write"])]
        mcp: String,
    },
    /// Serve tools for coding agents over standard input and output. Signs in to a dashboard
    /// with MIRA_SESSION, or with MIRA_USERNAME and MIRA_PASSWORD.
    Mcp {
        /// Address of the dashboard.
        #[arg(long, env = "MIRA_URL", default_value = "http://127.0.0.1:8000")]
        url: String,
        /// Include the tools that change learnings, settings and models.
        #[arg(long)]
        allow_writes: bool,
    },
    /// Review a GitHub pull request and post the result, or review the current branch or a diff.
    Review {
        /// Address of the pull request, or owner/repo#1.
        #[arg(long, required_unless_present_any = ["base", "stdin"], conflicts_with_all = ["base", "stdin"])]
        pr: Option<String>,
        /// Review what is committed on the current branch since it left this one. Uncommitted
        /// changes are not included and nothing is posted.
        #[arg(long, conflicts_with = "stdin")]
        base: Option<String>,
        /// Review a diff from standard input. Nothing is posted.
        #[arg(long)]
        stdin: bool,
        /// Print the result without posting anything.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, value_enum, default_value = "text")]
        output: output::Format,
        /// Synthetic JSON recording that replaces the model for --stdin. No network access.
        #[arg(long, conflicts_with_all = ["pr", "base"])]
        recording: Option<PathBuf>,
        /// Settings to use instead of the closest .mira.yaml. With --recording, only the
        /// first-pass review and filter settings are read.
        #[arg(long)]
        config: Option<PathBuf>,
        /// The file from --config is your own, so it may also choose the model's address,
        /// its API key and the other settings a repository must not change.
        #[arg(long, requires = "config")]
        trust_execution_settings: bool,
        #[arg(long, env = "MIRA_MODEL")]
        model: Option<String>,
        #[arg(long, env = "MIRA_MAX_COMMENTS")]
        max_comments: Option<usize>,
        #[arg(long, env = "MIRA_CONFIDENCE_THRESHOLD")]
        confidence: Option<f64>,
        /// Leave out the walkthrough, which saves a model request.
        #[arg(long)]
        no_walkthrough: bool,
        #[arg(long, env = "MIRA_GIT_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Used without --token.
        #[arg(long, env = "GITHUB_TOKEN", hide_env_values = true)]
        github_token: Option<String>,
        #[arg(
            long,
            env = "MIRA_GITHUB_API_URL",
            default_value = "https://api.github.com"
        )]
        github_api_url: String,
        #[arg(long, default_value = "https://api.osv.dev")]
        osv_api_url: String,
        /// Database of the server, for its settings, rules and index. Not written with --dry-run.
        /// Only its settings are used with --stdin, and nothing with --base.
        #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
        database_url: Option<String>,
    },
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

fn diff() -> Result<String, &'static str> {
    io::read_to_string(io::stdin()).map_err(|_| "could not read UTF-8 diff")
}

fn run(command: Command) -> Result<ExitCode, String> {
    let (recording, config, max_comments, confidence, format) = match command {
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
        Command::Mcp { url, allow_writes } => {
            let set = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
            let login = match (
                set("MIRA_SESSION"),
                set("MIRA_USERNAME"),
                set("MIRA_PASSWORD"),
            ) {
                (Some(session), ..) => mira_server::Login::Session(session),
                (_, Some(name), Some(password)) => mira_server::Login::Password(name, password),
                _ => return Err("set MIRA_SESSION or both MIRA_USERNAME and MIRA_PASSWORD".into()),
            };
            mira_server::mcp(&url, login, allow_writes)?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Review {
            pr,
            base,
            recording: None,
            dry_run,
            output,
            config,
            trust_execution_settings,
            model,
            max_comments,
            confidence,
            no_walkthrough,
            token,
            github_token,
            github_api_url,
            osv_api_url,
            database_url,
            ..
        } => {
            let source = match (pr, base) {
                (None, None) => mira_server::Source::Diff(diff()?),
                (_, Some(base)) => mira_server::Source::Base(base),
                (Some(address), _) => mira_server::Source::PullRequest {
                    address,
                    token: [token, github_token]
                        .into_iter()
                        .flatten()
                        .find(|token| !token.trim().is_empty())
                        .ok_or("set MIRA_GIT_TOKEN or GITHUB_TOKEN")?,
                },
            };
            let result = mira_server::review(mira_server::Review {
                source,
                config,
                trusted: trust_execution_settings,
                model,
                max_comments,
                confidence,
                walkthrough: !no_walkthrough,
                github_api_url,
                osv_api_url,
                database_url,
                publish: !dry_run,
            })?;
            output::print(&result, &output)?;
            for error in result["model_errors"].as_array().into_iter().flatten() {
                eprintln!("Mira model request failed: {error}");
            }
            if matches!(
                result["delivery"].as_str(),
                Some("failed" | "partial" | "unknown")
            ) {
                return Err("not every finding could be posted".into());
            }
            return Ok(if result["has_blocker"] == true {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            });
        }
        Command::Review {
            recording: Some(recording),
            config,
            max_comments,
            confidence,
            output,
            ..
        } => (recording, config, max_comments, confidence, output),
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
    let plan = Plan::prepare(&diff()?, settings, |s| s.chars().count() / 4)?;
    let bytes = std::fs::read(recording).map_err(|_| "could not read recording")?;
    let recording: Recording = serde_json::from_slice(&bytes).map_err(|_| "invalid recording")?;
    if let Some(expected) = &recording.expected_requests
        && expected.len() != plan.requests().len()
    {
        return Err("unexpected number of model requests".into());
    }
    if recording.replies.len() != plan.requests().len() {
        return Err("reply count does not match review chunks".into());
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
        "status":if outcome.failed_chunks > 0 {"incomplete"} else {"completed"},
        "summary":outcome.summary,
        "walkthrough":null,
        "comments":outcome.comments,
        "reviewed_files":outcome.reviewed_paths.len(),
        "token_usage":if outcome.skip_reason.is_some(){json!({})}else{json!(recording.token_usage)},
    });
    output::print(&result, &format)?;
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
