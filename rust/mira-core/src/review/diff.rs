//! Parse unified patches without opening any of the paths they name.
use regex::Regex;
use std::iter::Peekable;
use std::sync::LazyLock;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Change {
    Modified,
    Added,
    Renamed,
    Deleted,
}

impl Change {
    pub fn label(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Added => "added",
            Self::Renamed => "renamed",
            Self::Deleted => "deleted",
        }
    }
}

#[derive(Clone)]
pub(super) struct Hunk {
    pub start: u64,
    pub length: u64,
    pub text: String,
}

#[derive(Clone)]
pub(super) struct File {
    pub path: String,
    pub old: Option<String>,
    pub change: Change,
    pub hunks: Vec<Hunk>,
    pub added: usize,
    pub removed: usize,
    pub binary: bool,
}

impl File {
    fn new(old: &str, new: &str) -> Self {
        let old = old.strip_prefix("a/").unwrap_or(old);
        let new = new.strip_prefix("b/").unwrap_or(new);
        let change = match (old, new) {
            ("/dev/null", _) => Change::Added,
            (_, "/dev/null") => Change::Deleted,
            _ if old != new => Change::Renamed,
            _ => Change::Modified,
        };
        Self {
            path: if change == Change::Deleted { old } else { new }.into(),
            old: (change == Change::Renamed).then(|| old.to_owned()),
            change,
            hunks: vec![],
            added: 0,
            removed: 0,
            binary: false,
        }
    }

    pub fn changes(&self) -> usize {
        self.added + self.removed
    }

    pub fn merge_nearby(&mut self, padding: u32) {
        self.hunks.sort_by_key(|h| h.start);
        let mut merged: Vec<Hunk> = Vec::new();
        for h in self.hunks.drain(..) {
            if let Some(last) = merged.last_mut()
                && h.start <= last.start + last.length + 2 * u64::from(padding)
            {
                last.length = last.length.max(h.start + h.length - last.start);
                last.text.push('\n');
                last.text.push_str(&h.text);
            } else {
                merged.push(h);
            }
        }
        self.hunks = merged;
    }

    fn hunk<'a>(
        &mut self,
        line: &str,
        lines: &mut Peekable<impl Iterator<Item = &'a str>>,
    ) -> Result<(), &'static str> {
        static HEADER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^@@ -([0-9]+)(?:,([0-9]+))? \+([0-9]+)(?:,([0-9]+))? @@(.*)$").unwrap()
        });
        let fields = HEADER
            .captures(line.trim_end_matches('\n'))
            .ok_or("invalid hunk header")?;
        let number = |i| {
            fields
                .get(i)
                .map_or("1", |x| x.as_str())
                .parse::<u32>()
                .map_err(|_| "invalid hunk range")
        };
        let (source, old, target, new) = (number(1)?, number(2)?, number(3)?, number(4)?);
        if self.hunks.is_empty() && self.change == Change::Modified {
            if (source, old) == (0, 0) {
                self.change = Change::Added;
            } else if (target, new) == (0, 0) {
                self.change = Change::Deleted;
            }
        }
        let mut text = format!("@@ -{source},{old} +{target},{new} @@{}\n", &fields[5]);
        let (mut left, mut right) = (old, new);
        while left > 0 || right > 0 {
            let item = lines.next().ok_or("truncated diff hunk")?;
            match item.as_bytes().first() {
                Some(b'+') if right > 0 => {
                    right -= 1;
                    self.added += 1;
                }
                Some(b'-') if left > 0 => {
                    left -= 1;
                    self.removed += 1;
                }
                Some(b' ' | b'\n') if left > 0 && right > 0 => {
                    left -= 1;
                    right -= 1;
                }
                _ => return Err("invalid diff hunk length"),
            }
            text.push_str(item);
            if let Some(marker) = lines.next_if(|s| s.starts_with("\\ No newline at end of file")) {
                text.push_str(marker);
            }
        }
        self.hunks.push(Hunk {
            start: target.into(),
            length: new.into(),
            text,
        });
        Ok(())
    }
}

fn path(s: &str) -> &str {
    s.split('\t')
        .next()
        .unwrap_or("")
        .trim_end_matches(['\r', '\n'])
}

pub(super) fn parse(text: &str) -> Result<Vec<File>, &'static str> {
    let mut files = vec![];
    let mut git_header = false;
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        if let Some(pair) = line.strip_prefix("diff --git ") {
            let pair = pair.trim_end_matches(['\r', '\n']);
            let (old, new) = pair
                .split_once(" b/")
                .map(|(old, _)| (old, &pair[old.len() + 1..]))
                .or_else(|| pair.split_once(' '))
                .ok_or("invalid git file header")?;
            files.push(File::new(old, new));
            git_header = true;
        } else if let Some(old) = line.strip_prefix("--- ")
            && lines.peek().is_some_and(|s| s.starts_with("+++ "))
        {
            let new = &lines.next().unwrap()[4..];
            if git_header {
                files.pop();
            }
            files.push(File::new(path(old), path(new)));
            git_header = false;
        } else if let Some(file) = files.last_mut() {
            if line.starts_with("@@ ") {
                git_header = false;
                file.hunk(line, &mut lines)?;
            } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
                file.binary = true;
                git_header = false;
            } else if line.starts_with("deleted file mode ") {
                file.change = Change::Deleted;
            } else if line.starts_with("new file mode ") {
                file.change = Change::Added;
            } else if let Some(old) = line.strip_prefix("rename from ") {
                file.old = Some(path(old).into());
                file.change = Change::Renamed;
            } else if let Some(new) = line.strip_prefix("rename to ") {
                file.path = path(new).into();
            }
        }
    }
    Ok(files)
}
