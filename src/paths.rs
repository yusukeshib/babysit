//! The `Babysit` context — an explicit handle to a state root.
//!
//! Every operation in the library goes through a `Babysit` value, which owns the
//! root directory. Session files live under
//! `<root>/sessions/<id>/{meta.json,status.json,output.log,note}` and short,
//! hashed control-socket paths live under the user's private
//! `~/.babysit-sockets/` directory (falling back to `/tmp/babysit-<uid>` when a
//! home directory is unavailable or too long for a socket path). The library
//! NEVER reads the environment to discover its state root: the embedder passes
//! it in via [`Babysit::new`]. The CLI always uses `~/.babysit`
//! ([`Babysit::from_home`]); tests isolate it with a temporary `$HOME`.
//!
//! The socket directory does come from the home directory (through
//! `directories`: `$HOME`, or the user database's entry when `HOME` is unset
//! or empty), on purpose: tests and separate users of one account isolate
//! sockets the same way as the CLI's root, and `serve.sock` is not keyed by
//! the root. Only when that directory is too long for a socket path (or there
//! is no home at all) do sockets go to `/tmp/babysit-<uid>`. So every process
//! that shares a root must see the same `$HOME`; a client with a different
//! one computes other socket paths and finds no worker.

use anyhow::{Context, Result};
use directories::BaseDirs;
use std::path::{Path, PathBuf};

/// A handle to one babysit state root. Cheap to clone (a single `PathBuf`).
#[derive(Debug, Clone)]
pub struct Babysit {
    root: PathBuf,
    sockets: PathBuf,
    /// True only for the `babysit` CLI binary. The CLI exposes its session id to
    /// wrapped commands (BABYSIT_SESSION_ID, so nested `babysit` calls can omit
    /// -s) and prints the attach banner. Library embedders (e.g. `looop`) leave
    /// this off so babysit stays INVISIBLE to the wrapped program — otherwise an
    /// embedder's child (e.g. an LLM agent) sees babysit's identity and parrots
    /// `babysit attach -s …` guidance the human can't use.
    cli: bool,
    /// Explicit path to the executable re-exec'd as the detached worker
    /// supervisor. `None` = resolve at spawn time (Linux: `/proc/self/exe`, which
    /// survives the binary being replaced/deleted mid-run; elsewhere
    /// `current_exe()`). An embedder that re-execs itself (e.g. `looop`, which
    /// routes `run --detached-id` back into its own supervisor) can pin a stable
    /// path here so a long-lived process isn't broken by an upgrade/move of its
    /// own binary. See [`Babysit::with_supervisor_exe`].
    supervisor: Option<PathBuf>,
}

impl Babysit {
    /// Open a context rooted at `root`. Per-session state lives under
    /// `<root>/sessions/<id>/`. This is the explicit constructor that
    /// embedders use: the root never comes from the environment, but the
    /// socket directory does come from `$HOME` (see the module docs).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let uid = nix::unistd::Uid::effective().as_raw();
        let sockets = BaseDirs::new()
            .map(|base| base.home_dir().join(".babysit-sockets"))
            .filter(|dir| fits_socket_path(dir))
            .unwrap_or_else(|| PathBuf::from(format!("/tmp/babysit-{uid}")));
        Self {
            root: root.into(),
            sockets,
            cli: false,
            supervisor: None,
        }
    }

    /// Keep sockets (the sessions' and `serve.sock`) under `dir` (tests).
    #[cfg(test)]
    pub(crate) fn with_sockets_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.sockets = dir.into();
        self
    }

    /// Pin the executable that babysit re-execs as the detached worker
    /// supervisor (it is invoked as `<exe> run --detached-id <id> --root <dir>
    /// -- <cmd…>`). Use this when the embedder re-execs ITSELF and wants a stable
    /// path that outlives an upgrade/move of the running binary. When unset,
    /// babysit resolves it at spawn time, preferring `/proc/self/exe` on Linux
    /// (which stays valid even after the on-disk binary is replaced or unlinked).
    pub fn with_supervisor_exe(mut self, exe: impl Into<PathBuf>) -> Self {
        self.supervisor = Some(exe.into());
        self
    }

    /// The pinned supervisor exe override, if any (see
    /// [`with_supervisor_exe`](Self::with_supervisor_exe)).
    pub fn supervisor_override(&self) -> Option<&Path> {
        self.supervisor.as_deref()
    }

    /// Mark this context as the `babysit` CLI binary (not a library embedder).
    /// Enables exposing BABYSIT_SESSION_ID to wrapped commands and the attach
    /// banner. Library embedders never call this. Default: off (library-safe).
    pub fn cli_mode(mut self) -> Self {
        self.cli = true;
        self
    }

    /// Whether this is the CLI context (see [`cli_mode`](Self::cli_mode)).
    pub fn is_cli(&self) -> bool {
        self.cli
    }

    /// The `babysit` CLI context: the state root is always `~/.babysit`.
    /// Library embedders use [`Babysit::new`] with a path they computed.
    pub fn from_home() -> Result<Self> {
        let base = BaseDirs::new().context("could not determine home directory")?;
        Ok(Self::new(base.home_dir().join(".babysit")).cli_mode())
    }

    /// The state root (`<root>/sessions/<id>/...` live under it).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/pi` — the pi extension written by `babysit pi install`.
    pub fn pi_dir(&self) -> PathBuf {
        self.root.join("pi")
    }

    /// Where `babysit plugin install claude` writes the Claude Code plugin.
    pub fn claude_dir(&self) -> PathBuf {
        self.root.join("claude")
    }

    /// `<root>/sessions`.
    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    /// `<root>/registry.changed` — rewritten whenever a session changes in a
    /// way `babysit events` does not otherwise watch for (a finished session's
    /// note or title, a removal), so streams can skip re-checking finished
    /// sessions.
    pub(crate) fn registry_marker_path(&self) -> PathBuf {
        self.root.join("registry.changed")
    }

    /// `<root>/registry.removed` — rewritten after sessions are removed, so
    /// streams re-check out-of-scope sessions (whose ids a new session may
    /// reuse) only then, not on every note or title.
    pub(crate) fn registry_removal_marker_path(&self) -> PathBuf {
        self.root.join("registry.removed")
    }

    /// `<root>/list-cache.json` — parsed files of finished sessions, each
    /// valid while its files' stamps match (see `cache.rs`).
    pub(crate) fn list_cache_path(&self) -> PathBuf {
        self.root.join("list-cache.json")
    }

    /// `<root>/uploads/<id>` — files `babysit put` received for session `id`.
    pub fn uploads_dir(&self, id: &str) -> PathBuf {
        self.root.join("uploads").join(id)
    }

    /// `<root>/sessions/<id>`.
    pub fn session_dir(&self, id: &str) -> PathBuf {
        self.sessions_dir().join(id)
    }

    /// `<session_dir>/meta.json` — session metadata, including the current parent.
    pub fn meta_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("meta.json")
    }

    /// `<session_dir>/status.json` — live state (updated on transitions).
    pub fn status_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("status.json")
    }

    /// `<session_dir>/output.log` — the captured PTY output stream.
    pub fn output_log_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("output.log")
    }

    /// `~/.babysit-sockets/<root-hash>/<id-hash>` — the per-session control
    /// socket.
    ///
    /// Unix-domain socket paths are limited to roughly 104–108 bytes. Hashing
    /// both the root and session id keeps the socket path bounded even when the
    /// state root or valid 64-character session id is long. The control server
    /// creates the per-user directory privately (0700) before binding.
    pub fn control_socket_path(&self, id: &str) -> PathBuf {
        self.sockets
            .join(format!(
                "{:016x}",
                stable_hash(self.root.as_os_str().as_encoded_bytes())
            ))
            .join(format!("{:016x}", stable_hash(id.as_bytes())))
    }

    /// Socket location used before 0.13. Clients probe this as a fallback so an
    /// upgraded CLI can still control workers started by an older binary.
    pub fn legacy_control_socket_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("control.sock")
    }

    /// `~/.babysit-sockets/serve.sock` — the local socket of `babysit serve`.
    pub fn serve_socket_path(&self) -> PathBuf {
        self.sockets.join("serve.sock")
    }

    /// `<session_dir>/note` — optional attention note set by `flag`. Its
    /// presence means the session is flagged for a human; its contents are the
    /// message.
    pub fn note_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("note")
    }

    /// `<session_dir>/title` — optional human-readable title, set by
    /// `run --title` or `title`. Kept out of `meta.json` so it can change
    /// after start; written atomically (temp file + rename).
    pub fn title_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("title")
    }

    /// `<session_dir>/activity` — optional activity (`busy` or `idle`) the
    /// session's own program reports with `babysit activity`. Written
    /// atomically (temp file + rename).
    pub fn activity_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("activity")
    }

    /// `<root>/host-label` — this host's human-readable label, set by
    /// `babysit host-label` (see [`crate::host`]).
    pub fn host_label_path(&self) -> PathBuf {
        self.root.join("host-label")
    }

    /// `<root>/host-description` — one line on what this host is for, set by
    /// `babysit host-description` (see [`crate::host`]).
    pub fn host_description_path(&self) -> PathBuf {
        self.root.join("host-description")
    }
}

/// Unix socket paths are limited to 104 bytes including the NUL on macOS (108
/// on Linux). A control socket is `<dir>/<16 hex>/<16 hex>`, 34 bytes past
/// `dir`.
const SOCKET_PATH_MAX: usize = 103;

fn fits_socket_path(dir: &Path) -> bool {
    dir.as_os_str().as_encoded_bytes().len() + 34 <= SOCKET_PATH_MAX
}

/// Stable, dependency-free FNV-1a hash for compact socket names. This is not a
/// security primitive; it only needs deterministic, negligible-collision names
/// within one babysit root. `screenshot`'s `screen_hash` uses it too.
pub(crate) fn stable_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_is_library_mode_cli_mode_opts_in() {
        // Library embedders (Babysit::new) stay invisible: no BABYSIT_SESSION_ID
        // injected into wrapped commands, no attach banner. Only the CLI opts in.
        assert!(
            !Babysit::new("/tmp/x").is_cli(),
            "library default must be off"
        );
        assert!(
            Babysit::new("/tmp/x").cli_mode().is_cli(),
            "cli_mode opts in"
        );
    }

    #[test]
    fn supervisor_exe_override_defaults_off_and_is_settable() {
        assert_eq!(
            Babysit::new("/tmp/x").supervisor_override(),
            None,
            "no override by default — babysit resolves the exe at spawn time"
        );
        let b = Babysit::new("/tmp/x").with_supervisor_exe("/usr/local/bin/looop");
        assert_eq!(
            b.supervisor_override(),
            Some(Path::new("/usr/local/bin/looop")),
            "an embedder can pin a stable supervisor path"
        );
    }

    #[test]
    fn long_socket_dirs_do_not_fit() {
        assert!(fits_socket_path(Path::new(
            "/Users/someone/.babysit-sockets"
        )));
        assert!(!fits_socket_path(&Path::new("/").join("h".repeat(80))));
    }

    #[test]
    fn control_socket_path_is_short_and_stable_for_long_roots_and_session_ids() {
        let root = format!("/tmp/{}", "root".repeat(40));
        let bs = Babysit::new(&root);
        let id = "x".repeat(64);
        let path = bs.control_socket_path(&id);
        assert_eq!(path, bs.control_socket_path(&id));
        assert!(path.starts_with(&bs.sockets));
        assert_eq!(path.file_name().unwrap().to_string_lossy().len(), 16);
        assert!(path.as_os_str().as_encoded_bytes().len() < 100);
        assert_ne!(path, bs.control_socket_path(&"y".repeat(64)));
        assert_ne!(path, Babysit::new("/tmp/other").control_socket_path(&id));
        assert_eq!(
            bs.legacy_control_socket_path("worker"),
            Path::new(&root).join("sessions/worker/control.sock")
        );
    }
}
