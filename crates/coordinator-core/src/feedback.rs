//! Pure feedback DTOs, limits, and text helpers shared between server and templates.

use std::{fmt, str::FromStr};

use time::OffsetDateTime;
use uuid::Uuid;

/// Characters a message may have.
pub const MAX_MESSAGE_CHARS: usize = 2000;
/// Characters kept of the optional contact.
pub const MAX_CONTACT_CHARS: usize = 200;
/// Characters kept of the user agent and the page path.
pub const MAX_META_CHARS: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unknown feedback status {0:?}")]
pub struct UnknownFeedbackStatus(pub String);

/// Where the operator is with a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FeedbackStatus {
    New,
    Seen,
    Done,
}

impl FeedbackStatus {
    pub const ALL: [FeedbackStatus; 3] = [Self::New, Self::Seen, Self::Done];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Seen => "seen",
            Self::Done => "done",
        }
    }
}

impl fmt::Display for FeedbackStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FeedbackStatus {
    type Err = UnknownFeedbackStatus;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "new" => Ok(Self::New),
            "seen" => Ok(Self::Seen),
            "done" => Ok(Self::Done),
            other => Err(UnknownFeedbackStatus(other.to_owned())),
        }
    }
}

#[derive(Clone, Debug)]
pub struct FeedbackRow {
    pub id: Uuid,
    pub created_at: OffsetDateTime,
    pub message: String,
    pub contact: Option<String>,
    pub page: Option<String>,
    pub rid: Option<String>,
    pub sid: Option<String>,
    pub pubkey: Option<String>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
    pub status: FeedbackStatus,
    pub operator_note: Option<String>,
    pub notified_at: Option<OffsetDateTime>,
}

/// The first `max` characters of a message on one line, with an ellipsis when cut.
pub fn excerpt(message: &str, max: usize) -> String {
    let flat: String = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}
