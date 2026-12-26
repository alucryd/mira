use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::{Regex, RegexSet};
use std::{cmp::Reverse, sync::LazyLock};

use super::{
    Config, DATA,
    diff::{Change, File},
};

fn generated(file: &File) -> bool {
    file.hunks.iter().take(2).any(|h| {
        let text = h.text.chars().take(500).collect::<String>().to_uppercase();
        DATA.generated_markers
            .iter()
            .any(|marker| text.contains(&marker.to_uppercase()))
    })
}

fn gitlink(file: &File) -> bool {
    static POINTER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[+-]Subproject commit [0-9a-f]{7,64}\s*$").unwrap());
    let mut changes = file
        .hunks
        .iter()
        .flat_map(|h| h.text.lines())
        .filter(|s| s.starts_with(['+', '-']) && !s.starts_with("+++") && !s.starts_with("---"))
        .peekable();
    changes.peek().is_some() && changes.all(|s| POINTER.is_match(s))
}

fn priority(file: &File) -> i32 {
    static NEVER: LazyLock<RegexSet> = LazyLock::new(|| RegexSet::new(&DATA.never).unwrap());
    static SENSITIVE: LazyLock<RegexSet> =
        LazyLock::new(|| RegexSet::new(&DATA.sensitive).unwrap());
    static LOW: LazyLock<RegexSet> = LazyLock::new(|| RegexSet::new(&DATA.low).unwrap());
    if NEVER.is_match(&file.path) {
        return -5000;
    }
    // Python scores in increments of 1/50.
    let risk = i32::from(SENSITIVE.is_match(&file.path)) - i32::from(LOW.is_match(&file.path));
    let change = match file.change {
        Change::Added => 50,
        Change::Deleted => -50,
        _ => 25,
    };
    risk * 250 + change + file.changes().min(250) as i32
}

/// Matches the paths of files that hold resolved package versions, also in SQL.
pub fn lockfiles() -> &'static str {
    &DATA.lockfile
}

/// Whether a file holds resolved package versions.
pub fn is_lockfile(path: &str) -> bool {
    static LOCKFILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(lockfiles()).unwrap());
    LOCKFILE.is_match(path)
}

/// Whether a file names packages, including lockfiles.
pub fn is_manifest(path: &str) -> bool {
    static MANIFEST: LazyLock<RegexSet> = LazyLock::new(|| RegexSet::new(&DATA.manifests).unwrap());
    MANIFEST.is_match(path)
}

fn manifest(file: &File) -> bool {
    matches!(file.change, Change::Added | Change::Modified)
        && is_manifest(&file.path)
        && !is_lockfile(&file.path)
}

pub(crate) fn globs(patterns: &[String]) -> Result<GlobSet, &'static str> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(
            GlobBuilder::new(pattern)
                .backslash_escape(false)
                .build()
                .map_err(|_| "invalid exclusion pattern")?,
        );
    }
    builder.build().map_err(|_| "invalid exclusion patterns")
}

pub(super) struct Selection {
    pub files: Vec<File>,
    /// Every reviewable path, including those left out.
    pub all: Vec<String>,
    /// Changed dependency files, even if they are too large for the review.
    pub manifests: Vec<File>,
}

pub(super) fn select(
    mut files: Vec<File>,
    config: &Config,
    skipped: &mut Vec<String>,
) -> Result<Selection, &'static str> {
    let filter = &config.filter;
    let ignore = globs(&filter.exclude_patterns)?;
    files.retain(|f| {
        !f.binary
            && !(filter.exclude_deleted && f.change == Change::Deleted)
            && !ignore.is_match(&f.path)
            && !ignore.is_match(f.path.rsplit('/').next().unwrap())
            && !generated(f)
            && !gitlink(f)
    });
    files.sort_by_key(|f| (f.change, Reverse(f.changes())));
    files.truncate(filter.max_files);
    let all = files.iter().map(|f| f.path.clone()).collect();
    if let Some(only) = &config.only_paths {
        files.retain(|f| only.contains(&f.path));
    }
    let manifests = if config.review.dependency_overlap || config.review.osv_scan {
        files.iter().filter(|f| manifest(f)).cloned().collect()
    } else {
        vec![]
    };
    files.sort_by_cached_key(|f| (Reverse(priority(f)), f.path.clone()));
    let mut remaining = config.review.max_diff_size;
    files.retain(|f| {
        let size: usize = f.hunks.iter().map(|h| h.text.chars().count()).sum();
        if size > config.review.max_file_size || size > remaining {
            skipped.push(f.path.clone());
            return false;
        }
        remaining -= size;
        true
    });
    Ok(Selection {
        files,
        all,
        manifests,
    })
}

/// Requests for the security pass. Leaves out tests, docs, styles and lockfiles
/// unless there is nothing else.
pub(super) fn security(
    files: &[File],
    limit: usize,
    count: impl Fn(&str) -> usize,
) -> Vec<Vec<File>> {
    let relevant = |file: &&File| {
        let path = file.path.to_lowercase();
        !DATA.security_skip.iter().any(|s| path.contains(s))
            && !DATA.security_tests.iter().any(|s| path.ends_with(s))
    };
    let mut kept: Vec<_> = files.iter().filter(relevant).cloned().collect();
    if kept.is_empty() {
        kept = files.to_vec();
    }
    let split = chunks(kept.clone(), limit * 3 / 4, count);
    // Like Python, keep the priority order when everything fits one request.
    if split.len() == 1 && kept.len() > 1 {
        vec![kept]
    } else {
        split
    }
}

/// First-fit decreasing with the same prompt reservation as the Python chunker.
pub(super) fn chunks(
    files: Vec<File>,
    limit: usize,
    count: impl Fn(&str) -> usize,
) -> Vec<Vec<File>> {
    let available = limit.saturating_sub(2000);
    let mut estimates: Vec<_> = files
        .into_iter()
        .map(|file| {
            let text = file
                .hunks
                .iter()
                .map(|h| h.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            (file, count(&text))
        })
        .collect();
    estimates.sort_by_key(|(_, n)| Reverse(*n));
    let mut bins: Vec<(Vec<File>, usize)> = vec![];
    for (mut file, n) in estimates {
        if n > available {
            let mut budget = available.saturating_sub(20);
            let take = file
                .hunks
                .iter()
                .take_while(|h| {
                    let tokens = h.text.chars().count() / 4;
                    if tokens > budget {
                        return false;
                    }
                    budget -= tokens;
                    true
                })
                .count()
                .max(1);
            file.hunks.truncate(take);
            bins.push((vec![file], 0));
        } else if let Some((files, left)) = bins.iter_mut().find(|(_, left)| *left >= n) {
            files.push(file);
            *left -= n;
        } else {
            bins.push((vec![file], available - n));
        }
    }
    bins.into_iter().map(|(files, _)| files).collect()
}
