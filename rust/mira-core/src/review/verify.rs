//! Ask whether findings from earlier reviews are fixed. The prompt matches
//! Python's `verify_fixes.py`, but large batches are split to fit the model.
use super::{Message, findings::review_object, prompt::redact};
use std::collections::BTreeSet;

const FULL_FILE_LINES: usize = 500;
const CONTEXT_LINES: usize = 50;

const SYSTEM: &str = "You are verifying whether code review issues have been fixed.

For each issue below, you will see the current file content (full or relevant sections) with line numbers, and a list of previously flagged issues.

For each issue:
1. Look at the referenced line number in the current code.
2. Check if the EXACT problematic code pattern described in the issue is still present at or near that line.
3. Mark as fixed (true) if ANY of these apply:
   - The problematic pattern has been removed or replaced.
   - The issue description does not match the actual code (i.e. the issue was wrong or outdated).
   - The code at the referenced location has changed such that the concern no longer applies.
4. Mark as not fixed (false) ONLY if the exact problematic pattern described in the issue is still clearly present.

Issues tagged [OUTDATED] have been flagged by GitHub as having changed code around them — these are very likely fixed.

Respond with ONLY the JSON object below, no other text:
{\"results\": [{\"id\": \"<thread_id>\", \"fixed\": true/false}, ...]}";

pub struct Issue {
    pub id: String,
    /// Zero if GitHub no longer knows the location.
    pub line: u64,
    pub outdated: bool,
    pub body: String,
}

pub struct FileIssues {
    pub path: String,
    pub content: String,
    pub issues: Vec<Issue>,
}

/// One model call and the only thread IDs its reply may name.
pub struct Request {
    pub messages: Vec<Message>,
    pub ids: BTreeSet<String>,
}

fn numbered(lines: &[&str], start: usize, end: usize) -> String {
    let width = lines.len().to_string().len();
    (start..end)
        .map(|i| format!("{:>width$}| {}", i + 1, lines[i]))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Numbered windows around each issue, merged where they touch.
fn sections(lines: &[&str], issues: &[Issue]) -> String {
    let mut ranges: Vec<_> = issues
        .iter()
        .map(|issue| {
            let at = (issue.line as usize).saturating_sub(1).min(lines.len());
            (
                at.saturating_sub(CONTEXT_LINES),
                (at + CONTEXT_LINES + 1).min(lines.len()),
            )
        })
        .collect();
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = vec![];
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
        .into_iter()
        .map(|(start, end)| numbered(lines, start, end))
        .collect::<Vec<_>>()
        .join("\n...\n")
}

/// The title and explanation without the badge, suggestion and agent prompt.
fn description(body: &str) -> String {
    let mut text = body;
    for marker in ["**Suggested fix:**", "```suggestion", "<details>"] {
        if let Some((before, _)) = text.split_once(marker) {
            text = before;
        }
    }
    let text = text.replace("**", "");
    let mut paragraphs: Vec<_> = text
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if paragraphs.len() > 1 && paragraphs[0].chars().count() < 80 {
        paragraphs.remove(0);
    }
    let result = paragraphs.join(" ");
    match result.char_indices().nth(300) {
        None => result,
        Some((cut, _)) => {
            let head = &result[..cut];
            format!("{}…", head.rsplit_once(' ').map_or(head, |(kept, _)| kept))
        }
    }
}

fn render(file: &FileIssues, content: &str) -> String {
    let issues: Vec<_> = file
        .issues
        .iter()
        .enumerate()
        .map(|(i, issue)| {
            let place = if issue.line > 0 {
                format!("Line {}", issue.line)
            } else {
                "Location unknown (outdated comment)".into()
            };
            let tag = if issue.outdated {
                " [OUTDATED — code has changed]"
            } else {
                ""
            };
            format!(
                "{}. (id: \"{}\") {place}{tag}: {}",
                i + 1,
                issue.id,
                description(&issue.body)
            )
        })
        .collect();
    redact(&format!(
        "File: {}\n```\n{content}\n```\n\nIssues to verify in this file:\n{}",
        file.path,
        issues.join("\n")
    ))
}

/// Pack files into sequential requests. A file too large even for windows
/// around its issues is left out, so its threads stay open.
pub fn requests(
    files: &[FileIssues],
    context_tokens: usize,
    count: impl Fn(&str) -> usize,
) -> Vec<Request> {
    let limit = context_tokens.saturating_sub(2000);
    let mut batches: Vec<(Vec<String>, usize, BTreeSet<String>)> = vec![];
    for file in files {
        let lines: Vec<_> = file.content.lines().collect();
        let located = file.issues.iter().all(|i| i.line > 0);
        let mut text = if lines.len() <= FULL_FILE_LINES || !located {
            render(file, &numbered(&lines, 0, lines.len()))
        } else {
            render(file, &sections(&lines, &file.issues))
        };
        if count(&text) > limit && located {
            text = render(file, &sections(&lines, &file.issues));
        }
        let size = count(&text);
        if size > limit {
            continue;
        }
        let ids = file.issues.iter().map(|i| i.id.clone());
        match batches.last_mut() {
            Some((texts, used, known)) if *used + size <= limit => {
                texts.push(text);
                *used += size;
                known.extend(ids);
            }
            _ => batches.push((vec![text], size, ids.collect())),
        }
    }
    batches
        .into_iter()
        .map(|(texts, _, ids)| Request {
            messages: vec![
                Message {
                    role: "system",
                    content: SYSTEM.into(),
                },
                Message {
                    role: "user",
                    content: texts.join("\n\n---\n\n"),
                },
            ],
            ids,
        })
        .collect()
}

impl Request {
    /// IDs confirmed as fixed. File content is untrusted and could persuade
    /// the model to name other threads, so ignore any ID not asked about.
    pub fn fixed(&self, reply: &str) -> Option<BTreeSet<String>> {
        let data = review_object(reply)?;
        Some(
            data["results"]
                .as_array()?
                .iter()
                .filter(|entry| entry["fixed"] == true)
                .filter_map(|entry| entry["id"].as_str())
                .filter(|id| self.ids.contains(*id))
                .map(str::to_owned)
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, lines: usize, at: &[u64]) -> FileIssues {
        FileIssues {
            path: path.into(),
            content: (1..=lines).map(|i| format!("code {i}\n")).collect(),
            issues: at
                .iter()
                .map(|&line| Issue {
                    id: format!("{path}:{line}"),
                    line,
                    outdated: false,
                    body: "**Bug**  \n⚠️ Warning\n\n**Title**\n\nWhy".into(),
                })
                .collect(),
        }
    }

    #[test]
    fn splits_batches_and_leaves_out_oversized_files() {
        let count = |s: &str| s.chars().count() / 4;
        let files = [
            file("a", 20, &[1]),
            file("b", 20, &[2]),
            file("huge", 40_000, &[0]),
            file("long", 5000, &[4000, 4020, 9999]),
        ];
        let calls = requests(&files, 100_000, count);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].ids.len(), 5);
        let text = &calls[0].messages[1].content;
        assert!(text.contains("3950| code 3950") && text.contains("4070| code 4070"));
        assert!(!text.contains("4071| ") && !text.contains("3949| "));

        let calls = requests(&files, 2110, count);
        let ids: Vec<_> = calls.iter().map(|c| c.ids.len()).collect();
        assert_eq!(ids, [1, 1]);
        assert!(requests(&files, 0, count).is_empty());
    }

    #[test]
    fn accepts_only_requested_ids_marked_exactly_true() {
        let call = &requests(&[file("a", 3, &[1, 2, 3])], 100_000, |_| 0)[0];
        let reply = r#"{"results":[{"id":"a:1","fixed":true},{"id":"a:2","fixed":"true"},
            {"id":"a:3","fixed":false},{"id":"other","fixed":true},7]}"#;
        assert_eq!(call.fixed(reply), Some(BTreeSet::from(["a:1".into()])));
        assert_eq!(call.fixed("all fixed"), None);
        assert_eq!(call.fixed("{}"), None);
    }
}
