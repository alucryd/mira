//! Transport-independent first review pass. The caller supplies a model
//! transport and owns the future for the entire review.
mod critique;
mod diff;
mod findings;
pub mod learn;
mod operator;
mod prompt;
mod secrets;
mod select;
pub mod talk;
pub mod verify;

use crate::confidence::Severity;
pub use critique::Critic;
pub use findings::{Comment, review_object, without_thoughts};
use futures_util::{StreamExt, stream::FuturesUnordered};
pub use operator::instruct;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

const CLEAN: &str = "No issues found.";

#[derive(Deserialize)]
struct Vocabulary {
    extensions: HashMap<String, String>,
    filenames: HashMap<String, String>,
    prefixes: Vec<(String, String)>,
    footguns: HashMap<String, Vec<String>>,
    universal: Vec<String>,
    exclude_patterns: Vec<String>,
    generated_markers: Vec<String>,
    sensitive: Vec<String>,
    low: Vec<String>,
    never: Vec<String>,
    exploitable: Vec<String>,
    security: Vec<String>,
    /// Expression, whether to ignore case, and what it finds.
    secrets: Vec<(String, bool, String)>,
    secret_placeholder: String,
    security_skip: Vec<String>,
    security_tests: Vec<String>,
    style: Vec<String>,
}
static DATA: LazyLock<Vocabulary> = LazyLock::new(|| {
    serde_json::from_str(include_str!("data.json")).expect("valid embedded vocabulary")
});

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct Filter {
    pub confidence_threshold: f64,
    pub category_confidence_thresholds: HashMap<String, f64>,
    pub max_comments: usize,
    pub min_severity: String,
    pub exclude_patterns: Vec<String>,
    pub exclude_deleted: bool,
    pub max_files: usize,
}
impl Default for Filter {
    fn default() -> Self {
        Self {
            confidence_threshold: 0.7,
            category_confidence_thresholds: HashMap::new(),
            max_comments: 5,
            min_severity: "nitpick".into(),
            exclude_patterns: DATA.exclude_patterns.clone(),
            exclude_deleted: true,
            max_files: 50,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct Review {
    pub max_concurrent_chunks: usize,
    pub max_diff_size: usize,
    pub max_file_size: usize,
    pub context_lines: u32,
    pub include_summary: bool,
    pub focus_only_on_problems: bool,
    /// Grade each finding in a second model call and drop unsupported ones.
    pub self_critique: bool,
    /// Read the diff once more, looking for vulnerabilities.
    pub security_pass: bool,
    /// Look for hardcoded credentials, without a model.
    pub secrets_scan: bool,
    /// Trusted text for every prompt. Never read it from a repository.
    pub custom_instructions: Option<String>,
}
impl Default for Review {
    fn default() -> Self {
        Self {
            max_concurrent_chunks: 5,
            max_diff_size: 250_000,
            max_file_size: 50_000,
            context_lines: 3,
            include_summary: true,
            focus_only_on_problems: false,
            self_critique: true,
            security_pass: true,
            secrets_scan: true,
            custom_instructions: None,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct Llm {
    pub max_context_tokens: usize,
    /// Whether prompts may name the people behind comments.
    pub include_author_metadata: bool,
}
impl Default for Llm {
    fn default() -> Self {
        Self {
            max_context_tokens: 120_000,
            include_author_metadata: true,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub review: Review,
    pub filter: Filter,
    pub llm: Llm,
    // These are populated by the caller, never by a repository YAML file.
    #[serde(skip)]
    pub title: String,
    #[serde(skip)]
    pub description: String,
    #[serde(skip)]
    pub round: usize,
    /// Restrict the pass to files an earlier review left out.
    #[serde(skip)]
    pub only_paths: Option<BTreeSet<String>>,
    /// Preferences learned from feedback on earlier reviews.
    #[serde(skip)]
    pub learned_rules: Vec<String>,
    /// Rules written by the team.
    #[serde(skip)]
    pub custom_rules: Vec<Rule>,
}

#[derive(Clone, Serialize)]
pub struct Rule {
    pub title: String,
    pub content: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            review: Review::default(),
            filter: Filter::default(),
            llm: Llm::default(),
            title: String::new(),
            description: String::new(),
            round: 1,
            only_paths: None,
            learned_rules: vec![],
            custom_rules: vec![],
        }
    }
}
impl Config {
    pub fn instructions(&self) -> &str {
        self.review
            .custom_instructions
            .as_deref()
            .unwrap_or_default()
            .trim()
    }
}

#[derive(Clone, Serialize, PartialEq, Eq)]
pub struct Message {
    pub role: &'static str,
    pub content: String,
}

pub struct Plan {
    config: Config,
    chunks: Vec<Vec<diff::File>>,
    security: Vec<Vec<diff::File>>,
    secrets: Vec<Comment>,
    all: Vec<String>,
    selected: Vec<String>,
    skipped: Vec<String>,
    skip_reason: Option<&'static str>,
}

pub struct Outcome {
    pub comments: Vec<Comment>,
    pub summary: String,
    pub skip_reason: Option<&'static str>,
    /// Every reviewable file in the diff, including those left out.
    pub total_paths: Vec<String>,
    pub reviewed_paths: Vec<String>,
    pub skipped_paths: Vec<String>,
    pub failed_paths: Vec<String>,
    pub total_chunks: usize,
    pub failed_chunks: usize,
    /// Security requests without a usable reply. Not part of the chunk counts.
    pub failed_security: usize,
}

impl Outcome {
    pub fn has_blocker(&self) -> bool {
        self.comments
            .iter()
            .any(|c| c.severity == Severity::Blocker)
    }
}

impl Plan {
    pub fn prepare(
        text: &str,
        config: Config,
        count_tokens: impl Fn(&str) -> usize,
    ) -> Result<Self, &'static str> {
        let filter = &config.filter;
        if !(1..=20).contains(&config.review.max_concurrent_chunks) {
            return Err("review.max_concurrent_chunks must be 1–20");
        }
        if config.instructions().chars().count() > operator::MAX_CHARS {
            return Err("review.custom_instructions must be at most 4000 characters");
        }
        if filter.max_comments == 0 {
            return Err("filter.max_comments must be positive");
        }
        if std::iter::once(&filter.confidence_threshold)
            .chain(filter.category_confidence_thresholds.values())
            .any(|v| !(0.0..=1.0).contains(v))
        {
            return Err("invalid confidence threshold");
        }
        let patch = diff::parse(text)?;
        let empty = patch.is_empty();
        let mut skipped = vec![];
        let (mut files, all) = select::select(patch, &config, &mut skipped)?;
        let skip_reason = if empty {
            Some("No files to review.")
        } else if files.is_empty() && skipped.is_empty() {
            Some("All files were filtered out.")
        } else if files.is_empty() {
            Some("No files were selected for review.")
        } else {
            None
        };
        let selected = files.iter().map(|f| f.path.clone()).collect();
        let limit = config.llm.max_context_tokens;
        let security = if config.review.security_pass {
            select::security(&files, limit, &count_tokens)
        } else {
            vec![]
        };
        let secrets = if config.review.secrets_scan {
            secrets::scan(&files)
        } else {
            vec![]
        };
        for file in &mut files {
            file.merge_nearby(config.review.context_lines);
        }
        let chunks = select::chunks(files, limit, count_tokens);
        Ok(Self {
            config,
            chunks,
            security,
            secrets,
            all,
            selected,
            skipped,
            skip_reason,
        })
    }

    /// The review requests, then those of the security pass.
    pub fn requests(
        &self,
    ) -> impl ExactSizeIterator<Item = Result<Vec<Message>, &'static str>> + '_ {
        (0..self.chunks.len() + self.security.len()).map(|i| match self.chunks.get(i) {
            Some(files) => prompt::messages(files, &self.config),
            None => prompt::security(&self.security[i - self.chunks.len()], &self.config),
        })
    }

    /// How many of the requests belong to the review itself.
    pub fn review_requests(&self) -> usize {
        self.chunks.len()
    }

    /// The files in each request, in request order.
    pub fn chunk_paths(&self) -> Vec<Vec<String>> {
        self.chunks
            .iter()
            .chain(&self.security)
            .map(|files| files.iter().map(|f| f.path.clone()).collect())
            .collect()
    }

    /// The self-check, unless disabled. Create it before consuming the plan.
    pub fn critic(&self) -> Option<Critic> {
        self.config
            .review
            .self_critique
            .then(|| Critic::new(&self.config))
    }

    /// Compact metadata-only walkthrough. Render before consuming the plan.
    pub fn walkthrough_messages(&self) -> Result<Vec<Message>, &'static str> {
        prompt::walkthrough(self.chunks.iter().flatten(), &self.config)
    }

    /// Dropping this future drops all in-flight calls together. The transport
    /// must keep the actual work inside its future, never in detached tasks.
    /// Return Ok(None) for a failed chunk and Err for a fatal driver error.
    pub async fn execute<F>(
        self,
        mut submit: impl FnMut(usize, Vec<Message>) -> F,
        regenerated_summary: Option<&str>,
    ) -> Result<Outcome, &'static str>
    where
        F: Future<Output = Result<Option<String>, &'static str>>,
    {
        let mut replies = vec![None; self.requests().len()];
        let mut active = FuturesUnordered::new();
        {
            let mut requests = self.requests().enumerate();
            loop {
                while active.len() < self.config.review.max_concurrent_chunks {
                    let Some((index, messages)) = requests.next() else {
                        break;
                    };
                    let call = submit(index, messages?);
                    active.push(async move { (index, call.await) });
                }
                let Some((index, reply)) = active.next().await else {
                    break;
                };
                // A slow chunk must not change which diff receives each reply.
                replies[index] = reply?;
            }
        }
        self.finish(replies, regenerated_summary)
    }

    /// Missing model output is an explicit failed chunk. An incorrect number
    /// of replies is a transport error and must never produce a clean review.
    pub fn finish(
        self,
        mut replies: Vec<Option<String>>,
        regenerated_summary: Option<&str>,
    ) -> Result<Outcome, &'static str> {
        if replies.len() != self.requests().len() {
            return Err("reply count does not match review chunks");
        }
        let security = replies.split_off(self.chunks.len());
        let mut comments = vec![];
        let mut failed_paths = vec![];
        let mut summaries = vec![];
        let mut failed_chunks = 0;
        for (files, reply) in self.chunks.iter().zip(replies) {
            if let Some((drafts, summary)) = reply
                .as_deref()
                .and_then(|s| findings::parse(s, files, false))
            {
                comments.extend(drafts);
                if !summary.is_empty() {
                    summaries.push(summary);
                }
            } else {
                failed_chunks += 1;
                failed_paths.extend(files.iter().map(|f| f.path.clone()));
            }
        }
        let mut failed_security = 0;
        for (files, reply) in self.security.iter().zip(security) {
            match reply.and_then(|s| findings::parse(&s, files, true)) {
                Some((drafts, _)) => comments.extend(drafts),
                None => failed_security += 1,
            }
        }
        comments.extend(self.secrets);
        let comments = findings::filter(comments, &self.config);
        let total_chunks = self.chunks.len();
        let original = summaries.join(" ");
        let summary = if let Some(reason) = self.skip_reason {
            reason.to_owned()
        } else if !self.config.review.include_summary {
            String::new()
        } else if failed_chunks > 0 {
            incomplete(failed_chunks, total_chunks, &original)
        } else if comments.is_empty() {
            CLEAN.into()
        } else {
            // A recording may omit the separate summary pass. Never label
            // retained findings as a clean review when that happens.
            [regenerated_summary.unwrap_or_default(), &original]
                .into_iter()
                .map(str::trim)
                .find(|s| {
                    !s.is_empty()
                        && !s
                            .trim_end_matches('.')
                            .eq_ignore_ascii_case("no issues found")
                })
                .unwrap_or("See the review comments for details.")
                .into()
        };
        failed_paths.sort();
        failed_paths.dedup();
        let reviewed_paths = self
            .selected
            .into_iter()
            .filter(|p| failed_paths.binary_search(p).is_err())
            .collect();
        Ok(Outcome {
            comments,
            summary: cap(&summary),
            skip_reason: self.skip_reason,
            total_paths: self.all,
            reviewed_paths,
            skipped_paths: self.skipped,
            failed_paths,
            total_chunks,
            failed_chunks,
            failed_security,
        })
    }
}

fn incomplete(failed: usize, total: usize, original: &str) -> String {
    let mut lead = if failed == total {
        format!(
            "Review incomplete: all {total} chunks failed. No findings were returned for this PR."
        )
    } else {
        format!(
            "Review incomplete: {failed} of {total} chunks failed. No findings were returned for those files."
        )
    };
    lead.push_str(" Comment `@miracodeai review-rest` to retry the failed files.");
    if !original.trim().is_empty() && !original.to_lowercase().contains("no issues found") {
        lead.push_str("\n\n");
        lead.push_str(original.trim());
    }
    lead
}

fn cap(text: &str) -> String {
    let text = text.trim();
    let marker = " … [summary truncated]";
    if text.chars().count() <= 2000 {
        return text.into();
    }
    let prefix = text
        .chars()
        .take(2000 - marker.chars().count())
        .collect::<String>();
    let prefix = prefix.trim_end();
    let end = prefix
        .rfind([' ', '\n', '\t'])
        .filter(|&x| x > 0)
        .unwrap_or(prefix.len());
    format!("{}{marker}", prefix[..end].trim_end())
}
