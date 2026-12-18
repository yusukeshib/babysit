//! A memory limit per session (Linux with a systemd user manager).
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
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

/// The variable that sets the memory limit of each session.
pub const ENV_VAR: &str = "BABYSIT_MEMORY_MAX";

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

/// Move this process (the worker of session `id`) into a scope of its own
/// with the session's memory limit, before it starts the command. Best
/// effort: a host without `busctl` or a user manager runs the session without
/// a limit. Returns a problem worth a note on the session: a malformed
/// [`ENV_VAR`].
#[cfg(target_os = "linux")]
pub fn confine_worker(id: &str) -> Option<String> {
    let value = std::env::var(ENV_VAR).unwrap_or_default();
    let Some(limit) = parse(&value) else {
        return Some(format!(
            "{ENV_VAR}={value:?} is not a size, a percentage or `off`; \
             the session runs without a memory limit"
        ));
    };
    let max = bytes(&limit, physical_memory())?;
    let pid = std::process::id();
    let scope = scope_name(id, pid);
    // Without busctl or a user manager the session runs without a limit.
    let started = std::process::Command::new("busctl")
        .args([
            "--user",
            "--quiet",
            "--timeout=5",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
        ])
        .arg(&scope)
        .args(["fail", "6"])
        .args(["Description", "s"])
        .arg(format!("babysit session {id}"))
        .args(["PIDs", "au", "1"])
        .arg(pid.to_string())
        .args(["MemoryMax", "t"])
        .arg(max.to_string())
        .args(["MemorySwapMax", "t", "0"])
        .args(["OOMPolicy", "s", "continue"])
        .args(["CollectMode", "s", "inactive-or-failed"])
        .arg("0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if started {
        // The call only queues a job: the manager moves this process into
        // the scope a moment later. A command started before that would
        // stay outside the limit, so wait for the move (briefly: a manager
        // that never makes it leaves the session without a limit).
        let suffix = format!("/{scope}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            let moved = std::fs::read_to_string("/proc/self/cgroup")
                .is_ok_and(|cgroup| cgroup.lines().any(|line| line.ends_with(&suffix)));
            if moved {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
pub fn confine_worker(_id: &str) -> Option<String> {
    None
}

/// Physical memory in bytes, from `/proc/meminfo`.
#[cfg(target_os = "linux")]
fn physical_memory() -> Option<u64> {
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
    fn names_scopes() {
        assert_eq!(
            scope_name("wait-devbox-1-d90f27", 42),
            "babysit-wait-devbox-1-d90f27-42.scope"
        );
        assert_eq!(scope_name("a b/c", 1), "babysit-a_b_c-1.scope");
    }
}
