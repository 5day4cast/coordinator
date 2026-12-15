//! EscrowConfirmed state - escrow transactions confirmed, ready to create oracle event.

use super::HasCompetitionData;
use crate::competitions::Competition;
use time::OffsetDateTime;
use uuid::Uuid;

/// State where escrow transactions are confirmed and we can create the oracle event.
///
/// This is a "pass-through" state - the coordinator should immediately
/// proceed to create the oracle event.
#[derive(Debug, Clone)]
pub struct EscrowConfirmed {
    pub competition_id: Uuid,
    pub confirmed_at: OffsetDateTime,
    pub(crate) competition: Competition,
}

impl EscrowConfirmed {
    /// Reconstruct from an existing Competition loaded from DB.
    pub fn from_competition(competition: Competition) -> Self {
        Self {
            competition_id: competition.id,
            confirmed_at: competition
                .escrow_funds_confirmed_at
                .unwrap_or_else(OffsetDateTime::now_utc),
            competition,
        }
    }
}

impl HasCompetitionData for EscrowConfirmed {
    fn competition(&self) -> &Competition {
        &self.competition
    }

    fn competition_mut(&mut self) -> &mut Competition {
        &mut self.competition
    }

    fn into_competition(self) -> Competition {
        self.competition
    }
}
