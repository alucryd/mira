//! GitHub shows an error in place of a diagram Mermaid cannot read, so only
//! rewrite the simple shapes we know, and drop anything else.
use regex::Regex;
use std::sync::LazyLock;

const MAX_LINES: usize = 50;
const MAX_LEN: usize = 4000;

/// Longer openings come before those they start with.
const SHAPES: [(&str, &str); 6] = [
    ("[[", "]]"),
    ("[(", ")]"),
    ("[/", "/]"),
    ("{", "}"),
    ("(", ")"),
    ("[", "]"),
];
/// Mermaid reads these as keywords wherever a node name starts with them.
const RESERVED: [&str; 11] = [
    "end",
    "graph",
    "flowchart",
    "subgraph",
    "style",
    "class",
    "classDef",
    "linkStyle",
    "call",
    "href",
    "interpolate",
];

macro_rules! pattern {
    ($name:ident, $text:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($text).unwrap());
    };
}
pattern!(HEAD, r"^(?:graph|flowchart)\s+(LR|RL|TB|BT|TD|BR)$");
pattern!(ID, r"^[A-Za-z0-9_./$]+(?:-[A-Za-z0-9_]+)*");
pattern!(CLASS, r"^:::[A-Za-z_][A-Za-z0-9_.]*");
pattern!(ARROW, r"^(?:--+[-xo>]|==+[=xo>]|-\.+-[xo>]?|~~~+)");
pattern!(PIPED, r#"^\s*\|\s*("[^"]*"|[^|]+)\|"#);
// `-- uses -->`, where a run of dashes always ends the text.
pattern!(WORDED, r"^--\s+((?:[^|-]|-[^|-])+)(--+[-xo>])");
pattern!(
    SUBGRAPH,
    r#"^subgraph\s+("[^"]*[^"\s][^"]*"|[A-Za-z0-9_./$-]+)$"#
);
pattern!(DIRECTION, r"^direction\s+(?:LR|RL|TB|BT|TD|BR)$");
// Decoration only, and easy to get wrong.
pattern!(DECORATION, r"^(?:%%|(?:classDef|class|style|linkStyle)\s)");

fn label(text: &str) -> String {
    let text = text.replace(['"', '|'], "");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A node with its label in quotes, and the rest of the line.
fn node(line: &str) -> Option<(String, &str)> {
    let line = line.trim_start();
    let id = ID.find(line)?.as_str();
    let word = id
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()?;
    if RESERVED.contains(&word) || !id.contains(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut out = id.to_owned();
    let mut rest = line[id.len()..].trim_start();
    for (open, close) in SHAPES {
        let Some((text, after)) = rest.strip_prefix(open).and_then(|s| s.split_once(close)) else {
            continue;
        };
        // Quotes inside a quoted label are a common mistake, and repaired.
        let quoted = text.len() > 2 && text.starts_with('"') && text.ends_with('"');
        if !quoted && text.contains(['"', '[', ']', '(', ')', '{', '}', '|']) {
            continue;
        }
        let text = label(text);
        if text.is_empty() {
            return None;
        }
        out += &format!("{open}\"{text}\"{close}");
        rest = after;
        break;
    }
    let class = CLASS.find(rest).map_or(0, |m| m.end());
    Some((out, rest[class..].trim()))
}

fn link(line: &str) -> Option<(String, &str)> {
    let (arrow, text, rest) = if let Some(found) = WORDED.captures(line) {
        let (_, [text, arrow]) = found.extract();
        (arrow, label(text), &line[found[0].len()..])
    } else {
        let arrow = ARROW.find(line)?;
        let rest = &line[arrow.end()..];
        match PIPED.captures(rest) {
            Some(found) => (arrow.as_str(), label(&found[1]), &rest[found[0].len()..]),
            None => (arrow.as_str(), String::new(), rest),
        }
    };
    // Unquoted, a bracket in the label would break the diagram.
    let text = if text.is_empty() {
        text
    } else {
        format!("|\"{text}\"|")
    };
    Some((format!("{arrow}{text}"), rest))
}

fn chain(line: &str) -> Option<String> {
    let (mut out, mut rest) = node(line)?;
    while !rest.is_empty() {
        let (link, after) = link(rest)?;
        let (node, after) = node(after)?;
        out += &format!(" {link} {node}");
        rest = after;
    }
    Some(out)
}

/// The model's flowchart in a form Mermaid accepts, or None.
pub fn diagram(text: &str) -> Option<String> {
    let mut text = text.trim();
    if text.len() > MAX_LEN {
        return None;
    }
    if text.starts_with("```") {
        text = text.split_once(['\n', '\r'])?.1;
        text = text.rsplit_once("```").map_or(text, |(body, _)| body);
    }
    // Models often escape a line break twice.
    let text = text
        .replace("\\n", "\n")
        .replace("\\r", "\n")
        .replace("\\t", " ")
        .replace('\\', "");
    let mut lines = text
        .split(['\n', '\r'])
        .map(|s| s.trim().trim_end_matches(';').trim_end())
        .filter(|s| !s.is_empty() && !DECORATION.is_match(s));
    let head = HEAD.captures(lines.next()?)?;
    let mut out = vec![format!("graph {}", &head[1])];
    let mut depth = 0_u32;
    let mut nodes = false;
    for line in lines {
        if out.len() == MAX_LINES {
            return None;
        }
        out.push(if line == "end" {
            depth = depth.checked_sub(1)?;
            line.into()
        } else if let Some(found) = SUBGRAPH.captures(line) {
            depth += 1;
            format!("subgraph \"{}\"", label(&found[1]))
        } else if DIRECTION.is_match(line) {
            line.into()
        } else {
            nodes = true;
            format!("  {}", chain(line)?)
        });
    }
    (nodes && depth == 0).then(|| out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::diagram;

    #[test]
    fn repairs_or_drops() {
        let same = |s: &str| Some(format!("graph LR\n  {s}"));
        for (line, expected) in [
            (r#"a["core/"engine.py""]"#, same(r#"a["core/engine.py"]"#)),
            ("A-->B-->C;", same("A --> B --> C")),
            ("a-b[x]:::hot --> c", same(r#"a-b["x"] --> c"#)),
            (
                "A(x) -.-> B{y} ==> C[(z)]",
                same(r#"A("x") -.-> B{"y"} ==> C[("z")]"#),
            ),
            ("A -->|calls f()| B", same(r#"A -->|"calls f()"| B"#)),
            ("A -- reads a-b --> B", same(r#"A -->|"reads a-b"| B"#)),
            ("A --o B\n%% note\nclassDef hot fill:#f00", same("A --o B")),
            ("A --- B ~~~ C", same("A --- B ~~~ C")),
            (r#"a["é <b>"] --> b"#, same(r#"a["é <b>"] --> b"#)),
            (r"A\n  B --> A", Some("graph LR\n  A\n  B --> A".into())),
            (
                "subgraph Back\ndirection TB\nA\nend",
                Some("graph LR\nsubgraph \"Back\"\ndirection TB\n  A\nend".into()),
            ),
            ("A --> end", None),
            ("class-a --> B", None),
            ("A -- B", None),
            ("A -- uses -- B", None),
            ("A -- uses -->o B", None),
            ("A -->", None),
            (r#"a["oops --> b"#, None),
            ("A & B --> C", None),
            ("subgraph X\nA", None),
            ("A\nend", None),
            ("1 --> 2", None),
            ("classDef hot fill:#f00", None),
        ] {
            assert_eq!(diagram(&format!("graph LR\n{line}")), expected, "{line}");
        }
        let fenced = "```mermaid\r\nflowchart TB\r\n  A --> B\r\n```";
        assert_eq!(diagram(fenced).unwrap(), "graph TB\n  A --> B");
        for text in [
            "",
            "null",
            "graph LR",
            "sequenceDiagram\nA->>B: hi",
            "```",
            "gantt\nx",
        ] {
            assert_eq!(diagram(text), None, "{text}");
        }
        assert_eq!(
            diagram(&format!("graph LR{}", "\nA --> B".repeat(50))),
            None
        );
    }
}
