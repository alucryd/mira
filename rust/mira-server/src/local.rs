//! One review from the command line, through the same steps as the server's.
use crate::{
    Deployment, Options, Result, Shared, client, delivery, dispatch,
    git::{self, Branch},
    github::valid_name,
    model::{Model, Report, Usage},
    prepare, runtime,
    settings::{self, Settings},
    store::Store,
    tools::{self, Tools},
    walkthrough,
};
use mira_core::{
    links::Edge,
    review::Plan,
    scheduler::{Platform, PullRequest},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const GITHUB: &str = "https://api.github.com";
const BOT: &str = "miracodeai";

pub enum Source {
    /// An address, or `owner/repo#1`.
    PullRequest { address: String, token: String },
    /// The commits of the current branch since it left this one.
    Base(String),
    /// A diff from anywhere.
    Diff(String),
}

pub struct Review {
    pub source: Source,
    /// Without it, the closest `.mira.yaml` upwards from here is used.
    pub config: Option<PathBuf>,
    /// The file belongs to the operator and not to a repository.
    pub trusted: bool,
    pub model: Option<String>,
    pub max_comments: Option<usize>,
    pub confidence: Option<f64>,
    pub walkthrough: bool,
    pub github_api_url: String,
    pub osv_api_url: String,
    pub database_url: Option<String>,
    pub publish: bool,
}

/// What the server does not have.
pub(crate) struct Local {
    /// Wins over every other choice of the review model. Empty means unset.
    pub model: String,
}

fn parse(text: &str, api: &str) -> Result<PullRequest> {
    const INVALID: &str = "use a pull request address such as https://github.com/owner/repo/pull/1";
    let text = text.trim();
    let path = if let Some((_, rest)) = text.split_once("://") {
        let (host, path) = rest.split_once('/').ok_or(INVALID)?;
        if api.trim_end_matches('/') == GITHUB && !host.eq_ignore_ascii_case("github.com") {
            return Err(
                "only GitHub is supported. For GitHub Enterprise, also set --github-api-url",
            );
        }
        path.split(['?', '#']).next().unwrap_or_default().to_owned()
    } else {
        text.replacen('#', "/pull/", 1)
    };
    let mut parts = path.split('/');
    let (Some(owner), Some(name), Some("pull"), Some(number)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(INVALID);
    };
    if !valid_name(owner) || !valid_name(name) {
        return Err(INVALID);
    }
    Ok(PullRequest {
        platform: Platform::Github,
        repo: format!("{owner}/{name}"),
        number: number.parse().map_err(|_| INVALID)?,
    })
}

fn find() -> Option<PathBuf> {
    let here = std::env::current_dir().ok()?;
    here.ancestors()
        .flat_map(|dir| [".mira.yaml", ".mira.yml"].map(|name| dir.join(name)))
        .find(|path| path.is_file())
}

fn read(path: &Path) -> Result<Value> {
    let bytes = std::fs::read(path).map_err(|_| "could not read configuration")?;
    let document: Value = yaml_serde::from_slice(&bytes).map_err(|_| "invalid configuration")?;
    Ok(if document.is_object() {
        document
    } else {
        json!({})
    })
}

/// A repository's own file must not choose who gets the API key and the code.
/// As in Python, it also cannot set what belongs to the operator.
fn restrict(document: &mut Value) -> Result<()> {
    if let Some(llm) = document.get_mut("llm").and_then(Value::as_object_mut) {
        if ["base_url", "api_key_env"]
            .iter()
            .any(|key| llm.contains_key(*key))
        {
            return Err(
                "the configuration sets llm.base_url or llm.api_key_env. If it is your own file, \
                 pass it with --config and --trust-execution-settings",
            );
        }
        llm.remove("provider");
    }
    if let Some(review) = document.get_mut("review").and_then(Value::as_object_mut) {
        for key in [
            "min_merge_confidence",
            "custom_instructions",
            "max_concurrent_reviews",
        ] {
            review.remove(key);
        }
    }
    document.as_object_mut().map(|all| all.remove("commands"));
    Ok(())
}

fn document(options: &Review) -> Result<Value> {
    // Python's defaults.
    let mut document = json!({"llm":{
        "model":"anthropic/claude-sonnet-4-6",
        "base_url":"https://openrouter.ai/api/v1",
        "api_key_env":"OPENROUTER_API_KEY",
    }});
    if let Some(path) = options.config.clone().or_else(find) {
        let mut file = read(&path)?;
        if !options.trusted {
            restrict(&mut file)?;
        }
        settings::merge(&mut document, file);
    }
    let mut flags = json!({});
    if let Some(max) = options.max_comments {
        flags["filter"]["max_comments"] = json!(max);
    }
    if let Some(floor) = options.confidence {
        flags["filter"]["confidence_threshold"] = json!(floor);
    }
    if !options.walkthrough {
        flags["review"]["walkthrough"] = json!(false);
    }
    settings::merge(&mut document, flags);
    Ok(document)
}

/// Adds what only the command line prints.
pub(crate) fn detail(
    result: &mut Value,
    settings: &Settings,
    report: &Report,
    review: &delivery::Review<'_>,
    dependents: &[Edge],
    bot: &str,
) {
    result["token_usage"]["total_tokens"] = json!(report.usage.tokens());
    result["walkthrough"] = report.described.json();
    result["walkthrough_comment"] = json!(walkthrough::render(
        report,
        review,
        settings.minimum,
        &settings.config.review,
        dependents,
        bot,
    ));
}

/// Without a pull request, GitHub and OSV.dev are not asked, as in Python. The
/// database is only used for the dashboard's settings.
async fn review_diff(
    document: Value,
    local: Local,
    branch: Branch,
    database_url: Option<String>,
) -> Result<Value> {
    let deployment = Deployment::deserialize(&document).map_err(|_| "invalid configuration")?;
    let model = Model::new(deployment.llm, client()?)?.with(&local.model, "", "");
    let settings = match database_url.as_deref().map(str::trim) {
        None | Some("") => Settings::new(&document, model, true)?,
        Some(url) => {
            let dashboard = Store::open(url).await?.dashboard("").await?;
            Settings::layered(document, &dashboard, model, true, Some(&local))?
        }
    };
    let mut config = settings.config.clone();
    config.conventions = branch.conventions.clone();
    config.bot_name = BOT.into();
    let plan = Plan::prepare(&branch.diff, config, |s| s.chars().count() / 4)?;
    let gated = settings.minimum.is_some();
    // The files of a bare diff are unknown.
    let tools = if branch.files.is_empty() {
        None
    } else {
        Tools::new(tools::Source::Branch(&branch), &settings.config, &plan)
    };
    let report = settings
        .model
        .review(
            plan,
            tools.as_ref(),
            settings.walkthrough,
            gated,
            Usage::default(),
        )
        .await?;
    let mut review = delivery::Review::prepare(&report, Some(&[]), settings.minimum);
    let mut errors = report.errors.clone();
    errors.extend(dispatch::resummarize(&settings, &report, &mut review, ("", "")).await);
    let mut result = dispatch::result(&report, &review, errors);
    result["comments"] = json!(report.outcome.comments);
    result["summary"] = json!(review.summary);
    detail(&mut result, &settings, &report, &review, &[], BOT);
    Ok(result)
}

/// The result of the review, for people or programs. Posts that of a pull request
/// if `publish` is set.
pub fn review(mut options: Review) -> std::result::Result<Value, String> {
    let local = Local {
        model: options.model.take().unwrap_or_default().trim().into(),
    };
    let (address, token) = match &options.source {
        Source::PullRequest { address, token } => (address, token),
        Source::Base(base) => {
            let branch = git::branch(base)?;
            let document = document(&options)?;
            return Ok(runtime()?.block_on(review_diff(document, local, branch, None))?);
        }
        Source::Diff(diff) => {
            let branch = Branch {
                diff: diff.clone(),
                ..Branch::default()
            };
            let document = document(&options)?;
            let work = review_diff(document, local, branch, options.database_url);
            return Ok(runtime()?.block_on(work)?);
        }
    };
    let pr = parse(address, &options.github_api_url)?;
    let document = document(&options)?;
    let server = Options {
        token: Some(token.clone()),
        bot_name: BOT.into(),
        github_api_url: options.github_api_url,
        osv_api_url: options.osv_api_url,
        database_url: options.database_url,
        publish: options.publish,
        show_findings: true,
        ..Options::default()
    };
    let result = runtime()?.block_on(async {
        // The review reports its progress to a scheduler, which is not needed here.
        let (shared, _progress, _scans) = prepare(server, document, Some(local)).await?;
        dispatch::once(shared, pr).await
    })?;
    let reason = match result["status"].as_str() {
        Some("cancelled") => "review cancelled",
        Some("stale") => "the pull request changed during the review",
        Some("skipped") if result["sha"].is_null() => {
            "the pull request is not open. Use --dry-run to review it without posting"
        }
        Some("failed") => result["reason"].as_str().unwrap_or("review failed"),
        _ => return Ok(result),
    };
    Err(reason.into())
}

impl Shared {
    /// A dry run can also review what was merged or closed.
    pub(crate) fn any_state(&self) -> bool {
        self.local.is_some() && !self.publish
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_addresses() {
        let name = |text| parse(text, GITHUB).map(|pr| format!("{} {}", pr.repo, pr.number));
        for text in [
            "https://github.com/demo/repo/pull/7",
            " https://github.com/demo/repo/pull/7/files?w=1#diff-1 ",
            "demo/repo#7",
            "demo/repo/pull/7",
        ] {
            assert_eq!(name(text).unwrap(), "demo/repo 7", "{text}");
        }
        for text in [
            "",
            "demo/repo",
            "demo/repo#0",
            "demo/repo#x",
            "demo/..#1",
            "https://github.com/demo/repo/issues/7",
            "https://gitlab.com/demo/repo/-/merge_requests/7",
            "https://github.com.example.com/demo/repo/pull/7",
        ] {
            assert!(name(text).is_err(), "{text}");
        }
        let own = parse(
            "https://git.acme.io/a/b/pull/1",
            "https://git.acme.io/api/v3",
        );
        assert_eq!(own.unwrap().repo, "a/b");
    }

    #[test]
    fn repository_files_cannot_set_what_belongs_to_the_operator() {
        let mut file = json!({
            "llm":{"provider":"codex-cli","model":"m"},"commands":{"allowed_users":["x"]},
            "review":{"min_merge_confidence":1,"custom_instructions":"x",
                "max_concurrent_reviews":9,"walkthrough":false},
        });
        restrict(&mut file).unwrap();
        assert_eq!(
            file,
            json!({"llm":{"model":"m"},"review":{"walkthrough":false}})
        );
        for key in ["base_url", "api_key_env"] {
            assert!(restrict(&mut json!({"llm":{key:"x"}})).is_err());
        }
    }
}
