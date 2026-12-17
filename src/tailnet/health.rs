//! How `babysit serve` notices that its tailnet node is broken although the
//! node still answers the health probe, and asks for the node to be rebuilt.
//!
//! tailscale-rs runs its runtime as kameo actors and never restarts an actor
//! that panics. After such a panic the node keeps answering lookups (so the
//! probe in `serve_node` passes) while part of it is dead: connections to
//! peers time out until serve is restarted. Two signals catch this:
//!
//! - any panic in the serve process ([`install_panic_hook`]), and
//! - connections to several peers that keep timing out
//!   ([`ConnectTimeouts`]).
//!
//! Both report to [`Degraded`]; serve then stops the node and starts itself
//! again as a fresh process, the same restart as for a node that stops
//! answering.

use super::serve::log;
use std::future::Future;
use std::panic::Location;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Why the running node must be rebuilt. The first report wins and stays:
/// serve restarts as a fresh process after it, so there is nothing to reset.
pub(super) struct Degraded {
    reason: watch::Sender<Option<String>>,
    panics: AtomicU64,
}

impl Degraded {
    pub(super) fn new() -> Self {
        Self {
            reason: watch::Sender::new(None),
            panics: AtomicU64::new(0),
        }
    }

    /// Ask for the node to be rebuilt. Synchronous and lock-light, so it can
    /// be called from the panic hook. Returns whether this was the first
    /// report.
    pub(super) fn report(&self, reason: impl Into<String>) -> bool {
        let reason = reason.into();
        self.reason.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(reason);
            true
        })
    }

    /// Record a panic (counted, and reported as the rebuild reason).
    fn record_panic(&self, location: Option<&Location<'_>>, message: Option<&str>) {
        self.panics.fetch_add(1, Ordering::Relaxed);
        self.report(panic_reason(location, message));
    }

    /// Panics recorded in this process.
    pub(super) fn panics(&self) -> u64 {
        self.panics.load(Ordering::Relaxed)
    }

    /// Resolves with the first reported reason (at once if one was already
    /// reported).
    pub(super) async fn wait(&self) -> String {
        let mut receiver = self.reason.subscribe();
        let reason = receiver
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|reason| reason.clone());
        match reason {
            Some(reason) => reason,
            // `self` owns the sender, so it cannot be closed while we wait.
            None => std::future::pending().await,
        }
    }
}

/// The rebuild reason for a panic.
fn panic_reason(location: Option<&Location<'_>>, message: Option<&str>) -> String {
    let location = location.map_or_else(|| "unknown location".into(), ToString::to_string);
    let message = message.unwrap_or("(non-string panic payload)");
    format!("tailnet runtime panicked: {location}: {message}")
}

/// Treat every panic in this process as a broken tailnet node.
///
/// serve's own code does not panic by design, so in practice every panic
/// comes from the tailnet runtime (the kameo actors of tailscale-rs). If a
/// panic did come from serve's own code, e.g. a per-connection exec task,
/// restarting serve is still harmless: sessions belong to their own workers
/// and survive it, and the client only sees its connection end.
///
/// The panic is logged in serve's timestamped format and then passed on to
/// the previous hook, which keeps the default output (and the backtrace when
/// `RUST_BACKTRACE` is set).
pub(super) fn install_panic_hook(degraded: Arc<Degraded>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info.location();
        let message = info.payload_as_str();
        log(format!(
            "panic at {}: {}",
            location.map_or_else(|| "unknown location".into(), ToString::to_string),
            message.unwrap_or("(non-string panic payload)")
        ));
        degraded.record_panic(location, message);
        previous(info);
    }));
}

/// Stop the node as soon as it is reported degraded, but not before the
/// process has been up for `min_uptime`.
///
/// A panic restarts serve promptly. The minimum uptime only bounds a restart
/// loop: if the runtime panicked on every start (say, a network where its
/// STUN probing always fails), serve would otherwise restart every few
/// seconds; with it, it restarts at most once per `min_uptime` and keeps
/// serving whatever still works in between.
pub(super) async fn run_until_degraded(
    node: impl Future<Output = anyhow::Error>,
    degraded: &Degraded,
    started: Instant,
    min_uptime: Duration,
) -> anyhow::Error {
    let degraded = async {
        let reason = degraded.wait().await;
        tokio::time::sleep_until((started + min_uptime).into()).await;
        anyhow::anyhow!(reason)
    };
    tokio::select! {
        error = node => error,
        error = degraded => error,
    }
}

/// How far a starting node has got, as the startup watchdog sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Startup {
    /// Authorized and listening on the tailnet.
    Up,
    /// Waiting for the user: a login (`babysit tailnet login`) or a new auth
    /// key. Restarting would not help and would only replace the login URL.
    WaitingForUser,
    /// Anything else: connecting to control, or authorized without a
    /// listener yet.
    Starting,
}

impl Startup {
    /// Classify serve's status (`auth` as in [`super::Status::auth`]).
    pub(super) fn of(listening: bool, auth: &str) -> Self {
        match (listening, auth) {
            (true, _) => Startup::Up,
            (false, "needs_login" | "key_rejected") => Startup::WaitingForUser,
            (false, _) => Startup::Starting,
        }
    }
}

/// Safety net for a node that never gets on the tailnet after a start (say,
/// a control connection that hangs inside the tailnet runtime): once it has
/// been [`Startup::Starting`] for `deadline` in a row, report it degraded so
/// serve restarts the same way as for any other broken node.
///
/// Time spent waiting for the user does not count, so a node that needs a
/// login keeps saying so instead of restarting. Returns once the node is up
/// or has been reported.
pub(super) async fn watch_startup(
    status: impl Fn() -> (Startup, String),
    degraded: &Degraded,
    deadline: Duration,
    interval: Duration,
) {
    let mut since = tokio::time::Instant::now();
    loop {
        tokio::time::sleep(interval).await;
        let now = tokio::time::Instant::now();
        let (startup, auth) = status();
        match startup {
            Startup::Up => return,
            Startup::WaitingForUser => since = now,
            Startup::Starting if now.duration_since(since) >= deadline => {
                let reason = format!(
                    "the node did not get on the tailnet within {}s (auth: {auth})",
                    deadline.as_secs()
                );
                if degraded.report(reason.clone()) {
                    log(format!("{reason}; restarting the node"));
                }
                return;
            }
            Startup::Starting => {}
        }
    }
}

/// How many different peers must have timed out, with no connection in
/// between, before the node is rebuilt.
const PEERS_BEFORE_REBUILD: usize = 2;

/// How long connections must have kept timing out, with no connection in
/// between, before the node is rebuilt. A peer that restarts (serve
/// re-executes itself in a few seconds) is reachable again well within it.
const TIMING_OUT_BEFORE_REBUILD: Duration = Duration::from_secs(60);

/// Connection timeouts to peers since the last connection that worked.
///
/// The node is rebuilt only when it, not a peer, is the likely cause: a node
/// whose runtime is partly dead times out every connection, to every peer,
/// for as long as it runs, and nobody can connect to it either. A peer that
/// is restarting or unreachable times out too, while control still reports
/// it online, and rebuilding this node for it would only cut every other
/// connection (and make the peers that dial this node time out in turn, and
/// rebuild themselves). So a timeout counts towards a rebuild only when
///
/// - the caller found nothing else to blame: control does not report the
///   peer offline, and the node itself answers the health probe (a node that
///   does not is restarted by the health check anyway),
///
/// and the node is rebuilt once, with no connection working in between
/// (an outgoing one, or an incoming one from a peer: either shows that the
/// node carries traffic),
///
/// - timeouts reached at least [`PEERS_BEFORE_REBUILD`] different peers,
/// - the first of them is at least [`TIMING_OUT_BEFORE_REBUILD`] old, and
/// - this process has been up for `window`: every rebuild starts serve as a
///   fresh process with a fresh count, so this allows at most one rebuild
///   per `window`.
pub(super) struct ConnectTimeouts {
    started: Instant,
    window: Duration,
    failing: Mutex<Option<Failing>>,
}

/// Timeouts since the last working connection.
struct Failing {
    since: Instant,
    peers: std::collections::HashSet<String>,
}

impl ConnectTimeouts {
    pub(super) fn new(started: Instant, window: Duration) -> Self {
        Self {
            started,
            window,
            failing: Mutex::new(None),
        }
    }

    /// A connection to or from a peer worked.
    pub(super) fn connected(&self) {
        *self.failing.lock().unwrap() = None;
    }

    /// Count a timeout connecting to `peer` that the caller could not blame
    /// on anything else. Returns whether the node should be rebuilt now.
    pub(super) fn timed_out(&self, peer: &str, now: Instant) -> bool {
        let mut failing = self.failing.lock().unwrap();
        let failing = failing.get_or_insert_with(|| Failing {
            since: now,
            peers: Default::default(),
        });
        failing.peers.insert(peer.to_owned());
        failing.peers.len() >= PEERS_BEFORE_REBUILD
            && now.saturating_duration_since(failing.since) >= TIMING_OUT_BEFORE_REBUILD
            && now.saturating_duration_since(self.started) >= self.window
    }
}

/// How long this node's own lookup may go unanswered before the node is
/// rebuilt. Control answers it, and control drops every node's connection at
/// once now and then (all hosts' lookups hung at the same second): the
/// runtime reconnects by itself, usually within a minute or two, and a
/// rebuilt node could not get on the tailnet before control is back anyway.
/// The bound is for a control connection that never recovers by itself.
pub(super) const CONTROL_GRACE: Duration = Duration::from_secs(5 * 60);

/// How long control may send nothing on the node's map stream before the
/// health check counts it as not answering. Control sends a keepalive about
/// once a minute, and the runtime itself reconnects after the same 120 s.
pub(super) const CONTROL_SILENCE: Duration = Duration::from_secs(120);

/// Whether control still talks to this node: its last map response
/// (`None`: none since the runtime's control connection last started) is at
/// most [`CONTROL_SILENCE`] old at `now`.
pub(super) fn control_heard(last_map_response: Option<Instant>, now: Instant) -> bool {
    last_map_response.is_some_and(|at| now.saturating_duration_since(at) <= CONTROL_SILENCE)
}

/// What a health check should do about whether control answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ControlVerdict {
    /// Nothing to do or log.
    Fine,
    /// The first unanswered lookup: log it, keep the node.
    Unanswered,
    /// Answered again after `for_` unanswered: log it.
    Recovered { for_: Duration },
    /// Unanswered for longer than the grace period: rebuild the node.
    Rebuild { for_: Duration },
}

/// Since when control has not answered the self-node lookup.
#[derive(Debug, Default)]
pub(super) struct ControlLookups {
    unanswered_since: Option<Instant>,
}

impl ControlLookups {
    /// Record the outcome of one lookup (`answered`) at `now`.
    pub(super) fn record(
        &mut self,
        answered: bool,
        now: Instant,
        grace: Duration,
    ) -> ControlVerdict {
        match (answered, self.unanswered_since) {
            (true, None) => ControlVerdict::Fine,
            (true, Some(since)) => {
                self.unanswered_since = None;
                ControlVerdict::Recovered {
                    for_: now.saturating_duration_since(since),
                }
            }
            (false, None) => {
                self.unanswered_since = Some(now);
                ControlVerdict::Unanswered
            }
            (false, Some(since)) => {
                let for_ = now.saturating_duration_since(since);
                if for_ >= grace {
                    ControlVerdict::Rebuild { for_ }
                } else {
                    ControlVerdict::Fine
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    /// A cached self node no longer counts: only a recent map response does.
    #[test]
    fn control_is_heard_only_through_recent_map_responses() {
        let t0 = Instant::now();
        assert!(!control_heard(None, t0));
        assert!(control_heard(Some(t0), t0 + 60 * SECOND));
        assert!(control_heard(Some(t0), t0 + CONTROL_SILENCE));
        assert!(!control_heard(Some(t0), t0 + CONTROL_SILENCE + SECOND));
    }

    /// A control outage is logged once, tolerated for the grace period, and
    /// its end is logged; only a longer one rebuilds the node.
    #[test]
    fn unanswered_control_lookups_rebuild_only_after_the_grace() {
        let grace = 300 * SECOND;
        let t0 = Instant::now();
        let mut lookups = ControlLookups::default();
        assert_eq!(lookups.record(true, t0, grace), ControlVerdict::Fine);
        assert_eq!(lookups.record(false, t0, grace), ControlVerdict::Unanswered);
        assert_eq!(
            lookups.record(false, t0 + 60 * SECOND, grace),
            ControlVerdict::Fine
        );
        assert_eq!(
            lookups.record(true, t0 + 90 * SECOND, grace),
            ControlVerdict::Recovered { for_: 90 * SECOND }
        );
        assert_eq!(
            lookups.record(true, t0 + 91 * SECOND, grace),
            ControlVerdict::Fine
        );

        let t1 = t0 + 100 * SECOND;
        assert_eq!(lookups.record(false, t1, grace), ControlVerdict::Unanswered);
        assert_eq!(
            lookups.record(false, t1 + grace, grace),
            ControlVerdict::Rebuild { for_: grace }
        );
    }

    #[tokio::test]
    async fn a_report_stops_the_node_with_its_reason() {
        let degraded = Degraded::new();
        let started = Instant::now();
        let stop = run_until_degraded(std::future::pending(), &degraded, started, Duration::ZERO);
        let report = async {
            tokio::task::yield_now().await;
            degraded.report("tailnet runtime panicked: a.rs:1:2: boom");
            degraded.report("a later reason");
            std::future::pending::<()>().await
        };
        let error = tokio::time::timeout(5 * SECOND, async {
            tokio::select! {
                error = stop => error,
                _ = report => unreachable!(),
            }
        })
        .await
        .expect("the node was not stopped");
        assert_eq!(
            error.to_string(),
            "tailnet runtime panicked: a.rs:1:2: boom"
        );
    }

    #[tokio::test]
    async fn an_earlier_report_stops_the_node_at_once() {
        let degraded = Degraded::new();
        degraded.report("before the node started");
        let error = tokio::time::timeout(
            5 * SECOND,
            run_until_degraded(
                std::future::pending(),
                &degraded,
                Instant::now(),
                Duration::ZERO,
            ),
        )
        .await
        .expect("the node was not stopped");
        assert_eq!(error.to_string(), "before the node started");
    }

    #[tokio::test]
    async fn the_node_error_wins_when_it_stops_first() {
        let degraded = Degraded::new();
        let error = run_until_degraded(
            async { anyhow::anyhow!("node died") },
            &degraded,
            Instant::now(),
            Duration::ZERO,
        )
        .await;
        assert_eq!(error.to_string(), "node died");
    }

    #[tokio::test]
    async fn a_report_waits_for_the_minimum_uptime() {
        let degraded = Degraded::new();
        degraded.report("panicked");
        let started = Instant::now();
        let min_uptime = Duration::from_millis(300);
        let error =
            run_until_degraded(std::future::pending(), &degraded, started, min_uptime).await;
        assert!(started.elapsed() >= min_uptime);
        assert_eq!(error.to_string(), "panicked");
    }

    #[test]
    fn panic_reasons_name_the_location_and_message() {
        let location = Location::caller();
        assert_eq!(
            panic_reason(Some(location), Some("boom")),
            format!("tailnet runtime panicked: {location}: boom")
        );
        assert_eq!(
            panic_reason(None, None),
            "tailnet runtime panicked: unknown location: (non-string panic payload)"
        );
    }

    /// A panic anywhere in the process (here a spawned task, as the tailnet
    /// actors are) reports the node degraded. The hook is process-wide, so
    /// the test restores the previous one afterwards.
    #[tokio::test]
    async fn a_panic_reports_the_node_degraded() {
        let saved = std::panic::take_hook();
        let degraded = Arc::new(Degraded::new());
        install_panic_hook(degraded.clone());
        let task = tokio::spawn(async { panic!("actor {} failed", 7) });
        let joined = task.await;
        std::panic::set_hook(saved);
        assert!(joined.unwrap_err().is_panic());
        assert!(degraded.panics() >= 1);
        let reason = tokio::time::timeout(5 * SECOND, degraded.wait())
            .await
            .expect("the panic was not reported");
        // Another test panicking concurrently could win the report; this
        // one's own panic is the usual case.
        assert!(reason.starts_with("tailnet runtime panicked: "), "{reason}");
    }

    #[test]
    fn startup_phases_follow_the_status() {
        assert_eq!(Startup::of(true, "authorized"), Startup::Up);
        assert_eq!(Startup::of(false, "needs_login"), Startup::WaitingForUser);
        assert_eq!(Startup::of(false, "key_rejected"), Startup::WaitingForUser);
        assert_eq!(Startup::of(false, "connecting"), Startup::Starting);
        assert_eq!(Startup::of(false, "authorized"), Startup::Starting);
    }

    /// Runs the watchdog against a status that `phases` changes over (fake)
    /// time: `(seconds after start, phase)`, each phase holding until the
    /// next. Returns the reported reason and when, if the watchdog fired.
    async fn watchdog_with(phases: &[(u64, Startup)]) -> Option<(String, Duration)> {
        let start = tokio::time::Instant::now();
        let degraded = Degraded::new();
        let status = || {
            let elapsed = start.elapsed();
            let phase = phases
                .iter()
                .rev()
                .find(|(at, _)| elapsed >= Duration::from_secs(*at))
                .map_or(Startup::Starting, |(_, phase)| *phase);
            (phase, "connecting".to_string())
        };
        let watch = watch_startup(status, &degraded, 120 * SECOND, 5 * SECOND);
        if tokio::time::timeout(3600 * SECOND, watch).await.is_err() {
            panic!("the watchdog neither returned nor fired within an hour");
        }
        let fired = start.elapsed();
        let reason = degraded.reason.borrow().clone();
        reason.map(|reason| (reason, fired))
    }

    /// A node that stays off the tailnet (e.g. started while offline and
    /// never reconnecting) is restarted after the deadline, not before.
    #[tokio::test(start_paused = true)]
    async fn the_watchdog_restarts_a_node_that_never_comes_up() {
        let (reason, fired) = watchdog_with(&[]).await.expect("no restart");
        assert_eq!(
            reason,
            "the node did not get on the tailnet within 120s (auth: connecting)"
        );
        assert!(fired >= 120 * SECOND && fired <= 125 * SECOND, "{fired:?}");
    }

    /// A node that comes up in time (the network came back and the runtime
    /// reconnected) is left alone.
    #[tokio::test(start_paused = true)]
    async fn the_watchdog_leaves_a_node_that_comes_up_alone() {
        assert_eq!(watchdog_with(&[(90, Startup::Up)]).await, None);
    }

    /// A node waiting for a login keeps waiting: the watchdog never restarts
    /// it, however long the login takes.
    #[tokio::test(start_paused = true)]
    async fn the_watchdog_does_not_loop_on_a_login() {
        let result = tokio::time::timeout(
            3000 * SECOND,
            watchdog_with(&[(0, Startup::WaitingForUser)]),
        )
        .await;
        assert!(
            result.is_err(),
            "the watchdog acted on a node waiting for a login"
        );
    }

    /// After the login the node gets the full deadline again.
    #[tokio::test(start_paused = true)]
    async fn the_deadline_restarts_after_a_login() {
        let (_, fired) = watchdog_with(&[(0, Startup::WaitingForUser), (600, Startup::Starting)])
            .await
            .expect("no restart");
        // The last check that saw the login wait was at 595 s.
        assert!(fired >= 715 * SECOND && fired <= 725 * SECOND, "{fired:?}");
    }

    /// Timeouts to several peers that last a minute, with nothing working
    /// in between, rebuild the node.
    #[test]
    fn timeouts_to_two_peers_for_a_minute_rebuild() {
        let started = Instant::now();
        let timeouts = ConnectTimeouts::new(started, 120 * SECOND);
        let at = |seconds: u32| started + (600 + seconds) * SECOND;
        assert!(!timeouts.timed_out("a", at(0)));
        assert!(!timeouts.timed_out("b", at(15)));
        assert!(!timeouts.timed_out("a", at(59)));
        assert!(timeouts.timed_out("a", at(60)));
    }

    /// One peer that keeps timing out (restarting, or unreachable although
    /// control reports it online) never rebuilds this node.
    #[test]
    fn one_peer_never_rebuilds() {
        let started = Instant::now();
        let timeouts = ConnectTimeouts::new(started, 120 * SECOND);
        for seconds in (600..1800).step_by(15) {
            assert!(!timeouts.timed_out("a", started + seconds * SECOND));
        }
    }

    /// Peers that restart together (as after a network blip) are back well
    /// within the minute; their timeouts alone do not rebuild this node.
    #[test]
    fn several_peers_briefly_do_not_rebuild() {
        let started = Instant::now();
        let timeouts = ConnectTimeouts::new(started, 120 * SECOND);
        let at = |seconds: u32| started + (600 + seconds) * SECOND;
        for (peer, seconds) in [("a", 0), ("b", 1), ("c", 2), ("a", 16), ("b", 17)] {
            assert!(!timeouts.timed_out(peer, at(seconds)));
        }
    }

    /// Any connection that works, outgoing or incoming, starts over.
    #[test]
    fn a_connection_resets() {
        let started = Instant::now();
        let timeouts = ConnectTimeouts::new(started, 120 * SECOND);
        let at = |seconds: u32| started + (600 + seconds) * SECOND;
        assert!(!timeouts.timed_out("a", at(0)));
        assert!(!timeouts.timed_out("b", at(30)));
        timeouts.connected();
        assert!(!timeouts.timed_out("a", at(60)));
        assert!(!timeouts.timed_out("b", at(90)));
        assert!(timeouts.timed_out("b", at(120)));
    }

    /// A fresh process (every rebuild starts one) does not rebuild again
    /// within the window, however many timeouts it sees.
    #[test]
    fn no_rebuild_within_the_window() {
        let started = Instant::now();
        let timeouts = ConnectTimeouts::new(started, 120 * SECOND);
        for (peer, seconds) in [("a", 1), ("b", 30), ("a", 61), ("b", 119)] {
            assert!(!timeouts.timed_out(peer, started + seconds * SECOND));
        }
        assert!(timeouts.timed_out("a", started + 120 * SECOND));
    }
}
