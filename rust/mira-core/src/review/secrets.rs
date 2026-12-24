//! Find hardcoded credentials in added lines, without a model.
use super::{Comment, DATA, diff::File, findings};
use regex::{Regex, RegexBuilder};
use std::collections::HashMap;
use std::sync::LazyLock;

const MAX_PER_FILE: usize = 5;
/// Bits per character. Placeholders have less.
const MIN_ENTROPY: f64 = 3.5;

struct Pattern {
    regex: Regex,
    label: &'static str,
}

fn compile(source: &str, ignore_case: bool) -> Regex {
    RegexBuilder::new(source)
        .case_insensitive(ignore_case)
        .build()
        .expect("valid embedded pattern")
}

static PATTERNS: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
    DATA.secrets
        .iter()
        .map(|(source, ignore_case, label)| Pattern {
            regex: compile(source, *ignore_case),
            label,
        })
        .collect()
});
static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| compile(&DATA.secret_placeholder, true));

fn entropy(text: &str) -> f64 {
    let mut counts = HashMap::new();
    for c in text.chars() {
        *counts.entry(c).or_insert(0_u32) += 1;
    }
    let total = f64::from(counts.values().sum::<u32>());
    -counts
        .values()
        .map(|&n| f64::from(n) / total)
        .map(|share| share * share.log2())
        .sum::<f64>()
}

fn added(file: &File) -> Vec<(u64, &str)> {
    let mut found = vec![];
    for hunk in &file.hunks {
        let mut number = hunk.start;
        for line in hunk.text.lines() {
            if let Some(text) = line.strip_prefix('+') {
                found.push((number, text));
            }
            if !line.starts_with(['@', '-', '\\']) {
                number += 1;
            }
        }
    }
    found
}

/// Expects hunks as they are in the diff, before nearby ones are merged.
/// Reports each kind of credential once per file and never quotes it.
pub(super) fn scan(files: &[File]) -> Vec<Comment> {
    let mut comments = vec![];
    for file in files {
        let lines = added(file);
        let hits = PATTERNS.iter().enumerate().filter_map(|(i, pattern)| {
            // Only the last pattern matches by name rather than by key format.
            let by_name = i + 1 == PATTERNS.len();
            let (line, _) = lines.iter().find(|(_, text)| {
                pattern.regex.captures(text).is_some_and(|found| {
                    !by_name
                        || (entropy(&found[1]) >= MIN_ENTROPY && !PLACEHOLDER.is_match(&found[1]))
                })
            })?;
            Some(findings::secret(&file.path, *line, pattern.label))
        });
        comments.extend(hits.take(MAX_PER_FILE));
    }
    comments
}
