//! Prompts for questions about a pull request and replies to its threads.
use super::{
    Message,
    prompt::{REVIEW, redact},
};
use minijinja::context;

/// Answer a question in prose. Trims the diff to the given size in characters.
pub fn question(
    question: &str,
    diff: &str,
    title: &str,
    description: &str,
    max_chars: usize,
) -> Result<Vec<Message>, &'static str> {
    let system = REVIEW
        .get_template("conversation")
        .unwrap()
        .render(context!(pr_title=>title, pr_description=>description))
        .map_err(|_| "could not render conversation prompt")?;
    let room = max_chars
        .checked_sub(system.chars().count() + question.chars().count())
        .ok_or("question does not fit the model context")?;
    let mut diff = diff.to_owned();
    if let Some((cut, _)) = diff.char_indices().nth(room) {
        diff.truncate(diff[..cut].rfind('\n').unwrap_or(0));
        diff.push_str("\n[diff truncated]");
    }
    Ok(vec![
        Message {
            role: "system",
            content: redact(&system),
        },
        Message {
            role: "user",
            content: redact(&format!(
                "## Diff\n\n```diff\n{diff}\n```\n\n## Question\n\n{question}"
            )),
        },
    ])
}

/// Classify a reply to a finding and draft an answer, as JSON.
pub fn thread_reply(reply: &str, finding: &str) -> Result<Vec<Message>, &'static str> {
    let rendered = REVIEW
        .get_template("thread_reply")
        .unwrap()
        .render(context!(user_reply=>reply, original_suggestion=>finding))
        .map_err(|_| "could not render reply prompt")?;
    // The local client uses JSON mode rather than tool calls. Search from the
    // end, because the quoted comments above it are untrusted.
    let start = rendered
        .rfind("Call the `submit_thread_reply` tool")
        .ok_or("missing reply output instruction")?;
    let length = rendered[start..]
        .find("\n\n")
        .ok_or("missing reply output instruction")?;
    let content = format!(
        "{}Return a JSON object with intent (disagreement, question, agreement or other) and reply (plain text).{}",
        &rendered[..start],
        &rendered[start + length..]
    );
    Ok(vec![Message {
        role: "user",
        content: redact(&content),
    }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_diffs_are_cut_at_a_line_and_long_questions_refused() {
        let diff = "+line\n".repeat(1000);
        let text = &question("why?", &diff, "", "", 2000).unwrap()[1].content;
        assert!(text.contains("+line\n[diff truncated]\n```") && text.ends_with("why?"));
        assert!(text.len() < 2000);
        assert!(question(&"x".repeat(3000), "", "", "", 2000).is_err());
    }
}
