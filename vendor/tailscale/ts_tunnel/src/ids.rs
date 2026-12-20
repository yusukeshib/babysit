use core::fmt::{Debug, Formatter};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, Weak},
};

use ts_keys::NodePublicKey;

use crate::{PeerId, messages::SessionId};

/// How many retired session IDs [`IdMap`] remembers, across all peers.
///
/// A peer whose clock stopped while it slept (or whose copy of a handshake response we already
/// replaced) can keep sending on a session we discarded long ago, so retired IDs are kept by
/// count rather than by age. 4096 entries cost well under 100 KiB.
const RETIRED_SESSIONS_MAX: usize = 4096;

/// Live and recently retired session IDs.
#[derive(Default)]
struct Sessions {
    live: HashMap<SessionId, PeerId>,
    /// Session IDs whose session or tentative handshake has been dropped, with the peer they
    /// belonged to. Oldest first in `retired_order`; evicted beyond [`RETIRED_SESSIONS_MAX`].
    retired: HashMap<SessionId, PeerId>,
    retired_order: VecDeque<SessionId>,
}

impl Sessions {
    fn retire(&mut self, id: SessionId, peer: PeerId) {
        if self.retired.insert(id, peer).is_none() {
            self.retired_order.push_back(id);
        }
        while self.retired_order.len() > RETIRED_SESSIONS_MAX {
            if let Some(old) = self.retired_order.pop_front() {
                self.retired.remove(&old);
            }
        }
    }

    fn forget_retired(&mut self, peer: PeerId) {
        self.retired.retain(|_, p| *p != peer);
        let retired = &self.retired;
        self.retired_order.retain(|id| retired.contains_key(id));
    }
}

/// Tracks and allocates session IDs for peer sessions.
#[derive(Default)]
pub struct IdMap {
    sessions: Arc<Mutex<Sessions>>,
    node_keys: HashMap<NodePublicKey, PeerId>,
}

impl IdMap {
    /// Return the peer handle for a node public key, if any.
    pub fn get_by_nodekey(&self, key: &NodePublicKey) -> Option<PeerId> {
        self.node_keys.get(key).copied()
    }

    /// Return the peer handle for a session, if any.
    pub fn get_by_session_id(&self, key: &SessionId) -> Option<PeerId> {
        self.sessions.lock().unwrap().live.get(key).copied()
    }

    /// Return the peer a retired (no longer usable) session belonged to, if it is remembered.
    ///
    /// Transport data for such a session means the peer still believes it is live: it cannot be
    /// decrypted any more, but it tells us which peer needs a new handshake.
    pub fn get_retired(&self, key: &SessionId) -> Option<PeerId> {
        self.sessions.lock().unwrap().retired.get(key).copied()
    }

    /// Forget the retired sessions of a peer that is being removed, so that a later peer reusing
    /// its [`PeerId`] is not mistaken for it.
    pub fn forget_retired(&mut self, peer: PeerId) {
        self.sessions.lock().unwrap().forget_retired(peer);
    }

    /// Add a peer handle for communicating with the given peer pubkey.
    ///
    /// Returns `false` if a peer already exists for the key.
    pub fn add_peer(&mut self, id: PeerId, key: &NodePublicKey) -> bool {
        if self.node_keys.contains_key(key) {
            return false;
        }

        self.node_keys.insert(*key, id);
        true
    }

    /// Delete the peer handle for the given key.
    ///
    /// Panics if there is no peer currently using that key.
    pub fn remove_peer(&mut self, key: &NodePublicKey) {
        self.node_keys.remove(key).unwrap();
    }

    /// Allocate a new session ID for communication with the given peer.
    ///
    /// Note that due to key rotation, a peer can have multiple session IDs in use at once.
    pub fn allocate_session(&mut self, peer: PeerId) -> SessionHandle {
        let mut sessions = self.sessions.lock().unwrap();
        loop {
            // Never reuse a remembered retired ID, so that stale packets are not confused with
            // traffic on a new session.
            let ret = SessionId::random();
            if sessions.live.contains_key(&ret) || sessions.retired.contains_key(&ret) {
                continue;
            }
            sessions.live.insert(ret, peer);
            return SessionHandle {
                sessions: Arc::downgrade(&self.sessions),
                id: ret,
            };
        }
    }
}

/// A handle for a receiving session.
pub struct SessionHandle {
    sessions: Weak<Mutex<Sessions>>,
    id: SessionId,
}

impl SessionHandle {
    /// Return the wire ID for this session.
    pub fn id(&self) -> SessionId {
        self.id
    }
}

impl Debug for SessionHandle {
    fn fmt(&self, f: &mut Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&self.id, f)
    }
}

impl AsRef<SessionId> for SessionHandle {
    fn as_ref(&self) -> &SessionId {
        &self.id
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        let Some(sessions) = self.sessions.upgrade() else {
            return;
        };
        let mut sessions = sessions.lock().unwrap();
        let peer = sessions.live.remove(&self.id).unwrap();
        sessions.retire(self.id, peer);
    }
}
