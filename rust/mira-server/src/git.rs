//! What a branch of the local checkout changes. Only committed content is read.
use mira_core::index::{CONVENTIONS, conventions};
use std::{collections::BTreeMap, process::Command};

/// Larger files are not read, as in Python.
const LARGEST: u64 = 1024 * 1024;

#[derive(Default)]
pub(crate) struct Branch {
    /// Since it left the base.
    pub diff: String,
    pub conventions: String,
    /// The Git object of every readable file.
    pub files: BTreeMap<String, String>,
}

impl Branch {
    pub async fn read(&self, path: &str) -> Option<String> {
        let blob = self.files.get(path)?.clone();
        let read = tokio::task::spawn_blocking(move || text(&blob));
        read.await.ok()?.ok()?
    }
}

fn git(args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("--no-replace-objects")
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .output()
        .map_err(|_| "Git is required to review a branch")?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    Err(format!("could not read the branch: {}", detail.trim()))
}

/// None if it is not text.
fn text(blob: &str) -> Result<Option<String>, String> {
    let content = git(&["cat-file", "blob", blob])?;
    Ok((!content.contains(&0)).then(|| String::from_utf8_lossy(&content).into_owned()))
}

fn id(args: &[&str]) -> Result<String, String> {
    let id = String::from_utf8_lossy(&git(args)?).trim().to_owned();
    if id.is_empty() {
        return Err("could not read the branch: no result".into());
    }
    Ok(id)
}

/// The commits are resolved once, so a commit made meanwhile changes nothing.
pub(crate) fn branch(base: &str) -> Result<Branch, String> {
    let head = id(&["rev-parse", "--verify", "HEAD^{commit}"])?;
    let base = format!("{base}^{{commit}}");
    let base = id(&["rev-parse", "--verify", "--end-of-options", &base])?;
    let base = id(&["merge-base", &base, &head])?;
    // The user's Git settings must not change the format or run other programs.
    let diff = git(&[
        "-c",
        "core.quotePath=false",
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--no-relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--submodule=short",
        &base,
        &head,
        "--",
    ])?;

    let tree = git(&["ls-tree", "--full-tree", "-rlz", &head])?;
    let tree = String::from_utf8_lossy(&tree);
    let mut files = BTreeMap::new();
    for entry in tree.split_terminator('\0') {
        let Some((metadata, path)) = entry.split_once('\t') else {
            continue;
        };
        let fields: Vec<_> = metadata.split_whitespace().collect();
        // Not a symbolic link or submodule.
        let ["100644" | "100755", _, blob, size] = fields[..] else {
            continue;
        };
        if size.parse().is_ok_and(|size: u64| size <= LARGEST) {
            files.insert(path.to_owned(), blob.to_owned());
        }
    }
    let mut rules = BTreeMap::new();
    for path in CONVENTIONS {
        if let Some(blob) = files.get(path)
            && let Some(content) = text(blob)?
        {
            rules.insert(path.to_owned(), content);
        }
    }
    Ok(Branch {
        diff: String::from_utf8_lossy(&diff).into_owned(),
        conventions: conventions(&rules),
        files,
    })
}
