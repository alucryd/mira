//! What a model gets when it looks around in the repository. The caller reads
//! the files.
use super::{DATA, prompt::redact, select::globs};
use globset::GlobSet;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::LazyLock;

/// Characters in one part of a file.
const WINDOW: usize = 12_000;
/// Characters of all results for one request of the review.
pub const TOTAL: usize = 80_000;
const HITS: usize = 30;
const LINE: usize = 240;
/// Files one search reads.
const SCANNED: usize = 40;
pub const SPENT: &str =
    "[tool budget exhausted — no more tool calls accepted; submit your review now]";
pub const PROSE: &str = "Your previous response was prose, not a tool call. Call `submit_review` now with the findings you have. Do not answer in prose.";

#[derive(Deserialize)]
pub(crate) struct Texts {
    /// For reading, searching and submitting.
    definitions: Value,
    instructions: String,
    submit: String,
    skip_extensions: Vec<String>,
    skip_folders: Vec<String>,
    tests: Vec<String>,
    /// Words that say nothing about which file holds a match.
    common: Vec<String>,
}

pub fn definitions() -> &'static Value {
    &DATA.tools.definitions
}

/// For the end of the first system message.
pub fn instructions(turns: usize) -> String {
    let text = &DATA.tools.instructions;
    text.replace("{turns}", &turns.to_string())
}

/// Ends the investigation. `limit` means that the model used all its turns.
pub fn submit(limit: bool) -> String {
    let lead = if limit {
        "You have reached the tool-call limit. "
    } else {
        ""
    };
    format!("{lead}{}", DATA.tools.submit)
}

/// File content as a model may see it.
pub fn clean(content: &str) -> String {
    redact(content)
}

fn cut(text: &str, max: usize) -> (&str, bool) {
    match text.char_indices().nth(max) {
        Some((end, _)) => (&text[..end], true),
        None => (text, false),
    }
}

/// Models also send numbers as text.
fn number(value: &Value) -> Option<usize> {
    let n = match value {
        Value::String(text) => text.trim().parse().ok()?,
        value => value
            .as_u64()
            .or_else(|| value.as_f64().map(|n| n as u64))?,
    };
    usize::try_from(n).ok().filter(|n| *n > 0)
}

pub fn missing(path: &str, tree: &BTreeSet<String>) -> String {
    let part = path.to_lowercase();
    let close = tree.iter().filter(|p| p.to_lowercase().contains(&part));
    let close: Vec<_> = close.take(5).map(String::as_str).collect();
    let hint = if close.is_empty() {
        String::new()
    } else {
        format!(" Did you mean: {}?", close.join(", "))
    };
    format!("[file not found at PR head: `{path}`.{hint}]")
}

/// The lines the model asked for, as far as they fit.
pub fn window(path: &str, content: &str, args: &Value) -> String {
    let lines: Vec<_> = content.split('\n').collect();
    let total = lines.len();
    let first = number(&args["start_line"]).unwrap_or(1);
    if first > total {
        return format!("[`{path}` has {total} lines; `start_line` {first} is past the end]");
    }
    let last = number(&args["end_line"]).unwrap_or(total);
    let last = last.clamp(first, total);
    let mut shown = vec![];
    let mut used = 0;
    let mut long = false;
    for (i, line) in lines[first - 1..last].iter().enumerate() {
        let mut text = format!("{:>5}  {line}", first + i);
        if let (start, true) = cut(&text, WINDOW) {
            text = format!("{start}…");
            long = true;
        }
        let size = text.chars().count() + 1;
        if used + size > WINDOW && !shown.is_empty() {
            long = false;
            break;
        }
        used += size;
        shown.push(text);
        if long {
            break;
        }
    }
    let end = first + shown.len() - 1;
    let note = if end < last || long {
        format!(
            "\n... [truncated: window capped at line {end} of {total}; call read_file with start_line={} to continue]",
            end + 1
        )
    } else if first > 1 || end < total {
        format!("\n... [showing lines {first}-{end} of {total}]")
    } else {
        String::new()
    };
    format!("`{path}`:\n```\n{}{note}\n```", shown.join("\n"))
}

pub struct Search {
    pattern: String,
    regex: Regex,
    glob: Option<GlobSet>,
    /// Look at the names of files and not at their content.
    pub names: bool,
}

/// Files to read for a search, and how many it leaves out.
pub struct Selection {
    pub paths: Vec<String>,
    pub left_out: usize,
}

fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or_default();
    name.rfind('.')
        .map(|dot| name[dot..].to_lowercase())
        .unwrap_or_default()
}

fn folders(path: &str) -> Vec<&str> {
    let mut parts: Vec<_> = path.split('/').collect();
    parts.pop();
    parts
}

impl Search {
    /// Fails with a text for the model.
    pub fn new(args: &Value) -> Result<Self, String> {
        let pattern = args["pattern"].as_str().unwrap_or_default();
        if pattern.is_empty() {
            return Err("[error: missing `pattern` argument]".into());
        }
        let names = args["path_only"] == true;
        let regex = match Regex::new(pattern) {
            Err(_) if names => Regex::new(&regex::escape(pattern)),
            other => other,
        };
        let regex = regex.map_err(|_| {
            format!("[invalid regex `{pattern}`: it must be valid and without look-around or backreferences]")
        })?;
        let glob = match args["path_glob"].as_str().filter(|s| !s.is_empty()) {
            Some(glob) => Some(
                globs(&[glob.to_owned()]).map_err(|_| format!("[invalid `path_glob` `{glob}`]"))?,
            ),
            None => None,
        };
        Ok(Self {
            pattern: pattern.into(),
            regex,
            glob,
            names,
        })
    }

    fn wants(&self, path: &str) -> bool {
        self.glob.as_ref().is_none_or(|glob| glob.is_match(path))
    }

    pub fn paths(&self, tree: &BTreeSet<String>) -> String {
        let found = tree
            .iter()
            .filter(|p| self.wants(p) && self.regex.is_match(p));
        let found: Vec<_> = found.take(HITS).map(|p| format!("- `{p}`")).collect();
        if found.is_empty() {
            return format!("[no path matches for `{}`]", self.pattern);
        }
        format!("Path matches:\n{}", found.join("\n"))
    }

    /// The files most likely to hold a match: named like the pattern, then
    /// close to the changed files.
    pub fn select(&self, tree: &BTreeSet<String>, changed: &[String]) -> Selection {
        static WORD: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]{3,}").unwrap());
        let texts = &DATA.tools;
        let words: BTreeSet<_> = WORD
            .find_iter(&self.pattern)
            .map(|word| word.as_str().to_lowercase())
            .filter(|word| !texts.common.contains(word))
            .collect();
        let near: BTreeSet<_> = changed.iter().map(|path| folders(path)).collect();
        let extensions: BTreeSet<_> = changed.iter().map(|path| extension(path)).collect();
        let score = |path: &str| {
            let own = folders(path);
            let shared = near.iter().map(|other| {
                let same = own.iter().zip(other).take_while(|(a, b)| a == b).count();
                same + usize::from(own == *other)
            });
            let mut score = shared.max().unwrap_or(0).min(4) as i32;
            let kind = extension(path);
            score += i32::from(!kind.is_empty() && extensions.contains(&kind));
            let path = path.to_lowercase();
            score -= i32::from(texts.tests.iter().any(|hint| path.contains(hint)));
            let name = path.rsplit('/').next().unwrap_or_default();
            score
                + if words.iter().any(|word| name.contains(word)) {
                    6
                } else if words.iter().any(|word| path.contains(word)) {
                    2
                } else {
                    0
                }
        };
        let readable = tree.iter().filter(|path| {
            self.wants(path)
                && !texts.skip_extensions.iter().any(|end| path.ends_with(end))
                && !texts.skip_folders.iter().any(|dir| path.contains(dir))
        });
        let mut ranked: Vec<_> = readable.map(|path| (-score(path), path)).collect();
        ranked.sort();
        Selection {
            left_out: ranked.len().saturating_sub(SCANNED),
            paths: ranked
                .into_iter()
                .take(SCANNED)
                .map(|(_, path)| path.clone())
                .collect(),
        }
    }

    /// Matching lines, given what could be read of the selected files.
    pub fn lines<'a>(
        &self,
        files: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
        left_out: usize,
    ) -> String {
        let mut hits = vec![];
        let mut scanned = 0;
        for (path, content) in files {
            if hits.len() == HITS {
                break;
            }
            scanned += 1;
            for (i, line) in content.unwrap_or_default().split('\n').enumerate() {
                if content.is_some() && self.regex.is_match(line) {
                    let (text, long) = cut(line.trim(), LINE);
                    let more = if long { "…" } else { "" };
                    hits.push(format!("{path}:{}: {text}{more}", i + 1));
                    if hits.len() == HITS {
                        break;
                    }
                }
            }
        }
        if hits.is_empty() {
            let more = match left_out {
                0 => String::new(),
                n => format!("; {n} more files not scanned — narrow with `path_glob`"),
            };
            return format!(
                "[no content matches for `{}` (scanned {scanned} files{more})]",
                self.pattern
            );
        }
        let first = if hits.len() == HITS {
            format!(" showing first {HITS}")
        } else {
            String::new()
        };
        format!(
            "Content matches (scanned {scanned} files):{first}\n{}",
            hits.join("\n")
        )
    }
}
