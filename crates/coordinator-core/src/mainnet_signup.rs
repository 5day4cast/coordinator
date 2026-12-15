//! Pure mainnet launch signup DTO and constants shared between server and templates.

pub const MAX_EMAIL_BYTES: usize = 254;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignupRow {
    pub email: String,
    pub created_at: String,
}
