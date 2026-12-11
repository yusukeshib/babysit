//! How `babysit serve` notices that its tailnet node is broken although the
//! node still answers the health probe, and asks for the node to be rebuilt.
//!
//! tailscale-rs runs its runtime as kameo actors and never restarts an actor
//! that panics. After such a panic the node keeps answering lookups (so the
//! probe in `serve_node` passes) while part of it is dead: connections to
//! peers time out until serve is restarted. Two signals catch this:
//!
//! - any panic in the serve process ([`install_panic_hook`]), and
//! - repeated connection timeouts to peers ([`ConnectTimeouts`]).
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

/// Connection timeouts in a row before the node is rebuilt.
const TIMEOUTS_BEFORE_REBUILD: u32 = 2;

/// Consecutive connection timeouts to peers, across all peers. Any
/// successful connection resets the count.
///
/// A peer that is really unreachable must not make serve restart again and
/// again, so a timeout only counts towards a rebuild when
///
/// - the caller found nothing else to blame: control does not report the
///   peer offline, and the node itself answers the health probe (a node that
///   does not is restarted by the health check anyway), and
/// - this process has been up for `window`: every rebuild starts serve as a
///   fresh process with a fresh count, so this allows at most one rebuild
///   per `window`, even for a peer that control still shows online but that
///   never answers.
pub(super) struct ConnectTimeouts {
    started: Instant,
    window: Duration,
    consecutive: Mutex<u32>,
}

impl ConnectTimeouts {
    pub(super) fn new(started: Instant, window: Duration) -> Self {
        Self {
            started,
            window,
            consecutive: Mutex::new(0),
        }
    }

    pub(super) fn connected(&self) {
        *self.consecutive.lock().unwrap() = 0;
    }

    /// Count a timeout that the caller could not blame on anything else.
    /// Returns whether the node should be rebuilt now.
    pub(super) fn timed_out(&self, now: Instant) -> bool {
        let mut consecutive = self.consecutive.lock().unwrap();
        *consecutive = consecutive.saturating_add(1);
        *consecutive >= TIMEOUTS_BEFORE_REBUILD
            && now.saturating_duration_since(self.started) >= self.window
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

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

    #[test]
    fn two_timeouts_in_a_row_rebuild_after_the_window() {
        let started = Instant::now();
        let timeouts = ConnectTimeouts::new(started, 120 * SECOND);
        let later = started + 600 * SECOND;
        assert!(!timeouts.timed_out(later));
        assert!(timeouts.timed_out(later));
        assert!(timeouts.timed_out(later));
    }

    #[test]
    fn a_connection_resets_the_count() {
        let started = Instant::now();
        let timeouts = ConnectTimeouts::new(started, 120 * SECOND);
        let later = started + 600 * SECOND;
        assert!(!timeouts.timed_out(later));
        timeouts.connected();
        assert!(!timeouts.timed_out(later));
        timeouts.connected();
        assert!(!timeouts.timed_out(later));
        assert!(timeouts.timed_out(later));
    }

    /// A fresh process (every rebuild starts one) does not rebuild again
    /// within the window, however many timeouts it sees.
    #[test]
    fn no_rebuild_within_the_window() {
        let started = Instant::now();
        let timeouts = ConnectTimeouts::new(started, 120 * SECOND);
        for seconds in [1, 30, 60, 119] {
            assert!(!timeouts.timed_out(started + seconds * SECOND));
        }
        assert!(timeouts.timed_out(started + 120 * SECOND));
    }
}
