//! Why a submitted record is refused, in words the agent that wrote it can act on.

use crate::review::BlockerDecisions;

/// What answers a refused record, as the check that refuses it says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remedy {
    /// Rewriting the record alone can: only these count against the correction cap.
    Rewrite,
    /// It takes more than words, such as a review, a commit or waiting.
    Work,
    /// No required reviewer ran. The lead needs its review step.
    MissingReview,
    /// Every fail on record is answered and only whole-change coverage or a
    /// pass of the final head is missing: one more review settles it.
    FinalReview,
}

/// A refused record: what its agent is told, and what answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub why: String,
    pub remedy: Remedy,
    pub review_decisions: Option<Box<BlockerDecisions>>,
}

impl Refusal {
    pub fn new(why: impl Into<String>, remedy: Remedy) -> Self {
        let why = why.into();
        assert!(!why.is_empty(), "a refusal says why");
        Self {
            why,
            remedy,
            review_decisions: None,
        }
    }

    /// A refusal that no rewrite of the record answers.
    pub fn work(why: impl Into<String>) -> Self {
        Self::new(why, Remedy::Work)
    }
}

/// One missing or invalid field of a ship or review record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordError {
    /// The field's path in `structured`, such as `pr.title`.
    pub field: &'static str,
    /// What is wrong, naming the field.
    pub problem: String,
    /// What a valid value looks like.
    pub expected: String,
    pub remedy: Remedy,
}

impl RecordError {
    /// A field written wrong, so that rewriting it answers.
    pub(crate) fn new(
        field: &'static str,
        problem: impl Into<String>,
        expected: impl Into<String>,
    ) -> Self {
        let (problem, expected) = (problem.into(), expected.into());
        assert!(problem.contains(field), "{problem:?} names {field}");
        assert!(!expected.is_empty(), "{field} says what is valid");
        Self {
            field,
            problem,
            expected,
            remedy: Remedy::Rewrite,
        }
    }

    pub(crate) fn remedied_by(self, remedy: Remedy) -> Self {
        Self { remedy, ..self }
    }

    /// The refusal of a record, headed by the gate's words for its kind.
    pub(crate) fn under(&self, headline: &str) -> Refusal {
        Refusal::new(format!("{headline}: {self}"), self.remedy)
    }
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}. Expected: {}", self.problem, self.expected)
    }
}

impl std::error::Error for RecordError {}
