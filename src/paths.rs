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
//!
//! When the disk is full, a new session starts in the spill directory, a
//! memory-backed per-user directory (see [`Babysit::spill_dir`]), and its
//! worker moves it to `<root>/sessions/<id>` once the disk has room.
//! [`Babysit::session_dir`] finds a session in either place.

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
    /// The memory-backed directory sessions start in when the disk is full
    /// (`None`: there is none, and a launch on a full disk fails).
    spill: Option<PathBuf>,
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
            spill: default_spill_dir(uid),
        }
    }

    /// Spill sessions to `dir` instead of the default (tests).
    #[cfg(test)]
    pub(crate) fn with_spill_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.spill = dir;
        self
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

    /// `<root>/registry.changed` — gets a line, with the session's id,
    /// whenever a session changes in a way `babysit events` does not otherwise
    /// watch for (a finished session's note, title or parent, a removal), so
    /// streams can skip re-checking the other finished sessions.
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

    /// The directory of session `id`: `<root>/sessions/<id>`, or its spill
    /// directory while the session is there (it started while the disk was
    /// full and has not moved yet). A session in neither place gets the
    /// disk path.
    pub fn session_dir(&self, id: &str) -> PathBuf {
        let disk = self.disk_session_dir(id);
        if let Some(spilled) = self.spill_session_dir(id)
            && std::fs::symlink_metadata(&disk).is_err()
            && std::fs::symlink_metadata(&spilled).is_ok_and(|m| m.is_dir())
        {
            return spilled;
        }
        disk
    }

    /// `<root>/sessions/<id>`, wherever the session is.
    pub fn disk_session_dir(&self, id: &str) -> PathBuf {
        self.sessions_dir().join(id)
    }

    /// The per-root part of the spill directory:
    /// `<spill>/<root-hash>`. Holds `sessions/<id>` of the sessions that
    /// started while the disk was full. `<spill>` is `$BABYSIT_SPILL_DIR`,
    /// else on Linux `/dev/shm/babysit-spill-<uid>`: memory-backed, so a full
    /// disk does not stop it, and the same for every process of the user
    /// whatever its environment. Elsewhere there is none by default.
    /// `None` too when `<spill>` exists but is not a private directory of
    /// this user (`/dev/shm` is shared: another user could create it first).
    pub fn spill_dir(&self) -> Option<PathBuf> {
        let spill = self.spill.as_ref().filter(|spill| spill_trusted(spill))?;
        Some(spill.join(format!(
            "{:016x}",
            stable_hash(self.root.as_os_str().as_encoded_bytes())
        )))
    }

    /// `<spill_dir>/sessions`.
    pub fn spill_sessions_dir(&self) -> Option<PathBuf> {
        self.spill_dir().map(|dir| dir.join("sessions"))
    }

    /// `<spill_dir>/sessions/<id>`.
    pub fn spill_session_dir(&self, id: &str) -> Option<PathBuf> {
        self.spill_sessions_dir().map(|dir| dir.join(id))
    }

    /// Where a worker binds its control socket when the sockets directory
    /// is on a full disk: `<spill>/sockets/<root-hash>/<id-hash>`; `None` if
    /// there is no spill directory or the path is too long for a socket.
    pub fn spill_control_socket_path(&self, id: &str) -> Option<PathBuf> {
        let sockets = self
            .spill
            .as_ref()
            .filter(|spill| spill_trusted(spill))?
            .join("sockets");
        fits_socket_path(&sockets).then(|| Self::socket_in(&sockets, &self.root, id))
    }

    fn socket_in(dir: &Path, root: &Path, id: &str) -> PathBuf {
        dir.join(format!(
            "{:016x}",
            stable_hash(root.as_os_str().as_encoded_bytes())
        ))
        .join(format!("{:016x}", stable_hash(id.as_bytes())))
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
        Self::socket_in(&self.sockets, &self.root, id)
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

/// The spill directory (see [`Babysit::spill_dir`]) without the root part.
fn default_spill_dir(uid: u32) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("BABYSIT_SPILL_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    if !cfg!(target_os = "linux") {
        return None;
    }
    let shm = Path::new("/dev/shm");
    shm.is_dir()
        .then(|| shm.join(format!("babysit-spill-{uid}")))
}

/// Whether the spill directory can be used: missing (it is created private
/// when needed), or a real directory (not a symlink) of the effective user
/// that others cannot write to.
fn spill_trusted(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match std::fs::symlink_metadata(dir) {
        Ok(m) => {
            m.is_dir() && m.uid() == nix::unistd::Uid::effective().as_raw() && m.mode() & 0o022 == 0
        }
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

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
    fn only_a_private_spill_directory_of_this_user_is_used() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("babysit-spill-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bs = Babysit::new("/tmp/x").with_spill_dir(Some(dir.clone()));
        // Missing: created private when needed.
        assert!(bs.spill_dir().is_some());
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(bs.spill_dir().is_some());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(bs.spill_dir().is_none());
        assert!(bs.spill_control_socket_path("s").is_none());
        std::fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink("/tmp", &dir).unwrap();
        assert!(bs.spill_dir().is_none());
        std::fs::remove_file(&dir).unwrap();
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
