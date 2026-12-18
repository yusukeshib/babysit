//! `babysit serve install|uninstall|status`: run `babysit serve` as a user
//! service (systemd user unit on Linux, LaunchAgent on macOS).
//!
//! The unit records the current `PATH`, because remote `babysit run` commands
//! inherit serve's environment and a service manager's default `PATH` is
//! minimal.

use crate::paths::Babysit;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const SYSTEMD_UNIT: &str = "babysit-serve.service";
const LAUNCHD_LABEL: &str = "com.yusukeshib.babysit.serve";

fn home() -> Result<PathBuf> {
    directories::BaseDirs::new()
        .map(|base| base.home_dir().to_path_buf())
        .context("could not determine home directory")
}

fn run(command: &mut Command) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("running {command:?}"))?;
    if !status.success() {
        bail!("{command:?} failed ({status})");
    }
    Ok(())
}

fn current_path() -> String {
    std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into())
}

/// The `babysit serve` arguments of the service: `serve`, plus
/// `--hostname NAME` when the node name is set explicitly.
fn serve_args(hostname: Option<&str>) -> Vec<String> {
    let mut args = vec!["serve".to_string()];
    if let Some(name) = hostname {
        args.extend(["--hostname".to_string(), name.to_string()]);
    }
    args
}

/// How systemd reads a quoted value: which expansions apply besides
/// unquoting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Expands {
    /// `%` specifiers (`Environment=`, and `ExecStart=`'s executable path,
    /// where `$` is not substituted).
    Specifiers,
    /// `%` specifiers and `$VAR` / `${VAR}` (`ExecStart=` arguments).
    SpecifiersAndVariables,
}

/// `value` in double quotes for a systemd unit, so systemd reads it back
/// verbatim: `\` and `"` and control characters as C escapes (systemd
/// unquotes with them), `%` doubled, and `$` doubled where variables expand.
fn systemd_quote(value: &str, expands: Expands) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for c in value.chars() {
        match c {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\t' => quoted.push_str("\\t"),
            c if c.is_control() && c.is_ascii() => quoted.push_str(&format!("\\x{:02x}", c as u32)),
            '%' => quoted.push_str("%%"),
            '$' if expands == Expands::SpecifiersAndVariables => quoted.push_str("$$"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// The value of a [`systemd_quote`]d `ExecStart=` argument at the start of
/// `text` (after its opening quote), up to the closing quote.
fn systemd_unquote_arg(text: &str) -> Option<String> {
    let mut value = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next()? {
                'n' => value.push('\n'),
                't' => value.push('\t'),
                'x' => {
                    let hex: String = chars.by_ref().take(2).collect();
                    value.push(char::from(u8::from_str_radix(&hex, 16).ok()?));
                }
                c => value.push(c),
            },
            '%' | '$' => {
                // Doubled by `systemd_quote`; units written before 0.50.0 did
                // not double them.
                if chars.clone().next() == Some(c) {
                    chars.next();
                }
                value.push(c);
            }
            '"' => return Some(value),
            c => value.push(c),
        }
    }
    None
}

pub fn systemd_unit(exe: &Path, path: &str, hostname: Option<&str>) -> String {
    let args: Vec<String> = serve_args(hostname)
        .iter()
        .map(|arg| systemd_quote(arg, Expands::SpecifiersAndVariables))
        .collect();
    let exe = systemd_quote(&exe.display().to_string(), Expands::Specifiers);
    let path = systemd_quote(&format!("PATH={path}"), Expands::Specifiers);
    format!(
        "[Unit]\n\
         Description=babysit tailnet gateway\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         ExecStart={exe} {args}\n\
         Environment={path}\n\
         Restart=always\n\
         RestartSec=3\n\
         # Sessions started through serve belong to their own workers: a\n\
         # restart or stop ends serve only, never them.\n\
         KillMode=process\n\
         # A command of a session that the kernel kills for memory must\n\
         # not stop serve (and with it every command started through it).\n\
         OOMPolicy=continue\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        args = args.join(" "),
    )
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn launchd_plist(exe: &Path, path: &str, log: &Path, hostname: Option<&str>) -> String {
    let args: String = serve_args(hostname)
        .iter()
        .map(|arg| format!("<string>{}</string>", xml_escape(arg)))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{exe}</string>{args}</array>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>{path}</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        exe = xml_escape(&exe.display().to_string()),
        path = xml_escape(path),
        log = xml_escape(&log.display().to_string()),
    )
}

fn systemd_path() -> Result<PathBuf> {
    Ok(home()?.join(".config/systemd/user").join(SYSTEMD_UNIT))
}

fn launchd_path() -> Result<PathBuf> {
    Ok(home()?
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist")))
}

fn launchd_domain() -> String {
    format!("gui/{}", nix::unistd::Uid::effective().as_raw())
}

/// Why the installed systemd unit would take sessions down with serve, if it
/// would: a unit written before `KillMode=process` kills the whole cgroup on
/// restart, including sessions started through serve, and one written before
/// `OOMPolicy=continue` stops serve (and that cgroup) when the kernel
/// OOM-kills any process in it.
pub fn outdated_unit_warning() -> Option<String> {
    if cfg!(target_os = "macos") {
        return None;
    }
    let unit = systemd_path().ok()?;
    let text = std::fs::read_to_string(&unit).ok()?;
    let problems = unit_problems(&text);
    (!problems.is_empty()).then(|| {
        format!(
            "{} is outdated ({}); run `babysit serve install` to update it",
            unit.display(),
            problems.join("; ")
        )
    })
}

/// What an installed systemd unit lacks that [`systemd_unit`] writes today.
fn unit_problems(text: &str) -> Vec<&'static str> {
    let has = |line: &str| text.lines().any(|l| l.trim() == line);
    let mut problems = Vec::new();
    if !has("KillMode=process") {
        problems
            .push("no KillMode=process: restarting serve also kills sessions started through it");
    }
    if !has("OOMPolicy=continue") {
        problems.push(
            "no OOMPolicy=continue: a command the kernel kills for memory also stops serve \
             and the sessions started through it",
        );
    }
    problems
}

/// The `--hostname` an installed service file passes to `babysit serve`.
fn installed_hostname(text: &str) -> Option<String> {
    if let Some(rest) = text.split("<string>--hostname</string><string>").nth(1) {
        let name = rest.split("</string>").next()?;
        return Some(
            name.replace("&quot;", "\"")
                .replace("&gt;", ">")
                .replace("&lt;", "<")
                .replace("&amp;", "&"),
        );
    }
    let exec = text
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart="))?;
    let rest = exec.split("\"--hostname\" \"").nth(1)?;
    systemd_unquote_arg(rest)
}

/// The node name suffix the service runs with: `hostname` if given, else the
/// one the installed service already uses (so a reinstall keeps the name).
fn resolve_hostname(hostname: Option<String>, installed: &Path) -> Result<Option<String>> {
    let name = match hostname {
        Some(name) => Some(name),
        None => std::fs::read_to_string(installed)
            .ok()
            .and_then(|text| installed_hostname(&text)),
    };
    if let Some(name) = &name
        && super::sanitize_label(name).is_empty()
    {
        bail!("--hostname {name:?} gives an empty node name");
    }
    Ok(name)
}

pub fn install(bs: &Babysit, hostname: Option<String>) -> Result<()> {
    let exe = super::stable_exe();
    let path = current_path();
    let installed = if cfg!(target_os = "macos") {
        launchd_path()?
    } else {
        systemd_path()?
    };
    let hostname = resolve_hostname(hostname, &installed)?;
    let node = match &hostname {
        Some(name) => super::node_name(name),
        None => super::default_node_name()?,
    };
    if cfg!(target_os = "macos") {
        let plist = installed;
        std::fs::create_dir_all(plist.parent().unwrap())?;
        std::fs::create_dir_all(bs.root())?;
        let log = bs.root().join("serve.log");
        std::fs::write(
            &plist,
            launchd_plist(&exe, &path, &log, hostname.as_deref()),
        )?;
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("{}/{LAUNCHD_LABEL}", launchd_domain())])
            .stderr(std::process::Stdio::null())
            .status();
        launchctl_bootstrap(&plist)?;
        println!("installed {} (logs: {})", plist.display(), log.display());
    } else {
        let unit = installed;
        std::fs::create_dir_all(unit.parent().unwrap())?;
        std::fs::write(&unit, systemd_unit(&exe, &path, hostname.as_deref()))?;
        run(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
        run(Command::new("systemctl").args(["--user", "enable", SYSTEMD_UNIT]))?;
        run(Command::new("systemctl").args(["--user", "restart", SYSTEMD_UNIT]))?;
        let user = std::env::var("USER").unwrap_or_default();
        let linger = Command::new("loginctl")
            .args(["enable-linger", &user])
            .status();
        if !linger.is_ok_and(|status| status.success()) {
            eprintln!(
                "babysit: warning: `loginctl enable-linger {user}` failed; serve stops when you log out"
            );
        }
        println!(
            "installed {} (logs: journalctl --user -u {SYSTEMD_UNIT})",
            unit.display()
        );
    }
    println!("node: {node}");
    println!("next: `babysit tailnet login` if this node is not on the tailnet yet");
    Ok(())
}

/// Waits before each retry of `launchctl bootstrap` (about 8 seconds in all).
const BOOTSTRAP_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// Whether a failed `launchctl bootstrap` is worth another try, and after
/// how long. `bootout` can return before launchd has torn the old job down;
/// a `bootstrap` in that window fails with "5: Input/output error" (or
/// "37: Operation already in progress") and succeeds once the job is gone.
/// Other failures are final.
fn bootstrap_retry_delay(attempt: usize, code: Option<i32>, stderr: &str) -> Option<Duration> {
    let transient = matches!(code, Some(5 | 37))
        || stderr.contains("Input/output error")
        || stderr.contains("Operation already in progress");
    if !transient {
        return None;
    }
    BOOTSTRAP_RETRY_DELAYS.get(attempt).copied()
}

/// `launchctl bootstrap` the LaunchAgent, retrying while the previous job is
/// still being torn down (see [`bootstrap_retry_delay`]).
fn launchctl_bootstrap(plist: &Path) -> Result<()> {
    let domain = launchd_domain();
    let mut attempt = 0;
    loop {
        let output = Command::new("launchctl")
            .arg("bootstrap")
            .arg(&domain)
            .arg(plist)
            .output()
            .context("running launchctl bootstrap")?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        match bootstrap_retry_delay(attempt, output.status.code(), &stderr) {
            Some(delay) => {
                std::thread::sleep(delay);
                attempt += 1;
            }
            None => bail!(
                "launchctl bootstrap {domain} {} failed ({}): {}",
                plist.display(),
                output.status,
                stderr.trim()
            ),
        }
    }
}

pub fn uninstall() -> Result<()> {
    if cfg!(target_os = "macos") {
        let plist = launchd_path()?;
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("{}/{LAUNCHD_LABEL}", launchd_domain())])
            .status();
        if plist.exists() {
            std::fs::remove_file(&plist)?;
        }
        println!("removed {}", plist.display());
    } else {
        let unit = systemd_path()?;
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", SYSTEMD_UNIT])
            .status();
        if unit.exists() {
            std::fs::remove_file(&unit)?;
        }
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        println!("removed {}", unit.display());
    }
    Ok(())
}

pub async fn status(bs: &Babysit) -> Result<()> {
    let installed = if cfg!(target_os = "macos") {
        launchd_path()?
    } else {
        systemd_path()?
    };
    if installed.exists() {
        println!("service:   installed ({})", installed.display());
    } else {
        println!("service:   not installed");
    }
    use crate::host::{Field, read};
    if let Some(label) = read(bs, Field::Label) {
        println!("label:     {label}");
    }
    if let Some(description) = read(bs, Field::Description) {
        println!("desc:      {description}");
    }
    match super::serve::status(bs).await {
        Ok(status) => super::serve::print_status(&status),
        Err(error) => println!("serve:     not running ({error})"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the transient errors of a bootstrap racing the bootout are
    /// retried, a bounded number of times with growing waits.
    #[test]
    fn bootstrap_retries_only_the_bootout_race() {
        let eio = "Bootstrap failed: 5: Input/output error\n";
        let delays: Vec<_> = (0..)
            .map_while(|attempt| bootstrap_retry_delay(attempt, Some(5), eio))
            .collect();
        assert_eq!(delays, BOOTSTRAP_RETRY_DELAYS);
        assert!(delays.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(bootstrap_retry_delay(0, Some(1), eio).is_some());
        assert!(bootstrap_retry_delay(0, Some(37), "").is_some());
        let busy = "Bootstrap failed: 37: Operation already in progress";
        assert!(bootstrap_retry_delay(0, Some(1), busy).is_some());
        // A broken plist or a wrong domain does not get better by waiting.
        let invalid = "Bootstrap failed: 122: Path had bad ownership/permissions";
        assert_eq!(bootstrap_retry_delay(0, Some(122), invalid), None);
        assert_eq!(bootstrap_retry_delay(0, None, ""), None);
    }

    #[test]
    fn service_files_pin_exe_and_path() {
        let unit = systemd_unit(Path::new("/home/u/.cargo/bin/babysit"), "/a:/b", None);
        assert!(unit.contains("ExecStart=\"/home/u/.cargo/bin/babysit\" \"serve\"\n"));
        assert_eq!(installed_hostname(&unit), None);
        assert!(unit.contains("Environment=\"PATH=/a:/b\""));
        assert!(unit.contains("Restart=always"));
        assert!(unit.lines().any(|l| l == "KillMode=process"));
        assert!(unit.lines().any(|l| l == "OOMPolicy=continue"));
        assert!(unit_problems(&unit).is_empty());
        assert_eq!(unit_problems("[Service]\nKillMode=process\n").len(), 1);
        assert_eq!(unit_problems("[Service]\n").len(), 2);
        let plist = launchd_plist(
            Path::new("/opt/homebrew/bin/babysit"),
            "/x&y",
            Path::new("/Users/u/.babysit/serve.log"),
            None,
        );
        assert!(
            plist.contains(
                "<string>/opt/homebrew/bin/babysit</string><string>serve</string></array>"
            )
        );
        assert_eq!(installed_hostname(&plist), None);
        assert!(plist.contains("/x&amp;y"));
        assert!(plist.contains("<key>KeepAlive</key><true/>"));
    }

    /// `install --hostname` runs serve with it, and a later install without
    /// `--hostname` reads it back from the service file.
    #[test]
    fn service_files_round_trip_the_hostname() {
        for name in ["jerboa-conformance-mac", "a\"b&c<d>\\e"] {
            let unit = systemd_unit(Path::new("/b"), "/p", Some(name));
            assert_eq!(installed_hostname(&unit).as_deref(), Some(name), "{unit}");
            let plist = launchd_plist(Path::new("/b"), "/p", Path::new("/l"), Some(name));
            assert_eq!(installed_hostname(&plist).as_deref(), Some(name), "{plist}");
        }
        let plist = launchd_plist(Path::new("/b"), "/p", Path::new("/l"), Some("mac"));
        assert!(plist.contains(
            "<string>serve</string><string>--hostname</string><string>mac</string></array>"
        ));
        let unit = systemd_unit(Path::new("/b"), "/p", Some("box"));
        assert!(unit.contains("ExecStart=\"/b\" \"serve\" \"--hostname\" \"box\"\n"));
    }

    /// systemd expands `%` specifiers in `ExecStart=` and `Environment=`, and
    /// `$` variables in `ExecStart=` arguments: every value reaches serve
    /// verbatim, and the hostname reads back.
    #[test]
    fn systemd_unit_values_are_escaped() {
        let unit = systemd_unit(
            Path::new("/a%b/\"x\"/$HOME/babysit"),
            "/p%q:/r\"s\\t",
            Some("n$x%y"),
        );
        assert!(
            unit.contains(
                "ExecStart=\"/a%%b/\\\"x\\\"/$HOME/babysit\" \"serve\" \"--hostname\" \"n$$x%%y\"\n"
            ),
            "{unit}"
        );
        assert!(
            unit.contains("Environment=\"PATH=/p%%q:/r\\\"s\\\\t\"\n"),
            "{unit}"
        );
        assert_eq!(installed_hostname(&unit).as_deref(), Some("n$x%y"));
        for name in ["tab\there", "new\nline", "bell\u{7}"] {
            let unit = systemd_unit(Path::new("/b"), "/p", Some(name));
            let exec = unit.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
            assert!(!exec.chars().any(|c| c.is_control()), "{exec:?}");
            assert_eq!(installed_hostname(&unit).as_deref(), Some(name), "{unit}");
        }
    }

    #[test]
    fn resolve_hostname_prefers_the_flag_then_the_installed_unit() {
        let dir = std::env::temp_dir().join(format!("babysit-svc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("unit");
        assert_eq!(resolve_hostname(None, &file).unwrap(), None);
        std::fs::write(&file, systemd_unit(Path::new("/b"), "/p", Some("old"))).unwrap();
        assert_eq!(
            resolve_hostname(None, &file).unwrap().as_deref(),
            Some("old")
        );
        assert_eq!(
            resolve_hostname(Some("new".into()), &file)
                .unwrap()
                .as_deref(),
            Some("new")
        );
        assert!(resolve_hostname(Some("...".into()), &file).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
