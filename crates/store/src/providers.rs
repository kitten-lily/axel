//! Who serves each harness's model calls on this machine (ADR 0018).
//! Local-only: the choice goes with the provider key, which is this
//! machine's keychain's.  A harness never set runs on its own provider.

use rusqlite::{OptionalExtension, params};

use crate::{Error, Harness, Store};

/// Who serves and bills a harness's model calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Provider {
    /// The harness's own: its login, its endpoint.
    #[default]
    Native,
    /// Nous Portal, on the owner's Nous key, through the session's proxy.
    Nous,
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::Native, Provider::Nous];

    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Native => "native",
            Provider::Nous => "nous",
        }
    }

    pub fn parse(text: &str) -> Option<Provider> {
        Provider::ALL.into_iter().find(|p| p.as_str() == text.trim())
    }

    /// Whether `harness` can run on this provider: Nous serves Claude Code
    /// (Anthropic's API), Codex (Responses) and Antigravity (Gemini,
    /// translated); every harness runs on its own.
    pub fn serves(self, harness: &Harness) -> bool {
        match self {
            Provider::Native => true,
            Provider::Nous => matches!(harness, Harness::Claude | Harness::Codex | Harness::Antigravity),
        }
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Store {
    /// The provider `harness` runs on here.  A row naming a provider this
    /// build doesn't know is an error, never a silent fall back to the
    /// harness's own (which would bill another account).
    pub fn harness_provider(&self, harness: &Harness) -> Result<Provider, Error> {
        let stored: Option<String> = self
            .conn
            .query_row("SELECT provider FROM harness_providers WHERE harness = ?1", [harness.as_str()], |r| r.get(0))
            .optional()?;
        match stored {
            None => Ok(Provider::Native),
            Some(text) => Provider::parse(&text).ok_or_else(|| Error::Invalid(format!("provider: unknown provider {text:?} for {harness}"))),
        }
    }

    /// Run `harness` on `provider` from its next session.  Its own provider
    /// is the absence of a row.
    pub fn set_harness_provider(&self, harness: &Harness, provider: Provider) -> Result<(), Error> {
        if !provider.serves(harness) {
            return Err(Error::Invalid(format!("provider: {provider} does not serve {harness}")));
        }
        match provider {
            Provider::Native => {
                self.conn.execute("DELETE FROM harness_providers WHERE harness = ?1", [harness.as_str()])?;
            }
            Provider::Nous => {
                self.conn.execute(
                    "INSERT INTO harness_providers (harness, provider, updated_at_ms) VALUES (?1, ?2, ?3)
                     ON CONFLICT(harness) DO UPDATE SET provider = excluded.provider, updated_at_ms = excluded.updated_at_ms",
                    params![harness.as_str(), provider.as_str(), crate::now().saturating_mul(1000)],
                )?;
            }
        }
        debug_assert_eq!(self.harness_provider(harness).ok(), Some(provider));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_harness_runs_on_its_own_provider_until_set() {
        let store = Store::open_memory().unwrap();
        assert_eq!(store.harness_provider(&Harness::Antigravity).unwrap(), Provider::Native);
        store.set_harness_provider(&Harness::Antigravity, Provider::Nous).unwrap();
        store.set_harness_provider(&Harness::Antigravity, Provider::Nous).unwrap();
        assert_eq!(store.harness_provider(&Harness::Antigravity).unwrap(), Provider::Nous);
        assert_eq!(store.harness_provider(&Harness::Claude).unwrap(), Provider::Native, "each harness's choice is its own");
        store.set_harness_provider(&Harness::Antigravity, Provider::Native).unwrap();
        assert_eq!(store.harness_provider(&Harness::Antigravity).unwrap(), Provider::Native);
    }

    #[test]
    fn nous_serves_only_the_harnesses_it_can() {
        let store = Store::open_memory().unwrap();
        for harness in [Harness::Claude, Harness::Codex, Harness::Antigravity] {
            assert!(Provider::Nous.serves(&harness), "{harness}");
        }
        assert!(store.set_harness_provider(&Harness::Goose, Provider::Nous).is_err());
        assert!(store.set_harness_provider(&Harness::Custom("my-agent".into()), Provider::Nous).is_err());
        assert!(store.set_harness_provider(&Harness::Goose, Provider::Native).is_ok());
    }

    #[test]
    fn an_unknown_stored_provider_is_an_error_not_a_fall_back() {
        let store = Store::open_memory().unwrap();
        store.conn.execute("INSERT INTO harness_providers (harness, provider, updated_at_ms) VALUES ('claude', 'mystery', 0)", []).unwrap();
        assert!(store.harness_provider(&Harness::Claude).is_err());
        assert_eq!(Provider::parse(" nous "), Some(Provider::Nous));
        assert_eq!(Provider::parse("Nous"), None);
    }
}
