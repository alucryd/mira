//! Serialize webhook decisions and worker completions. A cancellation is only
//! a request to stop. Capacity is returned when JoinSet confirms cleanup.
use crate::{
    Result, Shared, command, context,
    delivery::{Check, Delivery, Receipt, Review},
    github::{State, Target},
    indexing::Job as Indexing,
    installs::{self, Change},
    learn, links, local,
    model::{Report, Usage},
    notices,
    push::{self, Push, Update},
    resolve,
    settings::Settings,
    shutdown_signal, skips,
    store::Record,
    tools::{Source, Tools},
    vulnerabilities,
    walkthrough::{self, Mode},
    webhook::Trigger,
};
use mira_core::{
    review::{Plan, cap, release_notes, summarize, without_thoughts},
    scheduler::{Action, Event, PullRequest, RunId, Scheduler},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    io::Write,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::{Id, JoinSet},
};

pub(crate) enum Command {
    Delivery(Box<Trigger>, oneshot::Sender<&'static str>),
    Head(RunId, String),
    /// A manual review that already passed authorization.
    /// The flag limits it to files earlier reviews left out.
    Review(PullRequest, Option<u64>, bool, skips::From),
    Index(Box<Push>, skips::From),
    /// An admin asked to index this repository.
    Update(Box<Update>, Arc<Indexing>),
    Installed(Change),
}

#[derive(Clone, Default)]
struct Job {
    installation: Option<u64>,
    /// Manual reviews bypass the automatic review filters and the pause label.
    manual: bool,
    /// Review only the files earlier reviews left out.
    rest: bool,
    origin: skips::From,
}

struct Worker {
    pr: PullRequest,
    run: RunId,
    stop: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct Deliveries {
    ids: HashSet<String>,
    order: VecDeque<(Instant, String)>,
}

impl Deliveries {
    fn duplicate(&mut self, id: String) -> bool {
        if id.is_empty() {
            return false;
        }
        let now = Instant::now();
        while self
            .order
            .front()
            .is_some_and(|(when, _)| now.duration_since(*when) >= Duration::from_secs(3600))
        {
            self.ids.remove(&self.order.pop_front().unwrap().1);
        }
        if !self.ids.insert(id.clone()) {
            return true;
        }
        self.order.push_back((now, id));
        if self.order.len() > 10_000 {
            self.ids.remove(&self.order.pop_front().unwrap().1);
        }
        false
    }
}

struct Dispatcher {
    shared: Arc<Shared>,
    tx: mpsc::Sender<Command>,
    scheduler: Scheduler,
    limit: usize,
    seen: Deliveries,
    pending: HashMap<PullRequest, Job>,
    workers: HashMap<Id, Worker>,
    tasks: JoinSet<Result<Value>>,
    /// Dropped on shutdown to interrupt model calls made for comments.
    alive: watch::Sender<()>,
}

impl Dispatcher {
    /// Shares the review tasks' set so shutdown waits for its writes.
    fn background<F: Future<Output = ()> + Send + 'static>(
        &mut self,
        work: impl FnOnce(Arc<Shared>, watch::Receiver<()>) -> F,
    ) {
        let work = work(self.shared.clone(), self.alive.subscribe());
        self.tasks.spawn(async {
            work.await;
            Ok(Value::Null)
        });
    }

    fn delivery(&mut self, trigger: Trigger) -> &'static str {
        if self.seen.duplicate(trigger.delivery) {
            return "ignored";
        }
        if trigger.limit != self.limit {
            self.limit = trigger.limit;
            self.apply(Event::Resize { limit: self.limit }, Job::default());
        }
        let pr = trigger.pr;
        if let Some(order) = trigger.command {
            // Shares the review tasks' set so shutdown waits for its writes.
            let work = command::run(
                self.shared.clone(),
                self.tx.clone(),
                pr,
                trigger.installation,
                order,
                trigger.origin,
                self.alive.subscribe(),
            );
            self.tasks.spawn(async {
                work.await;
                Ok(Value::Null)
            });
            return "processing";
        }
        if trigger.merged {
            self.apply(Event::Merged { pr: pr.clone() }, Job::default());
            if let Some(merge) = trigger.lesson {
                let work = learn::run(
                    self.shared.clone(),
                    pr,
                    trigger.installation,
                    merge,
                    self.alive.subscribe(),
                );
                self.tasks.spawn(async {
                    work.await;
                    Ok(Value::Null)
                });
            }
            return "processing";
        }
        if let Some(sha) = trigger.push {
            self.apply(
                Event::Push {
                    pr: pr.clone(),
                    sha,
                },
                Job::default(),
            );
        }
        if let Some(reason) = trigger.skip {
            return if reason == skips::PAUSED {
                "paused"
            } else {
                "ignored"
            };
        }
        let job = Job {
            installation: trigger.installation,
            manual: false,
            rest: false,
            origin: trigger.origin,
        };
        self.apply(Event::Request { pr }, job);
        "processing"
    }

    fn apply(&mut self, event: Event, job: Job) {
        for action in self.scheduler.apply(event) {
            match action {
                Action::Start { pr, run } => {
                    let job = self.pending.remove(&pr).unwrap_or_else(|| job.clone());
                    let (stop, cancelled) = oneshot::channel();
                    let task = self.tasks.spawn(review(
                        self.shared.clone(),
                        self.tx.clone(),
                        pr.clone(),
                        run,
                        job,
                        cancelled,
                    ));
                    self.workers.insert(
                        task.id(),
                        Worker {
                            pr,
                            run,
                            stop: Some(stop),
                        },
                    );
                }
                Action::Queue { pr } => {
                    self.pending.insert(pr, job.clone());
                }
                Action::DropMerged { pr } => {
                    if let Some(waiting) = self.pending.remove(&pr) {
                        skips::record(&waiting.origin, skips::MERGED);
                    }
                }
                Action::Cancel { run } => {
                    if let Some(worker) = self.workers.values_mut().find(|worker| worker.run == run)
                        && let Some(stop) = worker.stop.take()
                    {
                        let _ = stop.send(());
                    }
                }
                Action::Duplicate { pr } => {
                    skips::record(&job.origin, skips::BUSY);
                    // Widen the waiting request until it covers both.
                    if let Some(waiting) = self.pending.get_mut(&pr) {
                        waiting.manual |= job.manual;
                        waiting.rest &= job.rest;
                    }
                }
            }
        }
    }

    fn finished(&mut self, id: Id, result: Result<Value>) {
        let Some(worker) = self.workers.remove(&id) else {
            return;
        };
        if worker.stop.is_some() {
            let result = result.unwrap_or_else(|reason| json!({"status":"failed","reason":reason}));
            if result["status"] == "failed" {
                let reason = result["reason"].as_str().unwrap_or_default();
                notices::failed(&self.shared, &worker.pr, reason);
            }
            let record = json!({"pr":worker.pr,"run":worker.run,"result":result});
            if writeln!(std::io::stdout().lock(), "{record}").is_err() {
                eprintln!("Could not write review result");
            }
        }
        self.apply(Event::Finished { run: worker.run }, Job::default());
    }
}

pub(crate) async fn serve(
    shared: Arc<Shared>,
    mut rx: mpsc::Receiver<Command>,
    stop: oneshot::Receiver<()>,
) {
    let limit = shared.settings("").await.limit;
    let mut dispatcher = Dispatcher {
        scheduler: Scheduler::new(limit),
        limit,
        tx: shared.tx.clone(),
        shared,
        seen: Deliveries::default(),
        pending: HashMap::new(),
        workers: HashMap::new(),
        tasks: JoinSet::new(),
        alive: watch::channel(()).0,
    };
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _=&mut stop=>break,
            Some(command)=rx.recv()=>match command{
                Command::Delivery(trigger,respond)=>{let _=respond.send(dispatcher.delivery(*trigger));}
                Command::Head(run,sha)=>dispatcher.apply(Event::Head{run,sha},Job::default()),
                Command::Review(pr,installation,rest,origin)=>dispatcher.apply(Event::Request{pr},Job{installation,manual:true,rest,origin}),
                Command::Index(push,origin)=>dispatcher.background(|shared,alive|push::run(shared,*push,origin,alive)),
                Command::Update(update,job)=>dispatcher.background(|shared,alive|push::index(shared,*update,job,alive)),
                Command::Installed(change)=>dispatcher.background(|shared,alive|installs::run(shared,change,alive)),
            },
            Some(joined)=dispatcher.tasks.join_next_with_id(),if !dispatcher.tasks.is_empty()=>match joined{
                Ok((id,result))=>dispatcher.finished(id,result),
                Err(e)=>dispatcher.finished(e.id(),Err("worker stopped unexpectedly")),
            },
        }
    }
    // Stop taking work, but let workers close any check already created.
    rx.close();
    dispatcher.workers.clear();
    drop(dispatcher.alive);
    while dispatcher.tasks.join_next().await.is_some() {}
}

/// One review from the command line. Interrupting it closes its check.
pub(crate) async fn once(shared: Arc<Shared>, pr: PullRequest) -> Result<Value> {
    let (stop, cancelled) = oneshot::channel();
    tokio::spawn(async {
        shutdown_signal().await;
        let _ = stop.send(());
    });
    let job = Job {
        manual: true,
        ..Job::default()
    };
    let tx = shared.tx.clone();
    review(shared, tx, pr, RunId::default(), job, cancelled).await
}

async fn eligible(
    shared: &Shared,
    settings: &Settings,
    pr: &PullRequest,
    state: &State,
    manual: bool,
) -> bool {
    if !shared.any_state() && (state.merged || state.state != "open") {
        return false;
    }
    let body = state.body.as_deref();
    manual
        || settings
            .policy
            .skip(
                &pr.repo,
                &state.base,
                body,
                &state.labels,
                &shared.names(body.unwrap_or_default()).await,
            )
            .is_none()
}

async fn review(
    shared: Arc<Shared>,
    tx: mpsc::Sender<Command>,
    pr: PullRequest,
    run: RunId,
    job: Job,
    mut cancelled: oneshot::Receiver<()>,
) -> Result<Value> {
    let github = &shared.github;
    let (token, state, settings) = tokio::select! {
        biased;
        _=&mut cancelled=>return Ok(json!({"status":"cancelled"})),
        result=async{
            let token=github.token(job.installation).await?;
            let state=github.state(&pr,&token).await?;
            tx.send(Command::Head(run,state.head.sha.clone())).await.map_err(|_|"scheduler stopped")?;
            Result::Ok((token,state,shared.settings(&pr.repo).await))
        }=>result?,
    };
    if !eligible(&shared, &settings, &pr, &state, job.manual).await {
        return Ok(json!({"status":"skipped"}));
    }
    let only = if job.rest {
        let store = shared.store.as_ref().ok_or("missing database")?;
        // Read after admission, since the previous run may have covered them.
        let remaining = store.progress(&pr).await?.unwrap_or_default().remaining;
        if remaining.is_empty() {
            return Ok(json!({"status":"skipped"}));
        }
        Some(remaining)
    } else {
        None
    };
    let target = Target {
        github,
        pr: &pr,
        token: &token,
        sha: &state.head.sha,
    };
    // A check may already exist on GitHub before we receive its ID. Never
    // interrupt its creation or completion, including during server shutdown.
    let started = if shared.publish {
        Some(target.start().await)
    } else {
        None
    };
    let processed = tokio::select! {
        biased;
        _=&mut cancelled=>Ok((json!({"status":"cancelled"}),Check::cancelled(),None)),
        result=analyze(&shared,&settings,&target,&state,job.manual,only)=>result,
    };
    let (mut output, check, record) = processed.unwrap_or_else(|reason| {
        (
            json!({"status":"failed","reason":reason}),
            Check::failed(),
            None,
        )
    });
    if shared.publish || settings.walkthrough {
        output["conclusion"] = json!(check.conclusion);
    }
    if let Some(start) = started {
        let completion = match start {
            Ok(id) => {
                target
                    .finish(id, check.conclusion, check.title, &check.summary)
                    .await
            }
            Err(reason) => Err(reason),
        };
        output["check_published"] = json!(completion.is_ok());
        if let Err(reason) = completion {
            output["check_error"] = json!(reason);
            eprintln!(
                "Mira check unavailable for {}#{}: {reason}",
                pr.repo, pr.number
            );
        }
    }
    // A push or shutdown must not lose the history of findings already posted.
    if let (Some(store), Some(record)) = (&shared.store, record) {
        let saved = store.record(&pr, &record).await;
        output["history_saved"] = json!(saved.is_ok());
        let (what, result) = match saved {
            Ok(()) => (
                "learned rules not updated",
                store.suggest_patterns(&pr).await,
            ),
            failure => ("review history not saved", failure),
        };
        if let Err(reason) = result {
            eprintln!("Mira {what} for {}#{}: {reason}", pr.repo, pr.number);
        }
        // As in Python, only the server announces reviews.
        if output["status"] != "stale" && shared.local.is_none() {
            notices::reviewed(&shared, &pr, &record);
        }
    }
    Ok(output)
}

async fn analyze(
    shared: &Shared,
    settings: &Settings,
    target: &Target<'_>,
    state: &State,
    manual: bool,
    only: Option<BTreeSet<String>>,
) -> Result<(Value, Check, Option<Record>)> {
    let started = Instant::now();
    let rest = only.is_some();
    let github = target.github;
    let pr = target.pr;
    let diff = github.diff(pr, target.token).await?;
    let mut cfg = settings.config.clone();
    // Like Python, review without the rules if they cannot be read.
    if let Some(store) = &shared.store {
        match store.guidance(pr).await {
            Ok((learned, custom)) => {
                cfg.learned_rules = learned;
                cfg.custom_rules = custom;
            }
            Err(reason) => {
                eprintln!(
                    "Mira rules not loaded for {}#{}: {reason}",
                    pr.repo, pr.number
                )
            }
        }
    }
    if let Some(store) = &shared.store {
        match store.conventions(pr).await {
            Ok(text) => cfg.conventions = text,
            Err(reason) => {
                eprintln!(
                    "Mira conventions not loaded for {}#{}: {reason}",
                    pr.repo, pr.number
                )
            }
        }
    }
    cfg.title = state.title.clone();
    let description = walkthrough::authored(state.body.as_deref().unwrap_or_default());
    cfg.description = description.clone();
    cfg.only_paths = only;
    cfg.bot_name = shared.bot.clone();
    let mut plan = Plan::prepare(&diff, cfg, |s| s.chars().count() / 4)?;
    let dependents = links::dependents(shared, pr, state.private()).await;
    context::add(shared, target, &mut plan, &dependents).await;
    vulnerabilities::check(shared, target, &mut plan).await;
    if plan.asks_about_dependencies()
        && let Some(store) = &shared.store
    {
        match store.packages(pr).await {
            Ok(names) => plan.set_packages(names),
            Err(reason) => {
                eprintln!(
                    "Mira packages not loaded for {}#{}: {reason}",
                    pr.repo, pr.number
                )
            }
        }
    }
    let usage = Usage::default();
    // A failure here leaves threads open and must not stop the review.
    let resolution = if settings.auto_resolve {
        Some(
            resolve::run(shared, settings, target, &usage)
                .await
                .unwrap_or_else(|reason| json!({"error":reason})),
        )
    } else {
        None
    };
    let tools = Tools::new(Source::Github(target), &settings.config, &plan);
    let report = settings
        .model
        .review(
            plan,
            tools.as_ref(),
            settings.walkthrough,
            settings.minimum.is_some(),
            usage,
        )
        .await?;
    let outcome = &report.outcome;
    let skipped = outcome.skip_reason.is_some();
    // The security pass can still report findings when every chunk failed.
    let all_failed = outcome.failed_chunks > 0
        && outcome.failed_chunks == outcome.total_chunks
        && outcome.comments.is_empty();
    let threads = if !skipped && !all_failed && (shared.publish || settings.walkthrough) {
        target.threads().await.ok()
    } else {
        Some(vec![])
    };
    let mut review = Review::prepare(&report, threads.as_deref(), settings.minimum);
    let mut errors = report.errors.clone();
    if shared.publish || shared.show_findings {
        let about = (state.title.as_str(), description.as_str());
        errors.extend(resummarize(settings, &report, &mut review, about).await);
    }
    let mut notes = String::new();
    // `review-rest` describes only the remaining files.
    if settings.pr_summary != Mode::Disable
        && shared.publish
        && !rest
        && let Some(summary) = &report.described.summary
    {
        let messages = release_notes(
            summary,
            &report.described.changes,
            &state.title,
            &description,
            settings.config.instructions(),
        );
        match settings
            .model
            .complete(messages, &report.usage, Some(0.0), false)
            .await
        {
            Ok(reply) => notes = cap(without_thoughts(&reply).unwrap_or_default()),
            Err(reason) => errors.push(json!({"stage":"pr_summary","reason":reason})),
        }
    }
    let latest = github.state(pr, target.token).await?;
    if latest.head.sha != target.sha || !eligible(shared, settings, pr, &latest, manual).await {
        return Ok((json!({"status":"stale"}), Check::cancelled(), None));
    }
    let receipt = if !shared.publish {
        Receipt::new(Delivery::Preview, 0, 0)
    } else if review.comments.is_empty() {
        Receipt::new(Delivery::Skipped, 0, 0)
    } else {
        review.post(target).await
    };
    let delivery = receipt.status;
    let interrupted = matches!(delivery, Delivery::Stale);
    let mut described = None;
    if shared.publish
        && !interrupted
        && let Some(text) = walkthrough::render(
            &report,
            &review,
            settings.minimum,
            &settings.config.review,
            &dependents,
            &shared.bot,
        )
    {
        let posted = target.upsert(walkthrough::MARKER, &text).await;
        if let Err(reason) = posted {
            eprintln!(
                "Mira walkthrough not posted for {}#{}: {reason}",
                pr.repo, pr.number
            );
        }
        described = Some(posted.is_ok());
    }
    if !interrupted && !notes.is_empty() {
        // Read it again, as the author can edit it during the review.
        let written = match github.state(pr, target.token).await {
            Ok(now) if now.head.sha == target.sha => {
                let body = now.body.unwrap_or_default();
                let text = walkthrough::describe(&body, &notes, settings.pr_summary);
                target.set_description(&text).await
            }
            Ok(_) => Ok(()), // The review of the new commit will do it.
            Err(reason) => Err(reason),
        };
        if let Err(reason) = written {
            eprintln!(
                "Mira summary not added to {}#{}: {reason}",
                pr.repo, pr.number
            );
        }
    }
    // A read-only trial must not change the progress Python relies on.
    let record = (shared.store.is_some()
        && shared.publish
        && (!interrupted || receipt.delivered > 0))
        .then(|| {
            let author = state.user.clone().unwrap_or_default();
            let complete = !rest
                && outcome.failed_chunks + outcome.failed_security == 0
                && matches!(delivery, Delivery::Delivered | Delivery::Skipped);
            Record {
                title: state.title.clone(),
                url: state.html_url.clone(),
                author: author.login,
                avatar: author.avatar_url,
                comments: review.kept.iter().map(|&c| c.clone()).collect(),
                key_issues: review.key_issues.len(),
                total_paths: outcome.total_paths.clone(),
                reviewed_paths: outcome.reviewed_paths.clone(),
                skipped_paths: outcome.skipped_paths.clone(),
                failed_paths: outcome.failed_paths.clone(),
                lines_changed: diff.lines().filter(|l| l.starts_with(['+', '-'])).count(),
                tokens: report.usage.tokens(),
                duration: started.elapsed(),
                outcome: receipt.outcome(&report, review.kept.len(), &settings.model),
                reviewed_sha: complete.then(|| target.sha.to_owned()),
            }
        });
    let check = Check::evaluate(&report, &review, delivery, settings.walkthrough);
    if interrupted {
        return Ok((json!({"status":"stale"}), check, record));
    }
    let mut result = result(&report, &review, errors);
    result["sha"] = json!(target.sha);
    result["delivery"] = json!(delivery);
    result["threads_available"] = json!(threads.is_some());
    result["thread_resolution"] = json!(resolution);
    result["walkthrough_published"] = json!(described);
    if shared.show_findings {
        result["comments"] = json!(outcome.comments);
        result["summary"] = json!(review.summary);
        result["walkthrough"] = json!(report.described.summary);
    }
    if shared.local.is_some() {
        local::detail(
            &mut result,
            settings,
            &report,
            &review,
            &dependents,
            &shared.bot,
        );
    }
    Ok((result, check, record))
}

/// Without this, the summary can mention findings that were dropped. Returns the
/// error for the diagnostics if the model fails.
pub(crate) async fn resummarize(
    settings: &Settings,
    report: &Report,
    review: &mut Review<'_>,
    (title, description): (&str, &str),
) -> Option<Value> {
    if !settings.config.review.include_summary
        || report.outcome.failed_chunks > 0
        || review.kept.is_empty()
    {
        return None;
    }
    let messages = summarize(
        &review.kept,
        title,
        description,
        settings.config.instructions(),
    );
    match settings
        .model
        .complete(messages, &report.usage, Some(0.0), false)
        .await
    {
        Ok(reply) => {
            let text = cap(without_thoughts(&reply).unwrap_or_default());
            if !text.is_empty() {
                review.summary = text;
            }
            None
        }
        Err(reason) => Some(json!({"stage":"summary","reason":reason})),
    }
}

/// What every review reports, wherever its diff came from.
pub(crate) fn result(report: &Report, review: &Review<'_>, errors: Vec<Value>) -> Value {
    let outcome = &report.outcome;
    let status = if outcome.failed_chunks + outcome.failed_security > 0 {
        "incomplete"
    } else if outcome.skip_reason.is_some() {
        "skipped"
    } else {
        "completed"
    };
    json!({
        "status":status,"reviewed_files":outcome.reviewed_paths.len(),
        "total_chunks":outcome.total_chunks,"failed_chunks":outcome.failed_chunks,"security_failed":outcome.failed_security > 0,
        "skipped_files":outcome.skipped_paths.len(),"token_usage":report.usage,"model_errors":errors,
        "findings":outcome.comments.len(),"has_blocker":outcome.has_blocker(),"confidence":review.verdict,
    })
}
