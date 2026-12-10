//! The embedded tailnet node: `babysit serve` joins the tailnet as
//! `babysit-<host>` (tailscale-rs, no OS-level Tailscale) and runs `babysit`
//! commands for connections from the same user's untagged nodes. Clients reach
//! it through `--host ts://<name>`, which spawns the `__tailnet-exec` helper in
//! place of ssh.

pub mod exec;
pub mod frame;
pub mod serve;
pub mod service;

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// TCP port `babysit serve` listens on, on its tailnet address only.
pub const PORT: u16 = 7447;

/// Prefix of every babysit tailnet node name.
pub const NODE_PREFIX: &str = "babysit-";

/// `--host` prefix that selects the tailnet transport.
pub const HOST_SCHEME: &str = "ts://";

/// `ts://<name>` -> `<name>`, if `host` uses the tailnet scheme.
pub fn host_name(host: &str) -> Option<&str> {
    host.strip_prefix(HOST_SCHEME)
}

/// The tailnet node name for a `ts://<name>` host or a local hostname.
pub fn node_name(name: &str) -> String {
    format!("{NODE_PREFIX}{}", sanitize_label(name))
}

/// Lowercase the first DNS label and replace anything outside `[a-z0-9-]`
/// with `-`, so the requested hostname survives MagicDNS normalization.
pub fn sanitize_label(name: &str) -> String {
    let short = name.split('.').next().unwrap_or_default().to_lowercase();
    let mapped: String = short
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    mapped.trim_matches('-').to_string()
}

/// This machine's default node name: `babysit-<short hostname>`.
pub fn default_node_name() -> anyhow::Result<String> {
    let host = nix::unistd::gethostname()?;
    let label = sanitize_label(&host.to_string_lossy());
    if label.is_empty() {
        anyhow::bail!("cannot derive a node name from hostname {host:?}; pass --hostname");
    }
    Ok(format!("{NODE_PREFIX}{label}"))
}

/// The parts of a node that decide authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub user: i64,
    pub tagged: bool,
}

/// Owner-only policy: the peer must belong to the same user as this node, and
/// neither may be tagged (a tagged node's `user` is whoever tagged it, not an
/// owner).
pub fn authorize(this: &Identity, peer: Option<&Identity>) -> Result<(), String> {
    let Some(peer) = peer else {
        return Err("connection from an address that is not a known peer".into());
    };
    if this.tagged {
        return Err("this node is tagged; babysit serve only runs on user-owned nodes".into());
    }
    if peer.tagged {
        return Err("tagged peers are not allowed".into());
    }
    if peer.user != this.user {
        return Err("peer belongs to a different user".into());
    }
    Ok(())
}

/// Requests on the local `serve.sock`, one JSON line each.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum LocalRequest {
    /// Dial `peer` (a node name) on [`PORT`]; on success the socket becomes a
    /// raw relay to it.
    Exec { peer: String },
    /// Report this node's state.
    Status,
    /// List the babysit nodes this node would accept (same user, untagged).
    Hosts,
}

/// A babysit node on the tailnet, as reported by [`LocalRequest::Hosts`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Host {
    /// The `ts://<name>` name.
    pub name: String,
    /// The tailnet node name (`babysit-<name>`).
    pub node: String,
    pub ipv4: String,
    /// Whether control reports the node online (`None`: not known yet).
    pub online: Option<bool>,
}

/// `babysit-<name>` -> `<name>` for babysit node hostnames.
pub fn host_from_node(node: &str) -> Option<&str> {
    node.strip_prefix(NODE_PREFIX)
        .filter(|name| !name.is_empty())
}

/// Reply to [`LocalRequest::Exec`].
#[derive(Debug, Serialize, Deserialize)]
pub struct ExecReply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Reply to [`LocalRequest::Status`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub node: String,
    pub version: String,
    /// `authorized`, `needs_login`, `key_rejected`, or `connecting`.
    pub auth: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv4: Option<String>,
    /// True once the tailnet listener is up.
    pub listening: bool,
}

/// A path to the running babysit that survives upgrades: argv[0] resolved
/// through `PATH` without following symlinks (a Homebrew symlink keeps
/// pointing at the current version), else `current_exe()`.
pub fn stable_exe() -> PathBuf {
    let argv0 = std::env::args_os().next();
    argv0
        .and_then(|argv0| resolve_argv0(&argv0, std::env::var_os("PATH")))
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("babysit"))
}

fn resolve_argv0(argv0: &OsString, path: Option<OsString>) -> Option<PathBuf> {
    let candidate = Path::new(argv0);
    if candidate.components().count() > 1 {
        let absolute = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            std::env::current_dir().ok()?.join(candidate)
        };
        return absolute.is_file().then_some(absolute);
    }
    std::env::split_paths(&path?)
        .map(|dir| dir.join(candidate))
        .find(|full| full.is_absolute() && full.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_names_are_sanitized_short_labels() {
        assert_eq!(node_name("yusuke-t4-3"), "babysit-yusuke-t4-3");
        assert_eq!(
            node_name("Yusukes-MacBook.local"),
            "babysit-yusukes-macbook"
        );
        assert_eq!(node_name("a_b c"), "babysit-a-b-c");
        assert_eq!(sanitize_label("-x-"), "x");
        assert_eq!(host_name("ts://box"), Some("box"));
        assert_eq!(host_name("user@box"), None);
    }

    #[test]
    fn owner_only_authorization() {
        let me = Identity {
            user: 1,
            tagged: false,
        };
        let same = me.clone();
        let other = Identity {
            user: 2,
            tagged: false,
        };
        let tagged = Identity {
            user: 1,
            tagged: true,
        };
        assert!(authorize(&me, Some(&same)).is_ok());
        assert!(authorize(&me, Some(&other)).is_err());
        assert!(authorize(&me, Some(&tagged)).is_err());
        assert!(authorize(&me, None).is_err());
        assert!(authorize(&tagged, Some(&tagged)).is_err());
    }

    #[test]
    fn argv0_resolves_through_path_without_canonicalizing() {
        let dir = std::env::temp_dir().join(format!("babysit-argv0-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("babysit-fake");
        std::fs::write(&exe, "").unwrap();
        let resolved = resolve_argv0(&"babysit-fake".into(), Some(dir.clone().into_os_string()));
        assert_eq!(resolved, Some(exe.clone()));
        assert_eq!(
            resolve_argv0(&exe.clone().into_os_string(), None),
            Some(exe)
        );
        assert_eq!(
            resolve_argv0(&"missing".into(), Some(dir.into_os_string())),
            None
        );
    }
}
