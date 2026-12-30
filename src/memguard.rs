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
//! - it takes more than half of the limit, the slice is full, and for
//!   [`STALL_TICKS`] seconds the programs mostly waited to read back what had
//!   just been dropped.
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
/// How long a killed process may take to end before the log says so.
const END_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for memory that no process has any more.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(2);

/// What is kept for files out of `max` bytes: an eighth, at most 4 GiB.
fn file_room(max: u64) -> u64 {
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
    /// Microseconds in which some process waited for I/O or memory.
    waited: u64,
}

impl Sample {
    fn read(slice: &Path) -> Option<Self> {
        let read = |name: &str| std::fs::read_to_string(slice.join(name)).ok();
        // A limit above physical memory limits nothing.
        let max = memlimit::memory_max(slice)?.min(memlimit::physical_memory()?);
        let stat = read("memory.stat")?;
        let stat = |key: &str| counter(&stat, key).unwrap_or(0);
        let shmem = stat("shmem");
        Some(Self {
            max,
            held: ["anon", "kernel_stack", "pagetables", "percpu", "sock"]
                .into_iter()
                .chain(["vmalloc", "slab_unreclaimable"])
                .map(stat)
                .sum::<u64>()
                + shmem,
            anon: stat("anon"),
            shmem,
            // `file` counts tmpfs files too, `file_mapped` mapped ones.
            file: stat("file").saturating_sub(shmem),
            mapped: stat("file_mapped"),
            hits: counter(&read("memory.events.local")?, "max")?,
            refaults: stat("workingset_refault_file"),
            major_faults: stat("pgmajfault"),
            waited: ["io.pressure", "memory.pressure"]
                .into_iter()
                .filter_map(|name| waited(&read(name)?))
                .sum(),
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
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        Self::parse(pid, &status)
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
}

impl Guard {
    fn new() -> Self {
        Self {
            stalled: 0,
            count_shared: true,
        }
    }

    /// Whether what the sessions hold leaves too little room for files.
    fn too_full(&mut self, now: &Sample) -> bool {
        if now.held < now.level() {
            self.count_shared = true;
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
            && new.held > new.max / 2
            && new.mapped >= new.file / 2
            && faults >= 20
            && grown(|s| s.refaults) >= faults / 2
            && u128::from(grown(|s| s.waited)) >= elapsed.as_micros() / 2;
        self.stalled = if stalls {
            self.stalled + 1
        } else {
            self.stalled.saturating_sub(1)
        };
        self.stalled >= STALL_TICKS
    }

    /// The process to end: the largest. `None` when that does not help: when
    /// even ending all of them would leave too little room, or when files left
    /// in a tmpfs take much of the slice and no process holds enough to make
    /// up for them. Ending one small process after the other would free next
    /// to nothing then.
    fn victim<'a>(&self, sample: &Sample, processes: &'a [Process]) -> Option<&'a Process> {
        let size = |p: &Process| p.size(self.count_shared);
        let all: u64 = processes.iter().map(size).sum();
        if sample.held.saturating_sub(all) >= sample.level() {
            return None;
        }
        let mapped: u64 = processes.iter().map(|p| p.shared).sum();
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
        let freed = before.saturating_sub(after);
        if self.count_shared && victim.shared > victim.own && freed < victim.size(true) / 4 {
            self.count_shared = false;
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

/// The processes in `cgroup` and below, but this one.
fn processes(cgroup: &Path, found: &mut Vec<Process>) {
    let pids = std::fs::read_to_string(cgroup.join("cgroup.procs")).unwrap_or_default();
    found.extend(
        pids.lines()
            .filter_map(|pid| pid.parse().ok())
            .filter(|pid| *pid != std::process::id() as i32)
            .filter_map(Process::read),
    );
    for entry in std::fs::read_dir(cgroup).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            processes(&entry.path(), found);
        }
    }
}

/// The cgroup of `pid`.
fn cgroup_of(pid: i32) -> Option<PathBuf> {
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::/"))?;
    Some(Path::new("/sys/fs/cgroup").join(path))
}

/// The session and worker a scope belongs to
/// (`babysit-<id>-<worker pid>.scope`), if it is one of `bs`.
async fn session_of(bs: &Babysit, cgroup: &Path, slice: &Path) -> Option<String> {
    let scope = cgroup.strip_prefix(slice).ok()?.iter().next()?.to_str()?;
    let name = scope.strip_prefix("babysit-")?.strip_suffix(".scope")?;
    let (id, worker) = name.rsplit_once('-')?;
    let meta = session::read_meta(bs, id).await.ok()?;
    (Some(meta.babysit_pid) == worker.parse().ok()).then(|| id.to_string())
}

/// Send SIGKILL to process `victim`, if it still is in the slice. Returns a
/// descriptor that becomes readable when it has ended.
fn kill(victim: &Process, slice: &Path) -> std::io::Result<(OwnedFd, PathBuf)> {
    use nix::libc;
    // SAFETY: plain system calls; the descriptor is new and owned here.
    let pidfd = unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, victim.pid, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(fd as i32)
    };
    // The descriptor pins the process: it cannot turn into another one
    // between this check and the signal.
    let cgroup = cgroup_of(victim.pid)
        .filter(|cgroup| cgroup.starts_with(slice))
        .ok_or_else(|| std::io::Error::other("it is no longer in a session"))?;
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
    Ok((pidfd, cgroup))
}

/// Wait up to [`END_TIMEOUT`] for the process of `pidfd` to end; `false` if
/// it still has not.
async fn ended(pidfd: &OwnedFd) -> bool {
    use tokio::io::{Interest, unix::AsyncFd};
    // SAFETY: the borrow keeps the descriptor open for as long as it is
    // registered.
    let pidfd = unsafe { AsyncFd::register_with_interest(pidfd.as_fd(), Interest::READABLE) };
    let Ok(pidfd) = pidfd else {
        return true;
    };
    let ended = tokio::time::timeout(END_TIMEOUT, pidfd.readable()).await;
    ended.is_ok()
}

/// Watch the slice until cancelled. `log` gets a line for each thing done.
pub async fn run(bs: &Babysit, log: fn(String)) -> Result<()> {
    let slice = slice_dir();
    let mut guard = Guard::new();
    let mut old: Option<(Sample, Instant)> = None;
    // Whether the log already says that ending processes does not help.
    let mut helpless = false;
    let mut interval = INTERVAL;
    // Since when the guard has been waiting for the memory of ended processes.
    let mut releasing: Option<Instant> = None;
    loop {
        tokio::time::sleep(interval).await;
        // Without a session or a limit there is no slice to watch.
        let Some(new) = Sample::read(&slice) else {
            old = None;
            continue;
        };
        let (before, at) = old.get_or_insert_with(|| (new.clone(), Instant::now()));
        let mut stalling = false;
        if at.elapsed() >= STALL_INTERVAL {
            stalling = guard.stalling(before, &new, at.elapsed());
            (*before, *at) = (new.clone(), Instant::now());
        }
        interval = if new.close() {
            CLOSE_INTERVAL
        } else {
            INTERVAL
        };
        let too_full = guard.too_full(&new);
        helpless &= too_full;
        if !too_full && !stalling {
            releasing = None;
            continue;
        }
        let mut found = Vec::new();
        processes(&slice, &mut found);
        if too_full
            && new.is_being_freed(&found)
            && releasing.get_or_insert_with(Instant::now).elapsed() < RELEASE_TIMEOUT
        {
            continue;
        }
        let remark = memlimit::shmem_remark(new.shmem, new.max);
        let limit = format!(
            "all sessions of this host together reached their limit of {} ({})",
            gib(new.max),
            memlimit::TOTAL_ENV_VAR
        );
        let Some(victim) = guard.victim(&new, &found) else {
            if !std::mem::replace(&mut helpless, true) {
                log(format!(
                    "memory: {limit}, and ending processes would not free enough{remark}"
                ));
            }
            continue;
        };
        let what = format!(
            "{} (pid {}, {})",
            victim.name,
            victim.pid,
            gib(victim.size(guard.count_shared))
        );
        match kill(victim, &slice) {
            Ok((pidfd, cgroup)) => {
                let id = session_of(bs, &cgroup, &slice).await;
                let of = match &id {
                    Some(id) => format!("session {id}"),
                    None => cgroup.display().to_string(),
                };
                log(format!("memory: killed {what} of {of}: {limit}{remark}"));
                if let Some(id) = id {
                    let text = format!("killed {what} of this session: {limit}{remark}");
                    memlimit::note(bs, &id, &text).await;
                }
                // Judge the memory again only without this process: until it
                // is gone, another one would be ended for the same bytes.
                while !ended(&pidfd).await {
                    log(format!("memory: waiting for {what} to end"));
                }
                if let Some(after) = Sample::read(&slice) {
                    guard.ended(victim, new.held, after.held);
                }
                old = None;
            }
            // Never take a smaller one instead: the kernel's limit remains.
            Err(error) => log(format!("memory: cannot kill {what}: {error}; {limit}")),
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
            waited: s.waited + waited,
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
        let stall = ticks(sample(620, 380), 9_728, 9_740, 700_000);
        assert_eq!(stall, Some(STALL_TICKS));
        // The same with little held memory: the files are the load.
        assert_eq!(ticks(sample(400, 580), 9_728, 9_740, 700_000), None);
        // Reading files larger than the room again and again.
        assert_eq!(ticks(sample(789, 2), 115_000, 44, 720_000), None);
        // Reading mapped files for the first time.
        assert_eq!(ticks(sample(620, 380), 0, 9_740, 700_000), None);
        // Reading back now and then, hardly waiting for it.
        assert_eq!(ticks(sample(620, 380), 9_728, 9_740, 100_000), None);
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
        let s = sample(890, 0);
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
