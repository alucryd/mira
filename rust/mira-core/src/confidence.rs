//! Whole-PR confidence, after filtering findings. Delivery and coverage have
//! their own conclusions and cannot be upgraded by a passing score.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "u8")]
pub struct Score(u8);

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
        use Severity::{Blocker, Warning};
        let all = || self.comments.iter().chain(&self.open);
        if initial.0 <= 2 {
            return initial;
        }
        if all().any(|s| *s == Blocker) {
            return Score(2);
        }
        if self.failed_chunk
            || self.security_failed
            || all().filter(|s| **s == Warning).count() >= 3
        {
            return Score(3);
        }
        if !self.comments.is_empty() {
            return initial;
        }
        if self.open.contains(&Warning) {
            return Score(initial.0.min(4));
        }
        Score(if self.unverified { 4 } else { 5 })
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
