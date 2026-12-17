use alloc::collections::BTreeMap;

use bytes::Bytes;
use futures_util::Stream;
use tokio::io::{AsyncRead, AsyncReadExt};
use ts_control_serde::{MapRequest, MapResponse, PingRequest};
use ts_http_util::{BytesBody, ClientExt, Http2, ResponseExt};
use ts_packet::PacketMut;
use ts_packetfilter as pf;
use ts_packetfilter_state as pf_state;
use url::Url;

use crate::{DialPlan, NodeId, NodeStatus};

#[derive(Debug, thiserror::Error, Clone, Copy, Eq, PartialEq)]
pub enum MapStreamError {
    #[error("serialization error")]
    SerDe,
    #[error("unsuccessful HTTP request or upgrade")]
    Http,
    #[error("Network error")]
    NetworkError,
}

impl From<serde_json::Error> for MapStreamError {
    fn from(error: serde_json::Error) -> Self {
        tracing::error!(%error, "serialization error sending map request");
        MapStreamError::SerDe
    }
}

impl From<ts_http_util::Error> for MapStreamError {
    fn from(error: ts_http_util::Error) -> Self {
        tracing::error!(%error, "http error sending map request");

        if crate::http_error_is_recoverable(error) {
            MapStreamError::NetworkError
        } else {
            MapStreamError::Http
        }
    }
}

impl From<MapStreamError> for crate::Error {
    fn from(e: MapStreamError) -> Self {
        match e {
            MapStreamError::SerDe => crate::Error::Internal(
                crate::InternalErrorKind::SerDe,
                crate::Operation::MapRequest,
            ),
            MapStreamError::Http => {
                crate::Error::Internal(crate::InternalErrorKind::Http, crate::Operation::MapRequest)
            }
            MapStreamError::NetworkError => {
                crate::Error::NetworkError(crate::Operation::MapRequest)
            }
        }
    }
}

/// An update to the peers recorded in the netmap.
#[derive(Debug)]
pub enum PeerUpdate {
    /// Complete peer state.
    Full(Vec<crate::Node>),

    /// Delta update to the peer state.
    Delta {
        /// Peers with a few changed fields in the state.
        patch: Vec<crate::NodeUpdate>,
        /// Peers added to or completely changed in the state.
        upsert: Vec<crate::Node>,
        /// Peer [`NodeId`]s removed from the state.
        remove: Vec<NodeId>,
    },
}

/// The components of a packet filter update.
///
/// These can't be merged into a single map due to the update rules.
pub type FilterUpdate = (Option<pf::Ruleset>, BTreeMap<String, Option<pf::Ruleset>>);

/// An update to the netmap state produced from a mapresponse.
#[derive(Debug)]
pub struct StateUpdate {
    /// New derp map is available.
    pub derp: Option<crate::DerpMap>,
    /// New self-node.
    pub node: Option<crate::Node>,
    /// Updates to the set of peers in the netmap.
    pub peer_update: Option<PeerUpdate>,
    /// Send a ping request.
    pub ping: Option<PingRequest>,
    /// Update to the packet filter.
    pub packetfilter: Option<FilterUpdate>,
    /// This URL should be displayed to the user or opened in their browser automatically.
    pub pop_browser_url: Option<Url>,
    /// New dial plan sent by control.
    pub dial_plan: Option<DialPlan>,
}

/// How long a streaming map request may go without a map response before the stream counts
/// as dead. Control sends a keepalive response about once a minute on a stream that asked for
/// them (as [`MapRequestBuilder::as_stream`](crate::MapRequestBuilder::as_stream) does); the
/// Go client gives up after the same 120 s. Without it, a stream whose path died silently
/// looked open forever and the node never reconnected to control.
pub const MAP_RESPONSE_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(120);

/// Read a stream of netmap responses from `reader`, converting them into `StateUpdate`s.
///
/// The stream ends when a response does not arrive within [`MAP_RESPONSE_TIMEOUT`] of the
/// previous one.
pub fn map_stream(reader: impl AsyncRead + Unpin) -> impl Stream<Item = StateUpdate> {
    map_stream_within(reader, MAP_RESPONSE_TIMEOUT)
}

fn map_stream_within(
    reader: impl AsyncRead + Unpin,
    limit: core::time::Duration,
) -> impl Stream<Item = StateUpdate> {
    futures_util::stream::unfold((reader, limit), async |(mut reader, limit)| {
        let read = async {
            let msg_len = reader.read_u32_le().await.inspect_err(|e| {
                tracing::error!(error = %e, "could not read netmap length");
            })?;

            let mut buf = PacketMut::new(msg_len as usize);
            tracing::trace!(?msg_len, "reading netmap");

            reader.read_exact(buf.as_mut()).await.inspect_err(|e| {
                tracing::error!(error = %e, "could not read netmap");
            })?;
            Ok::<_, std::io::Error>((msg_len, buf))
        };
        let (msg_len, buf) = match tokio::time::timeout(limit, read).await {
            Ok(read) => read.ok()?,
            Err(_) => {
                tracing::error!(?limit, "no map response from control in time; ending the stream");
                return None;
            }
        };

        let map_response: MapResponse = serde_json::from_slice(buf.as_ref())
            .inspect_err(|e| {
                tracing::error!(error = %e, "deserializing netmap");
            })
            .ok()?;

        tracing::trace!(?msg_len, ?map_response);

        let packetfilter = packet_filter(&map_response);

        fn nonempty<T>(x: &Option<Vec<T>>) -> bool {
            x.as_ref().is_some_and(|x| !x.is_empty())
        }

        let peer_update = if let Some(full_map) = map_response.peers {
            Some(PeerUpdate::Full(full_map.iter().map(Into::into).collect()))
        } else if nonempty(&map_response.peers_removed)
            || nonempty(&map_response.peers_changed)
            || !map_response.peer_seen_change.is_empty()
            || !map_response.online_change.is_empty()
            || nonempty(&map_response.peers_changed_patch)
        {
            let mut updates: BTreeMap<NodeId, crate::NodeUpdate> = BTreeMap::new();
            for (id, seen) in map_response.peer_seen_change {
                let status = if seen {
                    // Not online, and no timestamp provided by control, so we have to estimate.
                    NodeStatus::new(Some(false), None)
                } else {
                    // We don't know whether the node is online or offline from this field.
                    NodeStatus::Unknown
                };
                updates
                    .entry(id)
                    .and_modify(|u| u.status = status)
                    .or_insert(crate::NodeUpdate {
                        id,
                        status,
                        ..Default::default()
                    });
            }

            for (id, online) in map_response.online_change {
                let status = NodeStatus::new(Some(online), None);
                updates
                    .entry(id)
                    .and_modify(|u| u.status = status)
                    .or_insert(crate::NodeUpdate {
                        id,
                        status,
                        ..Default::default()
                    });
            }

            let mut patches = map_response
                .peers_changed_patch
                .unwrap_or_default()
                .iter()
                .map(|x| (x.node_id, crate::NodeUpdate::from(x)))
                .collect();
            updates.append(&mut patches);

            Some(PeerUpdate::Delta {
                patch: updates.values().cloned().collect(),
                remove: map_response.peers_removed.unwrap_or_default(),
                upsert: map_response
                    .peers_changed
                    .unwrap_or_default()
                    .iter()
                    .map(Into::into)
                    .collect(),
            })
        } else {
            None
        };

        Some((
            StateUpdate {
                peer_update,
                node: map_response.node.as_ref().map(Into::into),
                derp: map_response
                    .derp_map
                    .as_ref()
                    .map(|x| crate::convert_derp_map(x).collect()),
                ping: map_response.ping_request,
                packetfilter,
                pop_browser_url: map_response.pop_browser_url.and_then(|u| {
                    u.parse()
                        .inspect_err(|e| tracing::error!(error = %e, "invalid pop browser url"))
                        .ok()
                }),
                dial_plan: map_response.control_dial_plan.map(Into::into),
            },
            (reader, limit),
        ))
    })
}

fn packet_filter(map_response: &MapResponse<'_>) -> Option<FilterUpdate> {
    if map_response.packet_filter.is_none() && map_response.packet_filters.is_empty() {
        return None;
    }

    Some((
        map_response
            .packet_filter
            .as_ref()
            .map(|x| pf_state::rules_to_pf(x).collect()),
        map_response
            .packet_filters
            .iter()
            .map(|(rule_name, rules)| {
                (
                    rule_name.to_string(),
                    rules
                        .as_ref()
                        .map(|x| Some(pf_state::rules_to_pf(x).collect()))
                        .unwrap_or_default(),
                )
            })
            .collect(),
    ))
}

/// Send a [`MapRequest`] on the given HTTP2 connection.
#[tracing::instrument(skip_all, fields(map_url = %url.as_str()))]
pub async fn send_map_request(
    map_request: MapRequest<'_>,
    url: &Url,
    http2_conn: &Http2<BytesBody>,
) -> Result<impl AsyncRead + 'static + use<>, MapStreamError> {
    tracing::debug!("sending map request to control server...");

    let body = if cfg!(debug_assertions) {
        serde_json::to_string_pretty(&map_request)?
    } else {
        serde_json::to_string(&map_request)?
    };
    tracing::trace!(
        %body,
        "sending map request"
    );

    let resp = http2_conn.post(url, None, Bytes::from(body).into()).await?;

    let status = resp.status();
    tracing::trace!(?status, "received map response");

    if !status.is_success() {
        tracing::error!(
            status = status.as_u16(),
            "failed to register map updates with unsuccessful HTTP status code"
        );
        return Err(MapStreamError::Http);
    }

    Ok(resp.into_read())
}

#[cfg(test)]
mod test {
    use core::time::Duration;

    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;

    use super::*;

    async fn send(server: &mut tokio::io::DuplexStream, body: &[u8]) {
        server.write_u32_le(body.len() as u32).await.unwrap();
        server.write_all(body).await.unwrap();
    }

    /// Keepalive responses keep the stream going; once control goes silent it ends, so the
    /// control runner reconnects.
    #[tokio::test]
    async fn the_stream_ends_when_control_goes_silent() {
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let stream = map_stream_within(client, Duration::from_millis(300));
        tokio::pin!(stream);

        let keepalives = tokio::spawn(async move {
            for _ in 0..5 {
                send(&mut server, br#"{"KeepAlive":true}"#).await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            // Silent from here on, without closing the connection.
            server
        });
        for _ in 0..5 {
            tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .expect("the stream ended while keepalives arrived");
        }
        let _server = keepalives.await.unwrap();
        let end = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("the stream did not end after control went silent");
        assert!(end.is_none());
    }
}
