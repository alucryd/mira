//! Single-owner scheduler. A driver serializes events, executes actions, and
//! reports Finished only after the old worker has drained all child tasks.

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Github,
    Gitlab,
    Forgejo,
    Bitbucket,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PullRequest {
    pub platform: Platform,
    pub repo: String,
    pub number: NonZeroU64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Deserialize, Serialize)]
pub struct RunId(u64);

#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum Event {
    /// A manual or automatic review that already passed authorization and filters.
    Request {
        pr: PullRequest,
    },
    /// Report the SHA fetched by the worker, not a queued webhook snapshot.
    Head {
        run: RunId,
        sha: String,
    },
    /// Invalidate the current review. Submit a separate Request if eligible.
    Push {
        pr: PullRequest,
        sha: String,
    },
    Merged {
        pr: PullRequest,
    },
    Finished {
        run: RunId,
    },
    Resize {
        limit: usize,
    },
}

#[derive(Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Start { pr: PullRequest, run: RunId },
    Queue { pr: PullRequest },
    Duplicate { pr: PullRequest },
    Cancel { run: RunId },
    DropMerged { pr: PullRequest },
}

struct Active {
    run: RunId,
    head: Option<String>,
    cancelling: bool,
}

#[derive(Default)]
pub struct Scheduler {
    limit: usize,
    serial: u64,
    active: HashMap<PullRequest, Active>,
    waiting: VecDeque<PullRequest>,
}

impl Scheduler {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    pub fn apply(&mut self, event: Event) -> Vec<Action> {
        let mut actions = Vec::new();
        match event {
            Event::Request { pr } => {
                if self.waiting.contains(&pr) || self.active.get(&pr).is_some_and(|a| !a.cancelling)
                {
                    actions.push(Action::Duplicate { pr });
                } else if self.full() || self.active.contains_key(&pr) {
                    self.waiting.push_back(pr.clone());
                    actions.push(Action::Queue { pr });
                } else {
                    actions.push(self.start(pr));
                }
            }
            Event::Head { run, sha } => {
                if let Some(active) = self.active.values_mut().find(|a| a.run == run) {
                    active.head = Some(sha);
                }
            }
            Event::Push { pr, sha } => {
                if let Some(active) = self.active.get_mut(&pr)
                    && !sha.is_empty()
                    && active.head.as_ref() != Some(&sha)
                    && !active.cancelling
                {
                    active.cancelling = true;
                    actions.push(Action::Cancel { run: active.run });
                }
            }
            Event::Merged { pr } => {
                if let Some(i) = self.waiting.iter().position(|p| p == &pr) {
                    self.waiting.remove(i);
                    actions.push(Action::DropMerged { pr });
                }
            }
            Event::Finished { run } => {
                // A late completion must never release the successor's slot.
                self.active.retain(|_, a| a.run != run);
                self.admit(&mut actions);
            }
            Event::Resize { limit } => {
                self.limit = limit;
                self.admit(&mut actions);
            }
        }
        actions
    }

    fn full(&self) -> bool {
        self.limit != 0 && self.active.len() >= self.limit
    }

    fn start(&mut self, pr: PullRequest) -> Action {
        self.serial += 1;
        let run = RunId(self.serial);
        self.active.insert(
            pr.clone(),
            Active {
                run,
                head: None,
                cancelling: false,
            },
        );
        Action::Start { pr, run }
    }

    fn admit(&mut self, actions: &mut Vec<Action>) {
        while !self.full() {
            // A replacement blocked on cleanup must not stall unrelated PRs.
            let Some(i) = self
                .waiting
                .iter()
                .position(|pr| !self.active.contains_key(pr))
            else {
                break;
            };
            let pr = self.waiting.remove(i).expect("position just found");
            actions.push(self.start(pr));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Event::*;
    use super::*;

    fn pr(number: u64) -> PullRequest {
        PullRequest {
            platform: Platform::Github,
            repo: "org/api".into(),
            number: number.try_into().unwrap(),
        }
    }

    #[test]
    fn replacement_waits_for_cleanup_even_at_unlimited_capacity() {
        let mut q = Scheduler::new(0);
        q.apply(Request { pr: pr(1) });
        q.apply(Head {
            run: RunId(1),
            sha: "a".into(),
        });
        assert!(
            q.apply(Push {
                pr: pr(1),
                sha: "a".into()
            })
            .is_empty()
        );
        assert_eq!(
            q.apply(Push {
                pr: pr(1),
                sha: "b".into()
            }),
            [Action::Cancel { run: RunId(1) }]
        );
        assert_eq!(
            q.apply(Request { pr: pr(1) }),
            [Action::Queue { pr: pr(1) }]
        );
        assert_eq!(
            q.apply(Request { pr: pr(2) }),
            [Action::Start {
                pr: pr(2),
                run: RunId(2)
            }]
        );
        assert_eq!(
            q.apply(Finished { run: RunId(1) }),
            [Action::Start {
                pr: pr(1),
                run: RunId(3)
            }]
        );
        q.apply(Finished { run: RunId(1) });
        assert_eq!(
            q.apply(Request { pr: pr(1) }),
            [Action::Duplicate { pr: pr(1) }]
        );
    }

    #[test]
    fn lowering_capacity_drains_without_preemption_and_preserves_order() {
        let mut q = Scheduler::new(2);
        for n in 1..=4 {
            q.apply(Request { pr: pr(n) });
        }
        assert!(q.apply(Resize { limit: 1 }).is_empty());
        assert!(q.apply(Finished { run: RunId(1) }).is_empty());
        assert_eq!(
            q.apply(Finished { run: RunId(2) }),
            [Action::Start {
                pr: pr(3),
                run: RunId(3)
            }]
        );
        assert_eq!(
            q.apply(Resize { limit: 0 }),
            [Action::Start {
                pr: pr(4),
                run: RunId(4)
            }]
        );
    }

    #[test]
    fn merge_only_drops_the_matching_waiter() {
        let mut q = Scheduler::new(1);
        let other = PullRequest {
            platform: Platform::Gitlab,
            ..pr(1)
        };
        q.apply(Request { pr: pr(1) });
        q.apply(Request { pr: other.clone() });
        assert!(q.apply(Merged { pr: pr(1) }).is_empty());
        assert_eq!(
            q.apply(Merged { pr: other.clone() }),
            [Action::DropMerged { pr: other }]
        );
        assert!(q.apply(Finished { run: RunId(1) }).is_empty());
    }
}
