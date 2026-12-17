use core::{fmt, time::Duration};

use crypto_box::aead::{Aead, AeadCore, AeadMutInPlace, OsRng};
use futures::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf},
    sync::Mutex,
    time::Instant,
};
use tokio_util::codec::{FramedRead, FramedWrite};
use ts_http_util::Client as _;
use ts_keys::{NodeKeyPair, NodePublicKey};
use ts_packet::PacketMut;
use ts_transport::{BatchRecvIter, BatchSendIter, DynEndpoint, UnderlayTransport};
use url::Url;

use crate::{
    Error, ServerConnInfo, frame,
    frame::{ClientInfo, FrameType, PeerGone, Ping, RawFrame, ServerInfo, ServerKey},
};

type DefaultIo = ts_http_util::Upgraded;

/// Type alias for the default derp client over upgraded HTTP on a tokio executor.
pub type DefaultClient = Client<DefaultIo>;

/// How long a connection may go without a frame from the server before it counts as dead.
///
/// The server sends a [`KeepAlive`](frame::KeepAlive) at least every
/// [`KEEP_ALIVE`](frame::KEEP_ALIVE) seconds, so this is two missed keepalives. Without it, a
/// connection whose path died silently (no reset, e.g. after the network changed under a
/// NAT) looked open forever, and peers could no longer reach this node through the server.
pub const SILENCE_LIMIT: Duration = Duration::from_secs(2 * frame::KEEP_ALIVE as u64);

/// Single-region DERP client.
pub struct Client<Io> {
    read_conn: Mutex<FramedRead<ReadHalf<Io>, frame::Codec>>,
    write_conn: Mutex<FramedWrite<WriteHalf<Io>, frame::Codec>>,
    /// When the last frame arrived from the server.
    last_frame: std::sync::Mutex<Instant>,
    /// See [`SILENCE_LIMIT`].
    silence_limit: Duration,
}

/// Establish and upgrade a http connection to the derp region.
#[tracing::instrument(skip_all, err)]
pub async fn connect<'c>(
    region: impl IntoIterator<Item = &'c ServerConnInfo>,
) -> Result<Option<DefaultIo>, Error> {
    let Some((conn, _, addr)) = crate::dial::dial_region_tls(region)
        .await
        .map_err(std::io::Error::other)?
    else {
        return Ok(None);
    };

    let url = Url::parse(&format!("https://{addr}/derp"))?;

    let client = ts_http_util::http1::connect(conn).await?;

    let resp = client
        .send(ts_http_util::make_upgrade_req(&url, "DERP", None)?)
        .await?;

    let upgraded = ts_http_util::do_upgrade(resp)
        .await
        .map_err(tokio::io::Error::other)
        .map_err(Error::from)?;

    Ok(Some(upgraded))
}

impl<Io> Client<Io>
where
    Io: AsyncRead + AsyncWrite,
{
    /// Perform a derp handshake over the given transport and return a [`Client`].
    #[tracing::instrument(skip_all)]
    pub async fn handshake(conn: Io, node_keypair: &NodeKeyPair) -> Result<Self, Error> {
        let (read_conn, write_conn) = tokio::io::split(conn);

        let mut fw = FramedWrite::new(write_conn, frame::Codec);
        let mut fr = FramedRead::new(read_conn, frame::Codec);

        let frame = fr.next().await.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "stream ended before server key",
            )
        })??;
        let (sk, _rest) = frame
            .get()
            .as_type::<ServerKey>()
            .ok_or_else(|| std::io::Error::other("initial message was not serverkey"))?;

        sk.validate()?;

        tracing::trace!(
            server_public_key = %sk.key,
            "derp server public key"
        );

        let (client_info, encrypted) = make_clientinfo(node_keypair, &sk.key)?;
        tracing::trace!(?client_info);

        fw.send((
            RawFrame::from_body(&client_info, encrypted.len())?,
            encrypted.as_ref(),
        ))
        .await?;

        tracing::trace!("sent client info");

        let frame = fr.next().await.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "stream ended before server info",
            )
        })??;
        let (si, payload) = frame
            .get()
            .as_type::<ServerInfo>()
            .ok_or_else(|| std::io::Error::other("frame was not serverinfo"))?;

        tracing::trace!(server_info = ?si, "got server info");

        let info = decrypt_server_info(node_keypair, sk, si, payload)?;
        tracing::trace!(server_info = ?info);

        Ok(Self::from_framed(fr, fw, SILENCE_LIMIT))
    }

    fn from_framed(
        read_conn: FramedRead<ReadHalf<Io>, frame::Codec>,
        write_conn: FramedWrite<WriteHalf<Io>, frame::Codec>,
        silence_limit: Duration,
    ) -> Self {
        Self {
            read_conn: Mutex::new(read_conn),
            write_conn: Mutex::new(write_conn),
            last_frame: std::sync::Mutex::new(Instant::now()),
            silence_limit,
        }
    }

    /// When the connection counts as dead unless a frame arrives first. Reads and writes
    /// both end with an error then: a write blocked on a dead connection would otherwise
    /// hold its caller as long as the kernel keeps retransmitting.
    fn deadline(&self) -> Instant {
        *self.last_frame.lock().unwrap() + self.silence_limit
    }

    fn silent(&self) -> Error {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "no frame from the derp server for {}s",
                self.silence_limit.as_secs_f32()
            ),
        )
        .into()
    }

    /// Send a message to a nodekey on the derp server.
    pub async fn send_one(&self, node_key: NodePublicKey, msg: &[u8]) -> Result<(), Error> {
        self.send_frame_with_extra(&frame::SendPacket { dest: node_key }, msg)
            .await
    }

    /// Send a frame to the derp server.
    pub async fn send_frame(
        &self,
        frame: &(impl frame::Body + zerocopy::IntoBytes + zerocopy::Immutable + Send),
    ) -> Result<(), Error> {
        self.send_frame_with_extra(frame, &[]).await
    }

    /// Send a frame to the derp server with the specified additional payload.
    pub async fn send_frame_with_extra(
        &self,
        frame: &(impl frame::Body + zerocopy::IntoBytes + zerocopy::Immutable + Send),
        additional_payload: &[u8],
    ) -> Result<(), Error> {
        let raw = RawFrame::from_body(frame, additional_payload.len())?;

        tokio::time::timeout_at(self.deadline(), async {
            let mut wr = self.write_conn.lock().await;
            wr.send((raw, additional_payload)).await
        })
        .await
        .map_err(|_| self.silent())??;

        Ok(())
    }

    /// Waits for a single data packet from a peer to arrive via this DERP server and returns it.
    /// DERP control messages (KeepAlive, Ping, etc) are handled inline and are not returned.
    pub async fn recv_one(&self) -> Result<(NodePublicKey, PacketMut), Error> {
        // DERP exchanges control messages (KeepAlives, Pings, etc) in-band with data messages
        // (SendPacket, RecvPacket, etc). The caller only cares about the payloads of data
        // messages, so we recv_one_raw() in a loop to handle any control messages while waiting
        // for data messages.

        loop {
            // The deadline does not restart when a caller drops this future and calls again
            // (as a select loop does whenever it sends).
            let frame = tokio::time::timeout_at(self.deadline(), async {
                let mut r = self.read_conn.lock().await;
                r.next().await
            })
            .await
            .map_err(|_| self.silent())?
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "derp stream ended")
            })??;
            *self.last_frame.lock().unwrap() = Instant::now();
            let frame = frame.get();

            match frame.header.typ {
                // TODO (dylan): handle other control message types
                // TODO (dylan): handle other data message types (ForwardPacket, etc)
                #[allow(deprecated)]
                FrameType::KeepAlive => {
                    // Every frame resets the deadline above.
                    tracing::trace!("received KeepAlive frame");
                }
                FrameType::Ping => {
                    let Some((&ping, _)) = frame.as_type::<Ping>() else {
                        tracing::warn!("ping frame was not ping");
                        continue;
                    };

                    tracing::trace!(payload = ?ping.payload, "ping");

                    let pong: frame::Pong = ping.into();
                    self.send_frame(&pong).await?;

                    tracing::trace!(payload = ?pong.payload, "pong");
                }
                FrameType::PeerGone => {
                    let (gone, _rest) = frame.as_type::<PeerGone>().unwrap();

                    tracing::debug!(
                        peer = %gone.key,
                        reason = %gone.reason()?,
                        "peer gone from derp server"
                    );
                }
                FrameType::RecvPacket => {
                    let (recv, payload) = frame.as_type::<frame::RecvPacket>().unwrap();

                    return Ok((recv.src, payload.into()));
                }
                t => {
                    return Err(Error::UnexpectedRecvFrameType(t));
                }
            }
        }
    }
}

impl Client<DefaultIo> {
    /// Connect to and handshake with the derp server with the given URL over HTTP.
    pub async fn connect<'c>(
        region: impl IntoIterator<Item = &'c ServerConnInfo>,
        node_keypair: &NodeKeyPair,
    ) -> Result<Self, Error> {
        let conn = connect(region).await?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "no server in the derp region could be dialed",
            )
        })?;

        Client::handshake(conn, node_keypair).await
    }
}

impl<Io> fmt::Debug for Client<Io> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<Io> fmt::Display for Client<Io> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Client").finish()
    }
}

fn make_clientinfo(
    node_keypair: &NodeKeyPair,
    server_key: &ts_keys::DerpServerPublicKey,
) -> Result<(ClientInfo, Vec<u8>), Error> {
    let cbox = crypto_box::SalsaBox::new(
        &server_key.to_crypto_box(),
        &node_keypair.private.to_crypto_box(),
    );
    let nonce = crypto_box::SalsaBox::generate_nonce(&mut OsRng);

    let json = serde_json::to_vec(&frame::ClientInfoPayload {
        can_ack_pings: false,
        is_prober: false,
        mesh_key: "none".to_string(),
        version: 2,
    })?;
    let encrypted = cbox
        .encrypt(&nonce, &json[..])
        .map_err(|_| frame::Error::EncryptionFailed)?;

    Ok((
        ClientInfo {
            key: node_keypair.public,
            nonce: nonce.into(),
        },
        encrypted,
    ))
}

fn decrypt_server_info(
    node_keypair: &NodeKeyPair,
    sk: &ServerKey,
    server_info: &ServerInfo,
    payload: &[u8],
) -> Result<frame::ServerInfoPayload, Error> {
    let mut payload = PacketMut::from(payload);

    let mut cbox = crypto_box::SalsaBox::new(
        &sk.key.to_crypto_box(),
        &node_keypair.private.to_crypto_box(),
    );
    cbox.decrypt_in_place(&server_info.nonce.into(), &[], &mut payload)
        .map_err(|e| frame::Error::DecryptionFailed(format!("err: {e}")))?;

    let sip = serde_json::from_slice::<frame::ServerInfoPayload>(payload.as_ref())?;
    if sip.version() != frame::PROTOCOL_VERSION {
        return Err(Error::UnsupportedProtocolVersion(
            sip.version(),
            frame::PROTOCOL_VERSION,
        ));
    }

    Ok(sip)
}

impl<Io> UnderlayTransport for Client<Io>
where
    Io: AsyncRead + AsyncWrite + Send,
{
    type Error = Error;

    async fn send(&self, packet_batch: impl BatchSendIter) -> Result<(), Self::Error> {
        for (ep, pkt) in packet_batch.batch_iter() {
            let Some(key) = ep.as_derp() else {
                tracing::warn!(?ep, "derp transport got wrong endpoint info type");
                continue;
            };

            for pkt in pkt {
                self.send_one(key, pkt.as_ref()).await?;
            }
        }

        Ok(())
    }

    async fn recv(&self) -> impl BatchRecvIter<Error = Self::Error> {
        [self
            .recv_one()
            .await
            .map(|(k, pkt)| (DynEndpoint::derp(k), [pkt]))]
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use tokio::io::DuplexStream;

    use super::*;

    /// A client over `io` without the handshake. The far end of `io` speaks the same framing,
    /// so a second one plays the server.
    fn over(io: DuplexStream, silence_limit: Duration) -> Client<DuplexStream> {
        let (read, write) = tokio::io::split(io);
        Client::from_framed(
            FramedRead::new(read, frame::Codec),
            FramedWrite::new(write, frame::Codec),
            silence_limit,
        )
    }

    fn timed_out(result: Result<impl fmt::Debug, Error>) -> bool {
        matches!(result, Err(Error::IoFailure(e)) if e.kind() == std::io::ErrorKind::TimedOut)
    }

    /// A server that stops sending (a path that died without a reset) fails the receive
    /// once the silence limit has passed, instead of leaving it waiting forever.
    #[tokio::test]
    async fn recv_fails_when_the_server_goes_silent() {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let client = over(ours, Duration::from_millis(200));
        let _server = theirs;

        let result = tokio::time::timeout(Duration::from_secs(5), client.recv_one())
            .await
            .expect("recv_one did not give up on a silent server");
        assert!(timed_out(result));
    }

    /// Keepalives keep a connection without traffic alive, and the limit counts from the
    /// last frame, also across receive calls that a caller dropped.
    #[tokio::test]
    async fn keepalives_keep_a_quiet_connection_alive() {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let client = over(ours, Duration::from_millis(300));
        let server = over(theirs, Duration::from_secs(60));
        let peer = NodeKeyPair::random().public;

        tokio::spawn(async move {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                #[allow(deprecated)]
                server.send_frame(&frame::KeepAlive).await.unwrap();
            }
            server
                .send_frame_with_extra(&frame::RecvPacket { src: peer }, b"hello")
                .await
                .unwrap();
            // Stay connected until the client is done.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        // A receive that a select loop drops does not restart the limit.
        assert!(
            tokio::time::timeout(Duration::from_millis(150), client.recv_one())
                .await
                .is_err()
        );
        let (src, packet) = tokio::time::timeout(Duration::from_secs(5), client.recv_one())
            .await
            .expect("recv_one hung")
            .expect("a connection with keepalives counted as dead");
        assert_eq!(src, peer);
        assert_eq!(packet.as_ref(), b"hello");
    }

    /// A write that cannot complete because the server stopped reading fails once nothing
    /// has arrived for the silence limit.
    #[tokio::test]
    async fn send_fails_when_the_server_goes_silent() {
        let (ours, theirs) = tokio::io::duplex(64);
        let client = over(ours, Duration::from_millis(200));
        let _server = theirs;
        let peer = NodeKeyPair::random().public;

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.send_one(peer, &[0; 4096]),
        )
        .await
        .expect("send_one did not give up on a silent server");
        assert!(timed_out(result));
    }
}
