use super::{
    Config, DATA, Message,
    diff::{Change, File},
};
use minijinja::{Environment, context};
use regex::Regex;
use std::{collections::BTreeMap, sync::LazyLock};

static REVIEW: LazyLock<Environment<'static>> = LazyLock::new(|| {
    let mut env = Environment::new();
    env.set_trim_blocks(true);
    env.set_lstrip_blocks(true);
    env.add_template(
        "review",
        include_str!("../../../../src/mira/llm/prompts/templates/review.jinja2"),
    )
    .expect("valid embedded review template");
    env
});

fn language(path: &str) -> &'static str {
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
fn redact(text: &str) -> String {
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

pub(super) fn messages(files: &[File], config: &Config) -> Result<Vec<Message>, &'static str> {
    let paths: Vec<_> = files.iter().map(|f| &f.path).collect();
    let rendered = REVIEW
        .get_template("review")
        .unwrap()
        .render(context!(
            file_paths=>paths,
            confidence_threshold=>format!("{:?}",config.filter.confidence_threshold),
            max_comments=>config.filter.max_comments,
            focus_only_on_problems=>config.review.focus_only_on_problems,
            review_round=>config.round,
            pr_title=>config.title,
            pr_description=>config.description,
            footguns=>footguns(files),
        ))
        .map_err(|_| "could not render review prompt")?;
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
    Ok(messages)
}
