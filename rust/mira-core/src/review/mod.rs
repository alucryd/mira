//! Transport-independent first review pass. The caller supplies a model
//! transport and owns the future for the entire review.
mod context;
mod critique;
mod diagram;
mod diff;
mod findings;
pub mod learn;
mod operator;
pub(crate) mod packages;
mod prompt;
mod secrets;
mod select;
pub mod symbols;
pub mod talk;
pub mod tools;
pub mod verify;

use crate::confidence::Severity;
pub use context::{Dependent, Entry, Nearby};
pub use critique::Critic;
pub use diagram::diagram;
pub use findings::{Comment, KeyIssue, review_object, without_thoughts};
use futures_util::{StreamExt, stream::FuturesUnordered};
pub use operator::instruct;
pub use packages::Package;
pub use prompt::{ChangedFile, release_notes, summarize};
pub(crate) use prompt::{REVIEW, language};
pub(crate) use select::globs;
pub use select::{is_lockfile, is_manifest, lockfiles};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

const CLEAN: &str = "No issues found.";

#[derive(Deserialize)]
pub(crate) struct Vocabulary {
    extensions: HashMap<String, String>,
    filenames: HashMap<String, String>,
    prefixes: Vec<(String, String)>,
    footguns: HashMap<String, Vec<String>>,
    universal: Vec<String>,
    exclude_patterns: Vec<String>,
    generated_markers: Vec<String>,
    manifests: Vec<String>,
    lockfile: String,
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
    /// Files and languages that are never indexed.
    pub index_skip: Vec<String>,
    pub unindexed: Vec<String>,
    tools: tools::Texts,
}
pub(crate) static DATA: LazyLock<Vocabulary> = LazyLock::new(|| {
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
    /// Add what the code index knows about the changed files.
    pub code_context: bool,
    pub context_token_budget: usize,
    /// Read the diff once more, looking for vulnerabilities.
    pub security_pass: bool,
    /// Look for hardcoded credentials, without a model.
    pub secrets_scan: bool,
    /// Look for added dependencies that duplicate one already in use.
    pub dependency_overlap: bool,
    /// Look up added packages on OSV.dev.
    pub osv_scan: bool,
    /// List plausible findings the self-check held back in the walkthrough.
    pub show_unverified_findings: bool,
    /// Ask for a diagram of the changed files in the walkthrough.
    pub walkthrough_sequence_diagram: bool,
    /// List the repositories that depend on this one in the walkthrough.
    pub blast_radius: bool,
    /// Let the model read and search the repository, which takes more requests.
    pub agentic_tools: bool,
    /// Also in the security pass.
    pub security_agentic: bool,
    /// How often it may ask for something before it has to submit.
    pub agentic_max_hops: usize,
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
            code_context: true,
            context_token_budget: 8000,
            security_pass: true,
            secrets_scan: true,
            dependency_overlap: true,
            osv_scan: true,
            show_unverified_findings: false,
            walkthrough_sequence_diagram: true,
            blast_radius: true,
            agentic_tools: true,
            security_agentic: true,
            agentic_max_hops: 10,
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
    /// How to address the bot in a comment.
    #[serde(skip)]
    pub bot_name: String,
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
    /// Taken from the repository's documentation for contributors.
    #[serde(skip)]
    pub conventions: String,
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
            bot_name: "miracodeai".into(),
            round: 1,
            only_paths: None,
            learned_rules: vec![],
            custom_rules: vec![],
            conventions: String::new(),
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

/// What a model request is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    Review,
    Security,
    Dependency,
}

pub struct Plan {
    config: Config,
    chunks: Vec<Vec<diff::File>>,
    security: Vec<Vec<diff::File>>,
    manifests: Vec<diff::File>,
    /// Names the repository already depends on.
    packages: Vec<String>,
    /// What the index knows about the changed files.
    context: String,
    /// Findings made without a model.
    scanned: Vec<Comment>,
    all: Vec<String>,
    selected: Vec<String>,
    skipped: Vec<String>,
    skip_reason: Option<&'static str>,
}

pub struct Outcome {
    pub comments: Vec<Comment>,
    /// Findings the self-check could not confirm. Never posted as comments.
    pub unverified: Vec<Comment>,
    /// What the model wants a person to look at. It may point at a dropped
    /// finding.
    pub key_issues: Vec<KeyIssue>,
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
    pub failed_dependency: bool,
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
        if !(1..=30).contains(&config.review.agentic_max_hops) {
            return Err("review.agentic_max_hops must be 1–30");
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
        let select::Selection {
            mut files,
            all,
            mut manifests,
        } = select::select(patch, &config, &mut skipped)?;
        let skip_reason = if empty {
            Some("No files to review.")
        } else if files.is_empty() && skipped.is_empty() {
            Some("All files were filtered out.")
        } else if files.is_empty() {
            Some("No files were selected for review.")
        } else {
            None
        };
        if skip_reason.is_some() {
            manifests.clear();
        }
        let selected = files.iter().map(|f| f.path.clone()).collect();
        let limit = config.llm.max_context_tokens;
        let security = if config.review.security_pass {
            select::security(&files, limit, &count_tokens)
        } else {
            vec![]
        };
        let scanned = if config.review.secrets_scan {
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
            manifests,
            packages: vec![],
            context: String::new(),
            scanned,
            all,
            selected,
            skipped,
            skip_reason,
        })
    }

    /// Whether a request will ask about added dependencies.
    pub fn asks_about_dependencies(&self) -> bool {
        self.config.review.dependency_overlap && !self.manifests.is_empty()
    }

    /// Files whose content is needed to find added packages.
    pub fn manifests(&self) -> Vec<&str> {
        if self.config.review.osv_scan {
            self.manifests.iter().map(|f| f.path.as_str()).collect()
        } else {
            vec![]
        }
    }

    /// Packages that are new in these files, given as path and content.
    pub fn added_packages(&self, contents: &[(String, String)]) -> Vec<Package> {
        packages::added(&self.manifests, contents)
    }

    /// Include the OSV advisories for a package in the review.
    pub fn report(&mut self, package: &Package, advisories: &[serde_json::Value]) {
        self.scanned.extend(packages::finding(package, advisories));
    }

    /// Tell that request what the repository already depends on.
    pub fn set_packages(&mut self, names: Vec<String>) {
        self.packages = names;
    }

    /// Files whose surroundings the review could use.
    pub fn changed(&self) -> &[String] {
        if self.config.review.code_context && self.skip_reason.is_none() {
            &self.selected
        } else {
            &[]
        }
    }

    pub fn set_context(&mut self, nearby: &Nearby, sources: &[(String, String)]) {
        self.context = nearby.text(sources, self.config.review.context_token_budget);
    }

    /// The files of each request, in request order.
    fn batches(&self) -> impl Iterator<Item = (Pass, &[diff::File])> {
        let review = self.chunks.iter().map(|f| (Pass::Review, f.as_slice()));
        let security = self.security.iter().map(|f| (Pass::Security, f.as_slice()));
        let dependency = self
            .asks_about_dependencies()
            .then_some((Pass::Dependency, self.manifests.as_slice()));
        review.chain(security).chain(dependency)
    }

    pub fn requests(
        &self,
    ) -> impl ExactSizeIterator<Item = Result<Vec<Message>, &'static str>> + '_ {
        let batches: Vec<_> = self.batches().collect();
        batches.into_iter().map(|(pass, files)| match pass {
            Pass::Review => prompt::messages(files, &self.context, &self.config),
            Pass::Security => prompt::security(files, &self.config),
            Pass::Dependency => prompt::dependency(files, &self.packages, &self.config),
        })
    }

    /// The purpose and files of each request, in request order.
    pub fn passes(&self) -> Vec<(Pass, Vec<String>)> {
        self.batches()
            .map(|(pass, files)| (pass, files.iter().map(|f| f.path.clone()).collect()))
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
        replies: Vec<Option<String>>,
        regenerated_summary: Option<&str>,
    ) -> Result<Outcome, &'static str> {
        if replies.len() != self.requests().len() {
            return Err("reply count does not match review chunks");
        }
        let mut comments = vec![];
        let mut key_issues = vec![];
        let mut failed_paths = vec![];
        let mut summaries = vec![];
        let mut failed_chunks = 0;
        let mut failed_security = 0;
        let mut failed_dependency = false;
        for ((pass, files), reply) in self.batches().zip(replies) {
            match (pass, reply.and_then(|s| findings::parse(&s, files, pass))) {
                (_, Some((drafts, issues, summary))) => {
                    comments.extend(drafts);
                    key_issues.extend(issues);
                    if pass == Pass::Review && !summary.is_empty() {
                        summaries.push(summary);
                    }
                }
                (Pass::Review, None) => {
                    failed_chunks += 1;
                    failed_paths.extend(files.iter().map(|f| f.path.clone()));
                }
                (Pass::Security, None) => failed_security += 1,
                (Pass::Dependency, None) => failed_dependency = true,
            }
        }
        comments.extend(self.scanned);
        let comments = findings::filter(comments, &self.config);
        let total_chunks = self.chunks.len();
        let original = summaries.join(" ");
        let summary = if let Some(reason) = self.skip_reason {
            reason.to_owned()
        } else if !self.config.review.include_summary {
            String::new()
        } else if failed_chunks > 0 {
            incomplete(
                failed_chunks,
                total_chunks,
                &original,
                &self.config.bot_name,
            )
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
            unverified: vec![],
            key_issues,
            summary: cap(&summary),
            skip_reason: self.skip_reason,
            total_paths: self.all,
            reviewed_paths,
            skipped_paths: self.skipped,
            failed_paths,
            total_chunks,
            failed_chunks,
            failed_security,
            failed_dependency,
        })
    }
}

fn incomplete(failed: usize, total: usize, original: &str, bot: &str) -> String {
    let mut lead = if failed == total {
        format!(
            "Review incomplete: all {total} chunks failed. No findings were returned for this PR."
        )
    } else {
        format!(
            "Review incomplete: {failed} of {total} chunks failed. No findings were returned for those files."
        )
    };
    lead.push_str(&format!(
        " Comment `@{bot} review-rest` to retry the failed files."
    ));
    if !original.trim().is_empty() && !original.to_lowercase().contains("no issues found") {
        lead.push_str("\n\n");
        lead.push_str(original.trim());
    }
    lead
}

/// Shorten a summary to what fits on top of a review.
pub fn cap(text: &str) -> String {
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
