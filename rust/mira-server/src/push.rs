//! Updates a repository's index, after a push or when an admin asks for it.
use crate::{
    Result, Shared,
    fetch::{MIB, Snapshot},
    index::hash,
    indexing::Job,
    model::{Model, Usage},
    notices,
    settings::Settings,
    skips::{self, From},
    store::Store,
};
use mira_core::{
    index::{
        CONVENTIONS, Scope, Source, batches, conventions, describe, descriptions, folder, folders,
        summaries, summarize,
    },
    inventory::packages,
    review::is_manifest,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    sync::{Arc, atomic::Ordering::Relaxed},
};
use tokio::{sync::watch, task::JoinSet};

/// Pushes with more changes check every file, from one download.
const SMALL: usize = 50;
pub(crate) const READS: usize = 10;
/// For manifests and conventions. Lockfiles are often larger than source files.
const LARGEST: usize = 16 * MIB;
/// The repository has no commits yet.
const EMPTY: &str = "default branch not found";

pub(crate) struct Update {
    pub repo: String,
    /// None to look up the default branch.
    pub branch: Option<String>,
    pub installation: Option<u64>,
    pub changed: BTreeSet<String>,
    /// Check every file, not only the changed ones.
    pub all: bool,
    /// Summarize unchanged files again too.
    pub again: bool,
}

pub(crate) struct Push {
    update: Update,
    sender: String,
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
            update: Update {
                repo: format!("{owner}/{name}"),
                branch: Some(repo["default_branch"].as_str().unwrap_or("main").into()),
                installation: data["installation"]["id"].as_u64().filter(|id| *id != 0),
                changed,
                // The old commits are gone, and GitHub does not say what was in them.
                all: data["forced"] == true,
                again: false,
            },
            sender: data["sender"]["login"].as_str().unwrap_or_default().into(),
        })
    }
}

/// Run up to `limit` at once. Dropping this stops them.
pub(crate) async fn each<T, R: Send + 'static, F: Future<Output = R> + Send + 'static>(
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
    let Push { update, sender } = push;
    let work = async {
        let settings = shared.settings(&update.repo).await;
        let skip = if let Some(reason) = settings.policy.sender(&sender) {
            Some(reason)
        } else if !store.is_indexed(&update.repo).await? {
            Some(skips::INDEX_STATUS)
        } else if update.changed.is_empty() && !update.all {
            Some(skips::NO_CHANGES)
        } else {
            None
        };
        if let Some(reason) = skip {
            skips::record(&origin, reason);
            return Ok(());
        }
        turn(&shared, store, &settings, &update, None)
            .await
            .map(|_| ())
    };
    let result = tokio::select! {
        biased;
        // Mark the run as unfinished even if it still waited for its turn.
        _ = alive.changed() => store.begin_index(&update.repo).await.map(|_| ()),
        result = work => result,
    };
    if let Err(reason) = result {
        eprintln!("Mira index not updated for {}: {reason}", update.repo);
    }
}

/// Index a repository because an admin asked for it.
pub(crate) async fn index(
    shared: Arc<Shared>,
    update: Update,
    job: Arc<Job>,
    mut alive: watch::Receiver<()>,
) {
    let Some(store) = &shared.store else {
        return;
    };
    let repo = &update.repo;
    let work = async {
        let settings = shared.settings(repo).await;
        turn(&shared, store, &settings, &update, Some(job.clone())).await
    };
    let result = tokio::select! {
        biased;
        // The next push or request continues, as the repository's status stays.
        _ = alive.changed() => {
            if let Err(reason) = store.begin_index(repo).await {
                eprintln!("Mira index not updated for {repo}: {reason}");
            }
            return;
        }
        _ = job.stop.notified() => None,
        result = work => Some(result),
    };
    let complete = match result {
        Some(Ok((updated, 0))) => Some(updated),
        _ => None,
    };
    // The status to show if this was the first index, and how the job ended.
    let (status, end, reason) = match result {
        None => ("pending", "cancelled", String::new()),
        Some(Ok((_, 0))) => ("ready", "completed", String::new()),
        Some(Ok((updated, missing))) => {
            let status = if updated > 0 { "ready" } else { "failed" };
            let reason = format!("{missing} files could not be indexed. Update the index to retry");
            (status, "failed", reason)
        }
        Some(Err(EMPTY)) => ("empty", "completed", "Repository is empty".into()),
        Some(Err(reason)) => {
            eprintln!("Mira index not updated for {repo}: {reason}");
            ("failed", "failed", reason.into())
        }
    };
    if let Err(reason) = store.stop_index(repo, status, &reason).await {
        eprintln!("Mira index status not saved for {repo}: {reason}");
    }
    // Last, because this allows the next job.
    job.finish(end, reason);
    if let Some(files) = complete {
        notices::indexed(&shared, repo, files);
    }
}

/// Wait for a turn and update. Returns how many files were updated and how
/// many are missing.
async fn turn(
    shared: &Arc<Shared>,
    store: &Store,
    settings: &Settings,
    update: &Update,
    job: Option<Arc<Job>>,
) -> Result<(usize, usize)> {
    // shortcut: one repository at a time, so a long run delays the others.
    // Lock per repository when that hurts.
    let turn = shared.indexing.acquire().await;
    let _turn = turn.map_err(|_| "indexing stopped")?;
    let run = Arc::new(Run {
        shared: shared.clone(),
        model: settings.model.indexing(),
        usage: Usage::default(),
        repo: update.repo.clone(),
        job,
    });
    let scope = Scope::new(&settings.config.filter.exclude_patterns)?;
    let size = match settings.index.max_file_size {
        0 => 64 * MIB,
        size => size,
    };
    run.update(store, update, &scope, size, settings.index.llm_concurrency)
        .await
}

struct Run {
    shared: Arc<Shared>,
    model: Model,
    usage: Usage,
    repo: String,
    /// Follows the progress if an admin started this.
    job: Option<Arc<Job>>,
}

impl Run {
    fn store(&self) -> Result<&Store> {
        self.shared.store.as_ref().ok_or("missing database")
    }

    async fn update(
        self: Arc<Self>,
        store: &Store,
        update: &Update,
        scope: &Scope,
        size: usize,
        limit: usize,
    ) -> Result<(usize, usize)> {
        let repo = &self.repo;
        let github = &self.shared.github;
        // First, so that the next push repairs whatever fails below.
        let repair = store.begin_index(repo).await?;
        let token = github.token(update.installation).await?;
        let branch = match &update.branch {
            Some(branch) => branch.clone(),
            None => github.default_branch(repo, &token).await?,
        };
        let at = github.snapshot(repo, &branch, &token).await?;
        let at = Arc::new(at.ok_or(EMPTY)?);
        let known = store.indexed(repo).await?;
        let all = repair || update.all || update.changed.len() > SMALL;
        let mut wanted = if all {
            github.files(repo, &at, &token).await?
        } else {
            update.changed.clone()
        };
        let rules = |path: &str| CONVENTIONS.contains(&path);
        // They are stored as one text, so one change needs all of them.
        let ruled = all || wanted.iter().any(|path| rules(path));
        let mut others: BTreeSet<String> = wanted
            .iter()
            .filter(|path| is_manifest(path) || rules(path))
            .cloned()
            .collect();
        if ruled && !all {
            others.extend(CONVENTIONS.map(String::from));
        }
        wanted.retain(|path| scope.contains(path));
        let candidates = if all {
            known.keys().collect()
        } else {
            update.changed.iter().collect::<Vec<_>>()
        };
        let mut gone: BTreeSet<String> = candidates
            .into_iter()
            .filter(|path| !wanted.contains(*path))
            .cloned()
            .collect();

        let mut limits: BTreeMap<_, _> = wanted.into_iter().map(|path| (path, size)).collect();
        limits.extend(others.iter().map(|path| (path.clone(), size.max(LARGEST))));
        let (contents, unread) = self.read(&at, limits, all, &token).await?;
        // Without one of them, the stored text is the better one.
        if ruled && !CONVENTIONS.iter().any(|path| unread.contains(*path)) {
            let rules = CONVENTIONS.iter().filter_map(|path| {
                let content = contents.get(*path)?.clone()?;
                Some((path.to_string(), content))
            });
            let rules = conventions(&rules.collect());
            store.save_conventions(repo, &rules).await?;
        }
        let manifests: Vec<_> = contents
            .iter()
            .filter(|(path, _)| is_manifest(path))
            .map(|(path, content)| (path.clone(), content.clone().unwrap_or_default()))
            .collect();
        // Large lockfiles take a while.
        let manifests = tokio::task::spawn_blocking(|| {
            let parsed = manifests.into_iter().map(|(path, content)| {
                let packages = packages(&path, &content);
                (path, packages)
            });
            parsed.collect::<Vec<_>>()
        });
        let manifests = manifests
            .await
            .map_err(|_| "could not read the manifests")?;
        let listed: Vec<_> = others.into_iter().collect();
        store
            .save_packages(repo, &manifests, all.then_some(&listed))
            .await?;
        if all || !manifests.is_empty() {
            // Fails if scans are turned off.
            let _ = self.shared.scans.send(repo.clone());
        }

        let mut files = vec![];
        let same = |path: &str, content: &str| {
            !update.again && known.get(path).is_some_and(|k| k.hash == hash(content))
        };
        for (path, content) in contents {
            if !scope.contains(&path) {
                continue;
            }
            match content.filter(|content| content.len() <= size) {
                // Absent now, or no longer something to index.
                None => {
                    gone.insert(path);
                }
                Some(content) if same(&path, &content) => {}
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
        self.progress(small.len());
        let saved = each(batches(files), limit, |batch| self.clone().summarize(batch)).await?;
        let updated = small.len() + saved.into_iter().sum::<usize>();
        let missing = total - updated + unread.len();

        if repair {
            // The last run may have stopped before its folders.
            touched.extend(known.keys().map(|path| folder(path).to_owned()));
        }
        let described = self.clone().describe(store, &touched, limit).await?;
        if missing == 0 {
            let changed = updated > 0 || !manifests.is_empty() || repair || self.job.is_some();
            store.finish_index(repo, changed).await?;
        }
        let record = json!({"repo":repo,"index":{
            "sha":at.commit,"updated":updated,"removed":gone.len(),"missing":missing,
            "folders":described,"token_usage":self.usage,
        }});
        if writeln!(std::io::stdout().lock(), "{record}").is_err() {
            eprintln!("Could not write indexing result");
        }
        Ok((updated, missing))
    }

    fn progress(&self, files: usize) {
        if let Some(job) = &self.job {
            job.done.fetch_add(files, Relaxed);
        }
    }

    /// Contents by path, and the files that could not be read. `wanted` has the
    /// size limit of each. None if the file is absent, too large or not text.
    async fn read(
        self: &Arc<Self>,
        at: &Arc<Snapshot>,
        wanted: BTreeMap<String, usize>,
        all: bool,
        token: &str,
    ) -> Result<(BTreeMap<String, Option<String>>, BTreeSet<String>)> {
        let mut contents = BTreeMap::new();
        if all && !wanted.is_empty() {
            let github = &self.shared.github;
            let archive = github.archive(&self.repo, at, wanted.clone(), token);
            match archive.await {
                Ok(found) => contents = found,
                Err(reason) => {
                    eprintln!("Mira reads the files of {} one by one: {reason}", self.repo)
                }
            }
        }
        let rest: Vec<_> = wanted
            .into_iter()
            .filter(|(path, _)| !contents.contains_key(path))
            .collect();
        let token: Arc<str> = token.into();
        let read = each(rest, READS, |(path, size)| {
            let (run, at, token) = (self.clone(), at.clone(), token.clone());
            async move {
                let github = &run.shared.github;
                let content = github.file(&run.repo, &at.commit, &path, size, &token);
                (content.await, path)
            }
        });
        let mut unread = BTreeSet::new();
        for (content, path) in read.await? {
            match content {
                Ok(content) => {
                    contents.insert(path, content);
                }
                Err(_) => {
                    unread.insert(path);
                }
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
            Ok(()) => {
                self.progress(files.len());
                files.len()
            }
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
        let files = files.collect();
        let all = folders(&files, None);
        let all: Vec<_> = all.iter().flatten().map(|f| f.path.clone()).collect();
        store.keep_folders(&self.repo, &all).await?;
        let groups = folders(&files, Some(touched));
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
