//! Which of the packages that repositories use to look up on OSV.dev, and what
//! to keep of its answers.
use crate::review::{
    is_lockfile,
    packages::{NPM_VERSION, fixes, link, lowest, rating},
};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

/// A package as the index stores it, once for each file that names it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Listed {
    pub owner: String,
    pub repo: String,
    pub kind: String,
    pub path: String,
    pub name: String,
    pub version: String,
    /// Whether OSV.dev may be asked about it.
    pub scan: bool,
}

/// Lowercase, as PyPI treats `PyJWT` and `pyjwt` as the same package.
type Key = (String, String, String, String);

impl Listed {
    fn key(&self) -> Key {
        let (owner, repo) = (self.owner.clone(), self.repo.clone());
        (owner, repo, self.kind.clone(), self.name.to_lowercase())
    }

    fn folder(&self) -> &str {
        self.path.rsplit_once('/').map_or("", |(folder, _)| folder)
    }

    /// OSV.dev's names for the ecosystem and the version, or None to not ask.
    /// Tags, addresses and `*` name no version, and can hold private names.
    pub fn query(&self) -> Option<(&'static str, &str)> {
        let ecosystem = match &*self.kind {
            "npm" => "npm",
            "pip" => "PyPI",
            "go" => "Go",
            "rust" => "crates.io",
            "composer" => "Packagist",
            _ => return None,
        };
        let version = lowest(&self.version);
        let number = version.strip_prefix('v').unwrap_or(version);
        let valid = number.starts_with(|c: char| c.is_ascii_digit()) && version.len() <= 100;
        (self.scan && valid && !self.name.is_empty()).then_some((ecosystem, version))
    }
}

/// Splits the packages into those to look up and those to skip, which are private
/// or have their installed version in a lockfile.
pub fn installed(mut listed: Vec<Listed>) -> (Vec<Listed>, Vec<Listed>) {
    listed.sort();
    let (locked, declared): (Vec<_>, Vec<_>) =
        listed.into_iter().partition(|p| is_lockfile(&p.path));
    // Private packages count too. The manifest must not look them up either.
    let mut folders: HashMap<Key, Vec<String>> = HashMap::new();
    for package in &locked {
        let folder = package.folder().to_owned();
        folders.entry(package.key()).or_default().push(folder);
    }
    let mut found: BTreeMap<Key, Vec<Listed>> = BTreeMap::new();
    let mut skipped = vec![];
    for package in locked {
        if !package.scan {
            skipped.push(package);
            continue;
        }
        let same = found.entry(package.key()).or_default();
        if same.iter().all(|p| p.version != package.version) {
            same.push(package);
        }
    }
    for package in declared {
        let key = package.key();
        let folders = folders.get(&key);
        // An unrelated project's lockfile says nothing about an exact version.
        let covers = |folder: &String| {
            let inside = package.folder().strip_prefix(&**folder);
            folder.is_empty() || inside.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let exact = package.kind == "npm" && NPM_VERSION.is_match(&package.version);
        let resolved = folders.is_some_and(|folders| !exact || folders.iter().any(covers));
        if resolved || !package.scan {
            skipped.push(package);
            continue;
        }
        let same = found.entry(key).or_default();
        let new = same.iter().all(|p| p.version != package.version);
        if same.is_empty() || folders.is_some() && new {
            same.push(package);
        } else if new {
            skipped.push(package);
        }
    }
    (found.into_values().flatten().collect(), skipped)
}

/// What the dashboard shows of an advisory.
pub struct Alert {
    pub id: String,
    pub summary: String,
    pub severity: String,
    pub url: String,
    pub fixed: String,
}

impl Alert {
    pub fn new(advisory: &Value) -> Self {
        let text = |key: &str| advisory[key].as_str().filter(|s| !s.is_empty());
        let summary = text("summary").or_else(|| text("details"));
        Self {
            id: text("id").unwrap_or_default().into(),
            summary: summary.unwrap_or_default().chars().take(500).collect(),
            severity: rating(advisory),
            url: link(advisory),
            fixed: fixes(advisory).join(", "),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Python only looks at one lockfile, and asks about private crates and tags.
    #[test]
    fn asks_about_what_is_installed() {
        let listed = |path: &str, name: &str, version: &str, scan| Listed {
            owner: "o".into(),
            repo: "r".into(),
            kind: "rust".into(),
            path: path.into(),
            name: name.into(),
            version: version.into(),
            scan,
        };
        let (used, _) = installed(vec![
            listed("Cargo.toml", "serde", "1", true),
            listed("a/Cargo.lock", "serde", "1.0.1", true),
            listed("b/Cargo.lock", "serde", "1.0.2", true),
            listed("b/Cargo.toml", "own", "=1.0.0", true),
            listed("b/Cargo.lock", "own", "1.0.0", false),
            listed("c/Cargo.toml", "tag", "github:corp/secret", true),
        ]);
        let asked: Vec<_> = used.iter().filter_map(Listed::query).collect();
        assert_eq!(asked, [("crates.io", "1.0.1"), ("crates.io", "1.0.2")]);
    }
}
