//! The comment that describes the whole pull request. Each review updates it.
use crate::{command::MARKER as REPLY, delivery::Review, model::Report};
use mira_core::{
    confidence::{Basis, Score, Severity},
    links::Edge,
    review::Review as Options,
};
use serde::Deserialize;

/// Python looks for the same marker, so either server continues the comment.
pub(crate) const MARKER: &str = "<!-- mira-walkthrough -->";

fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// The first few paths, and how many there are beyond these.
fn list(paths: &[String], shown: usize) -> String {
    let named: Vec<_> = paths.iter().take(shown).map(|p| format!("`{p}`")).collect();
    let more = match paths.len().saturating_sub(shown) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    named.join(", ") + &more
}

/// Why the review has its score. The model's own words only stand if the
/// findings did not settle it.
fn reason(report: &Report, basis: Basis, bot: &str) -> (String, String) {
    let earlier = |open| match open {
        0 => String::new(),
        n => format!(" ({n} still open from an earlier review)"),
    };
    let (label, reason) = match basis {
        Basis::Model => {
            return (
                report.described.label.clone(),
                report.described.reason.clone(),
            );
        }
        Basis::Blockers { total, open } => (
            "Do not merge",
            format!(
                "Found {} that must be fixed before merge{}.",
                count(total, "blocker"),
                earlier(open)
            ),
        ),
        Basis::Incomplete => {
            let outcome = &report.outcome;
            let (failed, total) = (outcome.failed_chunks, outcome.total_chunks);
            let what = match (failed, outcome.failed_security) {
                (0, _) => "The security pass did not complete".into(),
                (_, 0) => format!("{failed} of {total} review chunks failed"),
                _ => format!("{failed} of {total} review chunks and the security pass failed"),
            };
            (
                "Review incomplete",
                // `review-rest` only covers failed review chunks.
                format!(
                    "{what}, so findings may be missing. Comment `@{bot} {}` to retry.",
                    if failed > 0 { "review-rest" } else { "review" }
                ),
            )
        }
        Basis::Warnings { total, open } => (
            "Needs review",
            format!(
                "Found {total} warnings that need attention before merge{}.",
                earlier(open)
            ),
        ),
        Basis::StillOpen(open) => (
            "Earlier findings still open",
            format!(
                "No new issues in this push; {} from an earlier review {} still open.",
                count(open, "warning"),
                if open == 1 { "is" } else { "are" }
            ),
        ),
        Basis::Unverified => (
            "No confirmed issues",
            "No confirmed issues; possible issues are listed below for a manual check.".into(),
        ),
        Basis::Clean => (
            "No issues to flag",
            "No issues found in the reviewed changes.".into(),
        ),
    };
    (label.into(), reason)
}

fn totals(report: &Report, review: &Review) -> String {
    let mut parts = vec![];
    let reviewed = report.outcome.reviewed_paths.len();
    if reviewed > 0 {
        parts.push(count(reviewed, "file") + " reviewed");
    }
    if !review.kept.is_empty() {
        let kinds: Vec<_> = [
            (Severity::Blocker, "🛑", "blocker"),
            (Severity::Warning, "⚠️", "warning"),
            (Severity::Suggestion, "💡", "suggestion"),
            (Severity::Nitpick, "💬", "nitpick"),
        ]
        .into_iter()
        .filter_map(|(severity, emoji, name)| {
            let n = review
                .kept
                .iter()
                .filter(|c| c.severity == severity)
                .count();
            (n > 0).then(|| format!("{emoji} {}", count(n, name)))
        })
        .collect();
        parts.push(format!(
            "{} ({})",
            count(review.kept.len(), "comment"),
            kinds.join(", ")
        ));
    }
    if review.open > 0 {
        parts.push(count(review.open, "unresolved thread"));
    }
    parts.join(" · ")
}

/// None if the model did not describe the pull request.
pub(crate) fn render(
    report: &Report,
    review: &Review,
    minimum: Option<Score>,
    options: &Options,
    dependents: &[Edge],
    bot: &str,
) -> Option<String> {
    let summary = report.described.summary.as_ref()?;
    let outcome = &report.outcome;
    let mut parts = vec![format!("{MARKER}\n## Mira PR Walkthrough")];
    if review.verdict.gate_failed {
        let retry = match (review.verdict.score, minimum) {
            (None, Some(_)) => format!(" Comment `@{bot} review` to retry."),
            _ => String::new(),
        };
        parts.push(format!(
            "> **Merge confidence check failed.** {}{retry}",
            review.confidence
        ));
    }
    parts.push(summary.clone());
    if outcome.failed_chunks > 0 {
        parts.push(format!(
            "> ⚠️ **Review incomplete: {} of {} failed.** No findings were returned for {}. Comment `@{bot} review-rest` to retry.",
            outcome.failed_chunks,
            count(outcome.total_chunks, "chunk"),
            list(&outcome.failed_paths, 8),
        ));
    }
    if outcome.failed_security > 0 {
        let failed = report.failures.iter().filter(|f| f.stage == "security");
        let mut paths: Vec<_> = failed.flat_map(|f| f.paths.clone()).collect();
        paths.sort();
        paths.dedup();
        parts.push(format!(
            "> ⚠️ **Security review incomplete:** the security pass failed for {}. Security findings may be missing from this review.",
            list(&paths, 6)
        ));
    }
    if options.walkthrough_sequence_diagram
        && let Some(diagram) = &report.described.diagram
    {
        parts.push(format!("```mermaid\n{diagram}\n```"));
    }
    if let Some(score) = review.verdict.score {
        let (label, reason) = reason(report, review.basis, bot);
        let dots: String = (1..=5)
            .map(|n| if n <= score.get() { '◉' } else { '○' })
            .collect();
        let reason = if reason.is_empty() {
            reason
        } else {
            format!("- {reason}\n")
        };
        let mut files = String::new();
        if !review.key_issues.is_empty() {
            files = "\n**Key files to review:**\n".into();
            for (path, line, issue) in &review.key_issues {
                files += &format!("- `{path}:{line}` — {issue}\n");
            }
        }
        parts.push(format!(
            "<details>\n<summary><b>Confidence: {score}/5</b> &nbsp; {dots} &nbsp; {label}</summary>\n\n{reason}{files}\n</details>"
        ));
    }
    let unverified = &outcome.unverified;
    if !unverified.is_empty() {
        let mut lines: Vec<_> = unverified
            .iter()
            .take(5)
            .map(|c| format!("- `{}:{}` — {}", c.path, c.line, c.title))
            .collect();
        if unverified.len() > 5 {
            lines.push(format!("- _…and {} more_", unverified.len() - 5));
        }
        parts.push(format!(
            "<details>\n<summary><b>Worth a look (not verified)</b> — {}</summary>\n\n_Possible issues Mira's self-check could not confirm from the diff. Not posted as comments; check them yourself._\n\n{}\n\n</details>",
            unverified.len(),
            lines.join("\n")
        ));
    }
    if options.blast_radius && !dependents.is_empty() {
        let repos = match dependents.len() {
            1 => "repository",
            _ => "repositories",
        };
        let total: usize = dependents.iter().map(|edge| edge.refs.len()).sum();
        let mut lines = vec![format!(
            "> **Blast Radius** — {} dependent {repos}, {total} total references\n>",
            dependents.len()
        )];
        lines.extend(dependents.iter().take(20).map(|edge| {
            let refs = count(edge.refs.len(), "reference");
            format!("> `{}` — {refs}", edge.source)
        }));
        if dependents.len() > 20 {
            lines.push(format!("> _…and {} more_", dependents.len() - 20));
        }
        parts.push(lines.join("\n"));
    }
    let totals = totals(report, review);
    if !totals.is_empty() {
        parts.push(format!("*{totals}*"));
    }
    let skipped = &outcome.skipped_paths;
    if !skipped.is_empty() {
        let mut lines: Vec<_> = skipped.iter().take(8).map(|p| format!("- `{p}`")).collect();
        if skipped.len() > 8 {
            lines.push(format!("- _…and {} more_", skipped.len() - 8));
        }
        parts.push(format!(
            "---\n\n### 📋 Reviewed {} of {} files\n\nThis PR is large enough that some files were skipped to keep the review focused on the highest-priority changes. To review the rest, comment `@{bot} review-rest` on this PR.\n\n**Skipped:**\n{}",
            outcome.reviewed_paths.len(),
            outcome.total_paths.len(),
            lines.join("\n")
        ));
    }
    parts.push(format!(
        "---\n> Comment `@{bot} help` to get the list of available commands and usage tips."
    ));
    // With a personal token, Mira's comments look like they came from a user.
    parts.push(REPLY.into());
    Some(parts.join("\n\n"))
}

/// How `review.pr_summary` changes the pull request's description.
#[derive(Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    #[default]
    Disable,
    /// Keep what the author wrote and add a marked block, or update it.
    Append,
    Replace,
}

const START: &str = "<!-- mira-pr-summary-start -->";
const END: &str = "<!-- mira-pr-summary-end -->";

/// The text before and after our block.
fn around(body: &str) -> Option<(&str, &str)> {
    let (before, rest) = body.split_once(START)?;
    Some((before.trim_end(), rest.split_once(END)?.1.trim()))
}

/// What the author wrote. Our own notes must not shape the next review.
pub(crate) fn authored(body: &str) -> String {
    match around(body) {
        Some((before, after)) => format!("{before}\n\n{after}").trim().into(),
        None => body.into(),
    }
}

/// The new description with these release notes.
pub(crate) fn describe(body: &str, notes: &str, mode: Mode) -> String {
    let notes = notes.replace(START, "").replace(END, "");
    let block = format!("{START}\n## Summary by Mira\n\n{}\n{END}", notes.trim());
    if mode == Mode::Replace {
        return block;
    }
    let (before, after) = around(body).unwrap_or((body.trim_end(), ""));
    [before, &block, after]
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}
