//! Why a submitted record is refused, in words the agent that wrote it can act on.

/// One missing or invalid field of a ship or review record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordError {
    /// The field's path in `structured`, such as `pr.title`.
    pub field: &'static str,
    /// What is wrong, naming the field.
    pub problem: String,
    /// What a valid value looks like.
    pub expected: String,
}

impl RecordError {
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
        }
    }
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}. Expected: {}", self.problem, self.expected)
    }
}

impl std::error::Error for RecordError {}
