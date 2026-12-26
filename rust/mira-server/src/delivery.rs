//! GitHub review formatting and check policy. Never publish provider errors.
use crate::{
    github::{Target, Thread},
    model::{Model, Report},
};
use mira_core::{
    confidence::{Basis, Findings, Score, Severity, Verdict},
    review::Comment,
};
use serde::Serialize;
use serde_json::{Value, json};

fn badge(severity: Severity) -> &'static str {
    match severity {
        Severity::Blocker => "🛑 Blocker — must fix before merge",
        Severity::Warning => "⚠️ Warning",
        Severity::Suggestion => "💡 Suggestion",
        Severity::Nitpick => "💬 Nitpick",
    }
}

const CATEGORIES: [(&str, &str); 11] = [
    ("bug", "Bug"),
    ("security", "Security issue"),
    ("performance", "Performance"),
    ("error-handling", "Error Handling"),
    ("race-condition", "Race Condition"),
    ("resource-leak", "Resource Leak"),
    ("maintainability", "Refactor suggestion"),
    ("style", "Style"),
    ("clarity", "Clarity"),
    ("configuration", "Configuration"),
    ("other", "Note"),
];

fn category(name: &str) -> &'static str {
    CATEGORIES
        .iter()
        .find(|(id, _)| *id == name)
        .map_or("Note", |(_, label)| label)
}

fn bold(line: Option<&str>) -> String {
    line.map(str::trim)
        .and_then(|s| s.strip_prefix("**")?.strip_suffix("**"))
        .unwrap_or_default()
        .to_owned()
}

/// The title of one of Mira's comments.
pub(crate) fn title(body: &str) -> String {
    bold(body.lines().nth(3))
}

/// Category, severity and title read back from a posted finding. Python's
/// learned rules group feedback by category.
pub(crate) fn metadata(t: &Thread) -> (&'static str, &'static str, String) {
    let label = bold(t.body.lines().next());
    let category = CATEGORIES
        .iter()
        .find(|(_, name)| *name == label)
        .map_or("", |(id, _)| id);
    let severity = match severity(&t.body) {
        Some(Severity::Blocker) => "blocker",
        Some(Severity::Warning) => "warning",
        Some(Severity::Suggestion) => "suggestion",
        Some(Severity::Nitpick) => "nitpick",
        None => "",
    };
    (category, severity, title(&t.body))
}

fn inline(c: &Comment) -> Value {
    let mut body = format!(
        "**{}**  \n{}\n\n**{}**\n\n{}",
        category(&c.category),
        badge(c.severity),
        c.title,
        c.body
    );
    if let Some(suggestion) = &c.suggestion {
        let text = html_escape::decode_html_entities(suggestion);
        let mut lines: Vec<_> = text.lines().collect();
        if lines.first().is_some_and(|s| s.trim().starts_with("```")) {
            lines.remove(0);
        }
        if lines.last().is_some_and(|s| s.trim() == "```") {
            lines.pop();
        }
        if !lines.is_empty() && !lines.iter().any(|s| s.trim().starts_with("```")) {
            if body
                .lines()
                .filter(|s| s.trim_start().starts_with("```"))
                .count()
                % 2
                == 1
            {
                body.push_str("\n```");
            }
            body.push_str(&format!("\n\n```suggestion\n{}\n```", lines.join("\n")));
        }
    }
    let mut args =
        json!({"path":c.path,"body":body,"side":"RIGHT","line":c.end_line.unwrap_or(c.line)});
    if c.end_line.is_some() {
        args["start_line"] = json!(c.line);
        args["start_side"] = json!("RIGHT");
    }
    args
}

pub(crate) fn severity(body: &str) -> Option<Severity> {
    let line = body.lines().nth(1)?.trim();
    [
        Severity::Blocker,
        Severity::Warning,
        Severity::Suggestion,
        Severity::Nitpick,
    ]
    .into_iter()
    .find(|&s| line == badge(s))
}

pub(crate) struct Review<'a> {
    /// Findings left after dropping those already open on GitHub.
    pub kept: Vec<&'a Comment>,
    /// Path, line and problem of what a person should look at first: the
    /// model's choice, then whatever is still open from earlier.
    pub key_issues: Vec<(String, u64, String)>,
    /// Threads from earlier reviews that nobody resolved.
    pub open: usize,
    pub verdict: Verdict,
    pub basis: Basis,
    pub confidence: String,
    pub comments: Vec<Value>,
    pub summary: String,
}

impl<'a> Review<'a> {
    pub fn prepare(report: &'a Report, threads: Option<&[Thread]>, minimum: Option<Score>) -> Self {
        let outcome = &report.outcome;
        let skipped = outcome.skip_reason.is_some();
        let history_missing = threads.is_none();
        // GitHub marks a thread outdated when the code under it changed.
        let threads: Vec<_> = threads
            .unwrap_or_default()
            .iter()
            .filter(|t| !t.outdated)
            .collect();
        let comments: Vec<_> = outcome
            .comments
            .iter()
            .filter(|c| {
                !threads.iter().any(|t| {
                    t.path == c.path
                        && t.line == c.end_line.unwrap_or(c.line)
                        && severity(&t.body) == Some(c.severity)
                        && !c.title.is_empty()
                        && t.body.lines().nth(3) == Some(format!("**{}**", c.title).as_str())
                })
            })
            .collect();
        let mut key_issues: Vec<(String, u64, String)> = vec![];
        let chosen = outcome.key_issues.iter();
        let chosen = chosen
            .filter(|k| comments.iter().any(|c| k.concerns(c)))
            .map(|k| (k.path.clone(), k.line, k.issue.clone()));
        let still = threads.iter().map(|t| {
            let title = metadata(t).2;
            let title = if title.is_empty() {
                "see the open thread".into()
            } else {
                title
            };
            let issue = format!("Still open from an earlier review: {title}");
            (t.path.clone(), t.line, issue)
        });
        for (path, line, issue) in chosen.chain(still) {
            if !key_issues.iter().any(|k| k.0 == path && k.1 == line) {
                let issue = issue.split_whitespace().collect::<Vec<_>>().join(" ");
                key_issues.push((path, line, issue.chars().take(300).collect()));
            }
        }
        let findings = Findings {
            initial: if history_missing {
                None
            } else {
                report.described.score
            },
            comments: comments.iter().map(|c| c.severity).collect(),
            open: threads.iter().filter_map(|t| severity(&t.body)).collect(),
            failed_chunk: outcome.failed_chunks > 0,
            security_failed: outcome.failed_security > 0,
            unverified: !outcome.unverified.is_empty(),
            skipped,
        };
        let verdict = findings.evaluate(minimum);
        let confidence = if skipped {
            String::new()
        } else {
            match (verdict.score, minimum) {
                (Some(n), Some(m)) if verdict.gate_failed => {
                    format!("Merge confidence {n}/5 is below the required {m}/5.")
                }
                (Some(n), _) => format!("Merge confidence {n}/5."),
                (None, Some(m)) => format!("Merge confidence unavailable (minimum {m}/5)."),
                _ => String::new(),
            }
        };
        Self {
            key_issues,
            open: threads.len(),
            basis: findings.basis(),
            verdict,
            confidence,
            comments: comments.iter().copied().map(inline).collect(),
            kept: comments,
            summary: outcome.summary.clone(),
        }
    }

    pub async fn post(&self, target: &Target<'_>) -> Receipt {
        let total = self.comments.len();
        let text = format!("**Mira Review Summary**\n\n{}", self.summary);
        let body = json!({"commit_id":target.sha,"event":"COMMENT","body":text.trim_end(),"comments":self.comments});
        match target.post("reviews", &body).await {
            Some(200..=299) => return Receipt::new(Delivery::Delivered, total, 0),
            Some(422) if total > 0 => {}
            Some(400..=499) => return Receipt::new(Delivery::Failed, 0, 0),
            _ => return Receipt::new(Delivery::Unknown, 0, total),
        }
        // Only a definitive validation rejection permits a second attempt.
        // Fall back to the individual comment endpoint, pinned to the same SHA.
        let mut posted = 0;
        for comment in &self.comments {
            // A missed synchronize event should not allow a long fallback
            // sequence to keep posting against an obsolete commit.
            let Ok(latest) = target.github.state(target.pr, target.token).await else {
                break;
            };
            if latest.head.sha != target.sha || latest.state != "open" || latest.merged {
                return Receipt::new(Delivery::Stale, posted, 0);
            }
            let mut item = comment.clone();
            item["commit_id"] = json!(target.sha);
            match target.post("comments", &item).await {
                Some(200..=299) => posted += 1,
                Some(422) => continue,
                Some(400..=499) => break,
                _ => return Receipt::new(Delivery::Unknown, posted, 1),
            }
        }
        let status = if posted == total {
            Delivery::Delivered
        } else if posted > 0 {
            Delivery::Partial
        } else {
            Delivery::Failed
        };
        Receipt::new(status, posted, 0)
    }
}

/// What GitHub confirmed. Findings neither delivered nor unknown failed.
pub(crate) struct Receipt {
    pub status: Delivery,
    pub delivered: usize,
    pub unknown: usize,
}

impl Receipt {
    pub fn new(status: Delivery, delivered: usize, unknown: usize) -> Self {
        Self {
            status,
            delivered,
            unknown,
        }
    }

    /// Python's versioned `outcome_json`. The dashboard validates the counts.
    /// Keep model output and provider errors out of it.
    pub fn outcome(&self, report: &Report, retained: usize, model: &Model) -> Value {
        let outcome = &report.outcome;
        let failed = retained - self.delivered - self.unknown;
        let status = if self.delivered == retained {
            "complete"
        } else if self.delivered > 0 {
            "partial"
        } else if self.unknown > 0 {
            "unknown"
        } else {
            "failed"
        };
        let coverage = if outcome.skip_reason.is_some() {
            "skipped"
        } else if outcome.failed_chunks + outcome.failed_security == 0 {
            "complete"
        } else if outcome.failed_chunks == outcome.total_chunks {
            "failed"
        } else {
            "incomplete"
        };
        let failures: Vec<_> = report
            .failures
            .iter()
            .take(20)
            .map(|f| {
                let paths: Vec<String> = f
                    .paths
                    .iter()
                    .take(8)
                    .map(|p| p.chars().take(256).collect())
                    .collect();
                json!({"stage":f.stage,"chunk":f.chunk,"paths":paths,"reason":f.reason,
                    "hops":null,"diagnostics":[]})
            })
            .collect();
        let failure_count = outcome.failed_chunks
            + outcome.failed_security
            + usize::from(outcome.failed_dependency);
        json!({
            "version":1,"drafted":null,"retained":retained,"delivered":self.delivered,
            "failed":failed,"unknown":self.unknown,"status":status,"coverage":coverage,
            "delivery_error":matches!(self.status, Delivery::Failed | Delivery::Unknown),
            "diagnostics":{
                "review_model":model.name(),"fallback_model":model.fallback(),"api_style":"chat",
                "total_chunks":outcome.total_chunks,"failure_count":failure_count,
                "failures":failures,
            },
        })
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Delivery {
    Preview,
    Skipped,
    Delivered,
    Partial,
    Failed,
    Unknown,
    Stale,
}

pub(crate) struct Check {
    pub conclusion: &'static str,
    pub title: &'static str,
    pub summary: String,
}

impl Check {
    pub fn cancelled() -> Self {
        Self {
            conclusion: "cancelled",
            title: "Code Review Cancelled",
            summary: "Review cancelled. Check the latest commit for the current review.".into(),
        }
    }
    pub fn failed() -> Self {
        Self {
            conclusion: "failure",
            title: "Code Review Failed",
            summary: "The review could not complete.".into(),
        }
    }
    pub fn evaluate(
        report: &Report,
        review: &Review,
        delivery: Delivery,
        walkthrough: bool,
    ) -> Self {
        let outcome = &report.outcome;
        let skipped = outcome.skip_reason.is_some();
        let (mut conclusion, mut title, details) = match delivery {
            Delivery::Stale => return Self::cancelled(),
            _ if outcome.failed_chunks > 0 && outcome.failed_chunks == outcome.total_chunks => {
                ("failure", "Code Review Failed", "All review chunks failed.")
            }
            Delivery::Failed => (
                "failure",
                "Finding Delivery Failed",
                "GitHub rejected the findings.",
            ),
            Delivery::Partial => (
                "neutral",
                "Finding Delivery Incomplete",
                "Only some findings were posted.",
            ),
            Delivery::Unknown => (
                "neutral",
                "Finding Delivery Unconfirmed",
                "GitHub did not confirm delivery.",
            ),
            _ if outcome.failed_chunks > 0 => (
                "neutral",
                "Code Review Incomplete",
                "Part of the diff could not be reviewed.",
            ),
            _ if outcome.failed_security > 0 => (
                "neutral",
                "Code Review Incomplete",
                "The security pass failed.",
            ),
            _ if skipped => (
                "success",
                "Code Review Complete",
                "No files were selected for review.",
            ),
            _ if walkthrough && review.verdict.score.is_none() => (
                "neutral",
                "Code Review Completed with Warnings",
                "The walkthrough or open threads were unavailable.",
            ),
            _ => ("success", "Code Review Complete", "Review finished."),
        };
        if review.verdict.gate_failed {
            if conclusion != "failure" {
                title = "Merge Confidence Check Failed";
            }
            conclusion = "failure";
        }
        let summary = format!("{} {details}", review.confidence).trim().to_owned();
        Self {
            conclusion,
            title,
            summary,
        }
    }
}
