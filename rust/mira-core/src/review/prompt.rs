use super::{
    Config, DATA, Message,
    context::shorten,
    diff::{Change, File},
    instruct,
};
use minijinja::{Environment, context};
use regex::Regex;
use std::{collections::BTreeMap, sync::LazyLock};

pub(crate) static REVIEW: LazyLock<Environment<'static>> = LazyLock::new(|| {
    let mut env = Environment::new();
    env.set_trim_blocks(true);
    env.set_lstrip_blocks(true);
    env.add_template(
        "review",
        include_str!("../../../../src/mira/llm/prompts/templates/review.jinja2"),
    )
    .expect("valid embedded review template");
    env.add_template(
        "security",
        include_str!("../../../../src/mira/llm/prompts/templates/security_review.jinja2"),
    )
    .expect("valid embedded security template");
    env.add_template(
        "dependency",
        include_str!("../../../../src/mira/llm/prompts/templates/dependency_review.jinja2"),
    )
    .expect("valid embedded dependency template");
    env.add_template(
        "walkthrough",
        include_str!("../../../../src/mira/llm/prompts/templates/walkthrough.jinja2"),
    )
    .expect("valid walkthrough template");
    env.add_template(
        "conversation",
        include_str!("../../../../src/mira/llm/prompts/templates/conversation.jinja2"),
    )
    .expect("valid conversation template");
    env.add_template(
        "thread_reply",
        include_str!("../../../../src/mira/llm/prompts/templates/thread_reply.jinja2"),
    )
    .expect("valid reply template");
    env.add_template(
        "synthesize_feedback",
        include_str!("../../../../src/mira/llm/prompts/templates/synthesize_feedback.jinja2"),
    )
    .expect("valid learning template");
    env.add_template(
        "summarize",
        include_str!("../../../../src/mira/llm/prompts/templates/summarize.jinja2"),
    )
    .expect("valid indexing template");
    env
});

pub(crate) fn language(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap().to_lowercase();
    DATA.filenames
        .get(&name)
        .or_else(|| {
            DATA.prefixes
                .iter()
                .find(|(prefix, _)| name.starts_with(prefix))
                .map(|(_, lang)| lang)
        })
        .or_else(|| {
            name.rfind('.')
                .filter(|&idx| idx > 0)
                .and_then(|i| DATA.extensions.get(&name[i..]))
        })
        .map_or("", String::as_str)
}

fn footguns(files: &[File]) -> String {
    let mut scores = BTreeMap::new();
    for file in files {
        let lang = language(&file.path);
        if !lang.is_empty() {
            *scores.entry(lang).or_insert(0) += file.changes();
        }
    }
    let mut parts = vec![];
    if let Some((lang, _)) = scores
        .into_iter()
        .max_by_key(|(name, n)| (*n, std::cmp::Reverse(*name)))
        && let Some(rules) = DATA.footguns.get(lang)
    {
        parts.push(format!(
            "### {}{}\n- {}",
            lang[..1].to_uppercase(),
            &lang[1..],
            rules.join("\n- ")
        ));
    }
    if !DATA.universal.is_empty() {
        parts.push(format!(
            "### Cross-language\n- {}",
            DATA.universal.join("\n- ")
        ));
    }
    parts.join("\n\n")
}

fn file_context(file: &File) -> String {
    let mut parts = vec![format!("### `{}` ({})", file.path, file.change.label())];
    if file.change == Change::Renamed
        && let Some(old) = &file.old
    {
        parts.push(format!("Renamed from `{old}`"));
    }
    parts.push(format!("+{} / -{} lines\n", file.added, file.removed));
    for h in &file.hunks {
        parts.push(format!(
            "```{}\n{}\n```\n",
            language(&file.path),
            h.text.trim_end()
        ));
    }
    parts.join("\n")
}

// Defense in depth for recognizable credentials. Keep diff markers and line
// breaks intact. This is not a general-purpose secret scanner.
pub(super) fn redact(text: &str) -> String {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"\b(?:gh[pousr]_[A-Za-z0-9_]{20,}|github_pat_[A-Za-z0-9_]{20,}|sk-[A-Za-z0-9_-]{20,}|AKIA[A-Z0-9]{16})\b"
    ).unwrap()
    });
    static ASSIGN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?i)(\b(?:api[_-]?key|password|access[_-]?token|client[_-]?secret)["']?[ \t]*[:=][ \t]*["'])[^"'\n\r]+(["'])"#
    ).unwrap()
    });
    ASSIGN
        .replace_all(&TOKEN.replace_all(text, "[REDACTED]"), "$1[REDACTED]$2")
        .into_owned()
}

/// Tokens for the output format, which the caller adds.
const OUTPUT: usize = 100;

/// `context` is what the index knows. It only takes the room that is left, as
/// a small local model would refuse a larger request.
pub(super) fn messages(
    files: &[File],
    context: &str,
    config: &Config,
) -> Result<Vec<Message>, &'static str> {
    if context.is_empty() {
        return review(files, None, config);
    }
    // The instructions are longer with a context.
    let messages = review(files, Some(""), config)?;
    let used: usize = messages.iter().map(|m| m.content.chars().count()).sum();
    let limit = config.llm.max_context_tokens.saturating_sub(OUTPUT);
    match shorten(context, limit.saturating_mul(4).saturating_sub(used)) {
        context if context.is_empty() => review(files, None, config),
        context => review(files, Some(&context), config),
    }
}

fn review(
    files: &[File],
    context: Option<&str>,
    config: &Config,
) -> Result<Vec<Message>, &'static str> {
    let paths: Vec<_> = files.iter().map(|f| &f.path).collect();
    let rendered = REVIEW
        .get_template("review")
        .unwrap()
        .render(context!(
            has_code_context=>context.is_some(),
            team_conventions=>config.conventions,
            file_paths=>paths,
            confidence_threshold=>format!("{:?}",config.filter.confidence_threshold),
            max_comments=>config.filter.max_comments,
            focus_only_on_problems=>config.review.focus_only_on_problems,
            review_round=>config.round,
            pr_title=>config.title,
            pr_description=>config.description,
            footguns=>footguns(files),
            learned_rules=>config.learned_rules,
            custom_rules=>config.custom_rules,
        ))
        .map_err(|_| "could not render review prompt")?;
    let mut messages = assemble(&rendered, files, config);
    if let Some(context) = context
        && let Some(user) = messages.iter_mut().find(|m| m.role == "user")
    {
        user.content = format!("{}\n\n{}", redact(context), user.content);
    }
    Ok(messages)
}

pub(super) fn security(files: &[File], config: &Config) -> Result<Vec<Message>, &'static str> {
    let paths: Vec<_> = files.iter().map(|f| &f.path).collect();
    let rendered = REVIEW
        .get_template("security")
        .unwrap()
        .render(context!(file_paths=>paths, pr_title=>config.title))
        .map_err(|_| "could not render security prompt")?;
    Ok(assemble(&rendered, files, config))
}

pub(super) fn dependency(
    files: &[File],
    packages: &[String],
    config: &Config,
) -> Result<Vec<Message>, &'static str> {
    let paths: Vec<_> = files.iter().map(|f| &f.path).collect();
    let rendered = REVIEW
        .get_template("dependency")
        .unwrap()
        .render(context!(file_paths=>paths, existing_packages=>packages, pr_title=>config.title))
        .map_err(|_| "could not render dependency prompt")?;
    Ok(assemble(&rendered, files, config))
}

fn assemble(rendered: &str, files: &[File], config: &Config) -> Vec<Message> {
    let mut messages = vec![];
    let boundary = "<<<MIRA_CACHE_BOUNDARY>>>";
    for content in rendered.splitn(2, boundary) {
        let content = content.replace(boundary, "");
        if !content.trim().is_empty() {
            messages.push(Message {
                role: "system",
                content: redact(content.trim()),
            });
        }
    }
    let body = files
        .iter()
        .map(file_context)
        .collect::<Vec<_>>()
        .join("\n\n");
    messages.push(Message {
        role: "user",
        content: redact(&body),
    });
    instruct(&mut messages, config.instructions());
    messages
}

fn about(title: &str, description: &str) -> String {
    let mut about = String::new();
    if !title.is_empty() {
        about += &format!("PR title: {title}\n");
    }
    if !description.is_empty() {
        let start: String = description.chars().take(400).collect();
        about += &format!("PR description: {start}\n");
    }
    about
}

/// Ask for a summary of these findings only. The review's own summary can
/// mention some that were dropped. The text matches Python's `passes.py`.
pub fn summarize(
    comments: &[&super::Comment],
    title: &str,
    description: &str,
    instructions: &str,
) -> Vec<Message> {
    let filed: Vec<_> = comments
        .iter()
        .map(|c| {
            let severity = format!("{:?}", c.severity).to_uppercase();
            format!(
                "- {}:{} [{severity} / {}] {}",
                c.path, c.line, c.category, c.title
            )
        })
        .collect();
    let about = about(title, description);
    let content = format!(
        "Write a 2-3 sentence summary of a PR review. The summary will \
         appear at the top of the review on GitHub. It must describe \
         ONLY the issues listed below — do NOT invent, speculate, or \
         mention concerns that aren't in this list. If the list is \
         empty, say the PR looks clean. Use plain prose, no markdown \
         headers or bullets. Reference file paths inline where it \
         helps.\n\n{about}\n## Filed issues\n\n{}\n\n\
         Return just the summary text — no preamble, no quotes.",
        filed.join("\n")
    );
    let mut messages = vec![Message {
        role: "user",
        content: redact(&content),
    }];
    instruct(&mut messages, instructions);
    messages
}

/// One changed file, as the walkthrough describes it.
pub struct ChangedFile {
    pub group: String,
    pub path: String,
    pub kind: String,
    pub description: String,
}

/// Ask for release notes based on the walkthrough. The text matches Python's
/// `passes.py`.
pub fn release_notes(
    summary: &str,
    changes: &[ChangedFile],
    title: &str,
    description: &str,
    instructions: &str,
) -> Vec<Message> {
    let changes: Vec<_> = changes
        .iter()
        .map(|c| format!("- [{}] {} ({}): {}", c.group, c.path, c.kind, c.description))
        .collect();
    let content = format!(
        "Write release notes for this pull request, grouped by change type. \
         Use ONLY the changes described below — do NOT invent, speculate, or mention \
         anything not listed. Group bullets under bold headings chosen from: \
         **New Features**, **Bug Fixes**, **Refactor**, **Performance**, **Tests**, \
         **Documentation**, **Chores** — use only the headings that apply, omit empty \
         groups. 1-4 concise bullets per group; each bullet is a single sentence \
         describing one user-facing or code-level change (not a per-file list). Plain \
         markdown bullets only, no HTML, no code fences.\n\n\
         {}Walkthrough summary: {summary}\n\n## Changes\n\n{}\n\n\
         Return just the grouped bullets — no preamble, no quotes.",
        about(title, description),
        changes.join("\n")
    );
    let mut messages = vec![Message {
        role: "user",
        content: redact(&content),
    }];
    instruct(&mut messages, instructions);
    messages
}

pub(super) fn walkthrough<'a>(
    files: impl Iterator<Item = &'a File>,
    config: &Config,
) -> Result<Vec<Message>, &'static str> {
    let metadata: Vec<_> = files
        .map(|file| {
            let headers: Vec<_> = file
                .hunks
                .iter()
                .flat_map(|h| h.text.lines())
                .filter(|s| s.starts_with("@@ "))
                .collect();
            serde_json::json!({
                "path": file.path,
                "change_type": file.change.label(),
                "language": language(&file.path),
                "added_lines": file.added,
                "deleted_lines": file.removed,
                "hunk_headers": headers,
            })
        })
        .collect();
    let rendered = REVIEW
        .get_template("walkthrough")
        .unwrap()
        .render(context!(
            files_metadata=>metadata, pr_title=>config.title,pr_description=>config.description,
            include_sequence_diagram=>config.review.walkthrough_sequence_diagram,
        ))
        .map_err(|_| "could not render walkthrough prompt")?;
    // The local client uses JSON mode rather than tool calls.
    const OUTPUT: &str = concat!(
        "Return a JSON object with summary, change_groups, effort and confidence_score. ",
        "change_groups is an array of objects with a label and a files array. Each file needs path, ",
        "change_type (added, modified, deleted or renamed) and description. ",
        "confidence_score must be an object with an integer score from 1 through 5, label and reason."
    );
    const DIAGRAM: &str = " Add sequence_diagram, a string with the diagram, or null.";
    let output = if config.review.walkthrough_sequence_diagram {
        format!("{OUTPUT}{DIAGRAM}")
    } else {
        OUTPUT.into()
    };
    let tool_line = rendered
        .lines()
        .find(|line| line.starts_with("Use the `submit_walkthrough` tool"))
        .ok_or("missing walkthrough output instruction")?;
    let content = rendered.replacen(tool_line, &output, 1);
    let mut messages = vec![
        Message {
            role: "system",
            content: redact(&content),
        },
        Message {
            role: "user",
            content: "Generate the walkthrough for this PR. Respond with JSON only.".into(),
        },
    ];
    instruct(&mut messages, config.instructions());
    Ok(messages)
}
