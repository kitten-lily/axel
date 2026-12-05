//! Declutter (RFD 0008): a thread's switch and each agent's level.
//!
//! An agent's level is layered: what the owner set for the agent everywhere
//! ([`Store::agent_declutter`]), unless this thread says otherwise
//! ([`Store::thread_agent_declutter`]), else [`Declutter::default`].
//!
//! All of it is local-only, never an envelope: it says how one person looks
//! at a thread on this machine, and changes nothing a thread holds.

use rusqlite::{OptionalExtension, params};

use crate::{Declutter, Error, Store};

impl Store {
    /// Whether `thread_id` is shown decluttered.  Off until switched on.
    pub fn thread_declutter(&self, thread_id: &str) -> Result<bool, Error> {
        let on: Option<bool> = self
            .conn
            .query_row("SELECT declutter FROM thread_views WHERE thread_id = ?1", params![thread_id], |r| r.get(0))
            .optional()?;
        Ok(on.unwrap_or(false))
    }

    /// Switch declutter on or off for `thread_id`.
    pub fn set_thread_declutter(&self, thread_id: &str, on: bool) -> Result<(), Error> {
        self.conn.execute(
            "INSERT INTO thread_views (thread_id, declutter) VALUES (?1, ?2)
             ON CONFLICT(thread_id) DO UPDATE SET declutter = ?2",
            params![thread_id, on],
        )?;
        Ok(())
    }

    /// What a decluttered thread shows of `agent`, when the owner set it.
    /// `None`, or text this build does not know, is [`Declutter::default`].
    pub fn agent_declutter(&self, agent: &str) -> Result<Option<Declutter>, Error> {
        let level: Option<String> = self
            .conn
            .query_row("SELECT level FROM agent_declutter WHERE agent_pubkey = ?1", params![agent], |r| r.get(0))
            .optional()?;
        Ok(level.and_then(|l| l.parse().ok()))
    }

    /// Set what a decluttered thread shows of `agent`; `None` goes back to
    /// the default.
    pub fn set_agent_declutter(&self, agent: &str, level: Option<Declutter>) -> Result<(), Error> {
        match level {
            Some(l) => self.conn.execute(
                "INSERT INTO agent_declutter (agent_pubkey, level) VALUES (?1, ?2)
                 ON CONFLICT(agent_pubkey) DO UPDATE SET level = ?2",
                params![agent, l.as_str()],
            )?,
            None => self.conn.execute("DELETE FROM agent_declutter WHERE agent_pubkey = ?1", params![agent])?,
        };
        Ok(())
    }

    /// What `thread_id` shows of `agent` instead of the agent's own level,
    /// when this thread says.
    pub fn thread_agent_declutter(&self, thread_id: &str, agent: &str) -> Result<Option<Declutter>, Error> {
        let level: Option<String> = self
            .conn
            .query_row(
                "SELECT level FROM thread_agent_declutter WHERE thread_id = ?1 AND agent_pubkey = ?2",
                params![thread_id, agent],
                |r| r.get(0),
            )
            .optional()?;
        Ok(level.and_then(|l| l.parse().ok()))
    }

    /// Set what `thread_id` shows of `agent`; `None` goes back to the
    /// agent's own level.
    pub fn set_thread_agent_declutter(&self, thread_id: &str, agent: &str, level: Option<Declutter>) -> Result<(), Error> {
        match level {
            Some(l) => self.conn.execute(
                "INSERT INTO thread_agent_declutter (thread_id, agent_pubkey, level) VALUES (?1, ?2, ?3)
                 ON CONFLICT(thread_id, agent_pubkey) DO UPDATE SET level = ?3",
                params![thread_id, agent, l.as_str()],
            )?,
            None => self
                .conn
                .execute("DELETE FROM thread_agent_declutter WHERE thread_id = ?1 AND agent_pubkey = ?2", params![thread_id, agent])?,
        };
        Ok(())
    }

    /// Every agent back to its own level on `thread_id`.
    pub fn clear_thread_declutter(&self, thread_id: &str) -> Result<(), Error> {
        self.conn.execute("DELETE FROM thread_agent_declutter WHERE thread_id = ?1", params![thread_id])?;
        Ok(())
    }

    /// The level `thread_id` shows `agent` at: the thread's, else the
    /// agent's own, else the default.
    pub fn effective_declutter(&self, thread_id: &str, agent: &str) -> Result<Declutter, Error> {
        if let Some(level) = self.thread_agent_declutter(thread_id, agent)? {
            return Ok(level);
        }
        Ok(self.agent_declutter(agent)?.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_is_cluttered_until_switched_and_switches_back() {
        let s = Store::open_memory().unwrap();
        assert!(!s.thread_declutter("T1").unwrap());
        s.set_thread_declutter("T1", true).unwrap();
        assert!(s.thread_declutter("T1").unwrap());
        assert!(!s.thread_declutter("T2").unwrap(), "the switch is per thread");
        s.set_thread_declutter("T1", false).unwrap();
        assert!(!s.thread_declutter("T1").unwrap());
    }

    #[test]
    fn an_agents_level_is_unset_until_the_owner_sets_it() {
        let s = Store::open_memory().unwrap();
        assert_eq!(s.agent_declutter("A").unwrap(), None);
        s.set_agent_declutter("A", Some(Declutter::Replies)).unwrap();
        assert_eq!(s.agent_declutter("A").unwrap(), Some(Declutter::Replies));
        s.set_agent_declutter("A", Some(Declutter::Everything)).unwrap();
        assert_eq!(s.agent_declutter("A").unwrap(), Some(Declutter::Everything));
        s.set_agent_declutter("A", None).unwrap();
        assert_eq!(s.agent_declutter("A").unwrap(), None);
    }

    #[test]
    fn a_thread_overrides_an_agents_level_until_it_lets_go() {
        let s = Store::open_memory().unwrap();
        assert_eq!(s.effective_declutter("T1", "A").unwrap(), Declutter::Outcomes, "the default");
        s.set_agent_declutter("A", Some(Declutter::Replies)).unwrap();
        assert_eq!(s.effective_declutter("T1", "A").unwrap(), Declutter::Replies, "the agent's own");
        s.set_thread_agent_declutter("T1", "A", Some(Declutter::Everything)).unwrap();
        assert_eq!(s.effective_declutter("T1", "A").unwrap(), Declutter::Everything, "this thread's");
        assert_eq!(s.effective_declutter("T2", "A").unwrap(), Declutter::Replies, "another thread keeps the agent's own");
        assert_eq!(s.agent_declutter("A").unwrap(), Some(Declutter::Replies), "the agent's own is untouched");
        s.set_thread_agent_declutter("T1", "A", None).unwrap();
        assert_eq!(s.effective_declutter("T1", "A").unwrap(), Declutter::Replies);
        // Clearing a thread lets every agent go, on that thread only.
        s.set_thread_agent_declutter("T1", "A", Some(Declutter::Everything)).unwrap();
        s.set_thread_agent_declutter("T1", "B", Some(Declutter::Everything)).unwrap();
        s.set_thread_agent_declutter("T2", "B", Some(Declutter::Everything)).unwrap();
        s.clear_thread_declutter("T1").unwrap();
        assert_eq!(s.thread_agent_declutter("T1", "A").unwrap(), None);
        assert_eq!(s.thread_agent_declutter("T1", "B").unwrap(), None);
        assert_eq!(s.thread_agent_declutter("T2", "B").unwrap(), Some(Declutter::Everything));
    }

    #[test]
    fn a_level_this_build_does_not_know_reads_as_unset() {
        let s = Store::open_memory().unwrap();
        s.conn.execute("INSERT INTO agent_declutter (agent_pubkey, level) VALUES ('A', 'whisper')", []).unwrap();
        assert_eq!(s.agent_declutter("A").unwrap(), None);
        assert_eq!(Declutter::default(), Declutter::Outcomes);
    }
}
