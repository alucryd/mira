//! Serialize webhook decisions and worker completions. A cancellation is only
//! a request to stop. Capacity is returned when JoinSet confirms cleanup.
use crate::{Result, Shared, webhook::Trigger};
use mira_core::{
    review::Plan,
    scheduler::{Action, Event, PullRequest, RunId, Scheduler},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Write,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::{AbortHandle, Id, JoinSet},
};

pub(crate) enum Command {
    Delivery(Trigger, oneshot::Sender<&'static str>),
    Head(RunId, String),
}

struct Worker {
    pr: PullRequest,
    run: RunId,
    stop: AbortHandle,
    cancelled: bool,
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
    seen: Deliveries,
    pending: HashMap<PullRequest, Option<u64>>,
    workers: HashMap<Id, Worker>,
    tasks: JoinSet<Result<Value>>,
}

impl Dispatcher {
    fn delivery(&mut self, trigger: Trigger) -> &'static str {
        if self.seen.duplicate(trigger.delivery) {
            return "ignored";
        }
        let pr = trigger.pr;
        if trigger.merged {
            self.apply(Event::Merged { pr }, None);
            return "processing";
        }
        if let Some(sha) = trigger.push {
            self.apply(
                Event::Push {
                    pr: pr.clone(),
                    sha,
                },
                None,
            );
        }
        if let Some(skip) = trigger.skip {
            return skip;
        }
        self.apply(Event::Request { pr }, trigger.installation);
        "processing"
    }

    fn apply(&mut self, event: Event, installation: Option<u64>) {
        for action in self.scheduler.apply(event) {
            match action {
                Action::Start { pr, run } => {
                    let installation = self.pending.remove(&pr).unwrap_or(installation);
                    let stop = self.tasks.spawn(review(
                        self.shared.clone(),
                        self.tx.clone(),
                        pr.clone(),
                        run,
                        installation,
                    ));
                    self.workers.insert(
                        stop.id(),
                        Worker {
                            pr,
                            run,
                            stop,
                            cancelled: false,
                        },
                    );
                }
                Action::Queue { pr } => {
                    self.pending.insert(pr, installation);
                }
                Action::DropMerged { pr } => {
                    self.pending.remove(&pr);
                }
                Action::Cancel { run } => {
                    if let Some(worker) = self.workers.values_mut().find(|worker| worker.run == run)
                    {
                        worker.cancelled = true;
                        worker.stop.abort();
                    }
                }
                Action::Duplicate { .. } => {}
            }
        }
    }

    fn finished(&mut self, id: Id, result: Result<Value>) {
        let Some(worker) = self.workers.remove(&id) else {
            return;
        };
        if !worker.cancelled {
            let result = result.unwrap_or_else(|reason| json!({"status":"failed","reason":reason}));
            let record = json!({"pr":worker.pr,"run":worker.run,"result":result});
            if writeln!(std::io::stdout().lock(), "{record}").is_err() {
                eprintln!("Could not write review result");
            }
        }
        self.apply(Event::Finished { run: worker.run }, None);
    }
}

pub(crate) async fn serve(
    shared: Arc<Shared>,
    tx: mpsc::Sender<Command>,
    mut rx: mpsc::Receiver<Command>,
    stop: oneshot::Receiver<()>,
) {
    let mut dispatcher = Dispatcher {
        scheduler: Scheduler::new(shared.limit),
        shared,
        tx,
        seen: Deliveries::default(),
        pending: HashMap::new(),
        workers: HashMap::new(),
        tasks: JoinSet::new(),
    };
    tokio::pin!(stop);
    loop {
        tokio::select! {
            _=&mut stop=>break,
            Some(command)=rx.recv()=>match command{
                Command::Delivery(trigger,respond)=>{let _=respond.send(dispatcher.delivery(trigger));}
                Command::Head(run,sha)=>dispatcher.apply(Event::Head{run,sha},None),
            },
            Some(joined)=dispatcher.tasks.join_next_with_id(),if !dispatcher.tasks.is_empty()=>match joined{
                Ok((id,result))=>dispatcher.finished(id,result),
                Err(e)=>dispatcher.finished(e.id(),Err("worker stopped unexpectedly")),
            },
        }
    }
    dispatcher.tasks.shutdown().await;
}

async fn review(
    shared: Arc<Shared>,
    tx: mpsc::Sender<Command>,
    pr: PullRequest,
    run: RunId,
    installation: Option<u64>,
) -> Result<Value> {
    let github = &shared.github;
    let token = github.token(installation).await?;
    let state = github.state(&pr, &token).await?;
    if state.merged
        || state.state != "open"
        || shared
            .policy
            .skip(&pr.repo, &state.base, state.body.as_deref(), &state.labels)
            .is_some()
    {
        return Ok(json!({"status":"skipped"}));
    }
    let sha = state.head.sha;
    tx.send(Command::Head(run, sha.clone()))
        .await
        .map_err(|_| "scheduler stopped")?;
    let diff = github.diff(&pr, &token).await?;
    let mut cfg = shared.config.clone();
    cfg.title = state.title;
    cfg.description = state.body.unwrap_or_default();
    let plan = Plan::prepare(&diff, cfg, |s| s.chars().count() / 4)?;
    let (review, usage, errors) = shared.model.review(plan).await?;
    // A missed webhook or delayed close must not publish a stale result.
    let latest = github.state(&pr, &token).await?;
    if latest.head.sha != sha
        || latest.merged
        || latest.state != "open"
        || shared
            .policy
            .skip(
                &pr.repo,
                &latest.base,
                latest.body.as_deref(),
                &latest.labels,
            )
            .is_some()
    {
        return Ok(json!({"status":"stale"}));
    }
    let status = if review.failed_chunks > 0 {
        "incomplete"
    } else if review.skip_reason.is_some() {
        "skipped"
    } else {
        "completed"
    };
    let mut result = json!({
        "status":status,"sha":sha,"reviewed_files":review.reviewed_paths.len(),
        "total_chunks":review.total_chunks,"failed_chunks":review.failed_chunks,
        "skipped_files":review.skipped_paths.len(),"token_usage":usage,"model_errors":errors,
        "findings":review.comments.len(),"has_blocker":review.has_blocker(),
    });
    if shared.show_findings {
        result["comments"] = json!(review.comments);
        result["summary"] = json!(review.summary);
    }
    Ok(result)
}
