//! Packages a pull request adds or updates, and advisories about them.
use super::{Comment, diff::File};
use crate::confidence::Severity;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

const MAX_ADVISORIES: usize = 3;

pub(crate) fn regex(source: &str) -> Regex {
    Regex::new(source).expect("valid pattern")
}

pub(crate) static NPM_NAME: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(@[A-Za-z0-9_~-][A-Za-z0-9._~-]*/)?[A-Za-z0-9~-][A-Za-z0-9._~-]*$"));
/// One version, not a tag, range, URL or alias.
pub(crate) static NPM_VERSION: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$")
});
/// "1.2.3" also accepts later releases, so only "=1.2.3" names a crate's version.
pub(crate) static EXACT: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^=\s*\d+\.\d+\.\d+[0-9A-Za-z.+-]*$"));

/// A package version that was not in the file before.
#[derive(Clone, Debug, PartialEq)]
pub struct Package {
    /// As OSV.dev names it.
    pub ecosystem: &'static str,
    pub name: String,
    pub version: String,
    path: String,
    line: u64,
    /// Whether a different version could be installed.
    range: bool,
}

pub(crate) struct Declared {
    ecosystem: &'static str,
    pub name: String,
    pub requirement: String,
}

pub(crate) fn entries<'a>(
    table: &'a Value,
    key: &str,
) -> impl Iterator<Item = (&'a String, &'a Value)> + use<'a> {
    table[key].as_object().into_iter().flatten()
}

fn npm(data: &Value) -> Vec<Declared> {
    // Only exact versions. Tags, ranges, URLs and aliases do not name one.
    [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ]
    .iter()
    .flat_map(|section| entries(data, section))
    .filter_map(|(name, version)| Some((name, version.as_str()?.trim())))
    .filter(|(name, version)| {
        name.len() <= 214
            && NPM_NAME.is_match(name)
            && version.len() <= 256
            && NPM_VERSION.is_match(version)
    })
    .map(|(name, version)| Declared {
        ecosystem: "npm",
        name: name.clone(),
        requirement: version.into(),
    })
    .collect()
}

fn composer(data: &Value) -> Vec<Declared> {
    ["require", "require-dev"]
        .iter()
        .flat_map(|section| entries(data, section))
        // Without a vendor it is a platform requirement such as php.
        .filter(|(name, _)| name.contains('/'))
        .filter_map(|(name, version)| {
            Some(Declared {
                ecosystem: "Packagist",
                name: name.clone(),
                requirement: version.as_str()?.trim().into(),
            })
        })
        .collect()
}

pub(crate) fn python(spec: &str) -> Option<Declared> {
    static SPEC: LazyLock<Regex> =
        LazyLock::new(|| regex(r"^([A-Za-z0-9][A-Za-z0-9\-_.]*)\s*(?:\[[^\]]*\])?\s*([^;#]*)"));
    let found = SPEC.captures(spec.trim())?;
    Some(Declared {
        ecosystem: "PyPI",
        name: found[1].into(),
        requirement: found[2].trim().into(),
    })
}

fn pyproject(data: &Value) -> Vec<Declared> {
    let project = &data["project"];
    let groups = entries(project, "optional-dependencies").map(|(_, group)| group);
    let mut found: Vec<_> = std::iter::once(&project["dependencies"])
        .chain(groups)
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|spec| python(spec.as_str()?))
        .collect();
    let poetry = &data["tool"]["poetry"];
    let groups = entries(poetry, "group").map(|(_, group)| group);
    for table in std::iter::once(poetry).chain(groups) {
        for (name, spec) in entries(table, "dependencies").filter(|(name, _)| *name != "python") {
            found.push(Declared {
                ecosystem: "PyPI",
                name: name.clone(),
                requirement: requirement(spec).into(),
            });
        }
    }
    found
}

/// A version on its own or in a table with other options.
pub(crate) fn requirement(spec: &Value) -> &str {
    let version = spec.as_str().or_else(|| spec["version"].as_str());
    version.unwrap_or_default().trim()
}

fn cargo(data: &Value) -> Vec<Declared> {
    let targets = entries(data, "target").map(|(_, table)| table);
    [data, &data["workspace"]]
        .into_iter()
        .chain(targets)
        .flat_map(|table| {
            ["dependencies", "dev-dependencies", "build-dependencies"]
                .into_iter()
                .flat_map(|section| entries(table, section))
        })
        .filter(|(_, spec)| {
            // Crates hosted elsewhere are not the ones on crates.io.
            let elsewhere = ["path", "git", "registry", "registry-index"];
            EXACT.is_match(requirement(spec)) && !elsewhere.iter().any(|k| spec.get(k).is_some())
        })
        .map(|(name, spec)| Declared {
            ecosystem: "crates.io",
            name: spec["package"].as_str().unwrap_or(name).into(),
            requirement: requirement(spec).into(),
        })
        .collect()
}

fn go(content: &str) -> Vec<Declared> {
    let mut found = vec![];
    let mut block = false;
    for line in content.lines() {
        let line = line.split("//").next().unwrap_or_default().trim();
        if line.starts_with("require (") {
            block = true;
        } else if line == ")" {
            block = false;
        } else if let Some(spec) = line.strip_prefix("require ").or(block.then_some(line))
            && let [name, version] = spec.split_whitespace().collect::<Vec<_>>()[..]
        {
            found.push(Declared {
                ecosystem: "Go",
                name: name.into(),
                requirement: version.into(),
            });
        }
    }
    found
}

/// The data in a manifest with this name. None if it is neither JSON nor TOML.
pub(crate) fn parsed(name: &str, content: &str) -> Option<Value> {
    if name.ends_with(".json") || name == "composer.lock" {
        return serde_json::from_str(content).ok();
    }
    if !name.ends_with(".toml") && !name.ends_with(".lock") {
        return None;
    }
    let table = toml::from_str::<Map<String, Value>>(content);
    table.ok().map(Value::Object)
}

/// None if the file is invalid or not a kind OSV.dev knows, such as a Dockerfile.
fn declared(path: &str, content: &str) -> Option<Vec<Declared>> {
    let name = path.rsplit('/').next()?;
    let data = || parsed(name, content);
    Some(match name {
        "package.json" => npm(&data()?),
        "composer.json" => composer(&data()?),
        "pyproject.toml" => pyproject(&data()?),
        "Cargo.toml" => cargo(&data()?),
        "go.mod" => go(content),
        name if name.starts_with("requirements") && name.ends_with(".txt") => content
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with(['#', '-', '.', '/']))
            .filter_map(python)
            .collect(),
        _ => return None,
    })
}

/// The file before the change, and its added lines. None if the diff does not
/// belong to this content.
fn before<'a>(file: &'a File, content: &'a str) -> Option<(String, Vec<(u64, &'a str)>)> {
    let lines: Vec<_> = content.lines().collect();
    let mut old = vec![];
    let mut added = vec![];
    let mut next = 0;
    for hunk in &file.hunks {
        // A hunk that only removes lines names the line before it.
        let start = usize::try_from(hunk.start).ok()?;
        let start = if hunk.length == 0 {
            start
        } else {
            start.checked_sub(1)?
        };
        old.extend_from_slice(lines.get(next..start)?);
        next = start;
        for line in hunk.text.lines().filter(|s| !s.starts_with(['@', '\\'])) {
            if let Some(removed) = line.strip_prefix('-') {
                old.push(removed);
                continue;
            }
            let text = line.get(1..).unwrap_or_default();
            if lines.get(next) != Some(&text) {
                return None;
            }
            next += 1;
            if line.starts_with('+') {
                added.push((next as u64, text));
            } else {
                old.push(text);
            }
        }
    }
    old.extend_from_slice(lines.get(next..)?);
    Some((old.join("\n"), added))
}

/// Whether a line has this name or version, and not merely as part of another.
fn mentions(line: &str, text: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || "-_./@".contains(c);
    line.match_indices(text)
        .any(|(at, _)| !line[..at].ends_with(part) && !line[at + text.len()..].starts_with(part))
}

/// The version to look up, without operators or further conditions.
pub(crate) fn lowest(requirement: &str) -> &str {
    requirement
        .trim_start_matches(['^', '~', '=', '<', '>', '!'])
        .trim_start()
        .split([',', ' '])
        .next()
        .unwrap_or_default()
}

/// Expects hunks as they are in the diff, before nearby ones are merged.
pub(super) fn added(files: &[File], contents: &[(String, String)]) -> Vec<Package> {
    static RANGE: LazyLock<Regex> = LazyLock::new(|| regex(r"^[\^~<>!]|[*,|]|\.x\b| - "));
    let mut seen = HashSet::new();
    let mut found = vec![];
    for (path, content) in contents {
        let Some(file) = files.iter().find(|f| f.path == *path) else {
            continue;
        };
        let (Some(new), Some((old, lines))) = (declared(path, content), before(file, content))
        else {
            continue;
        };
        let known: HashSet<_> = declared(path, &old)
            .unwrap_or_default()
            .into_iter()
            .map(|p| (p.name, p.requirement))
            .collect();
        for package in new {
            let version = lowest(&package.requirement).to_owned();
            // The name may be on an unchanged line above the version.
            let line = [&package.name, &version]
                .into_iter()
                .find_map(|text| lines.iter().find(|(_, line)| mentions(line, text)));
            if let Some(&(line, _)) = line
                && !version.is_empty()
                && !known.contains(&(package.name.clone(), package.requirement.clone()))
                && seen.insert((package.ecosystem, package.name.clone(), version.clone()))
            {
                found.push(Package {
                    ecosystem: package.ecosystem,
                    name: package.name,
                    version,
                    path: path.clone(),
                    line,
                    range: RANGE.is_match(&package.requirement),
                });
            }
        }
    }
    found
}

/// CVSS base score from a number or a version 3 vector.
/// https://www.first.org/cvss/v3.1/specification-document (section 7.1)
fn score(text: &str) -> Option<f64> {
    if let Ok(score) = text.parse() {
        return Some(score);
    }
    let vector = text.strip_prefix("CVSS:3")?;
    let metric = |name: &str| {
        vector
            .split('/')
            .find_map(|part| part.strip_prefix(name)?.strip_prefix(':'))
    };
    let harm = |name| {
        Some(match metric(name)? {
            "H" => 0.56,
            "L" => 0.22,
            "N" => 0.0,
            _ => return None,
        })
    };
    let changed = match metric("S")? {
        "C" => true,
        "U" => false,
        _ => return None,
    };
    let reach = match metric("AV")? {
        "N" => 0.85,
        "A" => 0.62,
        "L" => 0.55,
        "P" => 0.2,
        _ => return None,
    };
    let complexity = match metric("AC")? {
        "L" => 0.77,
        "H" => 0.44,
        _ => return None,
    };
    let privileges = match (metric("PR")?, changed) {
        ("N", _) => 0.85,
        ("L", true) => 0.68,
        ("L", false) => 0.62,
        ("H", true) => 0.5,
        ("H", false) => 0.27,
        _ => return None,
    };
    let interaction = match metric("UI")? {
        "N" => 0.85,
        "R" => 0.62,
        _ => return None,
    };
    let base = 1.0 - (1.0 - harm("C")?) * (1.0 - harm("I")?) * (1.0 - harm("A")?);
    let impact = if changed {
        7.52 * (base - 0.029) - 3.25 * (base - 0.02_f64).powi(15)
    } else {
        6.42 * base
    };
    if impact <= 0.0 {
        return Some(0.0);
    }
    let total = impact + 8.22 * reach * complexity * privileges * interaction;
    let total = (total * if changed { 1.08 } else { 1.0 }).min(10.0);
    // Round up to one decimal, ignoring floating point noise.
    Some(((total * 100_000.0).round() / 10_000.0).ceil() / 10.0)
}

pub(crate) fn rating(advisory: &Value) -> String {
    if let Some(label) = advisory["database_specific"]["severity"].as_str()
        && !label.is_empty()
    {
        return label.to_lowercase();
    }
    let scores = advisory["severity"].as_array().into_iter().flatten();
    match scores.filter_map(|s| score(s["score"].as_str()?)).next() {
        Some(9.0..) => "critical",
        Some(7.0..) => "high",
        Some(4.0..) => "moderate",
        Some(_) => "low",
        None => "unknown",
    }
    .into()
}

pub(crate) fn link(advisory: &Value) -> String {
    let id = advisory["id"].as_str().unwrap_or_default();
    let references = advisory["references"].as_array();
    let references = || references.into_iter().flatten();
    references()
        .find(|r| r["type"] == "ADVISORY")
        .or_else(|| references().next())
        .and_then(|r| r["url"].as_str())
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .map_or_else(|| format!("https://osv.dev/vulnerability/{id}"), Into::into)
}

/// The first few releases with a fix.
pub(crate) fn fixes(advisory: &Value) -> Vec<&str> {
    let mut found = vec![];
    for affected in advisory["affected"].as_array().into_iter().flatten() {
        for range in affected["ranges"].as_array().into_iter().flatten() {
            for event in range["events"].as_array().into_iter().flatten() {
                if let Some(version) = event["fixed"].as_str()
                    && !version.is_empty()
                    && !found.contains(&version)
                {
                    found.push(version);
                }
            }
        }
    }
    found.truncate(5);
    found
}

/// None without advisories.
pub(super) fn finding(package: &Package, advisories: &[Value]) -> Option<Comment> {
    let ratings: Vec<_> = advisories.iter().map(rating).collect();
    let severe = ratings.iter().any(|r| r == "critical" || r == "high");
    let count = advisories.len();
    let subject = format!("{}@{}", package.name, package.version);
    let mut body = format!(
        "OSV.dev reports {count} known vulnerabilit{} affecting `{subject}`, introduced by this PR:\n",
        if count == 1 { "y" } else { "ies" }
    );
    for (advisory, rating) in advisories.iter().zip(&ratings).take(MAX_ADVISORIES) {
        let text = |key: &str| advisory[key].as_str().filter(|s| !s.is_empty());
        let summary = text("summary")
            .or_else(|| text("details"))
            .unwrap_or_default();
        let summary: String = summary.chars().take(500).collect();
        // One line, so that a long description stays inside its list item.
        let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
        let id = text("id").unwrap_or_default();
        body += &format!("\n- [{id}]({}) **{rating}**: {summary}", link(advisory));
        let fixed = fixes(advisory).join(", ");
        if !fixed.is_empty() {
            body += &format!(" — fixed in {fixed}");
        }
    }
    if count > MAX_ADVISORIES {
        body += &format!(
            "\n\n…and {} more — see the OSV links above.",
            count - MAX_ADVISORIES
        );
    }
    if let Some(fixed) = advisories.iter().map(fixes).find(|f| !f.is_empty()) {
        body += &format!("\n\nUpgrade to {} or later.", fixed.join(", "));
    }
    (count > 0).then(|| Comment {
        path: package.path.clone(),
        line: package.line,
        end_line: None,
        // With a range, a fixed release may be what actually gets installed.
        severity: if severe && !package.range {
            Severity::Blocker
        } else {
            Severity::Warning
        },
        category: "security".into(),
        title: format!("Known vulnerabilities in {subject}"),
        body,
        confidence: 0.9,
        suggestion: None,
        evidence: String::new(),
        certain: true,
    })
}
