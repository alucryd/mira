use super::{Config, DATA, Pass, critique, diff::File};
use crate::confidence::Severity;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::LazyLock;

pub(super) fn severity(name: &str) -> Severity {
    match name.trim().to_ascii_lowercase().as_str() {
        "error" | "critical" | "blocker" => Severity::Blocker,
        "warning" | "warn" => Severity::Warning,
        "nitpick" | "nit" | "style" => Severity::Nitpick,
        _ => Severity::Suggestion,
    }
}

fn mentions(text: &str, list: &[String]) -> bool {
    list.iter().any(|kw| text.contains(kw))
}

fn exploitable(text: &str) -> bool {
    static SPECIAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(rce|csrf|ssrf)\b").unwrap());
    mentions(text, &DATA.exploitable) || SPECIAL.is_match(text)
}

/// Plain defects the security pass noticed keep their category. Anything else
/// it reports is a security finding, whatever the model called it.
fn is_security(category: &str, text: &str) -> bool {
    let text = text.to_lowercase();
    !matches!(
        category,
        "bug"
            | "error-handling"
            | "race-condition"
            | "resource-leak"
            | "performance"
            | "configuration"
    ) || exploitable(&text)
        || mentions(&text, &DATA.security)
}

fn classify(level: Severity, category: &str, text: &str) -> Severity {
    let text = text.to_lowercase();
    if exploitable(&text) {
        Severity::Blocker
    } else if category == "security" || mentions(&text, &DATA.security) {
        Severity::Warning
    } else if category == "style"
        || (mentions(&text, &DATA.style)
            && !["bug", "error", "crash", "security", "vulnerability"]
                .iter()
                .any(|kw| text.contains(kw)))
    {
        Severity::Nitpick
    } else {
        level
    }
}

#[derive(Deserialize)]
struct Draft {
    path: String,
    line: i64,
    end_line: Option<i64>,
    #[serde(default)]
    severity: String,
    #[serde(default = "other")]
    category: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default = "half")]
    confidence: f64,
    suggestion: Option<String>,
    #[serde(default)]
    existing_code: String,
}
fn other() -> String {
    "other".to_string()
}
fn half() -> f64 {
    0.5
}

#[derive(Clone, Serialize, Debug)]
pub struct Comment {
    pub path: String,
    pub line: u64,
    pub end_line: Option<u64>,
    pub severity: Severity,
    pub category: String,
    pub title: String,
    pub body: String,
    pub confidence: f64,
    pub suggestion: Option<String>,
    /// Quote and diff for the self-check. Never published.
    #[serde(skip)]
    pub(super) evidence: String,
    /// Found without a model, so the self-check must not drop it.
    #[serde(skip)]
    pub(super) certain: bool,
}

pub(super) fn secret(path: &str, line: u64, label: &str) -> Comment {
    let title = format!("Hardcoded {label} in diff");
    let body = format!(
        "Deterministic scan found a {label} on the added line. Rotate/remove this key and move it to a secret store. Confidence 0.9."
    );
    Comment {
        path: path.into(),
        line,
        end_line: None,
        severity: Severity::Blocker,
        category: "security".into(),
        title,
        body,
        confidence: 0.9,
        suggestion: None,
        evidence: String::new(),
        certain: true,
    }
}

fn cited(file: &File, quote: &str) -> bool {
    let quote = quote.trim();
    if quote.is_empty() {
        return true;
    }
    let mut views = [vec![], vec![], vec![]];
    for line in file
        .hunks
        .iter()
        .flat_map(|h| h.text.lines())
        .filter(|s| !s.starts_with("@@"))
    {
        let body = line.strip_prefix(['+', '-', ' ']).unwrap_or(line);
        views[0].push(body);
        if !line.starts_with('-') {
            views[1].push(body);
        }
        if !line.starts_with('+') {
            views[2].push(body);
        }
    }
    let squash = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let needle = squash(quote);
    if views
        .iter()
        .any(|lines| squash(&lines.join("\n")).contains(&needle))
    {
        return true;
    }
    let mut anchors = quote
        .lines()
        .map(str::trim)
        .filter(|s| s.chars().count() >= 12)
        .peekable();
    anchors.peek().is_some() && anchors.all(|s| views[0].iter().any(|l| l.trim() == s))
}

impl Draft {
    fn locate(self, files: &[File], pass: Pass) -> Option<Comment> {
        let file = files.iter().find(|f| f.path == self.path)?;
        if self.line < 1
            || self
                .suggestion
                .as_ref()
                .is_some_and(|s| !s.is_empty() && self.body.trim().is_empty())
        {
            return None;
        }
        let mut line = self.line as u64;
        let mut end_line = self
            .end_line
            .filter(|&end| end > self.line)
            .map(|x| x as u64);
        let ranges = file
            .hunks
            .iter()
            .map(|h| (h.start, h.start + h.length.saturating_sub(1)));
        if !ranges
            .clone()
            .any(|(start, end)| (start..=end).contains(&line))
        {
            let nearest = ranges
                .flat_map(|(start, end)| [start, end])
                .min_by_key(|n| n.abs_diff(line))?;
            if nearest == 0 || nearest.abs_diff(line) > 5 {
                return None;
            }
            line = nearest;
            end_line = None;
        }
        let suggestion = self.suggestion.filter(|s| {
            self.existing_code.is_empty()
                || (self.existing_code.trim() != s.trim() && cited(file, &self.existing_code))
        });
        let title = self.title.chars().take(80).collect::<String>();
        let text = format!("{} {}", title, self.body);
        let category = match pass {
            Pass::Security if is_security(&self.category, &text) => "security".into(),
            Pass::Dependency => "dependency".into(),
            _ => self.category,
        };
        let severity = classify(severity(&self.severity), &category, &text);
        Some(Comment {
            evidence: critique::evidence(file, &self.existing_code, line, end_line),
            certain: false,
            path: self.path,
            line,
            end_line,
            severity,
            category,
            title,
            body: self.body,
            confidence: self.confidence,
            suggestion,
        })
    }
}

/// Drop a leading reasoning block. None if it never ends.
pub fn without_thoughts(text: &str) -> Option<&str> {
    let text = text.trim();
    if text.starts_with("<think>") {
        Some(text.split_once("</think>")?.1.trim())
    } else {
        Some(text)
    }
}

/// Decode common local-model wrappers before checking the response schema.
pub fn review_object(text: &str) -> Option<serde_json::Value> {
    let mut text = without_thoughts(text)?;
    if text.starts_with("```") {
        text = text.split_once('\n')?.1.strip_suffix("```")?.trim();
    }
    let mut value: serde_json::Value = serde_json::from_str(text).ok()?;
    let object = value.as_object_mut()?;
    if let Some(raw) = object.get_mut("comments")
        && let Some(s) = raw.as_str()
    {
        *raw = serde_json::from_str(s).ok()?;
    }
    Some(value)
}

/// A finding the model considers most critical.
#[derive(Clone, Deserialize)]
pub struct KeyIssue {
    pub issue: String,
    pub path: String,
    pub line: u64,
}

impl KeyIssue {
    /// Whether a finding is still there for it. The model sometimes gives the
    /// line of the function instead.
    pub fn concerns(&self, c: &Comment) -> bool {
        let lines = c.line.saturating_sub(3)..=c.end_line.unwrap_or(c.line) + 3;
        c.path == self.path && lines.contains(&self.line)
    }
}

type Parsed = (Vec<Comment>, Vec<KeyIssue>, String);

pub(super) fn parse(text: &str, files: &[File], pass: Pass) -> Option<Parsed> {
    #[derive(Deserialize)]
    struct Response {
        #[serde(default)]
        comments: Vec<Draft>,
        #[serde(default)]
        key_issues: serde_json::Value,
        #[serde(default)]
        summary: String,
    }
    let result: Response = serde_json::from_value(review_object(text)?).ok()?;
    if result
        .comments
        .iter()
        .any(|c| !(0.0..=1.0).contains(&c.confidence))
    {
        return None;
    }
    Some((
        result
            .comments
            .into_iter()
            .filter_map(|draft| draft.locate(files, pass))
            .collect(),
        // These are optional, so a malformed one must not fail the review.
        result
            .key_issues
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|issue| KeyIssue::deserialize(issue).ok())
            .collect(),
        result.summary,
    ))
}

fn similarity(a: &str, b: &str, identifiers: bool) -> f64 {
    fn tokens(s: &str, identifiers: bool) -> HashSet<&str> {
        if identifiers {
            s.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            s.split_whitespace().collect()
        }
    }
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (a, b) = (tokens(&a, identifiers), tokens(&b, identifiers));
    if a.len().min(b.len()) < if identifiers { 8 } else { 1 } {
        return 0.0;
    }
    a.intersection(&b).count() as f64 / a.union(&b).count() as f64
}

fn duplicate(a: &Comment, b: &Comment) -> bool {
    // Their wording is a template, so two packages or two keys look alike.
    if a.certain && b.certain {
        return (&a.path, a.line) == (&b.path, b.line);
    }
    let title = similarity(&a.title, &b.title, false);
    if a.path != b.path {
        return title >= 0.8 && similarity(&a.body, &b.body, false) >= 0.5;
    }
    let end_a = a.end_line.unwrap_or(a.line);
    let end_b = b.end_line.unwrap_or(b.line);
    if a.category == b.category {
        if (a.line, end_a) == (b.line, end_b) {
            return true;
        }
        if a.line.abs_diff(b.line) <= 3
            && similarity(
                &format!("{} {}", a.title, a.body),
                &format!("{} {}", b.title, b.body),
                true,
            ) >= 0.25
        {
            return true;
        }
    }
    title >= 0.6 || (title >= 0.2 && a.line <= end_b && b.line <= end_a)
}

pub(super) fn filter(mut comments: Vec<Comment>, config: &Config) -> Vec<Comment> {
    let filter = &config.filter;
    let mut floor = filter.confidence_threshold;
    let mut minimum = severity(&filter.min_severity);
    if config.round >= 2 {
        floor = floor.max(if config.round >= 3 { 0.85 } else { 0.8 });
        minimum = minimum.max(Severity::Warning);
    }
    comments.retain(|c| {
        c.severity >= minimum
            && c.confidence
                >= floor.max(
                    filter
                        .category_confidence_thresholds
                        .get(&c.category)
                        .copied()
                        .unwrap_or_default(),
                )
    });
    comments.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| b.confidence.total_cmp(&a.confidence))
    });
    let mut retained: Vec<Comment> = vec![];
    let mut remaining = filter.max_comments;
    for c in comments {
        if c.severity < Severity::Warning && remaining == 0 {
            break;
        }
        if let Some(prev) = retained.iter_mut().find(|prev| duplicate(&c, prev)) {
            prev.certain |= c.certain;
        } else {
            if c.severity < Severity::Warning {
                remaining -= 1
            }
            retained.push(c);
        }
    }
    retained
}
