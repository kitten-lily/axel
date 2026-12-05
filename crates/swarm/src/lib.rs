//! Local swarm admission and replay. Hosts commit intent before starting work.

mod engine;
mod journal;
mod types;

pub use journal::RunStore;
pub use types::*;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid swarm operation: {0}")]
    Invalid(String),
    #[error("swarm journal is corrupt: {0}")]
    Corrupt(String),
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub(crate) fn require(condition: bool, message: &str) -> Result<(), Error> {
    if condition {
        Ok(())
    } else {
        Err(Error::Invalid(message.into()))
    }
}

#[cfg(test)]
mod tests;
