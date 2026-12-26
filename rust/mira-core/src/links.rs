//! Links between indexed repositories, and which repositories belong together.
use regex::Regex;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::LazyLock,
};

/// Something a file uses from outside its repository.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Reference {
    pub path: String,
    pub kind: String,
    pub target: String,
    pub description: String,
}

/// The source depends on the target. Both are full names.
#[derive(Clone, Debug)]
pub struct Edge {
    pub source: String,
    pub target: String,
    /// Added by an admin, so it has no references.
    pub custom: bool,
    pub refs: Vec<Reference>,
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub name: String,
    pub repos: Vec<String>,
    pub confidence: f64,
    pub evidence: Vec<String>,
}

/// Source and target.
pub type Pair = (String, String);

fn short(repo: &str) -> &str {
    repo.rsplit('/').next().unwrap_or(repo)
}

/// The repository a reference means, by full name or else by its last part.
fn resolve<'a>(
    target: &str,
    repos: &'a BTreeSet<String>,
    by_name: &HashMap<&str, &'a str>,
) -> Option<&'a str> {
    static REPO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"git(?:hub|lab)\.com[:/]([^/\s]+)/([^/\s#?]+)").expect("valid pattern")
    });
    static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:ghcr|docker)\.io/[^/]+/([^/:\s]+)").expect("valid pattern")
    });
    if let Some(found) = REPO.captures(target) {
        let name = found[2].strip_suffix(".git").unwrap_or(&found[2]);
        let exact = repos.get(&format!("{}/{name}", &found[1]));
        if let Some(repo) = exact.map(|r| &**r).or(by_name.get(name).copied()) {
            return Some(repo);
        }
    }
    let image = IMAGE.captures(target);
    let image = image.and_then(|found| by_name.get(&found[1]).copied());
    image.or_else(|| by_name.get(short(target)).copied())
}

/// Every link, by source and target. `refs` starts with the repository that has
/// the reference.
pub fn edges(
    repos: &BTreeSet<String>,
    refs: Vec<(String, Reference)>,
    custom: Vec<Pair>,
    denied: &HashSet<Pair>,
) -> Vec<Edge> {
    // Nested GitLab projects only match by full name, as in Python.
    let names = repos.iter().filter(|r| r.matches('/').count() == 1);
    let by_name = names.map(|r| (short(r), &**r)).collect();
    let mut found: BTreeMap<(Pair, bool), Vec<Reference>> = BTreeMap::new();
    for (source, reference) in refs {
        if let Some(target) = resolve(&reference.target, repos, &by_name)
            && target != source
        {
            let pair = (source, target.to_owned());
            found.entry((pair, false)).or_default().push(reference);
        }
    }
    for pair in custom {
        found.entry((pair, true)).or_default();
    }
    found.retain(|(pair, _), _| !denied.contains(pair));
    let edges = found.into_iter().map(|(((source, target), custom), refs)| {
        let mut refs = refs;
        refs.sort();
        Edge {
            source,
            target,
            custom,
            refs,
        }
    });
    edges.collect()
}

/// Names of repositories that everything uses, which says nothing about their users.
const UTILITIES: [&str; 8] = [
    "shared", "common", "lib", "core", "infra", "utils", "tools", "platform",
];

/// Last parts of a name that suggest a larger system.
const COMPONENTS: [&str; 25] = [
    "service",
    "worker",
    "api",
    "web",
    "app",
    "frontend",
    "backend",
    "server",
    "client",
    "admin",
    "gateway",
    "proxy",
    "ingest",
    "consumer",
    "producer",
    "scheduler",
    "monitor",
    "dashboard",
    "cli",
    "sdk",
    "core",
    "lib",
    "common",
    "shared",
    "infra",
];

/// Words that any two repositories share. Shorter ones never count.
const COMMON: &str = "were been with from that this have does will would could should might file \
    files code function functions class classes module modules package import imports export \
    exports main entry point configuration config settings helper helpers utility utilities utils \
    common shared handler handlers implements implementation defines provides manages handles \
    contains includes using used";

/// Words that make a poor name for a group.
const FILLER: &str = "comprehensive modern simple advanced complete lightweight robust flexible \
    powerful fast small tiny minimal clean elegant beautiful generic basic standard default custom \
    offers supports application project repository codebase";

/// `payments` for `payments-api`.
fn system(name: &str) -> Option<&str> {
    ['-', '.', '_'].into_iter().find_map(|separator| {
        let (system, part) = name.rsplit_once(separator)?;
        let known = COMPONENTS.contains(&&*part.to_lowercase());
        (known && !system.is_empty()).then_some(system)
    })
}

type Words = HashMap<String, HashSet<String>>;

fn group_name(members: &[&str], words: &Words) -> String {
    let names: Vec<_> = members.iter().map(|m| short(m)).collect();
    let systems: Vec<_> = names.iter().filter_map(|n| system(n)).collect();
    let count = |name: &str| systems.iter().filter(|s| **s == name).count();
    // The first of the most frequent ones. `max_by_key` would take the last.
    let most = systems.iter().rev().max_by_key(|s| count(s));
    if let Some(name) = most.filter(|s| count(s) >= 2) {
        return (*name).to_owned();
    }
    let start = names.iter().skip(1).fold(names[0], |start, name| {
        let same = start.char_indices().zip(name.chars());
        let end = same.take_while(|((_, a), b)| a == b).last();
        &start[..end.map_or(0, |((at, c), _)| at + c.len_utf8())]
    });
    let start = start.trim_end_matches(['-', '.', '_']);
    if start.chars().count() >= 3 {
        return start.to_owned();
    }
    let known: Option<Vec<_>> = members.iter().map(|m| words.get(*m)).collect();
    if let Some([first, rest @ ..]) = known.as_deref() {
        let shared = first.iter().filter(|word| {
            rest.iter().all(|words| words.contains(*word))
                && !FILLER.split_whitespace().any(|f| f == **word)
        });
        if let Some(word) = shared.min_by_key(|w| (std::cmp::Reverse(w.len()), *w)) {
            return word.clone();
        }
    }
    names[..2].join("+")
}

/// Repositories that belong together. `words` holds the words of at least four
/// letters in each repository's summaries and symbols.
///
/// shortcut: compares every pair, which takes seconds with hundreds of large
/// repositories. Store the groups when that gets slow.
pub fn groups(repos: &BTreeSet<String>, edges: &[Edge], mut words: Words) -> Vec<Group> {
    let common: HashSet<_> = COMMON.split_whitespace().collect();
    for words in words.values_mut() {
        words.retain(|word| !common.contains(&**word));
    }
    let mut needs: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    let mut users: HashMap<&str, usize> = HashMap::new();
    for edge in edges {
        if needs.entry(&edge.source).or_default().insert(&edge.target) {
            *users.entry(&edge.target).or_default() += 1;
        }
    }
    let nothing = BTreeSet::new();
    let needs = |repo: &str| needs.get(repo).unwrap_or(&nothing);
    let is_utility = |repo: &str| {
        let name = short(repo).to_lowercase();
        name.split(['-', '.', '_'])
            .any(|part| UTILITIES.contains(&part))
            || users.get(repo).is_some_and(|n| *n >= 3) && needs(repo).len() <= 1
    };
    let utilities: HashSet<_> = repos
        .iter()
        .map(|r| &**r)
        .filter(|r| is_utility(r))
        .collect();

    let mut found: BTreeMap<(&str, &str), (Vec<String>, f64)> = BTreeMap::new();
    let mut add = |pair, evidence, score| {
        let (reasons, total) = found.entry(pair).or_default();
        reasons.push(evidence);
        *total += score;
    };
    let mut direct: BTreeMap<(&str, &str), BTreeSet<&str>> = BTreeMap::new();
    for edge in edges {
        let (a, b) = (&*edge.source, &*edge.target);
        if !utilities.contains(a) && !utilities.contains(b) {
            let kinds = edge.refs.iter().map(|r| &*r.kind);
            direct
                .entry((a.min(b), a.max(b)))
                .or_default()
                .extend(kinds);
        }
    }
    for ((a, b), kinds) in direct {
        let kinds: Vec<_> = kinds.into_iter().collect();
        add(
            (a, b),
            format!("direct dependency ({})", kinds.join(", ")),
            0.4,
        );
        if needs(a).contains(b) && needs(b).contains(a) {
            add((a, b), "mutual references (A↔B)".into(), 0.2);
        }
    }
    for (i, a) in repos.iter().enumerate() {
        for b in repos.iter().skip(i + 1) {
            let both = needs(a).intersection(needs(b));
            let both = both.filter(|r| **r != a && **r != b && !utilities.contains(**r));
            let both: Vec<_> = both.map(|r| short(r)).collect();
            if !both.is_empty() {
                let evidence = format!("shared dependencies: {}", both.join(", "));
                add((a, b), evidence, 0.3);
            }
            if let (Some(x), Some(y)) = (words.get(a), words.get(b)) {
                let mut both: Vec<_> = x.intersection(y).map(|w| &**w).collect();
                let overlap = both.len() as f64 / (x.len() + y.len() - both.len()).max(1) as f64;
                if overlap >= 0.2 && both.len() >= 3 {
                    both.sort_unstable();
                    both.truncate(5);
                    let evidence = format!("content overlap: {}", both.join(", "));
                    add((a, b), evidence, (overlap * 1.5).min(0.3));
                }
            }
            if let Some(name) = system(short(a))
                && system(short(b)) == Some(name)
                && short(a) != short(b)
            {
                add((a, b), format!("naming pattern: '{name}-*'"), 0.15);
            }
        }
    }

    // A name alone is not enough.
    let mut clusters: Vec<BTreeSet<&str>> = vec![];
    for ((a, b), _) in found.iter().filter(|(_, (_, score))| *score >= 0.3) {
        let mut merged = BTreeSet::from([*a, *b]);
        clusters.retain(|cluster| {
            let apart = !cluster.contains(a) && !cluster.contains(b);
            if !apart {
                merged.extend(cluster);
            }
            apart
        });
        clusters.push(merged);
    }
    // A link from a repository to itself leaves one member.
    clusters.retain(|cluster| cluster.len() > 1);
    let groups = clusters.into_iter().map(|cluster| {
        let members: Vec<_> = cluster.into_iter().collect();
        let mut evidence: Vec<String> = vec![];
        let mut confidence: f64 = 0.0;
        for (i, a) in members.iter().enumerate() {
            for b in &members[i + 1..] {
                if let Some((reasons, score)) = found.get(&(*a, *b)) {
                    confidence = confidence.max(*score);
                    for reason in reasons {
                        if !evidence.contains(reason) {
                            evidence.push(reason.clone());
                        }
                    }
                }
            }
        }
        Group {
            name: group_name(&members, &words),
            repos: members.into_iter().map(Into::into).collect(),
            confidence: confidence.min(1.0),
            evidence,
        }
    });
    let mut groups: Vec<_> = groups.collect();
    groups.sort_by(|a, b| {
        let by_confidence = b.confidence.total_cmp(&a.confidence);
        by_confidence.then_with(|| (&a.name, &a.repos).cmp(&(&b.name, &b.repos)))
    });
    groups
}
