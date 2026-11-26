use std::fmt;

const MAX_TITLE_BYTES: usize = 256;
const MAX_BODY_BYTES: usize = 65_536;

/// Validated user-authored title and body for Forge collaboration records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollaborationContent {
    title: String,
    body: String,
}

/// Validated body of one issue discussion comment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IssueCommentBody(String);

/// Validated body of one change review.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChangeReviewBody(String);

impl IssueCommentBody {
    /// Validates and owns one issue comment body.
    ///
    /// # Errors
    ///
    /// Rejects an empty, oversized, or NUL-bearing body.
    pub fn new(body: String) -> Result<Self, IssueCommentBodyError> {
        validate_discussion_body(&body).map_err(IssueCommentBodyError::from)?;
        Ok(Self(body))
    }

    /// Returns the validated body.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl ChangeReviewBody {
    /// Validates and owns one change review body.
    ///
    /// # Errors
    ///
    /// Rejects an empty, oversized, or NUL-bearing body.
    pub fn new(body: String) -> Result<Self, ChangeReviewBodyError> {
        validate_discussion_body(&body).map_err(ChangeReviewBodyError::from)?;
        Ok(Self(body))
    }

    /// Returns the validated body.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Failure to validate one issue comment body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IssueCommentBodyError {
    /// The comment is empty.
    Empty,
    /// The comment exceeds Forge's fixed UTF-8 byte bound.
    TooLong,
    /// The comment contains NUL.
    ContainsNul,
}

impl fmt::Display for IssueCommentBodyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "issue comment body cannot be empty",
            Self::TooLong => "issue comment body exceeds 65536 bytes",
            Self::ContainsNul => "issue comment body cannot contain NUL",
        })
    }
}

impl std::error::Error for IssueCommentBodyError {}

/// Failure to validate one change review body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeReviewBodyError {
    /// The review body is empty.
    Empty,
    /// The review body exceeds Forge's fixed UTF-8 byte bound.
    TooLong,
    /// The review body contains NUL.
    ContainsNul,
}

impl fmt::Display for ChangeReviewBodyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "change review body cannot be empty",
            Self::TooLong => "change review body exceeds 65536 bytes",
            Self::ContainsNul => "change review body cannot contain NUL",
        })
    }
}

impl std::error::Error for ChangeReviewBodyError {}

#[derive(Clone, Copy)]
enum DiscussionBodyViolation {
    Empty,
    TooLong,
    ContainsNul,
}

fn validate_discussion_body(body: &str) -> Result<(), DiscussionBodyViolation> {
    if body.is_empty() {
        return Err(DiscussionBodyViolation::Empty);
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(DiscussionBodyViolation::TooLong);
    }
    if body.contains('\0') {
        return Err(DiscussionBodyViolation::ContainsNul);
    }
    Ok(())
}

impl From<DiscussionBodyViolation> for IssueCommentBodyError {
    fn from(value: DiscussionBodyViolation) -> Self {
        match value {
            DiscussionBodyViolation::Empty => Self::Empty,
            DiscussionBodyViolation::TooLong => Self::TooLong,
            DiscussionBodyViolation::ContainsNul => Self::ContainsNul,
        }
    }
}

impl From<DiscussionBodyViolation> for ChangeReviewBodyError {
    fn from(value: DiscussionBodyViolation) -> Self {
        match value {
            DiscussionBodyViolation::Empty => Self::Empty,
            DiscussionBodyViolation::TooLong => Self::TooLong,
            DiscussionBodyViolation::ContainsNul => Self::ContainsNul,
        }
    }
}

impl CollaborationContent {
    /// Validates and owns one issue title and body.
    ///
    /// # Errors
    ///
    /// Rejects an empty, multiline, control-bearing, or oversized title, or an
    /// oversized or NUL-bearing body.
    pub fn issue(title: String, body: String) -> Result<Self, CollaborationContentError> {
        Self::new(ContentKind::Issue, title, body)
    }

    /// Validates and owns one change title and body.
    ///
    /// # Errors
    ///
    /// Rejects an empty, multiline, control-bearing, or oversized title, or an
    /// oversized or NUL-bearing body.
    pub fn change(title: String, body: String) -> Result<Self, CollaborationContentError> {
        Self::new(ContentKind::Change, title, body)
    }

    fn new(
        kind: ContentKind,
        title: String,
        body: String,
    ) -> Result<Self, CollaborationContentError> {
        if title.is_empty() {
            return Err(CollaborationContentError::new(
                kind,
                ContentViolation::EmptyTitle,
            ));
        }
        if title.len() > MAX_TITLE_BYTES {
            return Err(CollaborationContentError::new(
                kind,
                ContentViolation::TitleTooLong,
            ));
        }
        if body.len() > MAX_BODY_BYTES {
            return Err(CollaborationContentError::new(
                kind,
                ContentViolation::BodyTooLong,
            ));
        }
        if title.contains('\0') || body.contains('\0') {
            return Err(CollaborationContentError::new(
                kind,
                ContentViolation::ContainsNul,
            ));
        }
        if title.chars().any(char::is_control) {
            return Err(CollaborationContentError::new(
                kind,
                ContentViolation::InvalidTitleCharacter,
            ));
        }
        Ok(Self { title, body })
    }

    /// Returns the title.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Returns the body.
    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }
}

/// Failure to validate collaboration content.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CollaborationContentError {
    kind: ContentKind,
    violation: ContentViolation,
}

impl CollaborationContentError {
    const fn new(kind: ContentKind, violation: ContentViolation) -> Self {
        Self { kind, violation }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ContentKind {
    Issue,
    Change,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ContentViolation {
    EmptyTitle,
    TitleTooLong,
    BodyTooLong,
    ContainsNul,
    InvalidTitleCharacter,
}

impl fmt::Display for CollaborationContentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match (self.kind, self.violation) {
            (ContentKind::Issue, ContentViolation::EmptyTitle) => "issue title cannot be empty",
            (ContentKind::Issue, ContentViolation::TitleTooLong) => "issue title exceeds 256 bytes",
            (ContentKind::Issue, ContentViolation::BodyTooLong) => "issue body exceeds 65536 bytes",
            (ContentKind::Issue, ContentViolation::ContainsNul) => {
                "issue title and body cannot contain NUL"
            }
            (ContentKind::Issue, ContentViolation::InvalidTitleCharacter) => {
                "issue title cannot contain control characters"
            }
            (ContentKind::Change, ContentViolation::EmptyTitle) => "change title cannot be empty",
            (ContentKind::Change, ContentViolation::TitleTooLong) => {
                "change title exceeds 256 bytes"
            }
            (ContentKind::Change, ContentViolation::BodyTooLong) => {
                "change body exceeds 65536 bytes"
            }
            (ContentKind::Change, ContentViolation::ContainsNul) => {
                "change content cannot contain NUL"
            }
            (ContentKind::Change, ContentViolation::InvalidTitleCharacter) => {
                "change title cannot contain line or terminal controls"
            }
        })
    }
}

impl std::error::Error for CollaborationContentError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_validation_while_preserving_issue_and_change_errors() -> Result<(), std::io::Error> {
        assert!(CollaborationContent::issue("Ship it".to_owned(), String::new()).is_ok());
        assert!(CollaborationContent::change("Ship it".to_owned(), String::new()).is_ok());
        let cases = [
            (
                String::new(),
                String::new(),
                "issue title cannot be empty",
                "change title cannot be empty",
            ),
            (
                "x".repeat(257),
                String::new(),
                "issue title exceeds 256 bytes",
                "change title exceeds 256 bytes",
            ),
            (
                "ok".to_owned(),
                "x".repeat(65_537),
                "issue body exceeds 65536 bytes",
                "change body exceeds 65536 bytes",
            ),
            (
                "invalid\0title".to_owned(),
                String::new(),
                "issue title and body cannot contain NUL",
                "change content cannot contain NUL",
            ),
            (
                "valid".to_owned(),
                "invalid\0body".to_owned(),
                "issue title and body cannot contain NUL",
                "change content cannot contain NUL",
            ),
            (
                "forged\n#999 row".to_owned(),
                String::new(),
                "issue title cannot contain control characters",
                "change title cannot contain line or terminal controls",
            ),
            (
                "forged\rrow".to_owned(),
                String::new(),
                "issue title cannot contain control characters",
                "change title cannot contain line or terminal controls",
            ),
            (
                "\u{1b}[2J".to_owned(),
                String::new(),
                "issue title cannot contain control characters",
                "change title cannot contain line or terminal controls",
            ),
        ];
        for (title, body, issue_error, change_error) in cases {
            assert_error(
                CollaborationContent::issue(title.clone(), body.clone()),
                issue_error,
            )?;
            assert_error(CollaborationContent::change(title, body), change_error)?;
        }

        Ok(())
    }

    #[test]
    fn issue_comment_body_is_nonempty_bounded_and_postgres_safe()
    -> Result<(), Box<dyn std::error::Error>> {
        let valid = IssueCommentBody::new("Looks good".to_owned())?;
        assert_eq!(valid.as_str(), "Looks good");
        assert_eq!(
            IssueCommentBody::new(String::new()),
            Err(IssueCommentBodyError::Empty)
        );
        assert_eq!(
            IssueCommentBody::new("x".repeat(MAX_BODY_BYTES + 1)),
            Err(IssueCommentBodyError::TooLong)
        );
        assert_eq!(
            IssueCommentBody::new("invalid\0comment".to_owned()),
            Err(IssueCommentBodyError::ContainsNul)
        );
        Ok(())
    }

    #[test]
    fn change_review_body_has_review_specific_validation_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let valid = ChangeReviewBody::new("Looks good".to_owned())?;
        assert_eq!(valid.as_str(), "Looks good");
        assert_eq!(
            ChangeReviewBody::new(String::new()),
            Err(ChangeReviewBodyError::Empty)
        );
        assert_eq!(
            ChangeReviewBody::new("x".repeat(MAX_BODY_BYTES + 1)),
            Err(ChangeReviewBodyError::TooLong)
        );
        assert_eq!(
            ChangeReviewBody::new("invalid\0review".to_owned()),
            Err(ChangeReviewBodyError::ContainsNul)
        );
        assert_eq!(
            ChangeReviewBodyError::Empty.to_string(),
            "change review body cannot be empty"
        );
        Ok(())
    }

    fn assert_error(
        result: Result<CollaborationContent, CollaborationContentError>,
        expected: &str,
    ) -> Result<(), std::io::Error> {
        let error = result
            .err()
            .ok_or_else(|| std::io::Error::other("invalid collaboration content must fail"))?;
        assert_eq!(error.to_string(), expected);
        Ok(())
    }
}
