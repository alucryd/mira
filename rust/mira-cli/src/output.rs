//! Prints a review as Python does.
use clap::ValueEnum;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::io::{self, Write as _};

#[derive(Clone, ValueEnum)]
pub enum Format {
    Text,
    Json,
}

pub fn print(result: &Value, format: &Format) -> Result<(), &'static str> {
    let text = match format {
        Format::Text => text(result),
        Format::Json => {
            let result = json!({
                "summary":result["summary"],
                "walkthrough":result["walkthrough"],
                "comments":result["comments"],
                "reviewed_files":result["reviewed_files"],
                "token_usage":result["token_usage"],
            });
            serde_json::to_string_pretty(&result).map_err(|_| "cannot write JSON")?
        }
    };
    writeln!(io::stdout().lock(), "{text}").map_err(|_| "cannot write the result")
}

fn text(result: &Value) -> String {
    let word = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut out = String::new();
    let threads = result["thread_resolution"]["threads"].as_array();
    if let Some(threads) = threads.filter(|threads| !threads.is_empty()) {
        out += "Thread resolution:\n";
        for thread in threads {
            let action = if thread["fixed"] == true {
                "RESOLVE"
            } else {
                "KEEP"
            };
            let (path, title) = (word(&thread["path"]), word(&thread["title"]));
            let _ = writeln!(out, "  [{action}] {path}:{} — {title}", thread["line"]);
        }
        let resolution = &result["thread_resolution"];
        let _ = writeln!(
            out,
            "  {} of {} fixed, {} resolved on GitHub.\n",
            resolution["fixed"],
            threads.len(),
            resolution["resolved"]
        );
    }
    if let Some(comment) = result["walkthrough_comment"].as_str() {
        let _ = writeln!(out, "{comment}\n\n---\n");
    }
    let summary = word(&result["summary"]);
    if !summary.is_empty() {
        let _ = writeln!(out, "{summary}\n");
    }
    let incomplete = result["status"] == "incomplete";
    let comments = result["comments"].as_array().map_or(&[][..], Vec::as_slice);
    for (n, comment) in comments.iter().enumerate() {
        let severity = word(&comment["severity"]).to_uppercase();
        let (path, title) = (word(&comment["path"]), word(&comment["title"]));
        let _ = writeln!(
            out,
            "{}. [{severity}] {path}:{} — {title}\n   {}",
            n + 1,
            comment["line"],
            word(&comment["body"])
        );
        if let Some(suggestion) = comment["suggestion"].as_str().filter(|s| !s.is_empty()) {
            let _ = writeln!(out, "   Suggestion: {suggestion}");
        }
        out.push('\n');
    }
    if incomplete {
        out += "Review incomplete: one or more review chunks failed.\n";
    } else if comments.is_empty() {
        out += "No issues found.\n";
    }
    if !comments.is_empty() {
        let (files, count) = (&result["reviewed_files"], comments.len());
        let _ = writeln!(out, "Reviewed {files} files, {count} comments.");
        if let Some(tokens) = result["token_usage"]["total_tokens"].as_u64() {
            let _ = writeln!(out, "Tokens used: {tokens}");
        }
    }
    // The text quotes code and a model, which must not control the terminal.
    out.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    out.trim_end().into()
}
