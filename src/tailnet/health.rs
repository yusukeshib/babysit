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
