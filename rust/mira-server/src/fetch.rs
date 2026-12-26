//! Reads whole repositories from GitHub for the index.
use crate::{
    Result, TOO_LARGE,
    github::{Github, valid_sha},
    limited_body,
};
use flate2::read::MultiGzDecoder;
use reqwest::{Response, Url, header::LOCATION};
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    time::Duration,
};

pub(crate) const MIB: usize = 1024 * 1024;
// shortcut: an archive is held in memory, so larger repositories fail. Unpack
// it while it downloads when someone needs that.
const ARCHIVE: usize = 256 * MIB;
/// Text kept from an archive.
const KEPT: usize = 256 * MIB;
/// Everything in an archive, to stop on one that never ends.
const UNPACKED: u64 = 8 * 1024 * MIB as u64;

/// A commit to read from, so that a push in the meantime changes nothing.
#[derive(Debug, PartialEq)]
pub(crate) struct Snapshot {
    pub commit: String,
    tree: String,
}

fn text(bytes: Vec<u8>) -> Option<String> {
    String::from_utf8(bytes).ok()
}

async fn json<T: DeserializeOwned>(response: Response) -> Result<T> {
    let response = response
        .error_for_status()
        .map_err(|_| "repository request failed")?;
    serde_json::from_slice(&limited_body(response, 64 * MIB).await?)
        .map_err(|_| "invalid repository response")
}

impl Github {
    async fn read(&self, repo: &str, path: &[&str], query: &str, token: &str) -> Result<Response> {
        let mut url = self.repo_url(repo)?;
        url.path_segments_mut()
            .map_err(|()| "invalid repository URL")?
            .extend(path);
        url.set_query(Some(query).filter(|q| !q.is_empty()));
        self.client
            .get(url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|_| "repository request failed")
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "needed to index a new repository")
    )]
    pub async fn default_branch(&self, repo: &str, token: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Repository {
            default_branch: String,
        }
        let response = self.read(repo, &[], "", token).await?;
        Ok(json::<Repository>(response).await?.default_branch)
    }

    /// The latest commit of a branch. None if there is no such branch, as in an
    /// empty repository.
    pub async fn snapshot(
        &self,
        repo: &str,
        branch: &str,
        token: &str,
    ) -> Result<Option<Snapshot>> {
        #[derive(Deserialize)]
        struct Branch {
            commit: Head,
        }
        #[derive(Deserialize)]
        struct Head {
            sha: String,
            commit: Commit,
        }
        #[derive(Deserialize)]
        struct Commit {
            tree: Tree,
        }
        #[derive(Deserialize)]
        struct Tree {
            sha: String,
        }
        let response = self.read(repo, &["branches", branch], "", token).await?;
        if response.status() == 404 {
            return Ok(None);
        }
        let Branch { commit } = json(response).await?;
        let snapshot = Snapshot {
            commit: commit.sha,
            tree: commit.commit.tree.sha,
        };
        if !valid_sha(&snapshot.commit) || !valid_sha(&snapshot.tree) {
            return Err("invalid branch head");
        }
        Ok(Some(snapshot))
    }

    /// Every file. Fails rather than return an incomplete list, because files
    /// missing from it are removed from the index. Leaves out symbolic links,
    /// whose targets are listed themselves.
    pub async fn files(&self, repo: &str, at: &Snapshot, token: &str) -> Result<BTreeSet<String>> {
        #[derive(Deserialize)]
        struct Tree {
            truncated: bool,
            tree: Vec<Entry>,
        }
        #[derive(Deserialize)]
        struct Entry {
            path: String,
            mode: String,
            #[serde(rename = "type")]
            kind: String,
        }
        let path = ["git", "trees", &at.tree];
        let response = self.read(repo, &path, "recursive=1", token).await?;
        let Tree { truncated, tree } = json(response).await?;
        if truncated {
            return Err("repository has too many files to list");
        }
        Ok(tree
            .into_iter()
            .filter(|entry| entry.kind == "blob" && entry.mode != "120000")
            .map(|entry| entry.path)
            .collect())
    }

    /// These files from one download. The value is None for a file that is not
    /// text or has more than `limit` bytes. GitHub leaves out files marked
    /// `export-ignore`, so read absent ones separately.
    pub async fn archive(
        &self,
        repo: &str,
        at: &Snapshot,
        wanted: BTreeSet<String>,
        limit: usize,
        token: &str,
    ) -> Result<BTreeMap<String, Option<String>>> {
        let mut response = self.read(repo, &["tarball", &at.commit], "", token).await?;
        if response.status().is_redirection() {
            let base = self.repo_url(repo)?;
            let url = response
                .headers()
                .get(LOCATION)
                .and_then(|to| to.to_str().ok())
                .and_then(|to| base.join(to).ok())
                .filter(|to| to.scheme() == "https" || to.origin() == base.origin())
                .ok_or("invalid archive address")?;
            // The address carries its own key, so ours stays here.
            response = self
                .client
                .get(url)
                .timeout(Duration::from_secs(600))
                .send()
                .await
                .map_err(|_| "archive request failed")?;
        }
        if response.status() != 200 {
            return Err("archive request failed");
        }
        let packed = limited_body(response, ARCHIVE).await?;
        tokio::task::spawn_blocking(move || unpack(&packed, &wanted, limit, UNPACKED))
            .await
            .map_err(|_| "could not unpack the archive")?
    }

    /// One file. None if it is absent, not text or has more than `limit` bytes.
    pub async fn file(
        &self,
        repo: &str,
        commit: &str,
        path: &str,
        limit: usize,
        token: &str,
    ) -> Result<Option<String>> {
        let mut url: Url = self.repo_url(repo)?;
        url.path_segments_mut()
            .map_err(|()| "invalid file URL")?
            .push("contents")
            .extend(path.split('/'));
        url.query_pairs_mut().append_pair("ref", commit);
        let response = self
            .client
            .get(url)
            .bearer_auth(token)
            .header("Accept", "application/vnd.github.raw+json")
            .send()
            .await
            .map_err(|_| "file request failed")?;
        if response.status() == 404 {
            return Ok(None);
        }
        let response = response
            .error_for_status()
            .map_err(|_| "file request failed")?;
        match limited_body(response, limit).await {
            Err(TOO_LARGE) => Ok(None),
            body => body.map(text),
        }
    }
}

fn unpack(
    packed: &[u8],
    wanted: &BTreeSet<String>,
    limit: usize,
    total: u64,
) -> Result<BTreeMap<String, Option<String>>> {
    const INVALID: &str = "could not unpack the archive";
    let mut archive = tar::Archive::new(MultiGzDecoder::new(packed).take(total));
    let mut found = BTreeMap::new();
    let mut kept = 0;
    for entry in archive.entries().map_err(|_| INVALID)? {
        let mut entry = entry.map_err(|_| INVALID)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        // GitHub puts everything in one folder.
        let path = text(entry.path_bytes().into_owned())
            .and_then(|path| path.split_once('/').map(|(_, path)| path.to_owned()))
            .filter(|path| wanted.contains(path));
        let Some(path) = path else {
            continue;
        };
        let mut content = None;
        if entry.size() <= limit as u64 {
            let mut bytes = vec![];
            entry.read_to_end(&mut bytes).map_err(|_| INVALID)?;
            // A cut archive ends early without an error.
            if bytes.len() as u64 != entry.size() {
                return Err(INVALID);
            }
            kept += bytes.len();
            if kept > KEPT {
                return Err(TOO_LARGE);
            }
            content = text(bytes);
        }
        found.insert(path, content);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_archives_are_refused() {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(vec![], Default::default()));
        let mut header = tar::Header::new_gnu();
        header.set_size(5000);
        header.set_mode(0o644);
        tar.append_data(&mut header, "top/a.py", &[b'a'; 5000][..])
            .unwrap();
        let packed = tar.into_inner().unwrap().finish().unwrap();
        let wanted = BTreeSet::from(["a.py".to_owned()]);
        let unpack = |packed: &[u8], total| unpack(packed, &wanted, 5000, total);
        assert_eq!(
            unpack(&packed, UNPACKED).unwrap()["a.py"]
                .as_ref()
                .unwrap()
                .len(),
            5000
        );
        assert!(unpack(&packed, 3000).is_err());
        assert!(unpack(&packed[..packed.len() / 2], UNPACKED).is_err());
        assert!(unpack(b"private-canary", UNPACKED).is_err());
    }

    /// `test_fetch.py` runs this against a fake GitHub and reads the output.
    #[tokio::test]
    #[ignore = "needs the server that rust/compat/test_fetch.py starts"]
    async fn repository_reads() {
        let api = std::env::var("MIRA_TEST_GITHUB").unwrap();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let github = Github::new(client, &api, None, None, Some("key".into())).unwrap();
        for repo in ["demo/repo", "demo/empty", "demo/huge", "demo/elsewhere"] {
            let report = async {
                let branch = github.default_branch(repo, "key").await?;
                let Some(at) = github.snapshot(repo, &branch, "key").await? else {
                    return Ok(serde_json::json!({"branch": branch}));
                };
                let files = github.files(repo, &at, "key").await?;
                let archive = github
                    .archive(repo, &at, files.clone(), 1000, "key")
                    .await?;
                let mut single = BTreeMap::new();
                for path in files.iter().map(|p| &**p).chain(["absent.py"]) {
                    let file = github.file(repo, &at.commit, path, 1000, "key").await?;
                    single.insert(path, file);
                }
                Ok(serde_json::json!({"branch": branch, "commit": at.commit,
                    "files": files, "archive": archive, "single": single}))
            };
            let report: Result<serde_json::Value> = report.await;
            let report = report.unwrap_or_else(|error| serde_json::json!({"error": error}));
            println!("report {}", serde_json::json!([repo, report]));
        }
    }
}
