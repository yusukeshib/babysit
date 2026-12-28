use core::time::Duration;
use std::{collections::HashMap, time::Instant};

use itertools::Itertools;
use ts_keys::{NodeKeyPair, NodePublicKey};
use ts_packet::PacketMut;
use ts_time::{Handle, Scheduler, TimeRange};

use crate::{
    config::{PeerConfig, PeerId},
    handshake::{HANDSHAKE_RETRY_TIMEOUT, Handshake, ReceivedHandshake, TimeoutError},
    ids::IdMap,
    macs::MACReceiver,
    messages::{HandshakeResponse, Message, MessageMut, SessionId},
    queue::Queue,
    session::Session,
    time::TAI64NClock,
};

/// If an endpoint hasn't sent any packets to a peer for `KEEPALIVE_TIMEOUT` after receiving a
/// packet from that peer, it must send an empty keepalive message so that the peer can distinguish
/// lack of activity from loss of session.
/// See: WireGuard spec, section 6.5
const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);

/// If an endpoint has sent data to a peer but received no authenticated packet from it for this
/// long, it initiates a new handshake, whichever side initiated the current session. A live peer
/// answers data with a keepalive within `KEEPALIVE_TIMEOUT`, so silence means the peer lost the
/// session (e.g. it restarted with the same node key) and drops everything we send on it.
/// See: WireGuard spec, section 6.2 (`KEEPALIVE_TIMEOUT + REKEY_TIMEOUT`), and wireguard-go's
/// `timersDataSent` / `expiredNewHandshake`.
const NEW_HANDSHAKE_TIMEOUT: Duration =
    Duration::from_secs(KEEPALIVE_TIMEOUT.as_secs() + HANDSHAKE_RETRY_TIMEOUT.as_secs());

struct Peer {
    config: PeerConfig,
    session: Session,
    handshake: Handshake,
    queue: Queue,
    keepalive: Option<Handle<Event>>,
    send_another_keepalive: bool,
    /// Pending [`Event::NewHandshake`]: armed when data is sent, cancelled (dropped) when an
    /// authenticated packet is received.
    new_handshake: Option<Handle<Event>>,
}

impl From<PeerConfig> for Peer {
    fn from(config: PeerConfig) -> Self {
        let handshake = Handshake::new(&config.key);
        Self {
            config,
            handshake,

            session: Default::default(),
            keepalive: None,
            queue: Default::default(),
            send_another_keepalive: false,
            new_handshake: None,
        }
    }
}

impl Peer {
    fn schedule_keepalive(&mut self, scheduler: &mut Scheduler<Event>, now: Instant) {
        if self.keepalive.is_some() {
            self.send_another_keepalive = true;
            return;
        }
        let tr = TimeRange::new_around(now + KEEPALIVE_TIMEOUT, Duration::from_secs(1));
        self.keepalive = Some(scheduler.add(tr, Event::MaybeSendKeepalive(self.config.id)));
    }

    /// Record that data (not a keepalive) was sent on the session: unless an authenticated packet
    /// arrives first, start a new handshake after [`NEW_HANDSHAKE_TIMEOUT`].
    fn data_sent(&mut self, scheduler: &mut Scheduler<Event>, now: Instant) {
        if self.new_handshake.is_some() {
            return;
        }
        let at = now + NEW_HANDSHAKE_TIMEOUT;
        let tr = TimeRange::new(at, at + Duration::from_millis(500));
        self.new_handshake = Some(scheduler.add(tr, Event::NewHandshake(self.config.id)));
    }

    /// Record that an authenticated packet was received from the peer: the session is alive.
    fn authenticated_packet_received(&mut self) {
        self.new_handshake = None;
    }

    // TODO: consider replacing outparam with plain SendResult that supports merging.
    fn send(
        &mut self,
        endpoint: &mut EndpointState,
        mut packets: Vec<PacketMut>,
        now: Instant,
        out: &mut SendResult,
    ) {
        self.check_invariants(now);

        match self.session.send(&mut packets, now) {
            Ok(_) => {
                tracing::trace!("enqueueing packets to peer");
                if !packets.is_empty() {
                    self.data_sent(&mut endpoint.scheduler, now);
                }
                out.queue_to_peer(self.config.id, packets);
            }
            Err(_) => {
                self.queue.append(packets);
            }
        }

        self.maybe_start_handshake(endpoint, now, out);
    }

    #[tracing::instrument(skip_all, fields(?session_id, n_packets = packets.len()))]
    fn recv(
        &mut self,
        endpoint: &mut EndpointState,
        session_id: SessionId,
        mut packets: Vec<PacketMut>,
        now: Instant,
        out: &mut RecvResult,
    ) {
        self.check_invariants(now);

        let mut dropped = 0;
        packets.retain_mut(|packet| match MessageMut::try_from(packet.as_mut()) {
            Err(()) => {
                tracing::trace!("dropping invalid packet");
                dropped += 1;
                false
            }
            Ok(MessageMut::TransportDataHeader(_)) => true,
            Ok(MessageMut::HandshakeResponse(resp)) => {
                self.recv_handshake_response(endpoint, resp, now, out);
                false
            }
            Ok(MessageMut::CookieReply(resp)) => {
                self.handshake.cookie_reply(resp);
                false
            }
            Ok(MessageMut::HandshakeInitiation(_)) => {
                debug_assert!(
                    false,
                    "handshake initiations should have been filtered out prior to calling recv"
                );
                tracing::warn!("unexpected handshake init in recv");
                false
            }
        });

        if dropped > 0 {
            tracing::trace!(n_dropped = dropped, "dropped packets");
        }

        self.recv_transport_data(endpoint, session_id, packets, now, out);
    }

    fn recv_handshake_response(
        &mut self,
        endpoint: &mut EndpointState,
        packet: &mut HandshakeResponse,
        now: Instant,
        out: &mut RecvResult,
    ) {
        let Some(session) = self.handshake.finish(packet, endpoint, &self.config, now) else {
            tracing::error!("handshake failed to complete");
            return;
        };
        self.authenticated_packet_received();

        self.session
            .activate(endpoint, self.config.id, session, now);
        let mut packets = self.queue.drain();
        if packets.is_empty() {
            // Initiator must transmit one packet to confirm session. If there are none queued,
            // send a keepalive.
            packets.push(PacketMut::new(0));
        } else {
            self.data_sent(&mut endpoint.scheduler, now);
        }
        // Session was just activated, so can always send.
        self.session.send(&mut packets, now).unwrap();
        out.queue_to_peer(self.config.id, packets);
    }

    fn recv_transport_data(
        &mut self,
        endpoint: &mut EndpointState,
        session_id: SessionId,
        packets: Vec<PacketMut>,
        now: Instant,
        out: &mut RecvResult,
    ) {
        if let Some(recv) = self.session.get_recv(session_id, now) {
            let packets = recv.decrypt(packets);
            if !packets.is_empty() {
                self.authenticated_packet_received();
                out.queue_to_local(self.config.id, packets);
                self.schedule_keepalive(&mut endpoint.scheduler, now);
                self.maybe_start_handshake(endpoint, now, out);
            }
            return;
        }

        let Some(tentative_id) = self.handshake.session_id() else {
            return;
        };
        if tentative_id != session_id {
            return;
        }
        let Some((session, packets)) = self.handshake.confirm(packets) else {
            return;
        };
        self.authenticated_packet_received();

        out.queue_to_local(self.config.id, packets);
        self.schedule_keepalive(&mut endpoint.scheduler, now);

        self.session
            .activate(endpoint, self.config.id, session, now);
        let mut packets = self.queue.drain();
        if !packets.is_empty() {
            // Session was just activated, so can always send.
            self.session.send(&mut packets, now).unwrap();
            self.data_sent(&mut endpoint.scheduler, now);
            out.queue_to_peer(self.config.id, packets);
        }
    }

    fn respond_to_handshake(
        &mut self,
        endpoint: &mut EndpointState,
        handshake: ReceivedHandshake,
        now: Instant,
        out: &mut RecvResult,
    ) {
        let packet = self
            .handshake
            .respond(handshake, endpoint, &self.config, now);
        if let Some(packet) = packet {
            // A valid, non-replayed initiation proves the peer is alive.
            self.authenticated_packet_received();
            out.queue_to_peer(self.config.id, [packet]);
        }
    }

    /// Handle [`Event::NewHandshake`]: data went unanswered for [`NEW_HANDSHAKE_TIMEOUT`].
    #[tracing::instrument(skip_all, fields(peer_id = ?self.config.id))]
    fn new_handshake_timeout(
        &mut self,
        endpoint: &mut EndpointState,
        now: Instant,
        out: &mut EventResult,
    ) {
        self.new_handshake = None;

        if self.handshake.is_initiated() {
            // Our own initiation is in flight and retransmits on its own timer.
            tracing::trace!("no reply to sent data, but a handshake is already in flight");
            return;
        }

        // Never initiate more often than once per REKEY_TIMEOUT.
        if let Some(last) = self.handshake.last_initiation()
            && now < last + HANDSHAKE_RETRY_TIMEOUT
        {
            let at = last + HANDSHAKE_RETRY_TIMEOUT;
            let tr = TimeRange::new(at, at + Duration::from_millis(500));
            self.new_handshake = Some(
                endpoint
                    .scheduler
                    .add(tr, Event::NewHandshake(self.config.id)),
            );
            return;
        }

        tracing::debug!(
            timeout = ?NEW_HANDSHAKE_TIMEOUT,
            "no reply to sent data, initiating a new handshake"
        );
        let packet = self.handshake.initiate(endpoint, &self.config, now);
        out.queue_to_peer(self.config.id, [packet]);
    }

    /// Handle transport data the peer sent on a session we have retired: the peer still believes
    /// the session is live and drops everything we send on our current state, so it would only
    /// notice after its own `KEEPALIVE_TIMEOUT + REKEY_TIMEOUT` (15 s). Initiate a new handshake
    /// now instead, unless one is already in flight or the last initiation was less than
    /// `REKEY_TIMEOUT` ago.
    #[tracing::instrument(skip_all, fields(peer_id = ?self.config.id, ?session_id))]
    fn recv_on_retired_session(
        &mut self,
        endpoint: &mut EndpointState,
        session_id: SessionId,
        now: Instant,
        out: &mut RecvResult,
    ) {
        if self.handshake.is_active() {
            tracing::trace!("data on a retired session, but a handshake is already in flight");
            return;
        }
        if let Some(last) = self.handshake.last_initiation()
            && now < last + HANDSHAKE_RETRY_TIMEOUT
        {
            tracing::trace!("data on a retired session, but a handshake was initiated recently");
            return;
        }

        tracing::debug!("peer sent data on a retired session, initiating a new handshake");
        let packet = self.handshake.initiate(endpoint, &self.config, now);
        out.queue_to_peer(self.config.id, [packet]);
    }

    #[tracing::instrument(skip_all, fields(now, peer_id = ?self.config.id))]
    fn handshake_timeout(
        &mut self,
        endpoint: &mut EndpointState,
        now: Instant,
        out: &mut EventResult,
    ) {
        self.check_invariants(now);

        match self.handshake.timeout(endpoint, &self.config, now) {
            Ok(packet) => out.queue_to_peer(self.config.id, [packet]),
            Err(TimeoutError::WrongHandshakeState) => {}
            Err(TimeoutError::HandshakeTimeout) => {
                tracing::warn!("timeout while waiting for handshake response");
                self.queue.clear();
            }
        }
    }

    fn send_keepalive(
        &mut self,
        endpoint: &mut EndpointState,
        now: Instant,
        out: &mut EventResult,
    ) {
        // The event has fired: clear its handle first, so that a later `schedule_keepalive`
        // arms a new one even if this keepalive cannot be sent.
        self.keepalive = None;

        let Some(packet) = self.session.send_keepalive(now) else {
            tracing::trace!("send keepalive: session expired, skipping");
            self.send_another_keepalive = false;
            return;
        };
        out.queue_to_peer(self.config.id, [packet]);

        if self.send_another_keepalive {
            self.schedule_keepalive(&mut endpoint.scheduler, now);
            self.send_another_keepalive = false;
        }
    }

    fn cleanup_expired(&mut self, now: Instant) {
        self.check_invariants(now);
        self.session.cleanup_expired(now);
        self.handshake.cleanup_expired(now);
        // We may have packets queued that were waiting on session confirmation from the initiator.
        if !self.handshake.is_active() {
            self.queue.clear();
        }
    }

    fn shutdown(&mut self) {
        // TODO: should this just be a Drop impl instead of an explicit shutdown that leaves a moribund value?
        self.session.deactivate();
        self.handshake.abandon();
        self.keepalive = None;
        self.new_handshake = None;
    }

    #[tracing::instrument(skip_all, fields(now, peer_id = ?self.config.id))]
    fn maybe_start_handshake(
        &mut self,
        endpoint: &mut EndpointState,
        now: Instant,
        out: &mut impl QueueToPeer,
    ) {
        if self.handshake.is_active() {
            tracing::trace!("handshake is already in flight, bail");
            return;
        }

        if !self.session.needs_rotation(now) {
            tracing::trace!("session does not need new handshake");
            return;
        }

        let packet = self.handshake.initiate(endpoint, &self.config, now);
        out.queue_to_peer(self.config.id, [packet]);
    }

    fn check_invariants(&self, now: Instant) {
        if !cfg!(debug_assertions) {
            return;
        }
        if !self.queue.is_empty() {
            assert!(
                !self.session.is_active(now),
                "peer {:?}: packets in queue with active session",
                self.config.id
            );

            assert!(
                self.handshake.is_active(),
                "peer {:?}: packets in queue with no handshake in flight",
                self.config.id
            );
        }
    }
}

/// A WireGuard endpoint capable of communicating with multiple remote peers.
pub struct Endpoint {
    state: EndpointState,
    peers: HashMap<PeerId, Peer>,
}

pub struct EndpointState {
    pub my_key: NodeKeyPair,

    pub my_cookie: MACReceiver,
    pub ids: IdMap,
    pub timestamps: TAI64NClock,
    pub scheduler: Scheduler<Event>,
}

impl From<NodeKeyPair> for EndpointState {
    fn from(my_key: NodeKeyPair) -> Self {
        let my_cookie = MACReceiver::new(&my_key.public);
        Self {
            my_key,
            my_cookie,
            ids: IdMap::default(),
            timestamps: TAI64NClock::default(),
            scheduler: Scheduler::default(),
        }
    }
}

impl Endpoint {
    /// Construct a new endpoint with the given keypair.
    pub fn new(my_key: NodeKeyPair) -> Self {
        Self {
            state: my_key.into(),
            peers: HashMap::new(),
        }
    }

    /// Insert a peer if it doesn't exist, otherwise update the peer with the given `cfg.id`
    /// with the given config.
    ///
    /// Returns the old [`PeerConfig`] if there was one.
    ///
    /// # Panics
    ///
    /// If the [`NodePublicKey`] in the new [`PeerConfig`] collides with an existing key
    /// for a different [`PeerId`].
    pub fn upsert_peer(&mut self, mut cfg: PeerConfig) -> Option<PeerConfig> {
        match self.peers.get_mut(&cfg.id) {
            Some(peer) => {
                if peer.config.key != cfg.key {
                    self.state.ids.remove_peer(&peer.config.key);
                    self.state.ids.add_peer(cfg.id, &cfg.key);
                }

                core::mem::swap(&mut peer.config, &mut cfg);
                Some(cfg)
            }
            None => {
                if !self.state.ids.add_peer(cfg.id, &cfg.key) {
                    panic!("nodekey collision");
                }

                self.peers.insert(cfg.id, Peer::from(cfg));
                None
            }
        }
    }

    /// Remove the given peer.
    ///
    /// Returns whether the peer in question existed.
    pub fn remove_peer(&mut self, peer: PeerId) -> bool {
        match self.peers.remove(&peer) {
            None => false,
            Some(mut peer) => {
                peer.shutdown();
                self.state.ids.remove_peer(&peer.config.key);
                self.state.ids.forget_retired(peer.config.id);
                true
            }
        }
    }

    /// Send packets to peers.
    pub fn send(
        &mut self,
        now: Instant,
        packets: impl IntoIterator<Item = (PeerId, Vec<PacketMut>)>,
    ) -> SendResult {
        let mut ret = SendResult::default();
        for (peer_id, packets) in packets {
            let Some(peer) = self.peers.get_mut(&peer_id) else {
                tracing::warn!(?peer_id, "no peer stored for id");
                continue;
            };

            tracing::debug!(
                ?peer_id,
                n_packets = packets.len(),
                "processing send packets"
            );

            peer.send(&mut self.state, packets, now, &mut ret);
        }
        ret
    }

    /// Receive packets from peers.
    pub fn recv(
        &mut self,
        now: Instant,
        packets: impl IntoIterator<Item = PacketMut>,
    ) -> RecvResult {
        let mut ret = RecvResult::default();

        let mut packets = packets.into_iter().into_group_map_by(|packet| {
            u32::from(
                Message::try_from(packet.as_ref())
                    .ok()
                    .and_then(|message| message.receiver_id())
                    .unwrap_or_default(),
            )
        });

        let handshakes = packets.remove(&0).unwrap_or_default();
        if !handshakes.is_empty() {
            tracing::trace!(n = handshakes.len(), "processing handshakes");
        }

        for packet in handshakes {
            self.process_one_handshake(packet, now, &mut ret);
        }

        tracing::trace!(n = packets.len(), "processing packets");

        for (session_id, packets) in packets {
            let session_id = session_id.into();

            let Some(peer_id) = self.state.ids.get_by_session_id(&session_id) else {
                if let Some(peer_id) = self.state.ids.get_retired(&session_id)
                    && let Some(peer) = self.peers.get_mut(&peer_id)
                {
                    peer.recv_on_retired_session(&mut self.state, session_id, now, &mut ret);
                } else {
                    tracing::warn!(?session_id, "session not found");
                }
                continue;
            };
            let Some(peer) = self.peers.get_mut(&peer_id) else {
                tracing::warn!(?peer_id, "no peer found");
                continue;
            };

            peer.recv(&mut self.state, session_id, packets, now, &mut ret);
        }

        ret
    }

    fn process_one_handshake(&mut self, packet: PacketMut, now: Instant, out: &mut RecvResult) {
        let Some(handshake) =
            ReceivedHandshake::new(packet, &self.state.my_key, &self.state.my_cookie)
        else {
            tracing::error!("parsing received handshake failed");
            return;
        };

        let Some(peer_id) = self.state.ids.get_by_nodekey(&handshake.peer_static()) else {
            tracing::error!(peer_key = %handshake.peer_static(), "no peer id stored for peer's key");
            return;
        };
        let Some(peer) = self.peers.get_mut(&peer_id) else {
            tracing::error!(?peer_id, "no peer entry for peer id");
            return;
        };

        peer.respond_to_handshake(&mut self.state, handshake, now, out)
    }

    /// Dispatch time-based events that are due to occur at or before the given instant.
    ///
    /// Use [`Endpoint::next_event`] to know when to call dispatch_events. It is inefficient but
    /// harmless to call it more frequently than specified by [`Endpoint::next_event`].
    pub fn dispatch_events(&mut self, now: Instant) -> EventResult {
        let mut out = EventResult::default();
        for event in self.state.scheduler.dispatch(now) {
            match event {
                Event::HandshakeTimeout(peer_id) => {
                    let Some(peer) = self.peers.get_mut(&peer_id) else {
                        continue;
                    };
                    peer.handshake_timeout(&mut self.state, now, &mut out);
                }
                Event::MaybeSendKeepalive(peer_id) => {
                    let Some(peer) = self.peers.get_mut(&peer_id) else {
                        continue;
                    };
                    peer.send_keepalive(&mut self.state, now, &mut out);
                }
                Event::ExpireSession(peer_id) => {
                    let Some(peer) = self.peers.get_mut(&peer_id) else {
                        continue;
                    };
                    peer.cleanup_expired(now);
                }
                Event::NewHandshake(peer_id) => {
                    let Some(peer) = self.peers.get_mut(&peer_id) else {
                        continue;
                    };
                    peer.new_handshake_timeout(&mut self.state, now, &mut out);
                }
            }
        }
        out
    }

    /// Returns the next time range in which [`Endpoint::dispatch_events`] should next be called to
    /// dispatch events.
    ///
    /// [`Endpoint::dispatch_events`] should be called at some point in the returned [`TimeRange`]
    /// to keep the wireguard state machine functioning correctly.
    ///
    /// See [`Scheduler::next_dispatch_range`] for additional details.
    pub fn next_event(&self) -> Option<TimeRange> {
        self.state.scheduler.next_dispatch_range()
    }

    /// Return the node key for the selected peer.
    pub fn peer_key(&self, id: PeerId) -> Option<NodePublicKey> {
        let peer = self.peers.get(&id)?;
        Some(peer.config.key)
    }

    /// Return the peer id that has the selected node key.
    pub fn peer_id(&self, key: NodePublicKey) -> Option<PeerId> {
        self.state.ids.get_by_nodekey(&key)
    }
}

trait QueueToPeer {
    fn queue_to_peer(&mut self, peer: PeerId, packets: impl IntoIterator<Item = PacketMut>);
}

/// The outcome of attempting to send packets to peers.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct SendResult {
    /// Packets to be sent to remote peers.
    pub to_peers: HashMap<PeerId, Vec<PacketMut>>,
}

impl QueueToPeer for SendResult {
    fn queue_to_peer(&mut self, peer: PeerId, packets: impl IntoIterator<Item = PacketMut>) {
        self.to_peers.entry(peer).or_default().extend(packets);
    }
}

/// The outcome of processing received packets.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct RecvResult {
    /// Valid packets from peers to be delivered locally.
    pub to_local: HashMap<PeerId, Vec<PacketMut>>,
    /// Packets to be sent to remote peers.
    pub to_peers: HashMap<PeerId, Vec<PacketMut>>,
}

impl RecvResult {
    fn queue_to_local(&mut self, peer: PeerId, packets: impl IntoIterator<Item = PacketMut>) {
        self.to_local
            .entry(peer)
            .or_default()
            .extend(packets.into_iter().filter(|p| !p.is_empty()));
    }
}

impl QueueToPeer for RecvResult {
    fn queue_to_peer(&mut self, peer: PeerId, packets: impl IntoIterator<Item = PacketMut>) {
        self.to_peers.entry(peer).or_default().extend(packets);
    }
}

/// The outcome of processing an Event.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct EventResult {
    /// Packets to be sent to remote peers.
    pub to_peers: HashMap<PeerId, Vec<PacketMut>>,
}

impl QueueToPeer for EventResult {
    fn queue_to_peer(&mut self, peer: PeerId, packets: impl IntoIterator<Item = PacketMut>) {
        self.to_peers.entry(peer).or_default().extend(packets);
    }
}

/// An event that Endpoint needs to know about.
#[derive(Debug, Eq, PartialEq, PartialOrd, Ord, Copy, Clone)]
pub enum Event {
    /// Didn't receive a response to a handshake initiation.
    HandshakeTimeout(PeerId),
    /// Send a keepalive packet, if there was no recent outgoing traffic.
    MaybeSendKeepalive(PeerId),
    /// Clean up expired session state.
    ExpireSession(PeerId),
    /// Data sent to the peer went unanswered: start a new handshake.
    NewHandshake(PeerId),
}

#[cfg(test)]
mod tests {
    use zerocopy::TryFromBytes;

    use super::*;
    use crate::{
        config::PeerConfig,
        handshake::{HANDSHAKE_FAILURE_TIMEOUT, HANDSHAKE_RETRY_TIMEOUT},
        messages::{HandshakeInitiation, TransportDataHeader},
        session::SESSION_LIFETIME,
    };

    /// Matches different shapes of packets.
    #[derive(Clone)]
    enum PacketMatcher {
        /// Packet must be byte for byte identical to an expected packet.
        Exact(PacketMut),
        /// Packet must have the right size for a handshake initiation message.
        HandshakeInitiation,
        /// Packet must have the right size for a handshake response message.
        HandshakeResponse,
        /// Packet must be large enough to potentially be an encrypted transport data message.
        TransportData,
    }

    impl PacketMatcher {
        fn assert_matches(&self, packet: &PacketMut) {
            match self {
                PacketMatcher::Exact(want) => assert_eq!(want, packet),
                PacketMatcher::HandshakeInitiation => {
                    HandshakeInitiation::try_ref_from_bytes(packet.as_ref()).unwrap();
                }
                PacketMatcher::HandshakeResponse => {
                    HandshakeResponse::try_ref_from_bytes(packet.as_ref()).unwrap();
                }
                PacketMatcher::TransportData => {
                    TransportDataHeader::try_ref_from_prefix(packet.as_ref()).unwrap();
                }
            }
        }
    }

    impl From<PacketMut> for PacketMatcher {
        fn from(v: PacketMut) -> Self {
            PacketMatcher::Exact(v)
        }
    }

    /// Create a test packet consisting of four copies of the given byte.
    pub fn packet(v: u8) -> PacketMut {
        PacketMut::from(vec![v; 4])
    }

    /// A clock that creates instants relative to an arbitrary start point.
    struct TestClock {
        start: Instant,
    }

    impl TestClock {
        pub fn new() -> Self {
            Self {
                start: Instant::now(),
            }
        }

        /// Return an instant that is the given number of seconds after the arbitrary epoch.
        pub fn at(&self, secs: u64) -> Instant {
            self.start + Duration::from_secs(secs)
        }
    }

    /// Test helper for a pair of endpoints configured to talk to each other.
    ///
    /// As the endpoints send and receive traffic, the helper keeps track of what
    /// packets are currently "on the wire" between the peers in each direction, as well
    /// as the cleartext packets that have been delivered locally to each endpoint.
    ///
    /// Assertion helpers let tests inspect the packets on the wire that have not yet
    /// been received by the destination peer, as well as the post-decryption delivered
    /// packets.
    struct EndpointPair {
        a: Endpoint,
        b: Endpoint,

        key_a: NodeKeyPair,
        key_b: NodeKeyPair,
        psk: crate::Psk,

        a_to_b: Vec<PacketMut>,
        b_to_a: Vec<PacketMut>,

        received_at_a: Vec<PacketMut>,
        received_at_b: Vec<PacketMut>,
    }

    impl EndpointPair {
        pub fn new() -> Self {
            let key_a = NodeKeyPair::random();
            let key_b = NodeKeyPair::random();
            let mut a = Endpoint::new(key_a.clone());
            let mut b = Endpoint::new(key_b.clone());
            let psk = rand::random();
            assert!(
                a.upsert_peer(PeerConfig::new(PeerId(1), key_b.public, psk))
                    .is_none()
            );
            assert!(
                b.upsert_peer(PeerConfig::new(PeerId(1), key_a.public, psk))
                    .is_none()
            );
            Self {
                a,
                b,
                key_a,
                key_b,
                psk,
                a_to_b: Vec::new(),
                b_to_a: Vec::new(),
                received_at_a: Vec::new(),
                received_at_b: Vec::new(),
            }
        }

        fn send(
            now: Instant,
            sender: &mut Endpoint,
            packets: impl IntoIterator<Item = PacketMut>,
            out: &mut Vec<PacketMut>,
        ) {
            let id = PeerId(1);
            let mut acts = sender.send(now, HashMap::from([(id, packets.into_iter().collect())]));
            match acts.to_peers.len() {
                0 => (),
                1 => {
                    out.extend(acts.to_peers.remove(&id).unwrap());
                }
                _ => panic!(
                    "got packets for {} peers, expected 0 or 1",
                    acts.to_peers.len()
                ),
            }
        }

        fn recv(
            now: Instant,
            receiver: &mut Endpoint,
            packets: &mut Vec<PacketMut>,
            to_local: &mut Vec<PacketMut>,
            to_peer: &mut Vec<PacketMut>,
        ) {
            let id = PeerId(1);
            let mut acts = receiver.recv(now, std::mem::take(packets));
            match acts.to_peers.len() {
                0 => (),
                1 => to_peer.extend(acts.to_peers.remove(&id).unwrap()),
                _ => panic!(
                    "got packets for {} peers, expected 1 or 0",
                    acts.to_peers.len()
                ),
            }
            match acts.to_local.len() {
                0 => (),
                1 => to_local.extend(acts.to_local.remove(&id).unwrap()),
                _ => panic!(
                    "got packets from {} peers, expected 0 or 1",
                    acts.to_local.len()
                ),
            }
        }

        fn assert_packets<T: Into<PacketMatcher>>(
            packets: &[PacketMut],
            matchers: impl IntoIterator<Item = T>,
        ) {
            let matchers = matchers.into_iter();
            assert_eq!(packets.len(), matchers.size_hint().0);
            for (packet, matcher) in packets.iter().zip(matchers) {
                matcher.into().assert_matches(packet);
            }
        }

        fn events(now: Instant, ep: &mut Endpoint, to_peer: &mut Vec<PacketMut>) {
            let id = PeerId(1);
            let mut acts = ep.dispatch_events(now);
            match acts.to_peers.len() {
                0 => (),
                1 => to_peer.extend(acts.to_peers.remove(&id).unwrap()),
                _ => panic!(
                    "got packets for {} peers, expected 1 or 0",
                    acts.to_peers.len()
                ),
            }
        }

        /// Send cleartext packets from endpoint A to endpoint B.
        ///
        /// This may result in the queuing of encrypted packets from A to B, which can be
        /// inspected with [`EndpointPair::assert_a_to_b`].
        pub fn send_from_a(&mut self, now: Instant, packets: impl IntoIterator<Item = PacketMut>) {
            EndpointPair::send(now, &mut self.a, packets, &mut self.a_to_b);
        }

        /// Send cleartext packets from endpoint B to endpoint A.
        ///
        /// This may result in the queuing of encrypted packets from B to A, which can be
        /// inspected with [`EndpointPair::assert_b_to_a`].
        pub fn send_from_b(&mut self, now: Instant, packets: impl IntoIterator<Item = PacketMut>) {
            EndpointPair::send(now, &mut self.b, packets, &mut self.b_to_a);
        }

        /// Deliver all queued packets in transit from B to A.
        ///
        /// This may result in the queuing of encrypted packets from A to B, which can be inspected
        /// with [`EndpointPair::assert_a_to_b`], as well as locally delivered cleartext which can
        /// be inspected with [`EndpointPair::assert_recieved_at_a`].
        pub fn recv_at_a(&mut self, now: Instant) {
            EndpointPair::recv(
                now,
                &mut self.a,
                &mut self.b_to_a,
                &mut self.received_at_a,
                &mut self.a_to_b,
            );
        }

        /// Deliver all queued packets in transit from A to B.
        ///
        /// This may result in the queuing of encrypted packets from B to A, which can be inspected
        /// with [`EndpointPair::assert_b_to_a`], as well as locally delivered cleartext which can
        /// be inspected with [`EndpointPair::assert_recieved_at_b`].
        pub fn recv_at_b(&mut self, now: Instant) {
            EndpointPair::recv(
                now,
                &mut self.b,
                &mut self.a_to_b,
                &mut self.received_at_b,
                &mut self.b_to_a,
            );
        }

        /// Process pending events at A.
        ///
        /// This may result in the queuing of encrypted packets from A to B, which can be inspected
        /// with [`EndpointPair::assert_a_to_b`].
        pub fn event_a(&mut self, now: Instant) {
            EndpointPair::events(now, &mut self.a, &mut self.a_to_b);
        }

        /// Process pending events at B.
        ///
        /// This may result in the queuing of encrypted packets from B to A, which can be inspected
        /// with [`EndpointPair::assert_b_to_a`].
        pub fn event_b(&mut self, now: Instant) {
            EndpointPair::events(now, &mut self.b, &mut self.b_to_a);
        }

        /// Restart endpoint A with the same node key: all its session and handshake state is
        /// lost, and packets in flight to it are dropped.
        pub fn restart_a(&mut self) {
            let mut a = Endpoint::new(self.key_a.clone());
            assert!(
                a.upsert_peer(PeerConfig::new(PeerId(1), self.key_b.public, self.psk))
                    .is_none()
            );
            self.a = a;
            self.b_to_a.clear();
        }

        /// Drop in-flight packets from A to B.
        pub fn drop_a_to_b(&mut self) {
            self.a_to_b.clear();
        }

        /// Drop in-flight packets from B to A.
        pub fn drop_b_to_a(&mut self) {
            self.b_to_a.clear();
        }

        /// Assert that packets currently in flight from A to B match the expected packet shapes.
        ///
        /// The inspection is non-destructive, in-flight packets will be delivered by the next call
        /// to [`EndpointPair::recv_at_b`].
        pub fn assert_a_to_b<T: Into<PacketMatcher>>(&self, packets: impl IntoIterator<Item = T>) {
            EndpointPair::assert_packets(&self.a_to_b, packets);
        }

        /// Assert that packets currently in flight from B to A match the expected packet shapes.
        ///
        /// The inspection is non-destructive, in-flight packets will be delivered by the next call
        /// to [`EndpointPair::recv_at_a`].
        pub fn assert_b_to_a<T: Into<PacketMatcher>>(&self, packets: impl IntoIterator<Item = T>) {
            EndpointPair::assert_packets(&self.b_to_a, packets);
        }

        /// Assert that data packets decrypted at A match the expected packet shapes.
        ///
        /// The receive queue is cleared upon inspection.
        pub fn assert_received_at_a<T: Into<PacketMatcher>>(
            &mut self,
            packets: impl IntoIterator<Item = T>,
        ) {
            EndpointPair::assert_packets(&self.received_at_a, packets);
            self.received_at_a.clear();
        }

        /// Assert that data packets decrypted at B match the expected packet shapes.
        ///
        /// The receive queue is cleared upon inspection.
        pub fn assert_received_at_b<T: Into<PacketMatcher>>(
            &mut self,
            packets: impl IntoIterator<Item = T>,
        ) {
            EndpointPair::assert_packets(&self.received_at_b, packets);
            self.received_at_b.clear();
        }
    }

    /// Assert that the given packet slice is empty.
    pub fn assert_no_packets(packets: &[PacketMut]) {
        assert_eq!(packets.len(), 0);
    }

    #[test]
    fn test_one_peer() {
        use PacketMatcher::*;

        let mut p = EndpointPair::new();
        let t = TestClock::new();

        // A sends to B. Results in a handshake initiation being transmitted, not the
        // requested packet (which gets buffered internally by the endpoint).
        p.send_from_a(t.at(0), [packet(1), packet(2)]);
        p.assert_a_to_b([HandshakeInitiation]);

        // A sends another packet. No activity on the wire.
        p.send_from_a(t.at(1), [packet(3)]);
        p.assert_a_to_b([HandshakeInitiation]);

        // B processes the handshake and responds. No packets delivered to B.
        p.recv_at_b(t.at(2));
        p.assert_b_to_a([HandshakeResponse]);
        assert_no_packets(&p.received_at_b);

        // A processes the response, and sends its queued packets.
        p.recv_at_a(t.at(3));
        p.assert_a_to_b([TransportData, TransportData, TransportData]);
        assert_no_packets(&p.received_at_a);

        // B receives
        p.recv_at_b(t.at(4));
        p.assert_received_at_b([packet(1), packet(2), packet(3)]);
        assert_no_packets(&p.b_to_a);

        // B sends
        p.send_from_b(t.at(5), [packet(4)]);
        p.assert_b_to_a([TransportData]);

        // A receives
        p.recv_at_a(t.at(6));
        p.assert_received_at_a([packet(4)]);
        assert_no_packets(&p.a_to_b);
    }

    #[test]
    fn test_rotation_initiator() {
        use PacketMatcher::*;

        let mut p = EndpointPair::new();
        let t = TestClock::new();

        // A sends a packet to establish a session.
        p.send_from_a(t.at(0), [packet(1)]);
        p.recv_at_b(t.at(1));
        p.recv_at_a(t.at(2));
        p.recv_at_b(t.at(3));
        assert_no_packets(&p.received_at_a);
        p.assert_received_at_b([packet(1)]);
        assert_no_packets(&p.a_to_b);
        assert_no_packets(&p.b_to_a);

        // After session becomes stale, A sends a packet, causing a new handshake.
        p.send_from_a(t.at(125), [packet(2)]);
        p.assert_a_to_b([TransportData, HandshakeInitiation]);
        // B receives packet and responds to handshake.
        p.recv_at_b(t.at(126));
        p.assert_received_at_b([packet(2)]);
        p.assert_b_to_a([HandshakeResponse]);
        // A receives handshake response, sends empty confirmation packet.
        p.recv_at_a(t.at(127));
        assert_no_packets(&p.received_at_a);
        p.assert_a_to_b([TransportData]);
        // B receives confirmation, finalizes rotation.
        p.recv_at_b(t.at(128));
        assert_no_packets(&p.received_at_b);
    }

    #[test]
    fn test_rotation_responder() {
        use PacketMatcher::*;

        let mut p = EndpointPair::new();
        let t = TestClock::new();

        // A sends a packet to establish a session.
        p.send_from_a(t.at(0), [packet(1)]);
        p.recv_at_b(t.at(1));
        p.recv_at_a(t.at(2));
        p.recv_at_b(t.at(3));
        assert_no_packets(&p.received_at_a);
        p.assert_received_at_b([packet(1)]);
        assert_no_packets(&p.a_to_b);
        assert_no_packets(&p.b_to_a);

        // After session becomes stale, B sends a packet.
        p.send_from_b(t.at(125), [packet(2)]);
        p.assert_b_to_a([TransportData]);
        // A receives packet, initiates handshake.
        p.recv_at_a(t.at(126));
        p.assert_received_at_a([packet(2)]);
        p.assert_a_to_b([HandshakeInitiation]);
        // B receives handshake init, sends response.
        p.recv_at_b(t.at(127));
        assert_no_packets(&p.received_at_b);
        p.assert_b_to_a([HandshakeResponse]);
        // A receives response, sends confirmation
        p.recv_at_a(t.at(128));
        assert_no_packets(&p.received_at_a);
        p.assert_a_to_b([TransportData]);
        // B receives confirmation, finalizes rotation.
        p.recv_at_b(t.at(129));
        assert_no_packets(&p.received_at_b);
    }

    #[test]
    fn test_handshake_timeout() {
        use PacketMatcher::*;

        let mut p = EndpointPair::new();
        let t = TestClock::new();

        // A sends to B. Triggers a handshake initiation, which is lost.
        p.send_from_a(t.at(0), [packet(1)]);
        p.assert_a_to_b([HandshakeInitiation]);
        p.drop_a_to_b();

        // Timeout fires repeatedly, A retries.
        let mut at = 0;
        let timeout = HANDSHAKE_RETRY_TIMEOUT.as_secs();
        let deadline = HANDSHAKE_FAILURE_TIMEOUT.as_secs();
        while at + timeout < deadline {
            at += timeout;
            p.event_a(t.at(at));
            p.assert_a_to_b([HandshakeInitiation]);
            p.drop_a_to_b();
        }

        // Timeout fires for the final time, A gives up.
        p.event_a(t.at(at + timeout));
        assert_no_packets(&p.a_to_b);

        // A explicitly sends to B again. Triggers a new handshake initiation, which completes
        // this time.
        p.send_from_a(t.at(at + 10), [packet(2)]);
        p.assert_a_to_b([HandshakeInitiation]);

        p.recv_at_b(t.at(at + 11));
        p.assert_b_to_a([HandshakeResponse]);
        assert_no_packets(&p.received_at_b);

        p.recv_at_a(t.at(at + 12));
        p.assert_a_to_b([TransportData]);
        assert_no_packets(&p.received_at_a);

        p.recv_at_b(t.at(at + 13));
        assert_no_packets(&p.b_to_a);
        // B never receives packet(1), it was dropped when the first handshake failed.
        p.assert_received_at_b([packet(2)]);
    }

    /// Establish a session with A as the initiator. B has received the confirmation packet at
    /// t=3, so B's keepalive timer is due around t=13.
    fn established_pair(t: &TestClock) -> EndpointPair {
        let mut p = EndpointPair::new();
        p.send_from_a(t.at(0), [packet(1)]);
        p.recv_at_b(t.at(1));
        p.recv_at_a(t.at(2));
        p.recv_at_b(t.at(3));
        p.assert_received_at_b([packet(1)]);
        assert_no_packets(&p.a_to_b);
        assert_no_packets(&p.b_to_a);
        p
    }

    #[test]
    fn no_reply_rekey_after_peer_restart() {
        use PacketMatcher::*;

        let t = TestClock::new();
        let mut p = established_pair(&t);

        // B's keepalive for packet(1) goes out and is answered by nothing.
        p.event_b(t.at(14));
        p.assert_b_to_a([TransportData]);
        p.recv_at_a(t.at(14));
        assert_no_packets(&p.a_to_b);

        // A restarts with the same node key and loses the session.
        p.restart_a();

        // B, the responder of the session, sends data. A drops it: the session is unknown.
        p.send_from_b(t.at(20), [packet(2)]);
        p.assert_b_to_a([TransportData]);
        p.recv_at_a(t.at(20));
        assert_no_packets(&p.received_at_a);
        assert_no_packets(&p.a_to_b);

        // Nothing before KEEPALIVE_TIMEOUT + REKEY_TIMEOUT.
        p.event_b(t.at(20 + NEW_HANDSHAKE_TIMEOUT.as_secs() - 1));
        assert_no_packets(&p.b_to_a);

        // Then B initiates, although it is not the initiator of the session.
        p.event_b(t.at(20 + NEW_HANDSHAKE_TIMEOUT.as_secs() + 1));
        p.assert_b_to_a([HandshakeInitiation]);

        p.recv_at_a(t.at(37));
        p.assert_a_to_b([HandshakeResponse]);
        p.recv_at_b(t.at(38));
        p.assert_b_to_a([TransportData]);
        p.recv_at_a(t.at(39));

        // The new session carries data in both directions.
        p.send_from_b(t.at(40), [packet(3)]);
        p.recv_at_a(t.at(40));
        p.assert_received_at_a([packet(3)]);
        p.send_from_a(t.at(41), [packet(4)]);
        p.assert_a_to_b([TransportData]);
        p.recv_at_b(t.at(41));
        p.assert_received_at_b([packet(4)]);
    }

    #[test]
    fn data_on_retired_session_starts_handshake() {
        use PacketMatcher::*;

        let t = TestClock::new();
        let mut p = established_pair(&t);

        // B retires the session while A still believes it is live (e.g. A's clock stopped while
        // it slept).
        p.b.peers.get_mut(&PeerId(1)).unwrap().session.deactivate();

        // A sends data on it. B cannot decrypt it, but initiates a handshake at once instead of
        // leaving A to notice after KEEPALIVE_TIMEOUT + REKEY_TIMEOUT.
        p.send_from_a(t.at(10), [packet(2)]);
        p.assert_a_to_b([TransportData]);
        p.recv_at_b(t.at(10));
        assert_no_packets(&p.received_at_b);
        p.assert_b_to_a([HandshakeInitiation]);

        // More data on the retired session while B's initiation is in flight starts nothing.
        p.send_from_a(t.at(11), [packet(3)]);
        p.recv_at_b(t.at(11));
        p.assert_b_to_a([HandshakeInitiation]);

        // The handshake completes and the new session carries data in both directions.
        p.recv_at_a(t.at(12));
        p.assert_a_to_b([HandshakeResponse]);
        p.recv_at_b(t.at(12));
        p.assert_b_to_a([TransportData]);
        p.recv_at_a(t.at(13));
        p.send_from_a(t.at(14), [packet(4)]);
        p.assert_a_to_b([TransportData]);
        p.recv_at_b(t.at(14));
        p.assert_received_at_b([packet(4)]);
        p.send_from_b(t.at(15), [packet(5)]);
        p.recv_at_a(t.at(15));
        p.assert_received_at_a([packet(5)]);
    }

    #[test]
    fn data_on_retired_session_is_rate_limited() {
        use PacketMatcher::*;

        let t = TestClock::new();
        let mut p = established_pair(&t);
        p.b.peers.get_mut(&PeerId(1)).unwrap().session.deactivate();

        // B's initiation is lost and abandoned.
        p.send_from_a(t.at(10), [packet(2)]);
        p.recv_at_b(t.at(10));
        p.assert_b_to_a([HandshakeInitiation]);
        p.drop_b_to_a();
        p.b.peers.get_mut(&PeerId(1)).unwrap().handshake.abandon();

        // Within REKEY_TIMEOUT of that initiation, stale data starts nothing.
        p.send_from_a(t.at(12), [packet(3)]);
        p.recv_at_b(t.at(12));
        assert_no_packets(&p.b_to_a);

        // After it, B initiates again.
        p.send_from_a(t.at(10 + HANDSHAKE_RETRY_TIMEOUT.as_secs() + 1), [packet(4)]);
        p.recv_at_b(t.at(10 + HANDSHAKE_RETRY_TIMEOUT.as_secs() + 1));
        p.assert_b_to_a([HandshakeInitiation]);
    }

    #[test]
    fn duplicate_initiation_is_answered_once() {
        use PacketMatcher::*;

        let t = TestClock::new();
        let mut p = EndpointPair::new();

        // A has no confirmed path to B, so its initiation travels both directly and through a
        // relay, and arrives twice.
        p.send_from_a(t.at(0), [packet(1)]);
        p.assert_a_to_b([HandshakeInitiation]);
        let copy = p.a_to_b.clone();
        p.recv_at_b(t.at(1));
        p.a_to_b.extend(copy);
        p.recv_at_b(t.at(1));

        // B answers only the first copy: a second answer would replace the session of the first,
        // which is the one A uses.
        p.assert_b_to_a([HandshakeResponse]);
        p.recv_at_a(t.at(2));
        p.recv_at_b(t.at(3));
        p.assert_received_at_b([packet(1)]);
    }

    #[test]
    fn removed_peer_forgets_retired_sessions() {
        let t = TestClock::new();
        let mut p = established_pair(&t);
        let recv_id = p.b.peers[&PeerId(1)].session.recv_id_for_test();
        p.b.peers.get_mut(&PeerId(1)).unwrap().session.deactivate();
        assert_eq!(p.b.state.ids.get_retired(&recv_id), Some(PeerId(1)));
        assert!(p.b.remove_peer(PeerId(1)));
        assert_eq!(p.b.state.ids.get_retired(&recv_id), None);
    }

    #[test]
    fn no_reply_rekey_cancelled_by_reply() {
        use PacketMatcher::*;

        let t = TestClock::new();
        let mut p = established_pair(&t);

        // A sends data at t=4, B's keepalive answers it at t=14.
        p.send_from_a(t.at(4), [packet(2)]);
        p.recv_at_b(t.at(5));
        p.assert_received_at_b([packet(2)]);
        p.event_b(t.at(14));
        p.assert_b_to_a([TransportData]);
        p.recv_at_a(t.at(14));

        // Past A's deadline for a reply, nothing happens.
        p.event_a(t.at(4 + NEW_HANDSHAKE_TIMEOUT.as_secs() + 1));
        assert_no_packets(&p.a_to_b);

        // Keepalives do not count as data: B's second keepalive (for packet(2)) does not arm the
        // timer at B.
        p.event_b(t.at(25));
        p.assert_b_to_a([TransportData]);
        p.drop_b_to_a();
        p.event_b(t.at(25 + NEW_HANDSHAKE_TIMEOUT.as_secs() + 1));
        assert_no_packets(&p.b_to_a);
    }

    #[test]
    fn no_reply_rekey_is_rate_limited() {
        use PacketMatcher::*;

        let t = TestClock::new();
        let mut p = established_pair(&t);
        // Exchange keepalives so that neither side has a timer pending.
        p.event_b(t.at(14));
        p.recv_at_a(t.at(14));
        p.event_a(t.at(25));
        p.assert_a_to_b([TransportData]);
        p.drop_a_to_b();

        // A sends data that is never answered.
        p.send_from_a(t.at(26), [packet(2)]);
        p.drop_a_to_b();

        // Shortly before the deadline A sent an initiation, which was then abandoned.
        let deadline = 26 + NEW_HANDSHAKE_TIMEOUT.as_secs();
        {
            let Endpoint { state, peers } = &mut p.a;
            let peer = peers.get_mut(&PeerId(1)).unwrap();
            peer.handshake
                .initiate(state, &peer.config, t.at(deadline - 2));
            peer.handshake.abandon();
        }

        // The deadline passes, but REKEY_TIMEOUT since the last initiation has not.
        p.event_a(t.at(deadline + 1));
        assert_no_packets(&p.a_to_b);

        // Once it has, A initiates.
        p.event_a(t.at(deadline - 2 + HANDSHAKE_RETRY_TIMEOUT.as_secs() + 1));
        p.assert_a_to_b([HandshakeInitiation]);
    }

    #[test]
    fn keepalive_rearms_after_firing_without_session() {
        use PacketMatcher::*;

        let t = TestClock::new();
        let mut p = established_pair(&t);
        p.event_b(t.at(14));
        p.drop_b_to_a();

        // Data reaches B shortly before its session expires (B created it at t=1), so the
        // keepalive fires after the session is gone.
        let expiry = 1 + SESSION_LIFETIME.as_secs();
        p.send_from_a(t.at(expiry - 3), [packet(2)]);
        // A's session is stale, so A also starts a rotation; lose that initiation.
        p.assert_a_to_b([TransportData, HandshakeInitiation]);
        p.a_to_b.truncate(1);
        p.recv_at_b(t.at(expiry - 2));
        p.assert_received_at_b([packet(2)]);
        p.event_b(t.at(expiry + 10));
        assert_no_packets(&p.b_to_a);

        // Let every pending handshake attempt at A run out.
        let quiet = expiry + 120;
        p.event_a(t.at(quiet));
        p.drop_a_to_b();
        assert!(!p.a.peers[&PeerId(1)].handshake.is_active());

        // A new session is established, with A sending data again.
        p.send_from_a(t.at(quiet), [packet(3)]);
        p.assert_a_to_b([HandshakeInitiation]);
        p.recv_at_b(t.at(quiet + 1));
        p.recv_at_a(t.at(quiet + 2));
        p.recv_at_b(t.at(quiet + 3));
        p.assert_received_at_b([packet(3)]);

        // B still answers received data with a keepalive.
        p.event_b(t.at(quiet + 3 + KEEPALIVE_TIMEOUT.as_secs() + 1));
        p.assert_b_to_a([TransportData]);
    }

    #[test]
    fn responder_timeout() {
        use PacketMatcher::*;

        let mut p = EndpointPair::new();
        let t = TestClock::new();

        // A initiates, B responds.
        p.send_from_a(t.at(0), [packet(1)]);
        p.assert_a_to_b([HandshakeInitiation]);
        p.recv_at_b(t.at(1));
        p.assert_b_to_a([HandshakeResponse]);
        p.drop_b_to_a();

        // A vanishes, never confirms the handshake.
        // After session timeout, B abandons handshake state.
        p.event_b(t.at(1 + SESSION_LIFETIME.as_secs() + 1));

        // B tries to send. Triggers a handshake initiation since there's no more handshake state.
        p.send_from_b(t.at(1 + SESSION_LIFETIME.as_secs() + 2), [packet(1)]);
        p.assert_b_to_a([HandshakeInitiation]);
    }

    #[test]
    fn responder_timeout_with_packets() {
        use PacketMatcher::*;

        let mut p = EndpointPair::new();
        let t = TestClock::new();

        // A initiates, B responds.
        p.send_from_a(t.at(0), [packet(1)]);
        p.assert_a_to_b([HandshakeInitiation]);
        p.recv_at_b(t.at(1));
        p.assert_b_to_a([HandshakeResponse]);
        p.drop_b_to_a();

        // A vanishes, never confirms the handshake.

        // B sends while handshake is still pending. Packet queued.
        p.send_from_b(t.at(2), [packet(2)]);
        assert_no_packets(&p.b_to_a);

        // Pending handshake expires.
        let expiry = 1 + SESSION_LIFETIME.as_secs();
        p.event_b(t.at(expiry + 1));
        assert_no_packets(&p.b_to_a);

        // Expire A's handshake, to get everything back into an idle state.
        p.event_a(t.at(expiry + 1));
        assert_no_packets(&p.a_to_b);

        // B sends again, becomes initiator for a full completed handshake.
        p.send_from_b(t.at(expiry + 2), [packet(3)]);
        p.recv_at_a(t.at(expiry + 3));
        p.recv_at_b(t.at(expiry + 4));
        p.assert_b_to_a([TransportData]);
        p.recv_at_a(t.at(expiry + 5));

        // Only the latest sent packet survives, packet(1) and packet(2) are lost.
        assert_no_packets(&p.received_at_b);
        p.assert_received_at_a([packet(3)]);
    }
}
