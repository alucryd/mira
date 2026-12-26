//! Updates a repository's index after a push to its default branch.
use crate::{
    Result, Shared,
    fetch::{MIB, Snapshot},
    index::hash,
    model::{Model, Usage},
    skips::{self, From},
    store::Store,
};
use mira_core::index::{
    Scope, Source, batches, describe, descriptions, folder, folders, summaries, summarize,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    sync::Arc,
};
use tokio::{sync::watch, task::JoinSet};

/// Pushes with more changes check every file, from one download.
const SMALL: usize = 50;
const READS: usize = 10;

pub(crate) struct Push {
    repo: String,
    branch: String,
    sender: String,
    installation: Option<u64>,
    changed: BTreeSet<String>,
    /// The old commits are gone, and GitHub does not say what was in them.
    forced: bool,
}

impl Push {
    /// The caller has checked the repository's name and the branch.
    pub fn read(body: &[u8]) -> Option<Self> {
        let data: Value = serde_json::from_slice(body).ok()?;
        let repo = &data["repository"];
        let (owner, name) = (repo["owner"]["login"].as_str()?, repo["name"].as_str()?);
        let commits = data["commits"].as_array().into_iter().flatten();
        let changed = commits
            .flat_map(|commit| ["added", "modified", "removed"].map(|key| &commit[key]))
            .filter_map(Value::as_array)
            .flatten()
            .filter_map(|path| path.as_str().map(Into::into))
            .collect();
        Some(Self {
            repo: format!("{owner}/{name}"),
            branch: repo["default_branch"].as_str().unwrap_or("main").into(),
            sender: data["sender"]["login"].as_str().unwrap_or_default().into(),
            installation: data["installation"]["id"].as_u64().filter(|id| *id != 0),
            changed,
            forced: data["forced"] == true,
        })
    }
}

/// Run up to `limit` at once. Dropping this stops them.
async fn each<T, R: Send + 'static, F: Future<Output = R> + Send + 'static>(
    items: impl IntoIterator<Item = T>,
    limit: usize,
    work: impl Fn(T) -> F,
) -> Result<Vec<R>> {
    let mut items = items.into_iter();
    let mut tasks = JoinSet::new();
    let mut results = vec![];
    loop {
        while tasks.len() < limit
            && let Some(item) = items.next()
        {
            tasks.spawn(work(item));
        }
        let Some(result) = tasks.join_next().await else {
            return Ok(results);
        };
        results.push(result.map_err(|_| "indexing stopped unexpectedly")?);
    }
}

pub(crate) async fn run(
    shared: Arc<Shared>,
    push: Push,
    origin: From,
    mut alive: watch::Receiver<()>,
) {
    let Some(store) = &shared.store else {
        return;
    };
    let work = async {
        let settings = shared.settings(&push.repo).await;
        let skip = if let Some(reason) = settings.policy.sender(&push.sender) {
            Some(reason)
        } else if !store.is_indexed(&push.repo).await? {
            Some(skips::INDEX_STATUS)
        } else if push.changed.is_empty() && !push.forced {
            Some(skips::NO_CHANGES)
        } else {
            None
        };
        if let Some(reason) = skip {
            skips::record(&origin, reason);
            return Ok(None);
        }
        // shortcut: one repository at a time, so a long run delays the others.
        // Lock per repository when that hurts.
        let turn = shared.indexing.acquire().await;
        let _turn = turn.map_err(|_| "indexing stopped")?;
        let run = Arc::new(Run {
            shared: shared.clone(),
            model: settings.model.indexing(),
            usage: Usage::default(),
            repo: push.repo.clone(),
        });
        let scope = Scope::new(&settings.config.filter.exclude_patterns)?;
        let size = match settings.index.max_file_size {
            0 => 64 * MIB,
            size => size,
        };
        run.update(store, &push, &scope, size, settings.index.llm_concurrency)
            .await
            .map(Some)
    };
    let result = tokio::select! {
        biased;
        // Mark the run as unfinished even if it still waited for its turn.
        _ = alive.changed() => store.begin_index(&push.repo).await.map(|_| None),
        result = work => result,
    };
    match result {
        Ok(None) => {}
        Ok(Some(report)) => {
            let record = json!({"repo":push.repo,"index":report});
            if writeln!(std::io::stdout().lock(), "{record}").is_err() {
                eprintln!("Could not write indexing result");
            }
        }
        Err(reason) => eprintln!("Mira index not updated for {}: {reason}", push.repo),
    }
}

struct Run {
    shared: Arc<Shared>,
    model: Model,
    usage: Usage,
    repo: String,
}

impl Run {
    fn store(&self) -> Result<&Store> {
        self.shared.store.as_ref().ok_or("missing database")
    }

    async fn update(
        self: Arc<Self>,
        store: &Store,
        push: &Push,
        scope: &Scope,
        size: usize,
        limit: usize,
    ) -> Result<Value> {
        let repo = &self.repo;
        let github = &self.shared.github;
        // First, so that the next push repairs whatever fails below.
        let repair = store.begin_index(repo).await?;
        let token = github.token(push.installation).await?;
        let at = github.snapshot(repo, &push.branch, &token).await?;
        let at = Arc::new(at.ok_or("default branch not found")?);
        let known = store.indexed(repo).await?;
        let all = repair || push.forced || push.changed.len() > SMALL;
        let mut wanted = if all {
            github.files(repo, &at, &token).await?
        } else {
            push.changed.clone()
        };
        wanted.retain(|path| scope.contains(path));
        let candidates = if all {
            known.keys().collect()
        } else {
            push.changed.iter().collect::<Vec<_>>()
        };
        let mut gone: BTreeSet<String> = candidates
            .into_iter()
            .filter(|path| !wanted.contains(*path))
            .cloned()
            .collect();

        let (contents, unread) = self.read(&at, wanted, all, size, &token).await?;
        let mut files = vec![];
        for (path, content) in contents {
            match content {
                // Absent now, or no longer something to index.
                None => {
                    gone.insert(path);
                }
                Some(content) if known.get(&path).is_some_and(|k| k.hash == hash(&content)) => {}
                Some(content) => files.push(Source { path, content }),
            }
        }
        gone.retain(|path| known.contains_key(path));
        let mut touched: BTreeSet<String> = files
            .iter()
            .map(|file| &file.path)
            .chain(&gone)
            .map(|path| folder(path).to_owned())
            .collect();

        let gone: Vec<_> = gone.into_iter().collect();
        store.remove_files(repo, &gone).await?;
        let total = files.len();
        let (small, files): (Vec<_>, Vec<_>) = files.into_iter().partition(Source::is_trivial);
        let small: Vec<_> = small
            .into_iter()
            .map(|file| (file.clone(), file.without_summary()))
            .collect();
        store.save_files(repo, &small).await?;
        let saved = each(batches(files), limit, |batch| self.clone().summarize(batch)).await?;
        let updated = small.len() + saved.into_iter().sum::<usize>();
        let missing = total - updated + unread;

        if repair {
            // The last run may have stopped before its folders.
            touched.extend(known.keys().map(|path| folder(path).to_owned()));
        }
        let described = self.clone().describe(store, &touched, limit).await?;
        if missing == 0 {
            store.finish_index(repo, updated > 0 || repair).await?;
        }
        Ok(json!({
            "sha":at.commit,"updated":updated,"removed":gone.len(),"missing":missing,
            "folders":described,"token_usage":self.usage,
        }))
    }

    /// Contents by path, and how many could not be read. None if the file is
    /// absent, too large or not text.
    async fn read(
        self: &Arc<Self>,
        at: &Arc<Snapshot>,
        wanted: BTreeSet<String>,
        all: bool,
        size: usize,
        token: &str,
    ) -> Result<(BTreeMap<String, Option<String>>, usize)> {
        let mut contents = BTreeMap::new();
        if all && !wanted.is_empty() {
            let github = &self.shared.github;
            let archive = github.archive(&self.repo, at, wanted.clone(), size, token);
            match archive.await {
                Ok(found) => contents = found,
                Err(reason) => {
                    eprintln!("Mira reads the files of {} one by one: {reason}", self.repo)
                }
            }
        }
        let rest: Vec<_> = wanted
            .into_iter()
            .filter(|path| !contents.contains_key(path))
            .collect();
        let token: Arc<str> = token.into();
        let read = each(rest, READS, |path| {
            let (run, at, token) = (self.clone(), at.clone(), token.clone());
            async move {
                let github = &run.shared.github;
                let content = github.file(&run.repo, &at.commit, &path, size, &token);
                (content.await, path)
            }
        });
        let mut unread = 0;
        for (content, path) in read.await? {
            match content {
                Ok(content) => {
                    contents.insert(path, content);
                }
                Err(_) => unread += 1,
            }
        }
        Ok((contents, unread))
    }

    async fn ask(&self, messages: Vec<mira_core::review::Message>) -> Option<String> {
        let reply = self.model.complete(messages, &self.usage, None, true).await;
        reply
            .map_err(|reason| eprintln!("Mira summary failed for {}: {reason}", self.repo))
            .ok()
    }

    /// Store each reply at once, so that a restart does not ask again. Returns
    /// how many files it covered.
    async fn summarize(self: Arc<Self>, batch: Vec<Source>) -> usize {
        let Ok(messages) = summarize(&batch) else {
            return 0;
        };
        let Some(reply) = self.ask(messages).await else {
            return 0;
        };
        let mut found: BTreeMap<_, _> = summaries(&reply, &batch)
            .into_iter()
            .map(|summary| (summary.path.clone(), summary))
            .collect();
        let files: Vec<_> = batch
            .into_iter()
            .filter_map(|file| found.remove(&file.path).map(|summary| (file, summary)))
            .collect();
        let saved = async { self.store()?.save_files(&self.repo, &files).await };
        match saved.await {
            Ok(()) => files.len(),
            Err(reason) => {
                eprintln!("Mira summaries not saved for {}: {reason}", self.repo);
                0
            }
        }
    }

    /// Describe these folders again. One without a new text keeps its old one,
    /// as that is not worth another run.
    async fn describe(
        self: Arc<Self>,
        store: &Store,
        touched: &BTreeSet<String>,
        limit: usize,
    ) -> Result<usize> {
        if touched.is_empty() {
            return Ok(0);
        }
        let files = store.indexed(&self.repo).await?;
        let files = files.into_iter().map(|(path, k)| (path, k.summary));
        let groups = folders(&files.collect(), Some(touched));
        let saved = each(groups, limit, |group| {
            let run = self.clone();
            async move {
                let Some(reply) = run.ask(describe(&group)).await else {
                    return Ok(0);
                };
                let found = descriptions(&reply, &group);
                run.store()?.save_folders(&run.repo, &group, &found).await?;
                Ok(found.len())
            }
        });
        saved.await?.into_iter().sum()
    }
}
