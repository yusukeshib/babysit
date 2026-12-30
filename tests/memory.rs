//! The memory limit of all sessions together, against the real kernel and
//! systemd user manager: a slice of its own per test, with a limit of a few
//! hundred MiB, so real sessions and the host's memory are not touched.
//!
//! Without a user manager that controls memory (macOS, containers) the tests
//! pass without testing anything, unless `BABYSIT_TEST_MEMORY=1` says that
//! they must run (CI does).
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;

/// Writes a file, maps it and touches all of it ten times a second, as running
/// programs do with their code. Prints the time after each pass. The program
/// writes the file itself: its pages count for who touched them first.
const PROGRAM: &str = "
import mmap, os, sys, time
with open(sys.argv[1], 'wb') as f:
    for _ in range(int(sys.argv[2])): f.write(os.urandom(1 << 20))
    os.fsync(f.fileno())
f = open(sys.argv[1], 'rb')
m = mmap.mmap(f.fileno(), 0, prot=mmap.PROT_READ)
m.madvise(mmap.MADV_RANDOM)
while True:
    for i in range(0, len(m), 4096): m[i]
    print(time.time(), flush=True)
    time.sleep(0.1)
";

/// Takes `argv[1]` MiB at once, then up to `argv[3]` MiB at `argv[2]` MiB/s.
const GROWER: &str = "
import sys, time
first, rate, last = map(int, sys.argv[1:])
held = [b'x' * (1 << 20) for _ in range(first)]
while len(held) < last:
    held.append(b'x' * (1 << 20))
    time.sleep(1 / rate)
time.sleep(1000)
";

struct Host {
    home: PathBuf,
    files: PathBuf,
    slice: String,
    guard: Option<Child>,
}

impl Host {
    /// A state root and a slice of its own; `None` where there is no user
    /// manager to test with.
    fn new(name: &str) -> Option<Self> {
        let unique = format!("{name}{}", std::process::id());
        let slice = format!("babysittest{unique}.slice");
        let works = Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "-p", "MemoryMax=64M"])
            .args([&format!("--slice={slice}"), "sh", "-c"])
            .arg("test -e /sys/fs/cgroup$(cut -d: -f3- /proc/self/cgroup)/memory.max")
            .status()
            .is_ok_and(|status| status.success());
        if !works {
            assert!(
                std::env::var_os("BABYSIT_TEST_MEMORY").is_none(),
                "no systemd user manager that controls memory"
            );
            eprintln!("skipped: no systemd user manager that controls memory");
            return None;
        }
        // Short, for the path of the control sockets.
        let home = PathBuf::from("/tmp").join(format!("bsm-{unique}"));
        // On disk: files in a tmpfs cannot be dropped and read back.
        let files = Path::new(env!("CARGO_TARGET_TMPDIR")).join(unique);
        for dir in [&home, &files] {
            std::fs::create_dir_all(dir).unwrap();
        }
        Some(Self {
            home,
            files,
            slice,
            guard: None,
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_babysit"));
        command
            .env("HOME", &self.home)
            .env("BABYSIT_MEMORY_SLICE", &self.slice)
            .env_remove("BABYSIT_MEMORY_MAX")
            .env_remove("BABYSIT_MEMORY_MAX_TOTAL")
            .env_remove("BABYSIT_NAMESPACE")
            .env_remove("BABYSIT_SESSION_ID");
        command
    }

    fn babysit(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    /// Start a session with these variables.
    fn run(&self, id: &str, env: &[(&str, &str)], command: &[&str]) {
        let output = self
            .command()
            .envs(env.iter().copied())
            .args(["run", "-d", "--no-tty", "--id", id, "--"])
            .args(command)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    fn status(&self, id: &str) -> serde_json::Value {
        let output = self.babysit(&["status", "-s", id, "--json"]);
        let status: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"));
        status["status"].clone()
    }

    fn running(&self, id: &str) -> bool {
        self.status(id)["state"] == "running"
    }

    fn note(&self, id: &str) -> String {
        let output = self.babysit(&["list", "--json"]);
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
        let row = rows.iter().find(|row| row["id"] == id).unwrap();
        row["note"].as_str().unwrap_or("").to_string()
    }

    /// The cgroup directory of a session's command.
    fn cgroup(&self, id: &str) -> PathBuf {
        let pid = self.status(id)["child_pid"].as_u64().unwrap();
        let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        let path = cgroup.trim().strip_prefix("0::/").unwrap().to_string();
        Path::new("/sys/fs/cgroup").join(path)
    }

    /// The limit of the slice that holds session `id`.
    fn limit(&self, id: &str) -> u64 {
        let slice = self.cgroup(id).parent().unwrap().to_path_buf();
        assert!(slice.ends_with(&self.slice), "{}", slice.display());
        let max = std::fs::read_to_string(slice.join("memory.max")).unwrap();
        max.trim().parse().unwrap()
    }

    /// Watch the slice as serve does.
    fn start_guard(&mut self) {
        let log = std::fs::File::create(self.home.join("guard.log")).unwrap();
        let guard = self.command().arg("__memory-guard").stderr(log).spawn();
        self.guard = Some(guard.unwrap());
    }

    fn guard_log(&self) -> String {
        std::fs::read_to_string(self.home.join("guard.log")).unwrap()
    }

    /// Start `count` programs that keep using a mapped file of `mib` MiB.
    fn run_programs(&self, count: usize, mib: usize, env: &[(&str, &str)]) -> Vec<String> {
        (0..count)
            .map(|i| {
                let path = self.files.join(format!("file{i}"));
                let id = format!("program{i}");
                let (path, mib) = (path.to_str().unwrap(), mib.to_string());
                self.run(&id, env, &["python3", "-c", PROGRAM, path, &mib]);
                id
            })
            .collect()
    }

    /// The longest time a program took for one pass.
    fn longest_pass(&self, id: &str) -> f64 {
        let output = self.babysit(&["log", "-s", id]);
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let times: Vec<f64> = text.lines().filter_map(|l| l.trim().parse().ok()).collect();
        assert!(times.len() > 1, "{output:?}");
        times.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(guard) = &mut self.guard {
            let _ = guard.kill();
            let _ = guard.wait();
        }
        for verb in ["stop", "revert"] {
            let _ = Command::new("systemctl")
                .args(["--user", verb, &self.slice])
                .stderr(Stdio::null())
                .status();
        }
        let _ = std::fs::remove_dir_all(&self.home);
        let _ = std::fs::remove_dir_all(&self.files);
    }
}

fn wait_until(what: &str, limit: u64, mut done: impl FnMut() -> bool) -> Duration {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(limit),
            "timed out waiting until {what}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    start.elapsed()
}

const TOTAL: &str = "BABYSIT_MEMORY_MAX_TOTAL";

#[test]
fn sessions_share_a_slice_whose_limit_the_last_explicit_value_sets() {
    let Some(host) = Host::new("share") else {
        return;
    };
    // Started together, without a limit to begin with: one default for all.
    std::thread::scope(|scope| {
        for id in ["a", "b", "c", "d"] {
            let host = &host;
            scope.spawn(move || host.run(id, &[], &["sleep", "100"]));
        }
    });
    let default = host.limit("a");
    assert!(default > 256 * MIB);
    assert_eq!(host.limit("d"), default);

    host.run("sized", &[(TOTAL, "300M")], &["sleep", "100"]);
    assert_eq!(host.limit("sized"), 300 * MIB);
    // One that says nothing, or nonsense, leaves it.
    host.run("silent", &[], &["sleep", "100"]);
    host.run("typo", &[(TOTAL, "lots")], &["sleep", "100"]);
    assert_eq!(host.limit("silent"), 300 * MIB);
    assert!(host.note("typo").contains(TOTAL), "{}", host.note("typo"));
    assert_eq!(host.limit("typo"), 300 * MIB);

    // Its own limit off: still counted.
    let own = ("BABYSIT_MEMORY_MAX", "off");
    host.run("unlimited", &[own], &["sleep", "100"]);
    assert_eq!(host.limit("unlimited"), 300 * MIB);
    // Outside: as before there was a limit for all.
    host.run("outside", &[(TOTAL, "off")], &["sleep", "100"]);
    let outside = host.cgroup("outside");
    assert!(!outside.to_str().unwrap().contains(&host.slice));
    assert!(outside.to_str().unwrap().ends_with(".scope"));

    // The kernel spares workers, but not what they start, nested or not.
    let adjusted = |pid: u64| -> i32 {
        let value = std::fs::read_to_string(format!("/proc/{pid}/oom_score_adj")).unwrap();
        value.trim().parse().unwrap()
    };
    let scope = host.cgroup("sized");
    let worker = scope.file_stem().unwrap().to_str().unwrap();
    let worker = worker.rsplit('-').next().unwrap().parse().unwrap();
    let command = |id: &str| host.status(id)["child_pid"].as_u64().unwrap();
    assert_eq!(adjusted(worker), adjusted(command("sized")) - 100);

    // A session started inside another has a scope beside it, not below.
    let bin = env!("CARGO_BIN_EXE_babysit");
    let nested = format!("{bin} run -d --no-tty --id inner -- sleep 100; sleep 100");
    host.run("outer", &[], &["sh", "-c", &nested]);
    wait_until("the inner session runs", 10, || {
        host.babysit(&["status", "-s", "inner"]).status.success() && host.running("inner")
    });
    assert_eq!(host.limit("inner"), 300 * MIB);
    assert_eq!(adjusted(command("inner")), adjusted(command("outer")));
    let off = "BABYSIT_MEMORY_MAX=off BABYSIT_MEMORY_MAX_TOTAL=off";
    let free = format!("{off} {bin} run -d --no-tty --id free -- sleep 100; sleep 100");
    host.run("around", &[], &["sh", "-c", &free]);
    wait_until("the unlimited inner session runs", 10, || {
        host.babysit(&["status", "-s", "free"]).status.success() && host.running("free")
    });
    let free = host.cgroup("free");
    assert!(!free.to_str().unwrap().contains(&host.slice), "{free:?}");
    let max = std::fs::read_to_string(free.join("memory.max")).unwrap();
    assert_eq!(max.trim(), "max");
    for id in ["outside", "free"] {
        host.babysit(&["kill", "-s", id]);
    }
}

/// The kernel would kill until the sessions fit into a new, lower limit.
#[test]
fn a_limit_below_what_the_sessions_hold_is_refused() {
    let Some(host) = Host::new("lower") else {
        return;
    };
    let holder = ["python3", "-c", GROWER, "300", "1", "300"];
    host.run("holder", &[(TOTAL, "800M")], &holder);
    let current = host.cgroup("holder").join("memory.current");
    wait_until("the memory is taken", 20, || {
        let current = std::fs::read_to_string(&current).unwrap();
        current.trim().parse::<u64>().unwrap() > 300 * MIB
    });
    host.run("lower", &[(TOTAL, "200M")], &["sleep", "100"]);
    assert_eq!(host.limit("lower"), 800 * MIB);
    assert!(
        host.note("lower").contains("stays as it is"),
        "{}",
        host.note("lower")
    );
    host.run("possible", &[(TOTAL, "600M")], &["sleep", "100"]);
    assert_eq!(host.limit("possible"), 600 * MIB);
    assert!(host.running("holder"));
}

/// Of sessions started together, one that sets the limit wins over those that
/// find none and would set the default.
#[test]
fn the_default_never_replaces_a_limit_that_was_set() {
    for round in 0..5 {
        let Some(host) = Host::new(&format!("race{round}")) else {
            return;
        };
        std::thread::scope(|scope| {
            for id in ["a", "b", "set", "c", "d"] {
                let env: &[_] = if id == "set" { &[(TOTAL, "300M")] } else { &[] };
                let host = &host;
                scope.spawn(move || host.run(id, env, &["sleep", "100"]));
            }
        });
        assert_eq!(host.limit("a"), 300 * MIB);
    }
}

/// The case of 2026-12-30 in small: programs that run from mapped files, and
/// one process that grows slowly until all together are at the limit.
#[test]
fn the_largest_process_ends_before_the_programs_stall() {
    let Some(mut host) = Host::new("stall") else {
        return;
    };
    host.start_guard();
    let env = [(TOTAL, "640M")];
    let programs = host.run_programs(6, 10, &env);
    let grower = "python3 -c \"$1\" 300 20 2000; echo ended with $?; exec sleep 100";
    host.run("grower", &env, &["sh", "-c", grower, "sh", GROWER]);

    let took = wait_until("the grower is killed", 60, || {
        host.guard_log().contains("killed python3")
    });
    eprintln!("killed after {took:?}: {}", host.guard_log());
    // Alone: its session and all others go on, and it says why.
    wait_until("the session has a note", 5, || {
        !host.note("grower").is_empty()
    });
    let note = host.note("grower");
    assert!(note.contains("killed python3"), "{note}");
    assert!(note.contains(TOTAL), "{note}");
    assert!(host.running("grower"));
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(host.guard_log().matches("killed").count(), 1);
    let events = host
        .cgroup("grower")
        .parent()
        .unwrap()
        .join("memory.events");
    let events = std::fs::read_to_string(events).unwrap();
    assert!(events.contains("oom_kill 0"), "the kernel killed: {events}");
    for id in &programs {
        assert!(host.running(id));
        assert_eq!(host.note(id), "");
        let longest = host.longest_pass(id);
        eprintln!("{id}: longest pass {longest:.2} s");
        assert!(longest < 5.0, "{id} stood still for {longest} s");
    }
}

/// Programs that need more file memory than is left stall long before the
/// other memory reaches its bound.
#[test]
fn a_lasting_stall_ends_the_largest_process() {
    let Some(mut host) = Host::new("thrash") else {
        return;
    };
    host.start_guard();
    let env = [(TOTAL, "480M")];
    host.run(
        "holder",
        &env,
        &["python3", "-c", GROWER, "350", "1", "350"],
    );
    let programs = host.run_programs(4, 40, &env);
    wait_until("the holder is killed", 90, || {
        host.guard_log().contains("killed python3")
    });
    wait_until("the holder has ended", 10, || !host.running("holder"));
    let slice = host.cgroup("program0").parent().unwrap().to_path_buf();
    let read = |name: &str| std::fs::read_to_string(slice.join(name)).unwrap();
    assert!(read("memory.events").contains("oom_kill 0"));
    let refaults = read("memory.stat").lines().find_map(|line| {
        line.strip_prefix("workingset_refault_file ")?
            .parse::<u64>()
            .ok()
    });
    assert!(refaults.unwrap() > 1000, "{refaults:?}");
    for id in &programs {
        assert!(host.running(id));
    }
    assert_eq!(host.guard_log().matches("killed").count(), 1);
}

/// Files in a tmpfs outlive the session that wrote them. Ending the others
/// one by one would free next to nothing.
#[test]
fn left_over_tmpfs_files_do_not_cost_the_sessions() {
    let Some(mut host) = Host::new("tmpfs") else {
        return;
    };
    host.start_guard();
    let env = [(TOTAL, "800M")];
    let sleepers = ["s0", "s1", "s2"];
    for id in sleepers {
        host.run(id, &env, &["python3", "-c", GROWER, "5", "1", "5"]);
    }
    struct Left(PathBuf);
    impl Drop for Left {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let left = Left(format!("/dev/shm/{}", host.slice).into());
    let path = left.0.to_str().unwrap();
    let write = format!("head -c 705M /dev/zero > {path}");
    host.run("writer", &env, &["sh", "-c", &write]);
    wait_until("the guard says that no kill helps", 30, || {
        host.guard_log().contains("would not free enough")
    });
    std::thread::sleep(Duration::from_secs(3));
    let log = host.guard_log();
    assert!(log.contains("tmpfs"), "{log}");
    assert!(!log.contains("killed"), "{log}");
    assert_eq!(log.lines().count(), 1, "{log}");
    for id in sleepers {
        assert!(host.running(id));
    }
}

/// Without serve (or faster than it looks) the kernel kills; the session says
/// so, and which limit it was.
#[test]
fn a_kill_by_the_kernel_is_noted_on_the_session() {
    let Some(host) = Host::new("kernel") else {
        return;
    };
    let grow = ["python3", "-c", GROWER, "1000", "1", "1000"];
    host.run("small", &[(TOTAL, "300M")], &["sleep", "100"]);
    // One after the other: together, either could be taken for the total.
    host.run(
        "own",
        &[("BABYSIT_MEMORY_MAX", "100M")],
        &[
            "sh",
            "-c",
            "\"$@\"; sleep 100",
            "sh",
            grow[0],
            grow[1],
            grow[2],
            "1000",
            "1",
            "1000",
        ],
    );
    // Noted while the session goes on.
    wait_until("the kill is noted", 60, || !host.note("own").is_empty());
    let note = host.note("own");
    assert!(note.contains("(BABYSIT_MEMORY_MAX)"), "{note}");
    host.run("total", &[], &grow);
    wait_until("the command is killed", 60, || !host.running("total"));
    let note = host.note("total");
    assert!(note.contains("the kernel killed a process"), "{note}");
    assert!(note.contains(TOTAL), "{note}");
    assert!(host.running("own"));
    assert!(host.running("small"));
    assert_eq!(host.note("small"), "");
}
