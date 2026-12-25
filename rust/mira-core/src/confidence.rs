//! Whole-PR confidence, after filtering findings. Delivery and coverage have
//! their own conclusions and cannot be upgraded by a passing score.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "u8")]
pub struct Score(u8);

impl Score {
    pub fn get(self) -> u8 {
        self.0
    }
}

impl std::fmt::Display for Score {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl TryFrom<u8> for Score {
    type Error = &'static str;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        (1..=5)
            .contains(&value)
            .then_some(Self(value))
            .ok_or("expected 1–5")
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, Ord, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Nitpick,
    Suggestion,
    Warning,
    Blocker,
}

/// `open` contains only unresolved, non-outdated threads with known severity.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Findings {
    pub initial: Option<Score>,
    pub comments: Vec<Severity>,
    pub open: Vec<Severity>,
    pub unverified: bool,
    pub failed_chunk: bool,
    pub security_failed: bool,
    pub skipped: bool,
}

/// What settled the final score.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Basis {
    /// The model's score stands.
    Model,
    /// `open` counts those from earlier reviews.
    Blockers {
        total: usize,
        open: usize,
    },
    Incomplete,
    Warnings {
        total: usize,
        open: usize,
    },
    /// Nothing new, but these earlier warnings remain.
    StillOpen(usize),
    Unverified,
    Clean,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Verdict {
    pub score: Option<Score>,
    pub gate_failed: bool,
}

impl Findings {
    pub fn evaluate(&self, minimum: Option<Score>) -> Verdict {
        let score = self.initial.map(|initial| self.adjust(initial));
        let gate_failed =
            !self.skipped && minimum.is_some_and(|min| score.is_none_or(|actual| actual.0 < min.0));
        Verdict { score, gate_failed }
    }

    fn adjust(&self, initial: Score) -> Score {
        match self.basis() {
            Basis::Model => initial,
            Basis::Blockers { .. } => Score(2),
            Basis::Incomplete | Basis::Warnings { .. } => Score(3),
            Basis::StillOpen(_) => Score(initial.0.min(4)),
            Basis::Unverified => Score(4),
            Basis::Clean => Score(5),
        }
    }

    pub fn basis(&self) -> Basis {
        let count = |list: &[Severity], severity| list.iter().filter(|s| **s == severity).count();
        let open = |severity| count(&self.open, severity);
        let total = |severity| count(&self.comments, severity) + open(severity);
        let (blockers, warnings) = (total(Severity::Blocker), total(Severity::Warning));
        let initial = self.initial.map_or(0, |score| score.0);
        if initial <= 2 {
            Basis::Model
        } else if blockers > 0 {
            Basis::Blockers {
                total: blockers,
                open: open(Severity::Blocker),
            }
        } else if self.failed_chunk || self.security_failed {
            Basis::Incomplete
        } else if warnings >= 3 && initial > 3 {
            Basis::Warnings {
                total: warnings,
                open: open(Severity::Warning),
            }
        } else if !self.comments.is_empty() {
            Basis::Model
        } else if open(Severity::Warning) > 0 {
            Basis::StillOpen(open(Severity::Warning))
        } else if self.unverified {
            Basis::Unverified
        } else {
            Basis::Clean
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_score_fails_only_a_required_review() {
        let mut findings = Findings::default();
        assert!(!findings.evaluate(None).gate_failed);
        assert!(findings.evaluate(Some(Score(4))).gate_failed);
        findings.skipped = true;
        assert!(!findings.evaluate(Some(Score(4))).gate_failed);
    }

    #[test]
    fn earlier_blocker_outweighs_incomplete_coverage() {
        let findings = Findings {
            initial: Some(Score(5)),
            open: vec![Severity::Blocker],
            failed_chunk: true,
            ..Default::default()
        };
        let verdict = findings.evaluate(Some(Score(3)));
        assert_eq!(verdict.score, Some(Score(2)));
        assert!(verdict.gate_failed);
    }

    #[test]
    fn equality_passes_but_an_unconfirmed_finding_prevents_five() {
        let findings = Findings {
            initial: Some(Score(3)),
            unverified: true,
            ..Default::default()
        };
        assert_eq!(
            findings.evaluate(Some(Score(4))),
            Verdict {
                score: Some(Score(4)),
                gate_failed: false
            }
        );
    }
}
