//! What a review learns from the code index about files the diff only names.
use super::{language, symbols::symbols};
use crate::links::Edge;
use std::collections::{BTreeMap, BTreeSet};

/// Files to read for one review.
const SOURCES: usize = 20;

#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub summary: String,
    /// Signature or name, and description.
    pub symbols: Vec<(String, String)>,
    pub imports: Vec<String>,
}

/// Code that uses a changed file, directly or through one other file.
#[derive(Clone, Debug)]
pub struct Dependent {
    pub path: String,
    pub symbols: Vec<String>,
    pub depth: usize,
}

/// The part of the index around the changed files.
#[derive(Clone, Debug, Default)]
pub struct Nearby {
    /// The most used one first.
    pub changed: Vec<String>,
    /// Indexed files, both changed and imported ones.
    pub files: BTreeMap<String, Entry>,
    /// Path, summary and number of files.
    pub folders: Vec<(String, String, i32)>,
    /// By depth and path.
    pub dependents: Vec<Dependent>,
    /// Links from other repositories to this one.
    pub repos: Vec<Edge>,
}

/// Cut after the last line that fits.
pub(super) fn cut(text: &str, chars: usize) -> &str {
    let Some((end, _)) = text.char_indices().nth(chars) else {
        return text;
    };
    let text = &text[..end];
    text.rfind('\n')
        .filter(|&end| end > 0)
        .map_or(text, |end| &text[..end])
}

impl Nearby {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
            && self.folders.is_empty()
            && self.dependents.is_empty()
            && self.repos.iter().all(|edge| edge.refs.is_empty())
    }

    /// Files worth reading, the most important first.
    pub fn sources(&self) -> Vec<String> {
        let mut dependents: Vec<_> = self.dependents.iter().collect();
        dependents.sort_by_key(|d| std::cmp::Reverse(d.symbols.len()));
        let dependents = dependents.into_iter().map(|d| &d.path);
        let paths = self.changed.iter().chain(dependents);
        paths.take(SOURCES).cloned().collect()
    }

    /// Text for the prompt. `sources` has the contents of [`Self::sources`] that
    /// could be read, in the same order.
    pub fn text(&self, sources: &[(String, String)], tokens: usize) -> String {
        if self.is_empty() {
            return String::new();
        }
        let budget = tokens.saturating_mul(4);
        let share = |tenths: usize| budget / 10 * tenths;
        let mut parts = vec!["## Codebase Context\n".to_owned()];

        if !self.folders.is_empty() {
            let mut text = "### Repository Structure\n".to_owned();
            for (path, summary, files) in &self.folders {
                text += &format!("- `{path}/`: {summary} ({files} files)\n");
            }
            parts.push(cut(&text, share(1)).to_owned());
        }

        let (text, shown) = self.code(sources, share(6));
        if !text.is_empty() {
            parts.push(format!("### Source Code\n\n{text}"));
        }

        let describe = |text: &mut String, path: &str, entry: &Entry| {
            *text += &format!("- `{path}`: {}\n", entry.summary);
            for (signature, description) in &entry.symbols {
                *text += &format!("  - `{signature}`: {description}\n");
            }
        };
        let mut changed = String::new();
        let mut imported = String::new();
        let imports: BTreeSet<_> = self
            .changed
            .iter()
            .filter_map(|path| self.files.get(path))
            .flat_map(|entry| &entry.imports)
            .collect();
        for (path, entry) in &self.files {
            if shown.contains(&**path) {
                continue;
            }
            if self.changed.contains(path) {
                describe(&mut changed, path, entry);
                if !entry.imports.is_empty() {
                    changed += &format!("  - Imports: {}\n", entry.imports.join(", "));
                }
            } else if imports.contains(path) {
                describe(&mut imported, path, entry);
            }
        }
        let mut text = String::new();
        for (title, lines) in [
            ("Changed Files", changed),
            ("Related Files (imported by changed files)", imported),
        ] {
            if !lines.is_empty() {
                text += &format!("### {title}\n{lines}\n");
            }
        }
        if !text.is_empty() {
            parts.push(cut(text.trim_end_matches('\n'), share(3)).to_owned() + "\n");
        }

        let dependents = self.dependents.iter();
        let dependents: String = dependents
            .filter(|d| !shown.contains(&*d.path))
            .map(|d| {
                let symbols: Vec<_> = d.symbols.iter().map(|s| format!("`{s}()`")).collect();
                let symbols = symbols.join(", ");
                format!("- `{}` → calls {symbols} (depth {})\n", d.path, d.depth)
            })
            .collect();
        if !dependents.is_empty() {
            parts.push(format!(
                "### Blast Radius (code that depends on changed files)\n{dependents}"
            ));
        }
        let repos = self.repos();
        let repos = cut(&repos, share(1));
        shorten(&parts.join("\n"), budget - repos.chars().count()) + repos
    }

    /// Other repositories that may break, or empty.
    fn repos(&self) -> String {
        let used = self.repos.iter().filter(|edge| !edge.refs.is_empty());
        let lines = used.map(|edge| {
            let refs = edge.refs.iter().take(5);
            let refs: Vec<_> = refs.map(|r| format!("`{}` ({})", r.path, r.kind)).collect();
            let (repo, count) = (&edge.source, edge.refs.len());
            format!("- **{repo}** — {count} reference(s): {}", refs.join(", "))
        });
        let lines: Vec<_> = lines.collect();
        if lines.is_empty() {
            return String::new();
        }
        format!(
            "\n\n### Cross-Repo Impact\nOther repositories depend on code in this repo. \
             Breaking changes here may affect:\n{}\n",
            lines.join("\n")
        )
    }

    /// Whole functions and types that fit, and the files they are from. A
    /// dependent only shows what uses the change.
    fn code<'a>(
        &self,
        sources: &'a [(String, String)],
        mut room: usize,
    ) -> (String, BTreeSet<&'a str>) {
        let mut text = String::new();
        let mut shown = BTreeSet::new();
        for (path, source) in sources {
            let language = language(path);
            let lines: Vec<_> = source.lines().collect();
            let dependent = self.dependents.iter().find(|d| d.path == *path);
            // The last line shown, to not repeat the methods of a type.
            let mut last = 0;
            for symbol in symbols(source, language) {
                let wanted = dependent.is_none_or(|d| d.symbols.iter().any(|s| symbol.is(s)));
                if !wanted || symbol.end <= last {
                    continue;
                }
                let block = format!(
                    "#### `{path}` — `{}` (lines {}-{})\n```{language}\n{}\n```\n",
                    symbol.name,
                    symbol.start,
                    symbol.end,
                    lines[symbol.start - 1..symbol.end].join("\n")
                );
                let size = block.chars().count();
                if size > room {
                    continue;
                }
                room -= size;
                last = symbol.end;
                if !text.is_empty() {
                    text.push('\n');
                }
                text += &block;
                shown.insert(&**path);
            }
        }
        (text, shown)
    }
}

/// The start of a context that is too long, or nothing if hardly any fits.
pub(super) fn shorten(text: &str, chars: usize) -> String {
    const NOTE: &str = "\n\n*(codebase context truncated to fit token budget)*";
    if text.chars().count() <= chars {
        return text.to_owned();
    }
    if chars < 200 {
        return String::new();
    }
    cut(text, chars - NOTE.len()).to_owned() + NOTE
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where Python would lose code or show it twice.
    #[test]
    fn shows_each_function_once_and_whole() {
        let class = "class Cart:\n    def total(self):\n        return 1\n";
        let split = "def add(\n    a,\n) -> int:\n    return a\n";
        let long = format!("def long():\n    x = '{}'\n", "é".repeat(900));
        let source = format!("{long}{class}{split}");
        let nearby = Nearby {
            changed: vec!["a.py".into()],
            files: BTreeMap::from([("a.py".into(), Entry::default())]),
            ..Nearby::default()
        };
        let read = |source: &str| vec![("a.py".to_owned(), source.to_owned())];
        let text = nearby.text(&read(&source), 300);
        assert_eq!(text.matches("return 1").count(), 1);
        assert!(text.contains("return a"));
        assert!(!text.contains("def long") && !text.contains("Changed Files"));
        // Without any code that fits, the summary has to do.
        assert!(nearby.text(&read(&long), 300).contains("Changed Files"));
        assert_eq!(Nearby::default().text(&[], 300), "");
    }

    #[test]
    fn methods_are_found_in_impl_blocks() {
        let source = "struct A(u8);\nimpl A {\n    pub(crate) async fn run(&self) {\n        go()\n    }\n}\nfn b() {\n}\n";
        let found = symbols(source, "rust");
        let lines: Vec<_> = found.iter().map(|s| (s.name, s.start, s.end)).collect();
        assert_eq!(
            lines,
            [("A", 1, 1), ("A", 2, 6), ("run", 3, 5), ("b", 7, 8)]
        );
        assert!(found[2].is("run") && found[2].is("A.run") && !found[2].is("B.run"));
    }

    #[test]
    fn long_text_ends_at_a_line() {
        let text = "é line\n".repeat(100);
        let short = shorten(&text, 300);
        assert!(short.chars().count() <= 300 && short.contains("line\n\n*(codebase"));
        assert_eq!(shorten(&text, 100), "");
        assert_eq!(shorten("short", 5), "short");
    }
}
