/// Durable lifecycle state of one repository issue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IssueState {
    /// The requested outcome remains active.
    Open,
    /// The requested outcome is complete or no longer active.
    Closed,
}

impl IssueState {
    /// Returns the durable protocol spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

impl TryFrom<&str> for IssueState {
    type Error = IssueStateError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "open" => Ok(Self::Open),
            "closed" => Ok(Self::Closed),
            _ => Err(IssueStateError),
        }
    }
}

/// Failure to decode one durable issue state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IssueStateError;

impl std::fmt::Display for IssueStateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid issue state")
    }
}

impl std::error::Error for IssueStateError {}

#[cfg(test)]
mod tests {
    use super::IssueState;

    #[test]
    fn persisted_issue_states_round_trip() {
        for state in [IssueState::Open, IssueState::Closed] {
            assert_eq!(IssueState::try_from(state.as_str()), Ok(state));
        }
        assert!(IssueState::try_from("unknown").is_err());
    }
}
