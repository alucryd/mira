//! Turn feedback on merged pull requests into rules for later reviews. The
//! thresholds and wording match Python's `feedback.py`.
use super::{
    Message,
    findings::review_object,
    prompt::{REVIEW, redact},
};
use minijinja::context;
use serde::Serialize;
use std::collections::BTreeMap;

const MIN_REJECTS_PER_DIR: usize = 3;
const MIN_REJECTS: usize = 5;
const MIN_EVENTS_FOR_ACCEPT: usize = 5;
const ACCEPT_RATE: f64 = 0.8;
const MAX_COMMENTS: usize = 50;
const MAX_RULES: usize = 5;

pub struct Feedback {
    pub category: String,
    pub path: String,
    /// Otherwise it was rejected.
    pub accepted: bool,
}

pub struct Suggestion {
    pub text: String,
    pub source: &'static str,
    pub category: String,
    pub pattern: String,
    pub samples: usize,
}

/// Rules that follow from counting accepted and rejected findings.
pub fn patterns(events: &[Feedback]) -> Vec<Suggestion> {
    #[derive(Default)]
    struct Count<'a> {
        accepted: usize,
        rejected: usize,
        by_dir: BTreeMap<&'a str, usize>,
    }
    let mut counts: BTreeMap<&str, Count> = BTreeMap::new();
    for event in events
        .iter()
        .filter(|e| !matches!(e.category.as_str(), "" | "unknown"))
    {
        let count = counts.entry(&event.category).or_default();
        if event.accepted {
            count.accepted += 1;
        } else {
            count.rejected += 1;
            if let Some((dir, _)) = event.path.split_once('/') {
                *count.by_dir.entry(dir).or_default() += 1;
            }
        }
    }
    let mut rules = vec![];
    for (category, count) in counts {
        let mut suggest = |text, source, pattern, samples| {
            rules.push(Suggestion {
                text,
                source,
                category: category.into(),
                pattern,
                samples,
            });
        };
        let rejected = count.rejected;
        // A category-wide rule replaces narrower or contradicting ones.
        if rejected >= MIN_REJECTS {
            suggest(
                format!(
                    "This team frequently rejects '{category}' suggestions ({rejected} rejections). Raise the bar significantly for this category — only flag clear, high-confidence issues."
                ),
                "reject_pattern",
                String::new(),
                rejected,
            );
            continue;
        }
        for (dir, n) in count.by_dir {
            if !dir.is_empty() && n >= MIN_REJECTS_PER_DIR {
                suggest(
                    format!(
                        "Avoid '{category}' comments on files in {dir}/ — this team has rejected {n} such suggestions."
                    ),
                    "reject_pattern",
                    format!("{dir}/**"),
                    n,
                );
            }
        }
        let accepted = count.accepted;
        let total = accepted + rejected;
        let rate = accepted as f64 / total as f64;
        if total >= MIN_EVENTS_FOR_ACCEPT && rate >= ACCEPT_RATE {
            suggest(
                format!(
                    "This team consistently values '{category}' feedback ({accepted}/{total} accepted, {:.0}%). Continue flagging issues in this category when you spot them.",
                    rate * 100.0
                ),
                "accept_pattern",
                String::new(),
                total,
            );
        }
    }
    rules
}

#[derive(Serialize)]
pub struct HumanComment {
    pub path: String,
    pub line: i32,
    /// None if the deployment keeps names out of prompts.
    pub author: Option<String>,
    pub body: String,
}

/// A rule an admin already approved or rejected.
#[derive(Serialize)]
pub struct Decided {
    pub status: String,
    pub rule_text: String,
}

/// Ask for patterns in what people wrote, newest comments first. Older ones
/// are left out to fit the size in characters. Returns the number included,
/// or None if too few remain to show a pattern.
pub fn request(
    comments: &[HumanComment],
    decided: &[Decided],
    max_chars: usize,
) -> Option<(Vec<Message>, usize)> {
    let template = REVIEW.get_template("synthesize_feedback").unwrap();
    (2..=comments.len().min(MAX_COMMENTS))
        .rev()
        .find_map(|count| {
            let text = template
                .render(context!(
                    comments=>&comments[..count], decided=>decided, max_rules=>MAX_RULES,
                ))
                .ok()?;
            (text.chars().count() <= max_chars).then(|| {
                let message = Message {
                    role: "user",
                    content: redact(&text),
                };
                (vec![message], count)
            })
        })
}

/// Rule texts and their evidence. None if the reply is unusable.
pub fn suggestions(reply: &str) -> Option<Vec<(String, usize)>> {
    let data = review_object(reply)?;
    let field = |v: &serde_json::Value| v.as_str().unwrap_or_default().trim().to_owned();
    Some(
        data["rules"]
            .as_array()?
            .iter()
            .take(MAX_RULES)
            .filter_map(|item| {
                let rule = field(&item["rule"]);
                let rationale = field(&item["rationale"]);
                let evidence = item["evidence_count"].as_u64().unwrap_or(0) as usize;
                match (rule.is_empty(), rationale.is_empty()) {
                    (true, _) => None,
                    (_, true) => Some((rule, evidence)),
                    _ => Some((format!("{rule} ({rationale})"), evidence)),
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_the_oldest_comments_to_fit() {
        let comments: Vec<_> = (0..60)
            .map(|i| HumanComment {
                path: "a.rs".into(),
                line: i,
                author: None,
                body: "x".repeat(1000),
            })
            .collect();
        assert_eq!(request(&comments, &[], 1_000_000).unwrap().1, 50);
        let (messages, count) = request(&comments, &[], 10_000).unwrap();
        let text = &messages[0].content;
        assert!(text.len() <= 10_000 && (5..10).contains(&count));
        assert!(text.contains("a.rs:0\n") && !text.contains("by @"));
        assert!(request(&comments, &[], 3000).is_none());
        assert!(request(&comments[..1], &[], 1_000_000).is_none());
    }
}
