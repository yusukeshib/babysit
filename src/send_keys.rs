//! Idempotency keys for `send --key`: the worker remembers, per session, the
//! outcome of each keyed send, so a client that lost the answer can repeat
//! the send without the input being written twice.
//!
//! A key is claimed by the first request that uses it. The claimant records
//! the outcome once any byte may have been written; a failure before that
//! releases the key, so it can be used again. Requests that find the key
//! claimed wait for the claimant, then take its recorded outcome (or claim the
//! key themselves when it was released). Recorded outcomes are kept in memory
//! only, at most [`MAX_KEYS`] of them; the oldest is forgotten first.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use tokio::sync::watch;

/// How many recorded keys a session keeps.
pub const MAX_KEYS: usize = 1024;

/// The longest key, in bytes.
pub const MAX_KEY_BYTES: usize = 256;

/// Check a key: non-empty and at most [`MAX_KEY_BYTES`] bytes.
pub fn validate(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("the key must not be empty".into());
    }
    if key.len() > MAX_KEY_BYTES {
        return Err(format!(
            "the key is {} bytes long; at most {MAX_KEY_BYTES} are allowed",
            key.len()
        ));
    }
    Ok(())
}

/// The recorded outcome of a keyed send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every byte was written.
    Sent { sent: usize, offset: u64 },
    /// The send failed after some bytes may have been written.
    Failed(String),
}

enum Entry {
    /// A request is sending with this key. Waiters see the channel close when
    /// it records the outcome or releases the key.
    InFlight(watch::Receiver<()>),
    Recorded(Outcome),
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    /// Recorded keys, oldest first.
    order: VecDeque<String>,
}

/// One session's keys.
#[derive(Default)]
pub struct SendKeys {
    state: Mutex<State>,
}

/// The result of [`SendKeys::claim`].
pub enum Claim<'a> {
    /// The key is new (or was released): send, then record or release.
    Owner(OwnerClaim<'a>),
    /// The key's outcome is already recorded.
    Recorded(Outcome),
    /// Another request is sending with this key: wait for `changed()` to
    /// fail (the claimant finished), then claim again.
    InFlight(watch::Receiver<()>),
}

/// The right to send with a key. Dropping it without [`OwnerClaim::record`]
/// releases the key.
pub struct OwnerClaim<'a> {
    keys: &'a SendKeys,
    key: String,
    // Dropped when the claim ends, which wakes the waiters.
    _done: watch::Sender<()>,
}

impl SendKeys {
    pub fn claim(&self, key: &str) -> Claim<'_> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.entries.get(key) {
            Some(Entry::Recorded(outcome)) => Claim::Recorded(outcome.clone()),
            Some(Entry::InFlight(done)) => Claim::InFlight(done.clone()),
            None => {
                let (done, waiting) = watch::channel(());
                state
                    .entries
                    .insert(key.to_owned(), Entry::InFlight(waiting));
                Claim::Owner(OwnerClaim {
                    keys: self,
                    key: key.to_owned(),
                    _done: done,
                })
            }
        }
    }
}

impl OwnerClaim<'_> {
    /// Keep `outcome` as the answer for every later request with this key.
    pub fn record(self, outcome: Outcome) {
        let mut state = self.keys.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .entries
            .insert(self.key.clone(), Entry::Recorded(outcome));
        state.order.push_back(self.key.clone());
        while state.order.len() > MAX_KEYS {
            if let Some(oldest) = state.order.pop_front() {
                state.entries.remove(&oldest);
            }
        }
        // `Drop` sees the entry recorded and leaves it.
    }
}

impl Drop for OwnerClaim<'_> {
    fn drop(&mut self) {
        let mut state = self.keys.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(state.entries.get(&self.key), Some(Entry::InFlight(_))) {
            state.entries.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner<'a>(keys: &'a SendKeys, key: &str) -> OwnerClaim<'a> {
        match keys.claim(key) {
            Claim::Owner(claim) => claim,
            _ => panic!("{key} was not free"),
        }
    }

    fn recorded(keys: &SendKeys, key: &str) -> Option<Outcome> {
        match keys.claim(key) {
            Claim::Recorded(outcome) => Some(outcome),
            _ => None,
        }
    }

    #[test]
    fn a_recorded_outcome_answers_every_repeat() {
        let keys = SendKeys::default();
        owner(&keys, "k").record(Outcome::Sent { sent: 3, offset: 7 });
        for _ in 0..2 {
            assert_eq!(
                recorded(&keys, "k"),
                Some(Outcome::Sent { sent: 3, offset: 7 })
            );
        }
        owner(&keys, "f").record(Outcome::Failed("timed out".into()));
        assert_eq!(
            recorded(&keys, "f"),
            Some(Outcome::Failed("timed out".into()))
        );
    }

    #[test]
    fn a_released_key_can_be_claimed_again() {
        let keys = SendKeys::default();
        drop(owner(&keys, "k"));
        owner(&keys, "k").record(Outcome::Sent { sent: 1, offset: 0 });
        assert!(recorded(&keys, "k").is_some());
    }

    #[tokio::test]
    async fn a_request_in_flight_makes_others_wait_for_its_outcome() {
        let keys = SendKeys::default();
        let claim = owner(&keys, "k");
        let Claim::InFlight(mut waiting) = keys.claim("k") else {
            panic!("the key was not in flight");
        };
        let Claim::InFlight(mut released) = keys.claim("k") else {
            panic!("the key was not in flight");
        };
        claim.record(Outcome::Sent { sent: 2, offset: 5 });
        assert!(waiting.changed().await.is_err());
        assert!(released.changed().await.is_err());
        assert_eq!(
            recorded(&keys, "k"),
            Some(Outcome::Sent { sent: 2, offset: 5 })
        );

        // A release wakes waiters too, and they can claim the key.
        let claim = owner(&keys, "r");
        let Claim::InFlight(mut waiting) = keys.claim("r") else {
            panic!("the key was not in flight");
        };
        drop(claim);
        assert!(waiting.changed().await.is_err());
        drop(owner(&keys, "r"));
    }

    #[test]
    fn the_oldest_recorded_key_is_forgotten_first() {
        let keys = SendKeys::default();
        for i in 0..=MAX_KEYS {
            owner(&keys, &format!("k{i}")).record(Outcome::Sent { sent: i, offset: 0 });
        }
        assert!(recorded(&keys, "k0").is_none(), "k0 was kept");
        assert!(recorded(&keys, "k1").is_some());
        assert!(recorded(&keys, &format!("k{MAX_KEYS}")).is_some());
        let state = keys.state.lock().unwrap();
        assert_eq!(state.order.len(), MAX_KEYS);
    }

    #[test]
    fn keys_must_be_non_empty_and_bounded() {
        assert!(validate("").is_err());
        assert!(validate("a").is_ok());
        assert!(validate(&"a".repeat(MAX_KEY_BYTES)).is_ok());
        assert!(validate(&"a".repeat(MAX_KEY_BYTES + 1)).is_err());
    }
}
