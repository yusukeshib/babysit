use std::{
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use futures::FutureExt;
use kameo::{
    actor::{ActorRef, Spawn, WeakActorRef},
    error::ActorStopReason,
    message::{Context, Message},
};
use smol_str::SmolStr;
use tokio::sync::{Mutex, watch};
use ts_control::DerpRegion;
use ts_dataplane::async_tokio::{FromUnderlay, Rx, ToUnderlay, Tx};
use ts_derp::RegionId;
use ts_keys::NodeKeyPair;
use ts_packet::PacketMut;
use ts_transport::{BatchRecvIter, DynEndpoint, UnderlayTransport, UnderlayTransportId};

use crate::{
    Task,
    dataplane::{DataplaneActor, NewUnderlayTransport},
    derp_latency::DerpLatencyMeasurement,
    env::Env,
    multiderp::{Multiderp, SetRegionTransportId},
    peer_tracker::{PeerDb, PeerState},
    task::ErasedTask,
};

#[derive(Clone)]
pub struct Args {
    pub region_id: RegionId,
    pub region: DerpRegion,
    pub env: Env,
}

/// Single-region derp client.
pub struct Uniderp {
    /// Current state to spawn a runner task.
    ///
    /// Retained here because we may need to kill and restart the runner if we get updated region
    /// info.
    runner_state: Runner,

    /// The transport id this region is responsible for.
    transport_id: UnderlayTransportId,

    /// The task runner handling the transport for this region.
    task: ActorRef<ErasedTask>,

    home_derp_tx: watch::Sender<bool>,

    env: Env,
}

impl Uniderp {
    pub fn name(region_id: RegionId) -> SmolStr {
        smol_str::format_smolstr!("derp_region:{region_id}")
    }
}

#[kameo::messages]
impl Uniderp {
    #[message]
    pub fn transport_id(&self) -> Option<UnderlayTransportId> {
        Some(self.transport_id)
    }
}

async fn start_runner(mut runner: Runner) {
    runner.run().await;
}

impl kameo::Actor for Uniderp {
    type Args = Args;
    type Error = crate::Error;

    async fn on_start(args: Self::Args, slf: ActorRef<Self>) -> Result<Self, Self::Error> {
        let (home_derp_tx, home_derp_rx) = watch::channel(false);

        let (transport_id, from_dataplane, to_dataplane) = args
            .env
            .ask::<DataplaneActor, _>(Option::<SmolStr>::None, NewUnderlayTransport, true)
            .await?;

        args.env
            .ask::<Multiderp, _>(
                None,
                SetRegionTransportId(args.region_id, Some(transport_id)),
                true,
            )
            .await?;

        let runner = Runner {
            region_id: args.region_id,
            region: args.region,
            transport_id,
            peer_db: Arc::new(RwLock::new(None)),
            home_derp_rx,
            to_dataplane,
            keys: args.env.keys.node_keys.clone(),
            from_dataplane: Arc::new(Mutex::new(from_dataplane)),
            connect_timeout: CONNECT_TIMEOUT,
        };

        let task = Task::spawn_link(&slf, start_runner(runner.clone()).boxed()).await;

        args.env
            .subscribe::<Arc<ts_control::StateUpdate>>(&slf)
            .await?;
        args.env.subscribe::<Arc<PeerState>>(&slf).await?;
        args.env.subscribe::<DerpLatencyMeasurement>(&slf).await?;

        args.env
            .register(Some(Self::name(args.region_id)), &slf)
            .await?;

        Ok(Self {
            runner_state: runner,
            transport_id,
            home_derp_tx,
            task,
            env: args.env,
        })
    }

    async fn on_stop(
        &mut self,
        _: WeakActorRef<Self>,
        _: ActorStopReason,
    ) -> Result<(), Self::Error> {
        self.env
            .tell::<Multiderp, _>(
                None,
                SetRegionTransportId(self.runner_state.region_id, None),
            )
            .await?;

        Ok(())
    }
}

impl Message<Arc<ts_control::StateUpdate>> for Uniderp {
    type Reply = ();

    async fn handle(
        &mut self,
        msg: Arc<ts_control::StateUpdate>,
        ctx: &mut Context<Self, Self::Reply>,
    ) {
        let Some(derp) = &msg.derp else {
            return;
        };

        let Some(region) = derp.get(&self.runner_state.region_id) else {
            tracing::debug!(
                region_id = ?self.runner_state.region_id,
                "derp region disappeared from map, stopping"
            );
            ctx.stop();
            return;
        };

        if &self.runner_state.region == region {
            return;
        }

        tracing::debug!(id = %self.runner_state.region_id, "region changed, restarting task");
        self.runner_state.region = region.clone();

        self.task.unlink(ctx.actor_ref()).await;
        self.task.stop_gracefully().await.unwrap();
        self.task
            .wait_for_shutdown_with_result(|e| {
                if let Err(e) = e {
                    tracing::error!(error = ?e, "shutting down derp task on region update");
                }
            })
            .await;

        self.task = Task::spawn_link(
            ctx.actor_ref(),
            start_runner(self.runner_state.clone()).boxed(),
        )
        .await;
    }
}

impl Message<Arc<PeerState>> for Uniderp {
    type Reply = ();

    async fn handle(&mut self, msg: Arc<PeerState>, _ctx: &mut Context<Self, Self::Reply>) {
        let mut db = self.runner_state.peer_db.write().unwrap();
        *db = Some(msg.peers.clone());
    }
}

impl Message<DerpLatencyMeasurement> for Uniderp {
    type Reply = ();

    async fn handle(&mut self, msg: DerpLatencyMeasurement, _ctx: &mut Context<Self, Self::Reply>) {
        let Some(result) = msg.measurement.as_ref().first() else {
            tracing::trace!("received home derp measurement message but none was set");
            return;
        };

        self.home_derp_tx.send_if_modified(|x| {
            let new_val = result.id == self.runner_state.region_id;
            let changed = new_val != *x;
            *x = new_val;

            changed
        });
    }
}

#[derive(Clone)]
struct Runner {
    region_id: RegionId,
    region: DerpRegion,
    transport_id: UnderlayTransportId,
    home_derp_rx: watch::Receiver<bool>,
    to_dataplane: Tx<FromUnderlay>,
    from_dataplane: Arc<Mutex<Rx<ToUnderlay>>>,
    peer_db: Arc<RwLock<Option<Arc<PeerDb>>>>,
    keys: NodeKeyPair,
    /// [`CONNECT_TIMEOUT`], shorter in tests.
    connect_timeout: Duration,
}

/// What [`Runner::wait_for_activity`] waited for.
enum Activity {
    /// This region is the home region: stay connected even without traffic.
    Home,
    /// A packet to send through this region.
    Packet((DynEndpoint, Vec<PacketMut>)),
    /// The dataplane closed the queue of packets to send: the runner is done.
    QueueClosed,
}

/// How a DERP connection ended without an error.
enum Ended {
    /// Closed after [`Runner::INACTIVITY_TIMEOUT`] without traffic (not the home region).
    Idle,
    /// The dataplane closed the queue of packets to send: the runner is done.
    QueueClosed,
}

/// Delay before the first reconnect after a failed DERP connection.
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Reconnect delays double up to this.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Bound on dialing a region's server and the DERP handshake. A server that accepts the TCP
/// connection but never answers (or a path that dies meanwhile) held the runner forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Capped exponential backoff between failed DERP connections.
#[derive(Default)]
struct RetryDelay(Option<Duration>);

impl RetryDelay {
    fn next(&mut self) -> Duration {
        let delay = self
            .0
            .map_or(FIRST_RETRY_DELAY, |delay| (delay * 2).min(MAX_RETRY_DELAY));
        self.0 = Some(delay);
        delay
    }
}

impl Runner {
    const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(10);

    /// Run this region's DERP connection until the dataplane closes its queue.
    ///
    /// A failed connection (dial, handshake, send or receive) is retried after a capped
    /// exponential backoff: the home region reconnects at once, other regions on their next
    /// packet. Before, the first error ended this loop for good while the [`Uniderp`] actor and
    /// its transport stayed registered, so the region never reconnected and every peer homed
    /// there was reachable only over a direct path.
    #[tracing::instrument(skip_all, fields(region_id = %self.region_id))]
    async fn run(&mut self) {
        let mut retry = RetryDelay::default();

        loop {
            let pending = match self.wait_for_activity().await {
                Activity::Home => None,
                Activity::Packet(pending) => Some(pending),
                Activity::QueueClosed => return,
            };

            let mut received = false;
            let result = match self.connect(pending).await {
                Ok(transport) => self.run_transport(transport, &mut received).await,
                Err(e) => Err(e),
            };

            // A connection that got frames from the server worked; start the backoff over.
            if received {
                retry = RetryDelay::default();
            }

            match result {
                Ok(Ended::Idle) => {}
                Ok(Ended::QueueClosed) => return,
                Err(e) => {
                    let delay = retry.next();
                    tracing::warn!(
                        error = %e,
                        region_id = %self.region_id,
                        ?delay,
                        "derp connection failed; reconnecting"
                    );

                    if !self.drop_queued_for(delay).await {
                        return;
                    }
                }
            }
        }
    }

    /// Wait `delay`, dropping the packets queued for this region meanwhile (UDP may drop; a
    /// queue that kept them would deliver them stale). Returns `false` if the queue closed.
    async fn drop_queued_for(&mut self, delay: Duration) -> bool {
        let mut from_dataplane = self.from_dataplane.lock().await;
        let deadline = tokio::time::sleep(delay);
        tokio::pin!(deadline);
        let mut dropped = 0usize;

        loop {
            tokio::select! {
                _ = &mut deadline => break,

                from_net = from_dataplane.recv() => {
                    if from_net.is_none() {
                        return false;
                    }
                    dropped += 1;
                }
            }
        }

        tracing::trace!(dropped, "dropped packets queued while reconnecting");
        true
    }

    #[tracing::instrument(skip_all, level = "trace")]
    async fn wait_for_activity(&mut self) -> Activity {
        tracing::trace!("waiting for packet activity or for this to become home derp");

        let mut from_dataplane = self.from_dataplane.lock().await;

        while !*self.home_derp_rx.borrow_and_update() {
            tokio::select! {
                _ = self.home_derp_rx.changed() => {
                    tracing::trace!(is_home_derp = *self.home_derp_rx.borrow());
                },

                from_net = from_dataplane.recv() => {
                    tracing::trace!("received packet to send");
                    return from_net.map_or(Activity::QueueClosed, Activity::Packet);
                }
            }
        }

        Activity::Home
    }

    #[tracing::instrument(skip_all, level = "trace")]
    async fn connect(
        &self,
        pending: Option<(DynEndpoint, Vec<PacketMut>)>,
    ) -> Result<impl UnderlayTransport<Error = ts_derp::Error> + 'static, ts_derp::Error> {
        tracing::trace!("establishing derp connection");

        let transport = tokio::time::timeout(
            self.connect_timeout,
            ts_derp::DefaultClient::connect(&self.region.servers, &self.keys),
        )
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "connecting to the derp server timed out",
            )
        })??;

        if let Some((info, pending)) = pending {
            tracing::trace!("sending queued packet");
            transport.send([(info, pending)]).await?;
        }

        Ok(transport)
    }

    #[tracing::instrument(skip_all, fields(transport_id = ?self.transport_id), level = "trace")]
    async fn run_transport(
        &mut self,
        transport: impl UnderlayTransport<Error = ts_derp::Error>,
        received: &mut bool,
    ) -> Result<Ended, ts_derp::Error> {
        let mut last_activity = Instant::now();
        let mut from_dataplane = self.from_dataplane.lock().await;

        loop {
            let span = tracing::trace_span!("derp_loop");

            let inactivity_timeout =
                (!*self.home_derp_rx.borrow()).then(|| last_activity + Self::INACTIVITY_TIMEOUT);

            tokio::select! {
                from_derp = transport.recv() => {
                    last_activity = Instant::now();

                    for ret in from_derp.batch_iter() {
                        let (ep, pkts) = ret?;
                        *received = true;
                        let pkts = pkts.into_iter().collect::<Vec<_>>();

                        tracing::trace!(parent: &span, ?ep, len = pkts.len(), "packets from derp server");

                        let Ok(()) = self.to_dataplane.send((self.transport_id, ep, pkts)) else {
                            tracing::error!(parent: &span, "underlay receive channel closed");
                            break;
                        };
                    }
                },

                from_net = from_dataplane.recv() => {
                    last_activity = Instant::now();

                    let Some((ep, pkts)) = from_net else {
                        tracing::warn!(parent: &span, "transport queue closed");
                        return Ok(Ended::QueueClosed);
                    };

                    tracing::trace!(parent: &span, ?ep, packets = pkts.len(), "packets to derp server");

                    transport.send([(ep, pkts)]).await?;
                },

                _ = option_timeout(inactivity_timeout) => {
                    if !*self.home_derp_rx.borrow_and_update() {
                        tracing::trace!(parent: &span, "timed out and not home derp, closing derp conn");
                        return Ok(Ended::Idle);
                    }
                },

                _ = self.home_derp_rx.changed() => {
                    tracing::trace!(is_home_derp = *self.home_derp_rx.borrow());
                },
            }
        }
    }
}

async fn option_timeout(duration: Option<Instant>) {
    match duration {
        Some(dur) => tokio::time::sleep_until(dur.into()).await,
        None => core::future::pending().await,
    }
}

#[cfg(test)]
mod test {
    use core::{
        net::Ipv4Addr,
        num::NonZeroU32,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use ts_derp::{IpUsage, RegionInfo, ServerConnInfo, TlsValidationConfig};

    use super::*;

    #[test]
    fn retry_delay_doubles_up_to_the_cap() {
        let mut retry = RetryDelay::default();
        let delays: Vec<_> = (0..7).map(|_| retry.next().as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30]);
    }

    /// A local TCP server for one DERP region that counts its connections. It drops each one
    /// at once, or with `hold` keeps it open without ever answering.
    async fn server(hold: bool) -> (u16, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        tokio::spawn({
            let accepts = accepts.clone();
            async move {
                let mut held = Vec::new();
                loop {
                    let (conn, _) = listener.accept().await.unwrap();
                    accepts.fetch_add(1, Ordering::SeqCst);
                    if hold {
                        held.push(conn);
                    }
                }
            }
        });
        (port, accepts)
    }

    /// A runner for the home region served on `port`, the sender of its queue, and the sender
    /// of its home-region flag (a dropped one would make the runner spin).
    fn home_runner(
        port: u16,
        connect_timeout: Duration,
    ) -> (Runner, Tx<ToUnderlay>, watch::Sender<bool>) {
        let (home_tx, home_derp_rx) = watch::channel(true);
        let (to_dataplane, _from_runner) = tokio::sync::mpsc::unbounded_channel();
        let (to_runner, from_dataplane) = tokio::sync::mpsc::unbounded_channel();
        let runner = Runner {
            region_id: RegionId(NonZeroU32::new(1).unwrap()),
            region: DerpRegion {
                info: RegionInfo {
                    name: "test".into(),
                    code: "test".into(),
                    no_measure_no_home: false,
                },
                servers: vec![ServerConnInfo {
                    hostname: "localhost".into(),
                    ipv4: IpUsage::FixedAddr(Ipv4Addr::LOCALHOST),
                    ipv6: IpUsage::Disable,
                    tls_validation_config: TlsValidationConfig::CommonName {
                        common_name: "localhost".into(),
                    },
                    https_port: port,
                    stun_port: None,
                    stun_only: false,
                    supports_port_80: false,
                }],
            },
            transport_id: UnderlayTransportId(1),
            home_derp_rx,
            to_dataplane,
            from_dataplane: Arc::new(Mutex::new(from_dataplane)),
            peer_db: Arc::new(RwLock::new(None)),
            keys: NodeKeyPair::random(),
            connect_timeout,
        };
        (runner, to_runner, home_tx)
    }

    async fn wait_for_accepts(accepts: &AtomicUsize, n: usize, what: &str) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while accepts.load(Ordering::SeqCst) < n {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    /// A home region whose server drops every connection: the runner keeps reconnecting (it used
    /// to stop for good after the first error) and ends once the dataplane closes its queue.
    #[tokio::test]
    async fn runner_reconnects_after_errors_until_the_queue_closes() {
        let (port, accepts) = server(false).await;
        let (mut runner, to_runner, _home_tx) = home_runner(port, CONNECT_TIMEOUT);
        let run = tokio::spawn(async move { runner.run().await });

        // The first attempt is immediate, the second after FIRST_RETRY_DELAY.
        wait_for_accepts(
            &accepts,
            2,
            "the runner did not reconnect after a failed connection",
        )
        .await;
        assert!(!run.is_finished());

        drop(to_runner);
        tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("the runner did not stop after its queue closed")
            .unwrap();
    }

    /// A server that accepts the connection and then says nothing: the runner gives up on it
    /// after the connect timeout and connects again (it used to wait forever).
    #[tokio::test]
    async fn runner_reconnects_when_the_server_goes_silent() {
        let (port, accepts) = server(true).await;
        let (mut runner, _to_runner, _home_tx) = home_runner(port, Duration::from_millis(200));
        let run = tokio::spawn(async move { runner.run().await });

        wait_for_accepts(
            &accepts,
            2,
            "the runner did not reconnect after a server went silent",
        )
        .await;
        assert!(!run.is_finished());
        run.abort();
    }
}
