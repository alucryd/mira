//! An offline development tool. No network, database, or model client.
mod config;
mod index;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use mira_core::confidence::{Findings, Score, Verdict};
use mira_core::scheduler::{Action, Event, Scheduler};
use serde::{Deserialize, Serialize};

#[derive(Parser)]
#[command(about = "Replay a JSON review scenario from stdin without posting anything")]
struct Args {
    /// Deployment YAML file
    #[arg(long)]
    config: Option<PathBuf>,
    /// Dashboard overrides as a JSON or YAML mapping
    #[arg(long)]
    overrides: Option<PathBuf>,
    /// Untrusted repository YAML file
    #[arg(long)]
    repo_config: Option<PathBuf>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Scenario {
    events: Vec<Event>,
    findings: Vec<Findings>,
    index: Option<index::Sample>,
}

#[derive(Serialize)]
struct Report {
    review: config::ReviewPolicy,
    steps: Vec<Vec<Action>>,
    verdicts: Vec<Verdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<serde_json::Value>,
}

fn run(args: Args) -> Result<(), String> {
    let review = config::load(
        args.config.as_deref(),
        args.overrides.as_deref(),
        args.repo_config.as_deref(),
    )?;
    let scenario: Scenario = serde_json::from_reader(io::stdin().lock()).map_err(|e| {
        format!(
            "invalid scenario at line {}, column {}",
            e.line(),
            e.column()
        )
    })?;
    let mut scheduler = Scheduler::new(review.max_concurrent_reviews);
    let minimum = match review.min_merge_confidence {
        0 => None,
        n => Some(Score::try_from(n)?),
    };
    let report = Report {
        steps: scenario
            .events
            .into_iter()
            .map(|event| scheduler.apply(event))
            .collect(),
        verdicts: scenario
            .findings
            .iter()
            .map(|f| f.evaluate(minimum))
            .collect(),
        index: scenario.index.map(index::replay).transpose()?,
        review,
    };
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, &report).map_err(|e| e.to_string())?;
    writeln!(out).map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mira-replay: {e}");
            ExitCode::FAILURE
        }
    }
}
