//! Keeps the sessions of a host running when their memory limit
//! ([`crate::memlimit::TOTAL_ENV_VAR`]) is reached: ends the largest process.
//!
//! The kernel enforces the limit of the slice, but kills only once it finds
//! nothing left to drop. On the way there it drops the programs' own code and
//! mapped files, which they read back from disk at once: every session
//! stands still, for as long as the memory grows slowly or not at all. And
//! once it kills, it may take the next largest process too, before the memory
//! of the first is back. So `babysit serve`, which runs outside the slice,
//! watches it and acts before the kernel has to, when
//!
//! - the memory that cannot be dropped leaves less than [`file_room`] for
//!   files, or
//! - it leaves less than twice that, the slice is full, and for
//!   [`STALL_TICKS`] seconds the programs kept reading back what had just been
//!   dropped.
//!
//! Memory pressure (PSI) does not show the stall: reading dropped file pages
//! back counts as waiting for I/O, and memory pressure stayed at 1 to 2 %
//! while the programs ran at a hundredth of their speed.
//!
//! The kernel's limit stays the backstop for memory that grows faster than
//! this looks, and for hosts without serve.

use crate::memlimit::{self, counter, gib};
use crate::{Babysit, session};
use anyhow::Result;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_millis(250);
/// The same once little is missing: memory can grow by some GiB a second.
const CLOSE_INTERVAL: Duration = Duration::from_millis(50);
/// Over which time the programs' stalls are measured.
const STALL_INTERVAL: Duration = Duration::from_secs(1);
/// For how many of these the programs must stall.
const STALL_TICKS: u32 = 10;
/// How long a killed process may take to end before the guard goes on
/// without it.
const END_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for memory that no process has any more.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(2);
/// How many kills in a row may free next to nothing before the guard stops.
const USELESS_KILLS: u32 = 2;

/// What is kept for files out of `max` bytes: an eighth, at most 4 GiB.
pub fn file_room(max: u64) -> u64 {
    (max / 8).min(4 << 30)
}

/// The slice's counters at one moment.
#[derive(Debug, Clone, Default)]
struct Sample {
    /// The limit in bytes.
    max: u64,
    /// Memory that cannot be dropped: processes', the kernel's, tmpfs files.
    held: u64,
    /// The part of `held` that is processes' own.
    anon: u64,
    /// The part of `held` that is shared memory and tmpfs files.
    shmem: u64,
    /// File memory that can be dropped, and the part mapped by processes.
    file: u64,
    mapped: u64,
    /// Times the slice ran into its limit.
    hits: u64,
    /// File pages read back after they had been dropped.
    refaults: u64,
    /// Page faults that had to read from disk.
    major_faults: u64,
    /// Microseconds in which some process waited for I/O, and for memory. A
    /// process can wait for both at once.
    io_wait: u64,
    memory_wait: u64,
}

impl Sample {
    fn read(slice: &Path) -> Option<Self> {
        let read = |name: &str| std::fs::read_to_string(slice.join(name)).ok();
        // A limit above physical memory limits nothing.
        let max = memlimit::memory_max(slice)?.min(memlimit::physical_memory()?);
        let stat = read("memory.stat")?;
        let held = memlimit::held(&stat);
        let stat = |key: &str| counter(&stat, key).unwrap_or(0);
        let shmem = stat("shmem");
        Some(Self {
            max,
            held,
            anon: stat("anon"),
            shmem,
            // `file` counts tmpfs files too, `file_mapped` mapped ones.
            file: stat("file").saturating_sub(shmem),
            mapped: stat("file_mapped"),
            hits: counter(&read("memory.events.local")?, "max")?,
            refaults: stat("workingset_refault_file"),
            major_faults: stat("pgmajfault"),
            io_wait: read("io.pressure").and_then(|p| waited(&p)).unwrap_or(0),
            memory_wait: read("memory.pressure")
                .and_then(|p| waited(&p))
                .unwrap_or(0),
        })
    }

    /// The held memory from which on a process is ended.
    fn level(&self) -> u64 {
        self.max - file_room(self.max)
    }

    /// Whether `held` is close to that.
    fn close(&self) -> bool {
        self.held >= self.level().saturating_sub(file_room(self.max))
    }

    /// Whether the memory of processes that have just ended (none of
    /// `processes` has it) makes enough room as soon as the kernel is done
    /// with it.
    fn is_being_freed(&self, processes: &[Process]) -> bool {
        let own: u64 = processes.iter().map(|p| p.own).sum();
        self.held.saturating_sub(self.anon.saturating_sub(own)) < self.level()
    }
}

/// The total of the `some` line of a pressure file, in microseconds.
fn waited(pressure: &str) -> Option<u64> {
    let some = pressure.lines().find(|line| line.starts_with("some "))?;
    some.rsplit_once("total=")?.1.trim().parse().ok()
}

/// A process in the slice.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Process {
    pid: i32,
    name: String,
    /// Its own memory: freed when it ends.
    own: u64,
    /// Shared memory and tmpfs files it maps: freed only if nothing else
    /// refers to them.
    shared: u64,
}

impl Process {
    fn read(pid: i32) -> Option<Self> {
        // The kernel may cut a name within a character.
        let status = std::fs::read(format!("/proc/{pid}/status")).ok()?;
        Self::parse(pid, &String::from_utf8_lossy(&status))
    }

    /// `None` for a process that has no memory (left).
    fn parse(pid: i32, status: &str) -> Option<Self> {
        let field = |key: &str| status.lines().find_map(|line| line.strip_prefix(key));
        let bytes = |key: &str| -> Option<u64> {
            let kib: u64 = field(key)?.split_whitespace().next()?.parse().ok()?;
            Some(kib << 10)
        };
        Some(Self {
            pid,
            name: field("Name:")?.trim().to_string(),
            own: bytes("RssAnon:")? + bytes("VmPTE:").unwrap_or(0),
            shared: bytes("RssShmem:").unwrap_or(0),
        })
    }

    fn size(&self, count_shared: bool) -> u64 {
        self.own + if count_shared { self.shared } else { 0 }
    }
}

/// Decides when to end a process and which.
#[derive(Debug)]
struct Guard {
    /// How long the programs have been stalling, in ticks.
    stalled: u32,
    /// Whether a process's shared memory counts for its size. It does until
    /// ending one did not free it.
    count_shared: bool,
    /// Kills in a row that freed next to nothing.
    useless: u32,
}

impl Guard {
    fn new() -> Self {
        Self {
            stalled: 0,
            count_shared: true,
            useless: 0,
        }
    }

    /// Whether what the sessions hold leaves too little room for files.
    fn too_full(&mut self, now: &Sample) -> bool {
        if now.held < now.level() {
            self.count_shared = true;
            self.useless = 0;
        }
        now.held >= now.level()
    }

    /// Whether the programs have been stalling for too long, given what
    /// changed from `old` to `new` within `elapsed` (a [`STALL_INTERVAL`]).
    fn stalling(&mut self, old: &Sample, new: &Sample, elapsed: Duration) -> bool {
        let grown = |field: fn(&Sample) -> u64| field(new).saturating_sub(field(old));
        // Reading big files again and again also reads back what was dropped,
        // and waits for the disk, but it is not what the programs run from:
        // that is mapped, and comes back by page faults.
        let faults = grown(|s| s.major_faults);
        let stalls = grown(|s| s.hits) > 0
            && new.close()
            && new.mapped >= new.file / 2
            && faults >= 20
            && grown(|s| s.refaults) >= faults / 2
            // Measured: 21 to 97 % while the programs ran at a tenth of
            // their speed or less.
            && u128::from(grown(|s| s.io_wait).max(grown(|s| s.memory_wait)))
                >= elapsed.as_micros() / 8;
        self.stalled = if stalls {
            (self.stalled + 1).min(STALL_TICKS)
        } else {
            self.stalled.saturating_sub(1)
        };
        stalls && self.stalled >= STALL_TICKS
    }

    /// The process to end: the largest. `None` when that does not help: when
    /// even ending all of them would leave too little room, when files left in
    /// a tmpfs take much of the slice and no process holds enough to make up
    /// for them (ending one small process after the other would free next to
    /// nothing), or when the last kills did not help.
    fn victim<'a>(&self, sample: &Sample, processes: &'a [Process]) -> Option<&'a Process> {
        let size = |p: &Process| p.size(self.count_shared);
        // Processes that share memory each count it, the slice only once.
        let own = processes
            .iter()
            .map(|p| p.own)
            .sum::<u64>()
            .min(sample.anon);
        let mapped: u64 = processes.iter().map(|p| p.shared).sum();
        let shared = if self.count_shared { mapped } else { 0 };
        let all = own + shared.min(sample.shmem);
        if self.useless >= USELESS_KILLS || sample.held.saturating_sub(all) >= sample.level() {
            return None;
        }
        let left_over = sample.shmem.saturating_sub(mapped);
        let worthwhile = if left_over >= sample.max / 4 {
            file_room(sample.max) / 4
        } else {
            1
        };
        processes
            .iter()
            .max_by_key(|p| size(p))
            .filter(|p| size(p) >= worthwhile)
    }

    /// Learn from the end of `victim`, which changed the held memory from
    /// `before` to `after`.
    fn ended(&mut self, victim: &Process, before: u64, after: u64) {
        self.stalled = 0;
        if before.saturating_sub(after) >= victim.size(self.count_shared) / 4 {
            self.useless = 0;
        } else if self.count_shared && victim.shared > victim.own {
            self.count_shared = false;
        } else {
            self.useless += 1;
        }
    }
}

/// The slice's directory below the user manager's.
fn slice_dir() -> PathBuf {
    let uid = nix::unistd::Uid::effective();
    PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
    ))
    .join(memlimit::slice_name())
}

/// The processes of all sessions in `slice`, without the workers: ending one
/// ends the record of its session, not the command that has the memory.
fn processes(slice: &Path) -> Vec<Process> {
    fn add(cgroup: &Path, worker: i32, found: &mut Vec<Process>) {
        let pids = std::fs::read_to_string(cgroup.join("cgroup.procs")).unwrap_or_default();
        found.extend(
            pids.lines()
                .filter_map(|pid| pid.parse().ok())
                .filter(|pid| ![worker, std::process::id() as i32].contains(pid))
                .filter_map(Process::read),
        );
        for entry in std::fs::read_dir(cgroup).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                add(&entry.path(), worker, found);
            }
        }
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(slice).into_iter().flatten().flatten() {
        if let Some((_, worker)) = entry.file_name().to_str().and_then(memlimit::scope_session) {
            add(&entry.path(), worker, &mut found);
        }
    }
    found
}

/// The cgroup of `pid`.
fn cgroup_of(pid: i32) -> Option<PathBuf> {
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::/"))?;
    Some(Path::new("/sys/fs/cgroup").join(path))
}

/// The session whose scope holds `cgroup`, if it is one of `bs`.
async fn session_of(bs: &Babysit, cgroup: &Path, slice: &Path) -> Option<String> {
    let scope = cgroup.strip_prefix(slice).ok()?.iter().next()?.to_str()?;
    let (id, worker) = memlimit::scope_session(scope)?;
    let meta = session::read_meta(bs, id).await.ok()?;
    (meta.babysit_pid == worker as u32).then(|| id.to_string())
}

/// A process that was sent SIGKILL.
struct Dying {
    victim: Process,
    /// What it is, for the log.
    what: String,
    pidfd: OwnedFd,
    since: Instant,
    /// The held memory before.
    held: u64,
}

impl Dying {
    fn has_ended(&self) -> bool {
        use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
        // The descriptor becomes readable when the process has ended.
        let mut fds = [PollFd::new(self.pidfd.as_fd(), PollFlags::POLLIN)];
        poll(&mut fds, PollTimeout::ZERO).is_ok_and(|ready| ready > 0)
    }
}

/// Send SIGKILL to `victim`. `None` if it is not what it was any more: it has
/// ended, left the sessions, or given back most of its memory. Returns a
/// descriptor of the process and its cgroup.
fn kill(victim: &Process, slice: &Path) -> std::io::Result<Option<(OwnedFd, PathBuf)>> {
    use nix::libc;
    // SAFETY: plain system calls; the descriptor is new and owned here.
    let pidfd = unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, victim.pid, 0);
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(libc::ESRCH) => Ok(None),
                _ => Err(error),
            };
        }
        OwnedFd::from_raw_fd(fd as i32)
    };
    // The descriptor pins the process: it cannot turn into another one
    // between these checks and the signal.
    let same = Process::read(victim.pid).is_some_and(|now| now.size(true) >= victim.size(true) / 2);
    let cgroup = cgroup_of(victim.pid).filter(|cgroup| cgroup.starts_with(slice));
    let Some(cgroup) = cgroup.filter(|_| same) else {
        return Ok(None);
    };
    // SAFETY: as above.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if sent < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Some((pidfd, cgroup)))
}

/// Watch the slice until cancelled. `log` gets a line for each thing done.
pub async fn run(bs: &Babysit, log: fn(String)) -> Result<()> {
    let slice = slice_dir();
    let mut guard = Guard::new();
    let mut old: Option<(Sample, Instant)> = None;
    let mut interval = INTERVAL;
    // The process killed last, until it is gone.
    let mut dying: Option<Dying> = None;
    // Processes that did not end when killed.
    let mut stuck: Vec<i32> = Vec::new();
    // Since when the guard has been waiting for the memory of ended processes.
    let mut releasing: Option<Instant> = None;
    // What the log says already, until there is room again.
    let mut said: Option<String> = None;
    loop {
        tokio::time::sleep(interval).await;
        // Without a session or a limit there is no slice to watch.
        let Some(new) = Sample::read(&slice) else {
            (guard, old, interval) = (Guard::new(), None, INTERVAL);
            continue;
        };
        interval = if new.close() {
            CLOSE_INTERVAL
        } else {
            INTERVAL
        };
        // Judge the memory again only without the killed process: until it is
        // gone, another one would be ended for the same bytes.
        if let Some(killed) = &dying {
            if killed.has_ended() {
                guard.ended(&killed.victim, killed.held, new.held);
            } else if killed.since.elapsed() < END_TIMEOUT {
                continue;
            } else {
                log(format!("memory: {} does not end", killed.what));
                stuck.push(killed.victim.pid);
            }
            (dying, old) = (None, None);
        }
        let (before, at) = old.get_or_insert_with(|| (new.clone(), Instant::now()));
        let mut stalling = false;
        if at.elapsed() >= STALL_INTERVAL {
            stalling = guard.stalling(before, &new, at.elapsed());
            (*before, *at) = (new.clone(), Instant::now());
        }
        let too_full = guard.too_full(&new);
        if !too_full && !stalling {
            releasing = None;
            if new.held < new.level() - file_room(new.max) / 4 {
                (said, stuck) = (None, Vec::new());
            }
            continue;
        }
        let mut found = processes(&slice);
        found.retain(|process| !stuck.contains(&process.pid));
        if too_full
            && new.is_being_freed(&found)
            && releasing.get_or_insert_with(Instant::now).elapsed() < RELEASE_TIMEOUT
        {
            continue;
        }
        let mut say = |line: String| {
            if said.as_ref() != Some(&line) {
                log(line.clone());
                said = Some(line);
            }
        };
        let limit = format!(
            "all sessions of this host together reached their limit of {} ({}){}",
            gib(new.max),
            memlimit::TOTAL_ENV_VAR,
            memlimit::shmem_remark(new.shmem, new.max)
        );
        let Some(victim) = guard.victim(&new, &found) else {
            say(format!(
                "memory: ending processes would not free enough: {limit}"
            ));
            continue;
        };
        let what = format!(
            "{} (pid {}, {})",
            victim.name,
            victim.pid,
            gib(victim.size(guard.count_shared))
        );
        // Looking at every process takes a moment.
        if too_full && Sample::read(&slice).is_none_or(|now| now.held < now.level()) {
            continue;
        }
        match kill(victim, &slice) {
            Ok(None) => {}
            Ok(Some((pidfd, cgroup))) => {
                dying = Some(Dying {
                    victim: victim.clone(),
                    what: what.clone(),
                    pidfd,
                    since: Instant::now(),
                    held: new.held,
                });
                // The disk may be slow now: do not wait for it.
                let (bs, slice) = (bs.clone(), slice.clone());
                tokio::spawn(async move {
                    let Some(id) = session_of(&bs, &cgroup, &slice).await else {
                        log(format!(
                            "memory: killed {what} of {}: {limit}",
                            cgroup.display()
                        ));
                        return;
                    };
                    log(format!("memory: killed {what} of session {id}: {limit}"));
                    let text = format!("killed {what} of this session: {limit}");
                    memlimit::note(&bs, &id, &text).await;
                });
            }
            // Never take a smaller one instead: the kernel's limit remains.
            Err(error) => say(format!("memory: cannot kill {what}: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: u64 = 1 << 20;

    /// A slice of 1000 MiB with `held` MiB held and the rest full of files.
    fn sample(held: u64, mapped: u64) -> Sample {
        Sample {
            max: 1000 * M,
            held: held * M,
            anon: held * M,
            file: (1000 - held) * M,
            mapped: mapped * M,
            ..Sample::default()
        }
    }

    /// `sample` one second later, with these counters grown.
    fn later(s: &Sample, hits: u64, refaults: u64, major_faults: u64, waited: u64) -> Sample {
        Sample {
            hits: s.hits + hits,
            refaults: s.refaults + refaults,
            major_faults: s.major_faults + major_faults,
            io_wait: s.io_wait + waited,
            memory_wait: s.memory_wait + waited / 40,
            ..s.clone()
        }
    }

    fn process(pid: i32, own: u64, shared: u64) -> Process {
        Process {
            pid,
            name: format!("p{pid}"),
            own: own * M,
            shared: shared * M,
        }
    }

    #[test]
    fn keeps_room_for_files() {
        assert_eq!(file_room(8 << 30), 1 << 30);
        assert_eq!(file_room(100 << 30), 4 << 30);
        // Up to 875 of 1000 MiB a full slice is only a full cache.
        let mut guard = Guard::new();
        assert!(!guard.too_full(&sample(870, 0)));
        assert!(guard.too_full(&sample(880, 0)));
    }

    /// Seconds until the guard wants room, with the counters of measured
    /// cases.
    fn ticks(s: Sample, refaults: u64, major_faults: u64, waited: u64) -> Option<u32> {
        let mut guard = Guard::new();
        let mut s = s;
        (1..=60).find(|_| {
            let next = later(&s, 300, refaults, major_faults, waited);
            let stalling = guard.stalling(&s, &next, STALL_INTERVAL);
            s = next;
            stalling
        })
    }

    #[test]
    fn a_lasting_stall_needs_room_and_heavy_reading_does_not() {
        // Programs reading their own mapped files back all the time.
        let stall = ticks(sample(800, 200), 9_728, 9_740, 700_000);
        assert_eq!(stall, Some(STALL_TICKS));
        // On another day the disk was faster.
        let stall = ticks(sample(800, 200), 5_157, 5_157, 210_000);
        assert_eq!(stall, Some(STALL_TICKS));
        // The same with less held memory: the files are the load.
        assert_eq!(ticks(sample(620, 380), 9_728, 9_740, 700_000), None);
        // Reading files larger than the room again and again.
        assert_eq!(ticks(sample(789, 2), 115_000, 44, 720_000), None);
        // Reading mapped files for the first time.
        assert_eq!(ticks(sample(800, 200), 0, 9_740, 700_000), None);
        // Reading back now and then, hardly waiting for it.
        assert_eq!(ticks(sample(800, 200), 300, 300, 30_000), None);
    }

    #[test]
    fn takes_the_largest_process() {
        let guard = Guard::new();
        let all = [process(1, 60, 0), process(2, 500, 0), process(3, 200, 0)];
        assert_eq!(guard.victim(&sample(880, 0), &all).unwrap().pid, 2);
        assert_eq!(guard.victim(&sample(880, 0), &[]), None);
    }

    /// Files in a tmpfs outlive every process: no kill makes room.
    #[test]
    fn spares_the_processes_when_ending_them_does_not_help() {
        let guard = Guard::new();
        let all = [process(1, 20, 0), process(2, 30, 0)];
        assert_eq!(guard.victim(&sample(950, 0), &all), None);
        assert_eq!(guard.victim(&sample(900, 0), &all).unwrap().pid, 2);
        // They take much of the slice: only a process that makes room counts.
        let files = Sample {
            shmem: 600 * M,
            ..sample(900, 0)
        };
        assert_eq!(guard.victim(&files, &all), None);
        let all = [process(1, 20, 0), process(2, 250, 0)];
        assert_eq!(guard.victim(&files, &all).unwrap().pid, 2);
        // Processes that share their memory do not hold it several times.
        let files = Sample {
            anon: 20 * M,
            ..files
        };
        let all = [process(1, 20, 0), process(2, 20, 0), process(3, 20, 0)];
        assert_eq!(guard.victim(&files, &all), None);
    }

    /// Whatever the reason is that kills free nothing, they end.
    #[test]
    fn stops_after_useless_kills() {
        let mut guard = Guard::new();
        let all = [process(1, 400, 0), process(2, 400, 0)];
        let s = sample(900, 0);
        for _ in 0..USELESS_KILLS {
            assert!(guard.victim(&s, &all).is_some());
            guard.ended(&all[0], 900 * M, 899 * M);
        }
        assert_eq!(guard.victim(&s, &all), None);
        guard.too_full(&sample(500, 0));
        assert!(guard.victim(&s, &all).is_some());
    }

    /// A stall that is over does not cost a process later.
    #[test]
    fn a_stall_that_ended_is_forgotten() {
        let mut guard = Guard::new();
        let mut s = sample(800, 200);
        for _ in 0..60 {
            let next = later(&s, 300, 9_728, 9_740, 700_000);
            guard.stalling(&s, &next, STALL_INTERVAL);
            s = next;
        }
        assert!(!guard.stalling(&s, &later(&s, 0, 0, 0, 0), STALL_INTERVAL));
    }

    /// A process that is ending has no memory in /proc any more, but the slice
    /// still has it. Another one must not end for it.
    #[test]
    fn waits_for_the_memory_of_ended_processes() {
        let full = Sample {
            anon: 850 * M,
            ..sample(900, 0)
        };
        assert!(full.is_being_freed(&[process(1, 60, 0)]));
        assert!(!full.is_being_freed(&[process(1, 60, 0), process(2, 780, 0)]));
        // Pages shared after a fork count for each process.
        assert!(!full.is_being_freed(&[process(1, 800, 0), process(2, 800, 0)]));
    }

    #[test]
    fn stops_counting_shared_memory_that_is_not_freed() {
        let mut guard = Guard::new();
        let all = [process(1, 10, 500), process(2, 300, 0)];
        let s = Sample {
            shmem: 500 * M,
            ..sample(890, 0)
        };
        assert_eq!(guard.victim(&s, &all).unwrap().pid, 1);
        // Freed: it was the process's alone.
        guard.ended(&all[0], 890 * M, 380 * M);
        assert!(guard.count_shared);
        // Not freed: another process or a file keeps it.
        guard.ended(&all[0], 890 * M, 880 * M);
        assert_eq!(guard.victim(&s, &all).unwrap().pid, 2);
        // Until there is room again.
        guard.too_full(&sample(500, 0));
        assert!(guard.count_shared);
    }

    #[test]
    fn parses_what_the_kernel_says() {
        let status = "Name:\tpython3\nVmRSS:\t 300 kB\nRssAnon:\t     200 kB\n\
                      RssFile:\t      60 kB\nRssShmem:\t      40 kB\nVmPTE:\t       8 kB\n";
        let process = Process::parse(7, status).unwrap();
        assert_eq!(process.name, "python3");
        assert_eq!((process.own, process.shared), (208 << 10, 40 << 10));
        assert_eq!(process.size(false), 208 << 10);
        // A zombie has no memory.
        assert_eq!(Process::parse(7, "Name:\tsh\nState:\tZ (zombie)\n"), None);
        let pressure = "some avg10=1.50 avg60=0.00 avg300=0.00 total=1234\n\
                        full avg10=0.00 avg60=0.00 avg300=0.00 total=99\n";
        assert_eq!(waited(pressure), Some(1234));
    }
}
