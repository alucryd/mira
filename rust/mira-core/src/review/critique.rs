//! A second look at drafted findings. The model grades the evidence for each
//! one, and code decides what to keep.
use super::{
    Comment, Config, Message, Outcome,
    diff::{File, Hunk},
    prompt::redact,
    review_object,
};
use crate::confidence::Severity;
use serde_json::Value;

/// Diff lines shown on each side of the cited lines.
const CONTEXT: usize = 20;
const MAX_DIFF: usize = 2400;
/// Confidence a finding needs when its evidence is only plausible.
const PLAUSIBLE: f64 = 0.75;

const PROMPT: &str = "You are grading draft PR comments produced by another reviewer. For each comment, grade how well the shown code supports the claimed issue:

- `proven` — the shown code demonstrates the issue and the reasoning is correct.
- `plausible` — consistent with the shown code but depends on behaviour or code not shown (cross-file contracts, runtime values). Real findings often land here; this is a valid grade, not a failure.
- `unsupported` — the shown code contradicts the claim, the language-semantics reasoning is wrong (e.g. 'decorator only registers last route' — stacked decorators register both), or it's a style preference dressed up as an issue.

Grade the evidence; do NOT construct counter-arguments. A subtle issue clearly visible in the code (a predicate with side effects, an idiom misuse) is `proven` even if reasonable people might ship it anyway. Grade the code fact, not the consequence: when the shown code does what the comment says it does (returns a fresh instance instead of the receiver, skips a guard, compares a value to itself), that is `proven` even though the effect on callers or tests is inferred. Reserve `plausible` for comments whose claimed behaviour itself, not merely its impact, depends on code you cannot see.

";

// The local client uses JSON mode rather than tool calls.
const OUTPUT: &str = "
Return a JSON object with a verdicts array holding one verdict per draft comment, in input order. Each verdict needs index (the number in brackets), evidence (proven, plausible or unsupported) and reason (one short sentence).";

fn shorten(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.into(),
    }
}

fn window(hunk: &Hunk, start: u64, end: u64) -> String {
    let lines: Vec<_> = hunk.text.lines().collect();
    let mut number = hunk.start;
    let mut cited = vec![];
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with("@@") {
            // Nearby hunks are merged, so a header can also appear further down.
            number = line
                .split_once(" +")
                .and_then(|(_, s)| s.split([',', ' ']).next()?.parse().ok())
                .unwrap_or(number);
        } else if !line.starts_with(['-', '\\']) {
            if (start..=end).contains(&number) {
                cited.push(i);
            }
            number += 1;
        }
    }
    let (Some(first), Some(last)) = (cited.first(), cited.last()) else {
        return hunk.text.clone();
    };
    let from = first.saturating_sub(CONTEXT);
    let to = (last + 1 + CONTEXT).min(lines.len());
    let mut text = lines[from..to].join("\n");
    if from > 0 {
        text = format!("… [{from} earlier line(s) of this hunk omitted]\n{text}");
    }
    if to < lines.len() {
        text += &format!(
            "\n… [{} later line(s) of this hunk omitted]",
            lines.len() - to
        );
    }
    text
}

/// What the grader sees of the code behind a finding.
pub(super) fn evidence(file: &File, quote: &str, line: u64, end_line: Option<u64>) -> String {
    let end = end_line.unwrap_or(line);
    let quote = match quote.trim() {
        "" => "(no code citation)".into(),
        quote => shorten(quote, 400),
    };
    let windows: Vec<_> = file
        .hunks
        .iter()
        .filter(|h| line < h.start + h.length.max(1) && h.start <= end)
        .map(|h| window(h, line, end))
        .collect();
    let mut text = format!("    Cites: {quote}\n");
    if !windows.is_empty() {
        let diff = shorten(&windows.join("\n"), MAX_DIFF);
        text += &format!("    Diff (window around the cited lines):\n{diff}\n");
    }
    text
}

fn keep(verdict: &Value, comment: &Comment) -> bool {
    match verdict["evidence"].as_str() {
        Some("proven") => true,
        Some("plausible") => {
            comment.severity >= Severity::Warning && comment.confidence >= PLAUSIBLE
        }
        Some("unsupported") => false,
        // Some models answer keep or drop instead.
        _ => verdict["keep"] == true,
    }
}

/// Outlives the plan, which is consumed by the first pass.
pub struct Critic {
    rules: String,
    show_unverified: bool,
}

impl Critic {
    pub(super) fn new(config: &Config) -> Self {
        let custom = config.custom_rules.iter().map(|rule| {
            let (title, content) = (rule.title.trim(), rule.content.trim());
            if title.is_empty() {
                content.to_owned()
            } else {
                format!("{title}: {content}")
            }
        });
        let rules: Vec<_> = config
            .learned_rules
            .iter()
            .cloned()
            .chain(custom)
            .map(|rule| format!("- {rule}\n"))
            .collect();
        Self {
            show_unverified: config.review.show_unverified_findings,
            rules: if rules.is_empty() {
                String::new()
            } else {
                format!(
                    "## Team preferences (do NOT grade comments that enforce these as unsupported)\n\n{}\n",
                    rules.concat()
                )
            },
        }
    }

    /// None if there is nothing to grade. Prompts hide credentials, so the
    /// grader could not confirm the ones found by the scan.
    pub fn messages(&self, comments: &[Comment]) -> Option<Vec<Message>> {
        let drafts: Vec<_> = comments
            .iter()
            .filter(|c| !c.certain)
            .enumerate()
            .map(|(i, c)| {
                format!(
                    "[{i}] {}:{} — {} / {}\n    Title: {}\n    Body:  {}\n{}",
                    c.path,
                    c.line,
                    format!("{:?}", c.severity).to_uppercase(),
                    c.category,
                    c.title,
                    c.body.trim().chars().take(500).collect::<String>(),
                    c.evidence,
                )
            })
            .collect();
        if drafts.is_empty() {
            return None;
        }
        Some(vec![Message {
            role: "user",
            content: redact(&format!(
                "{PROMPT}{}## Draft comments\n\n{}{OUTPUT}",
                self.rules,
                drafts.join("\n")
            )),
        }])
    }

    /// Drop the findings the reply does not support. A reply without verdicts
    /// says nothing about them, so it changes nothing and returns an error.
    pub fn apply(&self, reply: &str, outcome: &mut Outcome) -> Result<(), &'static str> {
        let data = review_object(reply).ok_or("invalid structured output")?;
        let verdicts = data["verdicts"]
            .as_array()
            .filter(|v| !v.is_empty())
            .ok_or("missing verdicts")?;
        let drafts: Vec<_> = outcome.comments.iter().filter(|c| !c.certain).collect();
        // Without any index, trust the order only if no verdict is missing.
        let ordered = verdicts.len() == drafts.len()
            && verdicts
                .iter()
                .all(|verdict| verdict.get("index").is_none());
        let mut kept = vec![false; drafts.len()];
        let mut plausible = vec![false; drafts.len()];
        for (position, verdict) in verdicts.iter().enumerate() {
            let index = &verdict["index"];
            let index = if ordered {
                Some(position)
            } else {
                index
                    .as_u64()
                    .and_then(|n| n.try_into().ok())
                    .or_else(|| index.as_str()?.trim().parse().ok())
            };
            if let Some(i) = index
                && let Some(comment) = drafts.get(i)
            {
                kept[i] |= keep(verdict, comment);
                plausible[i] |= verdict["evidence"] == "plausible";
            }
        }
        if self.show_unverified {
            outcome.unverified = drafts
                .iter()
                .enumerate()
                .filter(|&(i, _)| plausible[i] && !kept[i])
                .map(|(_, &c)| c.clone())
                .collect();
        }
        let mut kept = kept.into_iter();
        let comments = &mut outcome.comments;
        comments.retain(|c| c.certain || kept.next().unwrap_or(false));
        if comments.is_empty() && outcome.failed_chunks == 0 && !outcome.summary.is_empty() {
            outcome.summary = super::CLEAN.into();
        }
        Ok(())
    }
}
