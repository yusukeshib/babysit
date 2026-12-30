//! Memory limits for sessions (Linux with a systemd user manager).
//!
//! A session's worker moves itself into a transient systemd scope of its own
//! before it starts the command, so the command and everything it starts
//! share one cgroup with `MemoryMax`. A command that outgrows the limit is
//! killed by the kernel inside that cgroup at once, instead of driving the
//! whole host into reclaim until the global OOM killer picks a victim (which
//! stalls every other process, the tailnet node of `babysit serve` included,
//! for minutes on a host without swap). The scope has `OOMPolicy=continue`, so
//! such a kill ends the command only: the worker records its exit as usual.
//!
//! The limit comes from [`ENV_VAR`]: unset means half of physical memory; a
//! size (`8G`, `512M`, bytes) or a percentage of physical memory (`75%`) sets
//! it; `off` disables it. Without `busctl` or a reachable user manager the
//! session runs without a limit, as before.
//!
//! The scopes share a slice ([`slice_name`]), whose `MemoryMax` limits what
//! all sessions of the user use together ([`TOTAL_ENV_VAR`], default
//! [`default_total`]). serve runs outside it, and watches it
//! ([`crate::memguard`]): the kernel alone kills only once no file memory is
//! left to drop, and stalls every session on the way there.
//!
//! The slice's limit belongs to the host, not to one session. A worker whose
//! environment sets the variable applies it; one without it leaves the limit
//! the slice has, and sets the default where there is none. systemd keeps the
//! limit until the user manager ends (a reboot), also while no session runs.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use crate::{Babysit, session};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The variable that sets the memory limit of each session.
pub const ENV_VAR: &str = "BABYSIT_MEMORY_MAX";

/// The variable that sets the memory limit of all sessions together.
pub const TOTAL_ENV_VAR: &str = "BABYSIT_MEMORY_MAX_TOTAL";

/// The variable that names another slice than [`SLICE`], so that tests do not
/// touch the limit of real sessions.
const SLICE_ENV_VAR: &str = "BABYSIT_MEMORY_SLICE";

/// The slice of the user manager that holds the scopes of all sessions.
const SLICE: &str = "babysit.slice";

/// Percentage of physical memory each session may use by default.
const DEFAULT_PERCENT: u64 = 50;

#[derive(Debug, PartialEq, Eq)]
enum Limit {
    Off,
    Bytes(u64),
    Percent(u64),
}

/// Parse a value of [`ENV_VAR`]; `None` if it is malformed.
fn parse(value: &str) -> Option<Limit> {
    let value = value.trim();
    if value.is_empty() {
        return Some(Limit::Percent(DEFAULT_PERCENT));
    }
    if ["off", "none", "infinity", "0"]
        .iter()
        .any(|off| value.eq_ignore_ascii_case(off))
    {
        return Some(Limit::Off);
    }
    if let Some(percent) = value.strip_suffix('%') {
        let percent: u64 = percent.trim().parse().ok()?;
        return (1..=100)
            .contains(&percent)
            .then_some(Limit::Percent(percent));
    }
    let (digits, shift) = match value.char_indices().last()? {
        (i, c) if c.is_ascii_alphabetic() => {
            let shift = match c.to_ascii_uppercase() {
                'K' => 10,
                'M' => 20,
                'G' => 30,
                'T' => 40,
                _ => return None,
            };
            (&value[..i], shift)
        }
        _ => (value, 0),
    };
    let number: u64 = digits.trim().parse().ok()?;
    let bytes = number.checked_mul(1u64 << shift)?;
    (bytes > 0).then_some(Limit::Bytes(bytes))
}

/// Resolve `limit` to bytes against `total` bytes of physical memory.
fn bytes(limit: &Limit, total: Option<u64>) -> Option<u64> {
    match *limit {
        Limit::Off => None,
        Limit::Bytes(bytes) => Some(bytes),
        Limit::Percent(percent) => {
            total.map(|total| (u128::from(total) * u128::from(percent) / 100) as u64)
        }
    }
}

/// A unit name for the scope of session `id`: systemd accepts ASCII letters,
/// digits and `:-_.\` in unit names.
fn scope_name(id: &str, pid: u32) -> String {
    let id: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("babysit-{id}-{pid}.scope")
}

/// The default of [`TOTAL_ENV_VAR`]: all of `total` bytes of physical memory
/// but an eighth (1 to 8 GiB, and never more than a quarter), which stays for
/// serve, the system and what else runs on the host.
fn default_total(total: u64) -> u64 {
    total - (total / 8).clamp(1 << 30, 8 << 30).min(total / 4)
}

/// The slice that holds the scopes of all sessions.
pub fn slice_name() -> String {
    std::env::var(SLICE_ENV_VAR)
        .ok()
        .filter(|name| name.len() > ".slice".len() && name.ends_with(".slice"))
        .unwrap_or_else(|| SLICE.into())
}

/// What this process's environment says about the limit of all sessions.
#[derive(Debug, PartialEq, Eq)]
enum Total {
    /// The session runs outside the slice.
    Off,
    /// The slice keeps the limit it has; without one it gets this.
    Unset(Option<u64>),
    Set(u64),
}

/// Resolve a value of [`TOTAL_ENV_VAR`] against `physical` memory. A
/// malformed one counts as unset and is returned as a problem.
fn total_limit(value: &str, physical: Option<u64>) -> (Total, Option<String>) {
    let unset = Total::Unset(physical.map(default_total));
    if value.trim().is_empty() {
        return (unset, None);
    }
    match parse(value) {
        Some(Limit::Off) => (Total::Off, None),
        Some(limit) => (bytes(&limit, physical).map_or(unset, Total::Set), None),
        None => (
            unset,
            Some(format!(
                "{TOTAL_ENV_VAR}={value:?} is not a size, a percentage or `off`; \
                 the limit of all sessions stays as it is"
            )),
        ),
    }
}

/// The limit to give the slice, if it is not the one it has (`memory.max`;
/// `None` for no limit).
fn slice_change(wanted: &Total, current: Option<u64>) -> Option<u64> {
    // The kernel rounds the limit down to pages.
    let same = |bytes: u64| current.is_some_and(|current| current >> 16 == bytes >> 16);
    match *wanted {
        Total::Set(bytes) if !same(bytes) => Some(bytes),
        Total::Unset(default) if current.is_none() => default,
        _ => None,
    }
}

/// The session id and worker pid in the name of a session's scope (see
/// [`scope_name`]).
pub fn scope_session(name: &str) -> Option<(&str, i32)> {
    let name = name.strip_prefix("babysit-")?.strip_suffix(".scope")?;
    let (id, worker) = name.rsplit_once('-')?;
    Some((id, worker.parse().ok()?))
}

/// Move this process (the worker of session `id`) into a scope of its own
/// with the session's memory limit, in the slice with the limit of all
/// sessions, before it starts the command. Best effort: a host without
/// `busctl` or a user manager runs the session without a limit. Returns a
/// problem worth a note on the session: a malformed variable.
#[cfg(target_os = "linux")]
pub fn confine_worker(id: &str) -> Option<String> {
    let physical = physical_memory();
    let value = std::env::var(ENV_VAR).unwrap_or_default();
    let (max, problem) = match parse(&value) {
        Some(limit) => (bytes(&limit, physical), None),
        None => (
            None,
            Some(format!(
                "{ENV_VAR}={value:?} is not a size, a percentage or `off`; \
                 the session runs without a memory limit of its own"
            )),
        ),
    };
    let value = std::env::var(TOTAL_ENV_VAR).unwrap_or_default();
    let (total, total_problem) = total_limit(&value, physical);
    let mut problems: Vec<String> = problem.into_iter().chain(total_problem).collect();
    // Nothing to limit, unless this process is inside another session's scope.
    let nested = || {
        let cgroup = own_cgroup()?;
        Some(
            cgroup
                .iter()
                .any(|part| part.to_str().is_some_and(|p| scope_session(p).is_some())),
        )
    };
    if (max.is_some() || total != Total::Off || nested() == Some(true))
        && let Some(cgroup) = enter_scope(id, max, total != Total::Off)
        && total != Total::Off
        && let Some(slice) = cgroup
            .parent()
            .filter(|parent| parent.ends_with(slice_name()))
    {
        problems.extend(limit_slice(slice, &total));
    }
    (!problems.is_empty()).then(|| problems.join("; "))
}

/// Move this process into a scope of its own with the memory limit `max`, in
/// the slice of all sessions or outside it. Returns the scope's cgroup.
#[cfg(target_os = "linux")]
fn enter_scope(id: &str, max: Option<u64>, in_slice: bool) -> Option<PathBuf> {
    let slice = slice_name();
    let pid = std::process::id().to_string();
    let scope = scope_name(id, std::process::id());
    let description = format!("babysit session {id}");
    let max = max.map(|max| max.to_string());
    let mut properties = vec![
        vec!["Description", "s", &description],
        vec!["PIDs", "au", "1", &pid],
        vec!["CollectMode", "s", "inactive-or-failed"],
    ];
    if let Some(max) = &max {
        properties.push(vec!["MemoryMax", "t", max]);
        properties.push(vec!["MemorySwapMax", "t", "0"]);
    }
    if in_slice {
        properties.push(vec!["Slice", "s", &slice]);
    }
    let start = |properties: &[Vec<&str>]| {
        let count = properties.len().to_string();
        let mut args = vec!["StartTransientUnit", "ssa(sv)a(sa(sv))", &scope, "fail"];
        args.push(&count);
        args.extend(properties.iter().flatten());
        args.push("0");
        call_manager(&args)
    };
    // systemd knows this property of scopes since version 253, and refuses
    // the whole call before.
    let mut with_policy = properties.clone();
    with_policy.push(vec!["OOMPolicy", "s", "continue"]);
    if !start(&with_policy) && !start(&properties) {
        return None;
    }
    // The call only queues a job: the manager moves this process into the
    // scope a moment later. A command started before that would stay outside
    // the limit, so wait for the move (briefly: a manager that never makes it
    // leaves the session without a limit).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let cgroup = own_cgroup().filter(|cgroup| cgroup.ends_with(&scope));
        if cgroup.is_some() || std::time::Instant::now() >= deadline {
            return cgroup;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Give the slice with cgroup `slice` the limit that `total` asks for, if it
/// is another one. Returns a problem worth a note on the session.
#[cfg(target_os = "linux")]
fn limit_slice(slice: &Path, total: &Total) -> Option<String> {
    slice_change(total, memory_max(slice))?;
    // One worker at a time looks and changes: one that found no limit must
    // not put the default over what another has just set.
    let _lock = lock_slice_limit();
    let max = slice_change(total, memory_max(slice))?;
    // The kernel would kill one process after the other until the sessions
    // fit into the new limit, which files in a tmpfs may never do.
    let stat = std::fs::read_to_string(slice.join("memory.stat")).unwrap_or_default();
    let held = held(&stat);
    if held >= max - crate::memguard::file_room(max) {
        return Some(format!(
            "the limit of all sessions stays as it is: they hold {} already, too much for {} \
             ({TOTAL_ENV_VAR}){}",
            gib(held),
            gib(max),
            shmem_remark(counter(&stat, "shmem").unwrap_or(0), max)
        ));
    }
    let value = max.to_string();
    let name = slice.file_name()?.to_str()?;
    let set = call_manager(&[
        "SetUnitProperties",
        "sba(sv)",
        name,
        "true",
        "2",
        "MemoryMax",
        "t",
        &value,
        "MemorySwapMax",
        "t",
        "0",
    ]);
    // systemd applies it a moment after its answer.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while set && std::time::Instant::now() < deadline {
        // Nothing left to change: it is in place.
        slice_change(&Total::Set(max), memory_max(slice))?;
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Some(format!(
        "could not limit the memory of all sessions to {} ({TOTAL_ENV_VAR})",
        gib(max)
    ))
}

/// A lock among the workers of this user, held until dropped.
#[cfg(target_os = "linux")]
fn lock_slice_limit() -> Option<nix::fcntl::Flock<std::fs::File>> {
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    let file = std::fs::File::create(dir.join("babysit-memory.lock")).ok()?;
    nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusive).ok()
}

/// Call a method of the systemd user manager; whether it succeeded.
#[cfg(target_os = "linux")]
fn call_manager(method_and_args: &[&str]) -> bool {
    use std::process::{Command, Stdio};
    Command::new("busctl")
        .args([
            "--user",
            "--quiet",
            "--timeout=5",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
        ])
        .args(method_and_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(target_os = "linux"))]
pub fn confine_worker(_id: &str) -> Option<String> {
    None
}

/// The directory of this process's cgroup (cgroup v2).
#[cfg(target_os = "linux")]
fn own_cgroup() -> Option<PathBuf> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::/"))?;
    Some(Path::new("/sys/fs/cgroup").join(path))
}

/// The memory of a cgroup that cannot be dropped, from its `memory.stat`:
/// processes' own, the kernel's, shared memory and tmpfs files.
pub fn held(stat: &str) -> u64 {
    ["anon", "shmem", "kernel_stack", "pagetables", "percpu"]
        .into_iter()
        .chain(["sock", "vmalloc", "slab_unreclaimable"])
        .filter_map(|key| counter(stat, key))
        .sum()
}

/// `memory.max` of a cgroup; `None` without a limit.
pub fn memory_max(cgroup: &Path) -> Option<u64> {
    let max = std::fs::read_to_string(cgroup.join("memory.max")).ok()?;
    max.trim().parse().ok()
}

/// The value of `key` in a cgroup file of `key value` lines.
pub fn counter(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        line.strip_prefix(key)?
            .strip_prefix(' ')?
            .trim()
            .parse()
            .ok()
    })
}

pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

/// What to say about `shmem` bytes in tmpfs files and shared
/// memory when all sessions together reached their limit `max`: ending
/// processes does not free files, and nobody would look for them.
pub fn shmem_remark(shmem: u64, max: u64) -> String {
    if shmem < max / 4 {
        return String::new();
    }
    format!(
        "; {} of it is shared memory or files in a tmpfs such as /tmp, which stay \
         until they are deleted",
        gib(shmem)
    )
}

/// How a note about memory begins (see [`note`]).
const NOTE: &str = "babysit: out of memory: ";

/// Say on session `id` that it lost processes for memory. Replaces an earlier
/// note of this kind and is added to any other.
pub async fn note(bs: &Babysit, id: &str, text: &str) {
    let old = session::read_note(bs, id).await.unwrap_or_default();
    let kept = match old.find(NOTE) {
        Some(at) => old[..at].trim_end_matches("; "),
        None => old.as_str(),
    };
    let separator = if kept.is_empty() { "" } else { "; " };
    let _ = session::write_note(bs, id, &format!("{kept}{separator}{NOTE}{text}")).await;
}

/// Watches a worker's own scope for processes the kernel killed for memory.
/// The kernel says so only in its log, and the command sees at most a child
/// that died of SIGKILL.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct KillWatch {
    scope: PathBuf,
    /// What the session's note says already. Locked while the note is
    /// written, so that a session does not finish before.
    noted: tokio::sync::Mutex<Kills>,
}

/// What the kernel counted.
#[derive(Debug, Clone, Copy, Default)]
struct Kills {
    /// Processes of the session killed for memory.
    kills: u64,
    /// Times the session found no memory within its own limit.
    session: u64,
    /// Times all sessions together did within theirs.
    total: u64,
}

impl Kills {
    fn read(scope: &Path) -> Self {
        let read = |path: PathBuf, key| {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            counter(&text, key).unwrap_or(0)
        };
        // The kills first: the reason of each is counted before it.
        let kills = read(scope.join("memory.events"), "oom_kill");
        let slice = scope.parent().unwrap_or(scope);
        Self {
            kills,
            session: read(scope.join("memory.events.local"), "oom"),
            total: read(slice.join("memory.events.local"), "oom"),
        }
    }
}

impl KillWatch {
    /// The watch of this process's scope; `None` when it has none.
    #[cfg(target_os = "linux")]
    pub fn new(id: &str) -> Option<Arc<Self>> {
        let scope = own_cgroup().filter(|c| c.ends_with(scope_name(id, std::process::id())))?;
        let noted = Kills::read(&scope).into();
        Some(Arc::new(Self { scope, noted }))
    }

    #[cfg(not(target_os = "linux"))]
    pub fn new(_id: &str) -> Option<Arc<Self>> {
        None
    }

    /// Note new kills on the session.
    pub async fn check(&self, bs: &Babysit, id: &str) {
        let now = Kills::read(&self.scope);
        let mut noted = self.noted.lock().await;
        if now.kills <= noted.kills {
            return;
        }
        let before = std::mem::replace(&mut *noted, now);
        let killed = match now.kills {
            1 => "a process".to_string(),
            n => format!("{n} processes"),
        };
        let slice = self.scope.parent().unwrap_or(&self.scope);
        let reason = match (memory_max(&self.scope), memory_max(slice)) {
            (Some(max), _) if now.session > before.session => {
                format!("the session reached its limit of {} ({ENV_VAR})", gib(max))
            }
            (_, Some(max)) if now.total > before.total => {
                let stat = std::fs::read_to_string(slice.join("memory.stat")).unwrap_or_default();
                format!(
                    "all sessions of this host together reached their limit of {} \
                     ({TOTAL_ENV_VAR}){}",
                    gib(max),
                    shmem_remark(counter(&stat, "shmem").unwrap_or(0), max)
                )
            }
            _ => "the host has no memory left".into(),
        };
        let text = format!("the kernel killed {killed} of this session: {reason}");
        note(bs, id, &text).await;
    }

    /// Note kills as they happen, for as long as the session runs.
    #[cfg(target_os = "linux")]
    pub async fn run(&self, bs: &Babysit, id: &str) {
        use tokio::io::{Interest, unix::AsyncFd};
        // The kernel signals changes of the file as priority events.
        let Ok(events) = std::fs::File::open(self.scope.join("memory.events")) else {
            return;
        };
        // SAFETY: the file is owned by the registration and never replaced.
        let events = unsafe { AsyncFd::register_with_interest(events, Interest::PRIORITY) };
        let Ok(events) = events else {
            return;
        };
        loop {
            let Ok(mut ready) = events.ready(Interest::PRIORITY).await else {
                return;
            };
            ready.clear_ready();
            self.check(bs, id).await;
            // A session at its limit changes the file all the time.
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn run(&self, _bs: &Babysit, _id: &str) {}
}

/// Make this process (a worker) one the kernel rather keeps than its command
/// when it kills for memory, or, with `false`, one like the command: what it
/// starts inherits that. Losing the worker ends the record of its session,
/// and frees next to nothing. Best effort.
pub fn keep_worker(keep: bool) {
    const PATH: &str = "/proc/self/oom_score_adj";
    /// The values of the worker and of the command.
    static VALUES: std::sync::OnceLock<Option<(i32, i32)>> = std::sync::OnceLock::new();
    let set = |value: i32| std::fs::write(PATH, value.to_string()).is_ok();
    let values = VALUES.get_or_init(|| {
        let given: i32 = std::fs::read_to_string(PATH).ok()?.trim().parse().ok()?;
        // A process may go down to what a privileged one gave it or its
        // ancestors: 100 below the value of what the user manager started, or
        // of the command of the session around this one, but not below that
        // of a login shell. The command goes up instead then.
        let lower = (given - 100).max(-1000);
        Some(if set(lower) {
            (lower, given)
        } else {
            (given, (given + 100).min(1000))
        })
    });
    if let Some((worker, command)) = *values {
        set(if keep { worker } else { command });
    }
}

/// Physical memory in bytes, from `/proc/meminfo`.
#[cfg(target_os = "linux")]
pub fn physical_memory() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kib.checked_mul(1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_values() {
        assert_eq!(parse(""), Some(Limit::Percent(DEFAULT_PERCENT)));
        assert_eq!(parse("off"), Some(Limit::Off));
        assert_eq!(parse("OFF"), Some(Limit::Off));
        assert_eq!(parse("0"), Some(Limit::Off));
        assert_eq!(parse("75%"), Some(Limit::Percent(75)));
        assert_eq!(parse("8G"), Some(Limit::Bytes(8 << 30)));
        assert_eq!(parse("512m"), Some(Limit::Bytes(512 << 20)));
        assert_eq!(parse("4096"), Some(Limit::Bytes(4096)));
        assert_eq!(parse("0%"), None);
        assert_eq!(parse("150%"), None);
        assert_eq!(parse("8X"), None);
        assert_eq!(parse("lots"), None);
        assert_eq!(parse("99999999999T"), None);
    }

    #[test]
    fn resolves_bytes() {
        assert_eq!(bytes(&Limit::Percent(50), Some(32 << 30)), Some(16 << 30));
        assert_eq!(bytes(&Limit::Percent(50), None), None);
        assert_eq!(bytes(&Limit::Bytes(7), None), Some(7));
        assert_eq!(bytes(&Limit::Off, Some(1)), None);
    }

    #[test]
    fn leaves_memory_for_the_host_by_default() {
        const G: u64 = 1 << 30;
        assert_eq!(default_total(2 * G), 2 * G - G / 2);
        assert_eq!(default_total(4 * G), 3 * G);
        assert_eq!(default_total(32 * G), 28 * G);
        assert_eq!(default_total(128 * G), 120 * G);
    }

    #[test]
    fn resolves_the_limit_of_all_sessions() {
        let physical = Some(32 << 30);
        let unset = || Total::Unset(Some(28 << 30));
        assert_eq!(total_limit("", physical), (unset(), None));
        assert_eq!(total_limit("off", physical), (Total::Off, None));
        assert_eq!(total_limit("8G", physical), (Total::Set(8 << 30), None));
        assert_eq!(total_limit("50%", physical), (Total::Set(16 << 30), None));
        assert_eq!(total_limit("50%", None), (Total::Unset(None), None));
        let (total, problem) = total_limit("lots", physical);
        assert_eq!(total, unset());
        assert!(problem.unwrap().contains(TOTAL_ENV_VAR));
    }

    /// A session that says nothing never changes the limit another one set.
    #[test]
    fn changes_the_slice_only_when_asked_or_unlimited() {
        let (a, b) = (1 << 30, 2 << 30);
        assert_eq!(slice_change(&Total::Unset(Some(a)), None), Some(a));
        assert_eq!(slice_change(&Total::Unset(Some(a)), Some(b)), None);
        assert_eq!(slice_change(&Total::Unset(None), None), None);
        assert_eq!(slice_change(&Total::Set(a), None), Some(a));
        assert_eq!(slice_change(&Total::Set(a), Some(b)), Some(a));
        assert_eq!(slice_change(&Total::Set(a + 1), Some(a)), None);
        assert_eq!(slice_change(&Total::Off, None), None);
    }

    #[test]
    fn reads_counters_by_their_whole_name() {
        let text = "oom 3\noom_kill 2\n";
        assert_eq!(counter(text, "oom"), Some(3));
        assert_eq!(counter(text, "oom_kill"), Some(2));
        assert_eq!(counter(text, "oo"), None);
    }

    #[tokio::test]
    async fn notes_keep_what_others_wrote() {
        let root = std::env::temp_dir().join(format!("babysit-memnote-{}", session::new_id()));
        let bs = Babysit::new(root.clone());
        note(&bs, "s", "one").await;
        assert_eq!(
            session::read_note(&bs, "s").await.unwrap(),
            format!("{NOTE}one")
        );
        session::write_note(&bs, "s", "look here").await.unwrap();
        note(&bs, "s", "two").await;
        note(&bs, "s", "three").await;
        assert_eq!(
            session::read_note(&bs, "s").await.unwrap(),
            format!("look here; {NOTE}three")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn names_scopes() {
        assert_eq!(
            scope_name("wait-devbox-1-d90f27", 42),
            "babysit-wait-devbox-1-d90f27-42.scope"
        );
        assert_eq!(scope_name("a b/c", 1), "babysit-a_b_c-1.scope");
        assert_eq!(scope_session("babysit-a-b-7.scope"), Some(("a-b", 7)));
        assert_eq!(scope_session("babysit-serve.service"), None);
        assert_eq!(scope_session("app-vim-7.scope"), None);
    }
}
