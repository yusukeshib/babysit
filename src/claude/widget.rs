//! `babysit claude widget`: the rows of the plugin's session band, as JSON.
//!
//! The plugin's hooks module (`claude/hooks/register.tsx`) runs this on a
//! timer with the session's hook environment (`$CLAUDE_PID`) and draws the
//! band above the prompt from it, as pi's session widget does: the babysit
//! sessions this Claude process started (not the ones it only addressed by
//! babysit id) that are still running, oldest first. Each row carries a
//! `babysit://` URL that opens the session in whatever app handles the
//! scheme (babysit-app); the host in it is this machine's tailnet host when
//! its `babysit serve` listens, so the link works on the machine that opens it.
//!
//! Output: `{"items":[{kind, id, title, link, host?, startedAt}]}`; `host` is
//! absent for this machine. With no Claude state or nothing running, the
//! items are empty, and no babysit command is run when nothing was started.

use super::bs::{BsOpts, LOCAL_HOST, bs};
use super::state::{Meta, all_meta, state_key, state_root};
use super::tools::BabysitTools;
use super::util::one_line;
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

/// Longest title in characters: the band truncates to its width anyway.
const TITLE_CHARS: usize = 200;

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WidgetItem {
    /// "process" or "subagent".
    pub kind: String,
    /// The id the model uses.
    pub id: String,
    pub title: String,
    pub link: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub started_at: i64,
}

#[derive(Debug, Default, Serialize)]
pub struct WidgetRows {
    pub items: Vec<WidgetItem>,
}

/// `text` as JavaScript's `encodeURIComponent` writes it.
fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The `babysit://` URL that names a session (pi's `sessionLink`).
pub fn session_link(host: &str, babysit_id: &str) -> String {
    format!(
        "babysit://open?host={}&session={}",
        encode_component(host),
        encode_component(babysit_id)
    )
}

/// What a row is called: the recorded description, else the command or task.
fn title(meta: &Meta) -> String {
    let text = [&meta.description, &meta.command, &meta.task]
        .into_iter()
        .flatten()
        .map(|t| t.trim())
        .find(|t| !t.is_empty())
        .unwrap_or(&meta.id);
    one_line(text, TITLE_CHARS)
}

/// The rows for `metas`, given which (host, babysit id) pairs are running and
/// the host a link names for this machine.
pub fn rows(metas: &[Meta], running: impl Fn(&str, &str) -> bool, self_host: &str) -> WidgetRows {
    let items = metas
        .iter()
        .filter(|meta| !meta.reference)
        .filter(|meta| running(meta.host_or_local(), &meta.babysit_id))
        .map(|meta| {
            let host = meta.host_or_local();
            let link_host = if host == LOCAL_HOST { self_host } else { host };
            WidgetItem {
                kind: meta.kind.clone(),
                id: meta.id.clone(),
                title: title(meta),
                link: session_link(link_host, &meta.babysit_id),
                host: (host != LOCAL_HOST).then(|| host.to_string()),
                started_at: meta.started_at,
            }
        })
        .collect();
    WidgetRows { items }
}

/// This machine's `ts://` host from `babysit tailnet status --json`, if its
/// serve listens on the tailnet.
async fn self_host() -> Option<String> {
    let r = bs(
        &["tailnet", "status", "--json"],
        BsOpts::default().timeout(3_000),
    )
    .await;
    if r.code != 0 {
        return None;
    }
    let status: Value = serde_json::from_str(&r.stdout).ok()?;
    status["host"].as_str().map(str::to_string)
}

/// The Claude process's state directory, without creating it.
fn state_dir(claude_pid: i32) -> Option<PathBuf> {
    let dir = state_root().join("state").join(state_key(claude_pid)?);
    dir.is_dir().then_some(dir)
}

pub async fn collect(claude_pid: i32) -> WidgetRows {
    let Some(dir) = state_dir(claude_pid) else {
        return WidgetRows::default();
    };
    let metas: Vec<Meta> = all_meta(&dir)
        .into_iter()
        .filter(|meta| !meta.reference)
        .collect();
    if metas.is_empty() {
        return WidgetRows::default();
    }
    let ((listed, _failed), self_host) =
        tokio::join!(BabysitTools::list_rows(&metas, None), self_host());
    let self_host = self_host.unwrap_or_else(|| LOCAL_HOST.to_string());
    rows(
        &metas,
        |host, id| {
            listed
                .get(&(host.to_string(), id.to_string()))
                .is_some_and(|row| row.is_running())
        },
        &self_host,
    )
}

/// `babysit claude widget`: print the rows; always exits 0 so the band
/// treats a failure as nothing to show.
pub async fn main() -> i32 {
    let env = super::limits::process_env();
    let claude_pid = env
        .get("CLAUDE_PID")
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| nix::unistd::getppid().as_raw());
    let rows = collect(claude_pid).await;
    println!(
        "{}",
        serde_json::to_string(&rows).unwrap_or_else(|_| "{\"items\":[]}".into())
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: &str, kind: &str, host: Option<&str>, started_at: i64) -> Meta {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "babysitId": format!("{id}-abc123"),
            "host": host,
            "kind": kind,
            "startedAt": started_at,
        }))
        .unwrap()
    }

    #[test]
    fn rows_keep_running_sessions_started_here() {
        let mut described = meta("build", "process", None, 1);
        described.description = Some("cargo build\nrelease".into());
        described.command = Some("cargo build --release".into());
        let mut agent = meta("rev", "subagent", Some("ts://gpu"), 2);
        agent.task = Some("review the diff".into());
        let done = meta("old", "process", None, 3);
        let mut referenced = meta("other", "process", None, 4);
        referenced.reference = true;
        let metas = vec![described, agent, done, referenced];
        let out = rows(&metas, |_, id| id != "old-abc123", "ts://mac");
        assert_eq!(
            out.items,
            vec![
                WidgetItem {
                    kind: "process".into(),
                    id: "build".into(),
                    title: "cargo build\\nrelease".into(),
                    link: "babysit://open?host=ts%3A%2F%2Fmac&session=build-abc123".into(),
                    host: None,
                    started_at: 1,
                },
                WidgetItem {
                    kind: "subagent".into(),
                    id: "rev".into(),
                    title: "review the diff".into(),
                    link: "babysit://open?host=ts%3A%2F%2Fgpu&session=rev-abc123".into(),
                    host: Some("ts://gpu".into()),
                    started_at: 2,
                },
            ]
        );
    }

    #[test]
    fn links_encode_like_encode_uri_component() {
        assert_eq!(
            session_link("ts://a b", "x/é"),
            "babysit://open?host=ts%3A%2F%2Fa%20b&session=x%2F%C3%A9"
        );
    }

    #[test]
    fn title_falls_back_to_the_id() {
        assert_eq!(title(&meta("x", "process", None, 0)), "x");
    }

    #[test]
    fn json_uses_camel_case_and_omits_local_host() {
        let out = rows(&[meta("a", "process", None, 5)], |_, _| true, LOCAL_HOST);
        assert_eq!(
            serde_json::to_value(&out).unwrap(),
            serde_json::json!({"items": [{
                "kind": "process", "id": "a", "title": "a",
                "link": "babysit://open?host=local&session=a-abc123", "startedAt": 5,
            }]})
        );
    }
}
