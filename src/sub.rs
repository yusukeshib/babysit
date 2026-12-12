//! `babysit` subcommand handlers (the "API" surface that agents use).
//!
//! Every handler is a method on [`Babysit`], so it operates on an explicit
//! state root rather than a process-global one. `list` is answered directly from
//! disk; the others open a short-lived connection to the session's control
//! socket and forward the request as a JSON line.

use crate::cli::ShotFormat;
use crate::control::{Request, Response, last_n_lines};
use crate::paths::Babysit;
use crate::session::{self, Meta, NamespaceFilter, State, Status};
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Local, Utc};
use regex::Regex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

impl Babysit {
    /// List sessions matching `filter`. With `recent` (an age such as `1d`),
    /// only sessions [recent](session::is_recent) within it.
    pub async fn list(
        &self,
        filter: &NamespaceFilter,
        recent: Option<String>,
        json: bool,
        watch: bool,
        interval: String,
    ) -> Result<()> {
        use std::io::IsTerminal as _;
        let recent = recent.as_deref().map(session::parse_age).transpose()?;
        // Screen-clearing only makes sense on a terminal; when stdout is piped
        // or redirected, fall through to a single plain render instead of
        // emitting cursor/clear escapes in a loop forever.
        let is_tty = std::io::stdout().is_terminal();
        if json || !watch || !is_tty {
            let entries = gather_list_entries(self, filter, recent).await?;
            if json {
                let arr: Vec<serde_json::Value> = entries
                    .iter()
                    .map(
                        |ListEntry {
                             meta: m,
                             status: s,
                             note,
                             title,
                         }| {
                            serde_json::json!({
                                "id": m.id,
                                "namespace": m.namespace,
                                "parent": m.parent,
                                "cwd": m.cwd,
                                "cmd": m.cmd,
                                "state": s.state,
                                "alive": is_owner_alive(m, s),
                                "status": session::status_str(s.state, is_owner_alive(m, s)),
                                "exit_code": s.exit_code,
                                "started_at": m.started_at,
                                "last_change": s.last_change,
                                "note": note,
                                "title": title,
                            })
                        },
                    )
                    .collect();
                println!("{}", serde_json::to_string_pretty(&arr)?);
            } else {
                print!("{}", render_list_text(&entries, is_tty, &[], 0));
            }
            return Ok(());
        }

        // --watch: redraw the list in place until interrupted. A zero period
        // would make `tokio::time::interval` panic.
        let period = crate::run::parse_interval(&interval)?;
        use std::io::Write as _;
        let color = is_tty;
        let mut ticker = tokio::time::interval(period);
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    // Show the cursor again and move below the cleared region.
                    print!("\x1b[?25h");
                    let _ = std::io::stdout().flush();
                    println!();
                    return Ok(());
                }
                _ = ticker.tick() => {
                    let entries = gather_list_entries(self, filter, recent).await?;
                    // Read each session's latest output line (cheap: tail of
                    // the log only) so the watch view shows current activity.
                    let mut last_lines = Vec::with_capacity(entries.len());
                    for entry in &entries {
                        last_lines.push(read_last_output_line(self, &entry.meta.id).await);
                    }
                    let cols = match crossterm::terminal::size() {
                        Ok((c, _)) if c > 0 => c as usize,
                        _ => 80,
                    };
                    let now = Local::now().format("%H:%M:%S");
                    let body = render_list_text(&entries, color, &last_lines, cols);
                    // Clear screen + home cursor, hide cursor while drawing.
                    let mut out = std::io::stdout();
                    let header = if color {
                        format!("\x1b[2mevery {interval}  {now}  (Ctrl-C to stop)\x1b[0m\n")
                    } else {
                        format!("every {interval}  {now}  (Ctrl-C to stop)\n")
                    };
                    let _ = write!(out, "\x1b[?25l\x1b[2J\x1b[H{header}{body}");
                    let _ = out.flush();
                }
            }
        }
    }

    pub async fn status(&self, session: Option<String>, json: bool) -> Result<()> {
        let id = session::resolve(self, session).await?;
        // Prefer the live state via the control socket; fall back to disk if
        // the babysit process isn't running.
        let resp = request(self, &id, &Request::Status).await;
        let data = match resp {
            Ok(r) if r.ok => r.data,
            _ => {
                // Disk fallback (worker dead). Keep the same shape an agent
                // polls for: `output_bytes` from the log size; `screen_seq` is
                // live-only, so report it as null.
                let mut obj = serde_json::to_value(session::read_status(self, &id).await?)?;
                if let serde_json::Value::Object(map) = &mut obj {
                    let output_bytes = tokio::fs::metadata(self.output_log_path(&id))
                        .await
                        .map(|m| m.len())
                        .unwrap_or(0);
                    map.insert("output_bytes".into(), output_bytes.into());
                    map.insert("screen_seq".into(), serde_json::Value::Null);
                }
                obj
            }
        };
        if json {
            let mut out = serde_json::Map::new();
            out.insert("session".into(), serde_json::Value::String(id));
            out.insert("status".into(), data);
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            let s: Status = serde_json::from_value(data)?;
            let meta = session::read_meta(self, &id).await.ok();
            println!("session: {id}");
            if let Some(m) = meta.as_ref() {
                println!("cmd:     {}", m.cmd.join(" "));
            }
            println!("state:   {}", state_label_for(meta.as_ref(), &s));
            if let Some(c) = s.exit_code {
                println!("exit:    {c}");
            }
            if let Some(note) = session::read_note(self, &id).await {
                println!("flag:    ⚑ {note}");
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn log(
        &self,
        session: Option<String>,
        tail: Option<usize>,
        grep: Option<String>,
        raw: bool,
        since: Option<u64>,
        follow: bool,
        json: bool,
        timestamps: bool,
    ) -> Result<()> {
        let id = session::resolve(self, session).await?;
        let path = self.output_log_path(&id);
        let re = grep
            .as_deref()
            .map(Regex::new)
            .transpose()
            .context("invalid --grep regex")?;

        if follow {
            return follow_log(self, &id, &path, raw, since.unwrap_or(0), re.as_ref()).await;
        }

        if let Some(off) = since {
            // Incremental read straight from the (append-only) log file.
            let (text, offset) = read_slice(&path, off, raw).await?;
            if timestamps {
                let rows =
                    capture_rows_in(&path.with_extension("timestamps.jsonl"), off, offset).await;
                let done = is_finished(self, &id).await;
                let obj = serde_json::json!({ "text": text, "offset": offset, "done": done, "timestamps": rows });
                println!("{}", serde_json::to_string(&obj)?);
                return Ok(());
            }
            emit_log(self, &id, grep_filter(text, re.as_ref()), offset, json).await
        } else {
            // Whole log (or --tail). Prefer the live socket; fall back to disk.
            // With --grep we fetch the full log and filter+tail client-side, so
            // the server-side tail is skipped.
            let server_tail = if re.is_some() { None } else { tail };
            let resp = request(
                self,
                &id,
                &Request::Log {
                    tail: server_tail,
                    raw,
                },
            )
            .await;
            let text = match resp {
                Ok(r) if r.ok => r
                    .data
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                _ => {
                    let bytes = tokio::fs::read(&path).await.unwrap_or_default();
                    let processed = if raw {
                        bytes
                    } else {
                        strip_ansi_escapes::strip(&bytes)
                    };
                    let text = String::from_utf8_lossy(&processed).into_owned();
                    match server_tail {
                        Some(n) => last_n_lines(&text, n),
                        None => text,
                    }
                }
            };
            // Apply --grep, then --tail to the matching lines.
            let text = match re.as_ref() {
                Some(re) => {
                    let filtered = grep_filter(text, Some(re));
                    match tail {
                        Some(n) => last_n_lines(&filtered, n),
                        None => filtered,
                    }
                }
                None => text,
            };
            let offset = tokio::fs::metadata(&path)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            emit_log(self, &id, text, offset, json).await
        }
    }

    /// Capture the current visible screen of a session. Prefers the live worker
    /// (via the control socket); if the worker is gone, falls back to replaying
    /// the on-disk output log through a fresh virtual terminal.
    pub async fn screenshot(
        &self,
        session: Option<String>,
        format: ShotFormat,
        trim: bool,
    ) -> Result<()> {
        let id = session::resolve(self, session).await?;
        let req = Request::Screenshot { format, trim };
        let data = match request(self, &id, &req).await {
            Ok(r) if r.ok => r.data,
            _ => {
                // Worker not running: render from the log on disk.
                let bytes = tokio::fs::read(self.output_log_path(&id))
                    .await
                    .unwrap_or_default();
                crate::render::render_log(&bytes, format, trim)
            }
        };

        match format {
            // For text formats the rendered screen is the payload; print it raw.
            // JSON returns the full metadata object (size, cursor, cells).
            ShotFormat::Plain | ShotFormat::Ansi => {
                if let Some(text) = data.get("text").and_then(|v| v.as_str()) {
                    println!("{text}");
                }
            }
            ShotFormat::Json => println!("{}", serde_json::to_string_pretty(&data)?),
        }
        Ok(())
    }

    pub async fn restart(&self, session: Option<String>, json: bool) -> Result<()> {
        let id = session::resolve(self, session).await?;
        let data = operate(self, &id, &Request::Restart, "restart").await?;
        emit_result(json, data, || format!("restarted session {id}"))
    }

    pub async fn kill(
        &self,
        session: Option<String>,
        filter: &NamespaceFilter,
        json: bool,
    ) -> Result<()> {
        if !filter.is_all() {
            anyhow::ensure!(
                session.is_none(),
                "-s cannot be combined with --namespace/--namespace-prefix"
            );
            return self.kill_namespace(filter, json).await;
        }
        let id = session::resolve(self, session).await?;
        let data = operate(self, &id, &Request::Kill, "kill").await?;
        emit_result(json, data, || format!("killed session {id}"))
    }

    /// Kill every live session matching `filter`. A session that finishes on
    /// its own between the scan and the kill counts as skipped, not failed.
    /// Fails (after reporting every session) if any kill failed.
    async fn kill_namespace(&self, filter: &NamespaceFilter, json: bool) -> Result<()> {
        let entries = gather_list_entries(self, filter, None).await?;
        let mut results = Vec::new();
        let mut failed = 0usize;
        for entry in entries
            .iter()
            .filter(|e| is_owner_alive(&e.meta, &e.status))
        {
            let id = &entry.meta.id;
            match operate(self, id, &Request::Kill, "kill").await {
                Ok(data) => {
                    if !json {
                        println!("killed session {id}");
                    }
                    results.push(serde_json::json!({ "id": id, "result": data }));
                }
                Err(error) => {
                    let finished = session::read_status(self, id)
                        .await
                        .is_ok_and(|s| s.state.is_terminal());
                    if finished {
                        results.push(serde_json::json!({ "id": id, "skipped": "finished" }));
                        continue;
                    }
                    failed += 1;
                    if !json {
                        eprintln!("babysit: {error:#}");
                    }
                    results.push(serde_json::json!({ "id": id, "error": format!("{error:#}") }));
                }
            }
        }
        if json {
            println!("{}", serde_json::to_string(&results)?);
        } else if results.is_empty() {
            println!("(no live sessions)");
        }
        anyhow::ensure!(failed == 0, "failed to kill {failed} session(s)");
        Ok(())
    }

    pub async fn send(
        &self,
        session: Option<String>,
        text: String,
        newline: bool,
        json: bool,
    ) -> Result<()> {
        let id = session::resolve(self, session).await?;
        let data = operate(self, &id, &Request::Send { text, newline }, "send").await?;
        // Non-JSON success stays silent (as before); JSON returns {sent, offset}.
        if json {
            println!("{}", serde_json::to_string(&data)?);
        }
        Ok(())
    }

    /// Send one or more named keys (e.g. `Down Down Enter`, `C-c`) to the
    /// wrapped command by encoding them to their terminal byte sequences and
    /// writing them raw (no trailing newline).
    pub async fn key(&self, session: Option<String>, keys: Vec<String>, json: bool) -> Result<()> {
        let id = session::resolve(self, session).await?;
        let mut bytes = Vec::new();
        for name in &keys {
            let seq = key_to_bytes(name).ok_or_else(|| {
                anyhow!("unknown key `{name}` (try Enter, Tab, Esc, Up, C-c, F1, …)")
            })?;
            bytes.extend_from_slice(&seq);
        }
        // Key escape sequences are ASCII, so a lossless String round-trips them
        // over the JSON `send` op without a newline.
        let text = String::from_utf8(bytes).expect("key sequences are ASCII");
        let data = operate(
            self,
            &id,
            &Request::Send {
                text,
                newline: false,
            },
            "send keys",
        )
        .await?;
        if json {
            println!("{}", serde_json::to_string(&data)?);
        }
        Ok(())
    }

    /// Resize a session's terminal from a `COLSxROWS` string.
    pub async fn resize(&self, session: Option<String>, size: String, json: bool) -> Result<()> {
        let id = session::resolve(self, session).await?;
        let (cols, rows) = crate::run::parse_size(&size)?;
        let data = operate(self, &id, &Request::Resize { cols, rows }, "resize").await?;
        emit_result(json, data, || {
            format!("resized session {id} to {cols}x{rows}")
        })
    }

    /// Flag a session for human attention, with an optional note.
    pub async fn flag(
        &self,
        session: Option<String>,
        message: Option<String>,
        json: bool,
    ) -> Result<()> {
        let id = session::resolve(self, session).await?;
        let msg = message.unwrap_or_else(|| "needs attention".to_string());
        session::write_note(self, &id, &msg).await?;
        emit_result(
            json,
            serde_json::json!({ "flagged": true, "note": msg }),
            || format!("flagged session {id}: {msg}"),
        )
    }

    /// Clear a session's attention flag.
    pub async fn unflag(&self, session: Option<String>, json: bool) -> Result<()> {
        let id = session::resolve(self, session).await?;
        session::clear_note(self, &id).await?;
        emit_result(json, serde_json::json!({ "unflagged": true }), || {
            format!("unflagged session {id}")
        })
    }

    /// Set (`text`) or remove (`clear`) a session's human-readable title.
    /// Works whether or not the worker is alive. An empty title after
    /// normalization is an error; use `clear` to remove one.
    pub async fn title(
        &self,
        session: Option<String>,
        text: Option<String>,
        clear: bool,
        json: bool,
    ) -> Result<()> {
        let id = session::resolve(self, session).await?;
        match (text, clear) {
            (Some(text), false) => {
                let title = session::write_title(self, &id, &text).await?;
                emit_result(
                    json,
                    serde_json::json!({ "id": id, "title": title }),
                    || format!("titled session {id}: {title}"),
                )
            }
            (None, true) => {
                session::clear_title(self, &id).await?;
                emit_result(json, serde_json::json!({ "id": id, "title": null }), || {
                    format!("cleared title of session {id}")
                })
            }
            _ => Err(anyhow!("pass either a title or --clear")),
        }
    }

    /// Block until `pattern` (a regex) appears in the output, or `timeout`
    /// elapses. Scans incrementally from `since` if given, else from the
    /// current end when `from_now`, else from the start of the log. With
    /// `screen`, matches against the rendered virtual-terminal grid instead of
    /// the raw stream (for full-screen TUIs). Returns 0 on match, 124 on
    /// timeout, 1 if the session ends before the pattern appears.
    #[allow(clippy::too_many_arguments)]
    pub async fn expect(
        &self,
        session: Option<String>,
        pattern: String,
        timeout: String,
        since: Option<u64>,
        from_now: bool,
        raw: bool,
        screen: bool,
        json: bool,
    ) -> Result<i32> {
        let id = session::resolve(self, session).await?;
        let path = self.output_log_path(&id);
        let re = Regex::new(&pattern).context("invalid expect regex")?;
        let timeout = crate::run::parse_timeout(&timeout)?;
        let deadline = timeout.map(|d| std::time::Instant::now() + d);

        if screen {
            return expect_screen(self, &id, &re, &pattern, deadline, json).await;
        }

        // Where to start scanning. Default: the whole log, so an already-printed
        // marker still matches. `--from-now` opts into stream semantics;
        // `--since` is the race-free way to wait for output after a point.
        let mut off = match since {
            Some(o) => o,
            None if from_now => tokio::fs::metadata(&path)
                .await
                .map(|m| m.len())
                .unwrap_or(0),
            None => 0,
        };
        let mut buf = String::new();

        loop {
            let (text, new_off) = read_slice(&path, off, raw).await?;
            off = new_off;
            if !text.is_empty() {
                buf.push_str(&text);
                if let Some(m) = re.find(&buf) {
                    if json {
                        let obj = serde_json::json!({
                            "matched": m.as_str(),
                            "offset": off,
                        });
                        println!("{}", serde_json::to_string(&obj)?);
                    } else {
                        println!("{}", m.as_str());
                    }
                    return Ok(0);
                }
            }
            if is_finished(self, &id).await {
                // Drain any final bytes once more before giving up.
                let (tail, _) = read_slice(&path, off, raw).await?;
                buf.push_str(&tail);
                if re.is_match(&buf) {
                    return Ok(0);
                }
                eprintln!("babysit: session {id} ended before matching /{pattern}/");
                return Ok(1);
            }
            if let Some(dl) = deadline
                && std::time::Instant::now() >= dl
            {
                eprintln!("babysit: timed out waiting for /{pattern}/ in session {id}");
                return Ok(124);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// Block until the session's output has been quiet for `settle`. Returns
    /// immediately (idle) if the session already finished; exits 124 on timeout.
    pub async fn wait_idle(
        &self,
        session: Option<String>,
        settle: String,
        timeout: String,
    ) -> Result<i32> {
        let id = session::resolve(self, session).await?;
        let path = self.output_log_path(&id);
        let settle = crate::run::parse_duration(&settle)?;
        let timeout = crate::run::parse_timeout(&timeout)?;
        let deadline = timeout.map(|d| std::time::Instant::now() + d);

        let mut last_size = tokio::fs::metadata(&path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let mut quiet_since = std::time::Instant::now();

        loop {
            let size = tokio::fs::metadata(&path)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            if size != last_size {
                last_size = size;
                quiet_since = std::time::Instant::now();
            } else if quiet_since.elapsed() >= settle {
                return Ok(0);
            }
            // A finished session is, by definition, idle.
            if is_finished(self, &id).await {
                return Ok(0);
            }
            if let Some(dl) = deadline
                && std::time::Instant::now() >= dl
            {
                eprintln!("babysit: timed out waiting for session {id} to settle");
                return Ok(124);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Block until the session's wrapped command exits, then return its exit
    /// code. Polls the on-disk status, gives up with exit 124 after `timeout`,
    /// and returns 137 if the owning babysit process dies without recording a
    /// terminal state.
    pub async fn wait(&self, session: Option<String>, timeout: Option<String>) -> Result<i32> {
        let id = session::resolve(self, session).await?;
        let timeout = match timeout {
            Some(s) => crate::run::parse_timeout(&s)?,
            None => None,
        };
        let deadline = timeout.map(|d| std::time::Instant::now() + d);

        loop {
            if let Ok(status) = session::read_status(self, &id).await {
                match status.state {
                    // An exit without a code is never a success.
                    State::Exited => return Ok(status.exit_code.unwrap_or(1)),
                    State::Killed => return Ok(status.exit_code.unwrap_or(130)),
                    State::Starting | State::Running => {
                        // Owner gone without a terminal state ⇒ it crashed.
                        if let Ok(meta) = session::read_meta(self, &id).await
                            && !session::is_pid_alive(meta.babysit_pid)
                        {
                            eprintln!("babysit: session {id} owner died before exiting");
                            return Ok(137);
                        }
                    }
                }
            }
            if let Some(dl) = deadline
                && std::time::Instant::now() >= dl
            {
                eprintln!("babysit: timed out waiting for session {id}");
                return Ok(124);
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    /// Delete session directories for sessions that are in a terminal state
    /// (exited / killed) or whose owning babysit process has died. Live
    /// sessions (running, with a live owner) are never touched.
    pub async fn prune(
        &self,
        filter: &NamespaceFilter,
        older_than: Option<String>,
        dry_run: bool,
        json: bool,
    ) -> Result<()> {
        let older_than = older_than.as_deref().map(session::parse_age).transpose()?;
        let cutoff = older_than.map(|age| Utc::now() - age);
        let ids = session::list_ids(self).await?;
        let mut targets: Vec<(String, Meta)> = Vec::new();
        for id in &ids {
            let meta = match session::read_meta(self, id).await {
                Ok(m) => m,
                // Unparseable meta — leave it alone rather than silently nuke it.
                Err(_) => continue,
            };
            if !filter.matches(meta.namespace.as_deref()) {
                continue;
            }
            let status = session::read_status(self, id).await.ok();
            if let Some(cutoff) = cutoff {
                let last_change = status
                    .as_ref()
                    .map_or(meta.started_at, |status| status.last_change);
                if last_change > cutoff {
                    continue;
                }
            }
            let alive = session::is_pid_alive(meta.babysit_pid);
            let should_delete = match status.as_ref().map(|s| s.state) {
                Some(State::Exited | State::Killed) => true,
                // Starting/Running with a dead owner ⇒ "dead" in `babysit list`.
                Some(State::Starting | State::Running) if !alive => true,
                // No status file at all and no live owner ⇒ orphan.
                None if !alive => true,
                _ => false,
            };
            if should_delete {
                targets.push((id.clone(), meta));
            }
        }

        if targets.is_empty() {
            if json {
                println!("[]");
            } else {
                println!("(nothing to prune)");
            }
            return Ok(());
        }

        let mut results = Vec::new();
        for (id, meta) in &targets {
            let cmd = meta.cmd.join(" ");
            if dry_run {
                if !json {
                    println!("would delete {id}  {cmd}");
                }
                results.push(serde_json::json!({ "id": id, "cmd": cmd, "deleted": false }));
            } else {
                let dir = self.session_dir(id);
                if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
                    eprintln!("babysit: failed to remove {}: {e}", dir.display());
                    continue;
                }
                let _ = tokio::fs::remove_file(self.control_socket_path(id)).await;
                let _ = tokio::fs::remove_file(self.legacy_control_socket_path(id)).await;
                if !json {
                    println!("deleted {id}  {cmd}");
                }
                results.push(serde_json::json!({ "id": id, "cmd": cmd, "deleted": true }));
            }
        }
        // Even a failed removal may have deleted some of a session's files.
        if !dry_run {
            session::mark_registry_removed(self).await?;
        }
        if json {
            println!("{}", serde_json::to_string_pretty(&results)?);
        }
        Ok(())
    }
}

/// Read the most recent non-blank output line of a session, cheaply: only the
/// tail of `output.log` is read, then ANSI escapes are stripped and control
/// chars dropped. Returns `None` if there's no log or no printable line. For
/// full-screen TUIs that redraw in place the raw tail is a partial frame, so
/// the result may look noisy — a best-effort "what's happening now" hint.
async fn read_last_output_line(bs: &Babysit, id: &str) -> Option<String> {
    use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
    const TAIL_BYTES: u64 = 8192;
    let mut file = tokio::fs::File::open(bs.output_log_path(id)).await.ok()?;
    let len = file.metadata().await.ok()?.len();
    let start = len.saturating_sub(TAIL_BYTES);
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).await.ok()?;
    let stripped = strip_ansi_escapes::strip(&buf);
    let text = String::from_utf8_lossy(&stripped);
    last_visible_line(&text)
}

/// Extract the latest visible line from ANSI-stripped output. Splits on CR *and*
/// LF: full-screen TUIs overwrite the current line with a bare `\r` (no newline)
/// between redraws, so `lines()` would glue an entire spinner history into one
/// cell. Splitting on `\r` too isolates the latest frame. Residual control
/// chars are dropped so the cell can't smear across the terminal.
fn last_visible_line(text: &str) -> Option<String> {
    let line = text
        .split(['\n', '\r'])
        .map(str::trim_end)
        .rev()
        .find(|l| !l.trim().is_empty())?;
    let cleaned: String = line.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Truncate `s` to at most `max` display columns (char count), appending an
/// ellipsis when clipped. `max == 0` means no limit.
fn truncate_cols(s: &str, max: usize) -> String {
    if max == 0 || s.chars().count() <= max {
        return s.to_string();
    }
    let take = max.saturating_sub(1);
    let mut out: String = s.chars().take(take).collect();
    out.push('\u{2026}');
    out
}

/// One session as read from disk for `list` and namespace operations.
struct ListEntry {
    meta: Meta,
    status: Status,
    note: Option<String>,
    title: Option<String>,
}

/// The sessions matching `filter`, and recent within `recent` if given.
async fn gather_list_entries(
    bs: &Babysit,
    filter: &NamespaceFilter,
    recent: Option<chrono::Duration>,
) -> Result<Vec<ListEntry>> {
    let since = recent.map(|age| Utc::now() - age);
    let mut entries: Vec<_> = session::read_sessions(bs, filter, since)
        .await?
        .into_iter()
        .map(|files| ListEntry {
            meta: files.meta,
            status: files.status.unwrap_or_else(Status::starting),
            note: files.note,
            title: files.title,
        })
        .collect();
    // Most-recently-active first.
    entries.sort_by_key(|e| std::cmp::Reverse(e.status.last_change));
    Ok(entries)
}

/// Render the session table to a string (no trailing print). `color` enables
/// ANSI dim/state coloring. When `last_lines` is non-empty it is indexed in
/// step with `entries`; each present line is printed dimmed under its row,
/// truncated to `width` columns (0 = no limit).
fn render_list_text(
    entries: &[ListEntry],
    color: bool,
    last_lines: &[Option<String>],
    width: usize,
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if entries.is_empty() {
        out.push_str("(no sessions)\n");
        return out;
    }
    // Precompute each row's display columns so we can size each column to
    // its widest value; fixed widths break alignment when an id is long.
    let rows: Vec<(String, String, String, String)> = entries
        .iter()
        .map(
            |ListEntry {
                 meta: m,
                 status: s,
                 note,
                 title,
             }| {
                let age = format_age(m.started_at, Utc::now());
                // A title, when set, replaces the command in the table.
                let cmd = title.clone().unwrap_or_else(|| m.cmd.join(" "));
                // A flagged session is prefixed with ⚑ and its note appended, so
                // a human scanning `babysit ls` sees what needs attention.
                let suffix = match note {
                    Some(n) if !n.is_empty() => format!("  ⚑ {n}"),
                    Some(_) => "  ⚑".to_string(),
                    None => String::new(),
                };
                (
                    m.id.clone(),
                    state_label_for(Some(m), s),
                    age,
                    format!("{cmd}{suffix}"),
                )
            },
        )
        .collect();

    let id_w = rows
        .iter()
        .map(|r| r.0.chars().count())
        .chain(std::iter::once("ID".len()))
        .max()
        .unwrap_or(2);
    let state_w = rows
        .iter()
        .map(|r| r.1.chars().count())
        .chain(std::iter::once("STATE".len()))
        .max()
        .unwrap_or(5);
    let age_w = rows
        .iter()
        .map(|r| r.2.chars().count())
        .chain(std::iter::once("AGE".len()))
        .max()
        .unwrap_or(3);

    let dim = if color { "\x1b[2m" } else { "" };
    let reset = if color { "\x1b[0m" } else { "" };

    let _ = writeln!(
        out,
        "{dim}{:<id_w$} {:<state_w$} {:<age_w$} CMD{reset}",
        "ID", "STATE", "AGE"
    );
    // The continuation line is indented to align under the CMD column.
    let indent = id_w + 1 + state_w + 1 + age_w + 1;
    for (i, (id, state, age, cmd)) in rows.iter().enumerate() {
        // Pad first, then wrap the trimmed label in color so the SGR codes
        // don't count toward the column width.
        let state_cell = if color {
            let padded = format!("{state:<state_w$}");
            format!(
                "{}{state}{}{}",
                state_color(state),
                reset,
                &padded[state.len()..]
            )
        } else {
            format!("{state:<state_w$}")
        };
        let _ = writeln!(out, "{id:<id_w$} {state_cell} {age:<age_w$} {cmd}");
        if let Some(Some(last)) = last_lines.get(i) {
            let avail = width.saturating_sub(indent + 2);
            let line = truncate_cols(last, avail);
            let _ = writeln!(out, "{:indent$}{dim}↳ {line}{reset}", "");
        }
    }
    out
}

/// Print log output, either as raw text or as JSON `{text, offset, done}`
/// (so a poller can resume from `offset` and stop when `done`).
async fn emit_log(bs: &Babysit, id: &str, text: String, offset: u64, json: bool) -> Result<()> {
    if json {
        let done = is_finished(bs, id).await;
        let obj = serde_json::json!({ "text": text, "offset": offset, "done": done });
        println!("{}", serde_json::to_string(&obj)?);
    } else {
        print!("{text}");
    }
    Ok(())
}

/// Capture-time rows `[start, length, unix_ms]` overlapping raw bytes
/// `[from, to)`, clipped to that range. The sidecar is optional metadata:
/// missing, partial, malformed, or non-monotonic rows are skipped.
async fn capture_rows_in(sidecar: &std::path::Path, from: u64, to: u64) -> Vec<[u64; 3]> {
    let Ok(text) = tokio::fs::read_to_string(sidecar).await else {
        return Vec::new();
    };
    clip_capture_rows(&text, from, to)
}

fn clip_capture_rows(text: &str, from: u64, to: u64) -> Vec<[u64; 3]> {
    let mut rows = Vec::new();
    let mut previous_end = 0u64;
    for line in text.lines() {
        let Ok([start, length, time]) = serde_json::from_str::<[u64; 3]>(line) else {
            continue;
        };
        let Some(end) = start.checked_add(length) else {
            continue;
        };
        if length == 0 || start < previous_end {
            continue;
        }
        previous_end = end;
        let (clipped_start, clipped_end) = (start.max(from), end.min(to));
        if clipped_start < clipped_end {
            rows.push([clipped_start, clipped_end - clipped_start, time]);
        }
    }
    rows
}

/// Keep only lines matching `re` (no-op when `re` is None). Each kept line is
/// terminated with a newline.
fn grep_filter(text: String, re: Option<&Regex>) -> String {
    let Some(re) = re else { return text };
    let mut out = String::new();
    for line in text.lines() {
        if re.is_match(line) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Read the raw log from byte `off` to EOF. Returns the (optionally
/// ANSI-stripped) text plus the new raw-byte offset to resume from.
///
/// To keep incremental readers (`--since`, `--follow`, `expect`) from splitting
/// a multi-byte UTF-8 char or an ANSI escape across a chunk boundary, a partial
/// trailing sequence is held back: only the safe prefix is returned and the
/// resume offset stops before it, so the next read picks it up once the rest has
/// been written.
async fn read_slice(path: &std::path::Path, off: u64, raw: bool) -> Result<(String, u64)> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut f = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((String::new(), off)),
        Err(e) => return Err(e.into()),
    };
    let len = f.metadata().await?.len();
    if off >= len {
        return Ok((String::new(), len));
    }
    f.seek(std::io::SeekFrom::Start(off)).await?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).await?;
    let safe = safe_prefix_len(&bytes);
    let chunk = &bytes[..safe];
    let processed = if raw {
        chunk.to_vec()
    } else {
        strip_ansi_escapes::strip(chunk)
    };
    Ok((
        String::from_utf8_lossy(&processed).into_owned(),
        off + safe as u64,
    ))
}

/// How many leading bytes of `bytes` are safe to emit right now. Holds back a
/// trailing unterminated ANSI escape and a trailing truncated UTF-8 char so an
/// incremental reader never splits one. Genuinely invalid mid-stream bytes are
/// NOT held back (they'd never complete) — they fall through to lossy
/// replacement.
fn safe_prefix_len(bytes: &[u8]) -> usize {
    let mut end = bytes.len();
    // 1) Unterminated ANSI escape: if the run from the last ESC has no
    //    terminator yet, cut before it.
    if let Some(esc) = bytes.iter().rposition(|&b| b == 0x1b)
        && !escape_complete(&bytes[esc..])
    {
        end = esc;
    }
    // 2) Truncated trailing UTF-8 char within [0, end): back up to where the
    //    bytes are still valid (only for an incomplete tail, not real junk).
    if let Err(e) = std::str::from_utf8(&bytes[..end])
        && e.error_len().is_none()
    {
        end = e.valid_up_to();
    }
    end
}

/// True if the ANSI escape run starting at `tail[0] == ESC (0x1b)` already
/// carries its terminator. Conservative: unknown/short forms are treated as
/// complete so a reader never stalls on output it can't classify.
fn escape_complete(tail: &[u8]) -> bool {
    match tail.get(1) {
        None => false, // lone trailing ESC — more is coming
        // CSI `ESC [ … final`: final byte is 0x40..=0x7e.
        Some(b'[') => tail[2..].iter().any(|&b| (0x40..=0x7e).contains(&b)),
        // OSC `ESC ] … (BEL | ST)`: terminated by 0x07 or `ESC \`.
        Some(b']') => tail[2..].contains(&0x07) || tail.windows(2).any(|w| w == [0x1b, b'\\']),
        // SS3 `ESC O <byte>` (e.g. F1–F4): needs the trailing byte.
        Some(b'O') => tail.len() >= 3,
        // Two-byte `ESC <byte>`: already complete.
        Some(_) => true,
    }
}

async fn is_finished(bs: &Babysit, id: &str) -> bool {
    session::read_status(bs, id)
        .await
        .map(|s| s.state.is_terminal())
        .unwrap_or(false)
}

/// Stream new log output to stdout until the session finishes (tail -f style).
async fn follow_log(
    bs: &Babysit,
    id: &str,
    path: &std::path::Path,
    raw: bool,
    start: u64,
    re: Option<&Regex>,
) -> Result<()> {
    use std::io::Write as _;
    let mut off = start;
    let mut idle_after_done = 0u32;
    loop {
        let (text, new_off) = read_slice(path, off, raw).await?;
        let text = grep_filter(text, re);
        if !text.is_empty() {
            let mut out = std::io::stdout();
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
        }
        let advanced = new_off > off;
        off = new_off;
        // The worker flips status to terminal slightly before its final
        // post-exit flush completes, so wait for a couple of idle polls after
        // `done` before stopping, to avoid cutting off the tail.
        if is_finished(bs, id).await {
            if advanced {
                idle_after_done = 0;
            } else {
                idle_after_done += 1;
                if idle_after_done >= 2 {
                    break;
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Send a control request that needs a live worker, mapping failures to an
/// actionable message instead of a raw socket error.
async fn operate(bs: &Babysit, id: &str, req: &Request, action: &str) -> Result<serde_json::Value> {
    match request(bs, id, req).await {
        Ok(r) if r.ok => Ok(r.data),
        Ok(r) => Err(anyhow!(
            r.error.unwrap_or_else(|| format!("{action} failed"))
        )),
        Err(e) => Err(dead_worker_error(bs, id, action, e).await),
    }
}

/// Explain why a control op couldn't reach the worker: a finished session, or a
/// worker that's gone. Falls back to the underlying error if state is
/// unreadable.
async fn dead_worker_error(
    bs: &Babysit,
    id: &str,
    action: &str,
    err: anyhow::Error,
) -> anyhow::Error {
    match session::read_status(bs, id).await {
        Ok(s) if s.state.is_terminal() => anyhow!(
            "cannot {action}: session {id} has already finished — it no longer accepts input"
        ),
        _ => anyhow!("cannot {action}: session {id} is not running (its worker is gone): {err}"),
    }
}

/// Print `data` as JSON when `json`, else the human message.
fn emit_result(json: bool, data: serde_json::Value, human: impl FnOnce() -> String) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(&data)?);
    } else {
        println!("{}", human());
    }
    Ok(())
}

/// `expect --screen`: poll the rendered virtual-terminal grid and match the
/// regex against the on-screen text. Returns 0 on match, 124 on timeout, 1 if
/// the session ends without the pattern showing.
async fn expect_screen(
    bs: &Babysit,
    id: &str,
    re: &Regex,
    pattern: &str,
    deadline: Option<std::time::Instant>,
    json: bool,
) -> Result<i32> {
    loop {
        let text = current_screen_text(bs, id).await;
        if let Some(m) = re.find(&text) {
            if json {
                let obj = serde_json::json!({ "matched": m.as_str() });
                println!("{}", serde_json::to_string(&obj)?);
            } else {
                println!("{}", m.as_str());
            }
            return Ok(0);
        }
        if is_finished(bs, id).await {
            // One last look in case the final frame landed after the check.
            let text = current_screen_text(bs, id).await;
            if re.is_match(&text) {
                return Ok(0);
            }
            eprintln!("babysit: session {id} ended before matching /{pattern}/ on screen");
            return Ok(1);
        }
        if let Some(dl) = deadline
            && std::time::Instant::now() >= dl
        {
            eprintln!("babysit: timed out waiting for /{pattern}/ on screen of session {id}");
            return Ok(124);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Fetch the current rendered screen as plain text. Prefers the live worker;
/// falls back to replaying the on-disk log through a fresh parser when the
/// worker is gone.
async fn current_screen_text(bs: &Babysit, id: &str) -> String {
    let req = Request::Screenshot {
        format: ShotFormat::Plain,
        trim: false,
    };
    let data = match request(bs, id, &req).await {
        Ok(r) if r.ok => r.data,
        _ => {
            let bytes = tokio::fs::read(bs.output_log_path(id))
                .await
                .unwrap_or_default();
            crate::render::render_log(&bytes, ShotFormat::Plain, false)
        }
    };
    data.get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Open a short-lived connection to the session's control socket, send a single
/// JSON request, and parse the JSON response.
async fn request(bs: &Babysit, id: &str, req: &Request) -> Result<Response> {
    let mut stream = connect_with_retry(bs, id).await?;
    let mut bytes = serde_json::to_vec(req)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    stream.flush().await?;

    let mut br = BufReader::new(stream);
    let mut line = String::new();
    br.read_line(&mut line).await?;
    let resp: Response = serde_json::from_str(line.trim())?;
    Ok(resp)
}

/// Connect to a session's control socket, retrying for up to ~1s while the
/// worker is still binding it. Bails immediately if the session is already in a
/// terminal state or its owner process has died (no socket is coming).
async fn connect_with_retry(bs: &Babysit, id: &str) -> Result<UnixStream> {
    let paths = [
        bs.control_socket_path(id),
        bs.legacy_control_socket_path(id),
    ];
    let mut last_error = None;
    // ~1s total: 25 attempts × 40ms. Covers fork+exec+tokio+PTY spawn before
    // the worker binds, without hanging on a truly absent worker. Probe the
    // legacy location too so upgraded clients can control older workers.
    for attempt in 0..25 {
        for path in &paths {
            match UnixStream::connect(path).await {
                Ok(s) => return Ok(s),
                Err(e) => last_error = Some(e),
            }
        }
        // Don't keep retrying a session that will never bind.
        if let Ok(status) = session::read_status(bs, id).await {
            if status.state.is_terminal() {
                return Err(anyhow!("session {id} is no longer running"));
            }
            if let Ok(meta) = session::read_meta(bs, id).await
                && !session::is_pid_alive(meta.babysit_pid)
            {
                return Err(anyhow!("session {id} supervisor is not running"));
            }
        }
        if attempt < 24 {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
    }
    Err(last_error.unwrap()).with_context(|| {
        format!(
            "connecting to control sockets {} or {}",
            paths[0].display(),
            paths[1].display()
        )
    })
}

/// Map a key name to the bytes a terminal sends for it. Names are
/// case-insensitive. `C-x` / `Ctrl-x` produce the corresponding control byte.
fn key_to_bytes(name: &str) -> Option<Vec<u8>> {
    let lower = name.to_ascii_lowercase();
    // Ctrl combinations: C-c, Ctrl-c, ^c → control byte for the letter.
    let ctrl = lower
        .strip_prefix("c-")
        .or_else(|| lower.strip_prefix("ctrl-"))
        .or_else(|| name.strip_prefix('^'));
    if let Some(rest) = ctrl
        && rest.len() == 1
    {
        let c = rest.as_bytes()[0];
        if c.is_ascii_alphabetic() {
            return Some(vec![c.to_ascii_uppercase() - b'@']); // Ctrl-A = 0x01
        }
    }
    let seq: &[u8] = match lower.as_str() {
        "enter" | "return" | "cr" => b"\r",
        "tab" => b"\t",
        "esc" | "escape" => b"\x1b",
        "space" => b" ",
        "backspace" | "bs" => b"\x7f",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        "home" => b"\x1b[H",
        "end" => b"\x1b[F",
        "insert" | "ins" => b"\x1b[2~",
        "delete" | "del" => b"\x1b[3~",
        "pageup" | "pgup" => b"\x1b[5~",
        "pagedown" | "pgdn" => b"\x1b[6~",
        "f1" => b"\x1bOP",
        "f2" => b"\x1bOQ",
        "f3" => b"\x1bOR",
        "f4" => b"\x1bOS",
        "f5" => b"\x1b[15~",
        "f6" => b"\x1b[17~",
        "f7" => b"\x1b[18~",
        "f8" => b"\x1b[19~",
        "f9" => b"\x1b[20~",
        "f10" => b"\x1b[21~",
        "f11" => b"\x1b[23~",
        "f12" => b"\x1b[24~",
        _ => return None,
    };
    Some(seq.to_vec())
}

/// ANSI SGR color for a state label (see `state_label_for`). Green for
/// healthy/clean-exit, yellow for transient/unknown, red for failure.
fn state_color(label: &str) -> &'static str {
    if label == "exit:0" || label == "running" {
        "\x1b[32m" // green
    } else if label == "starting" || label == "exited" {
        "\x1b[33m" // yellow
    } else {
        // exit:<nonzero>, killed, dead
        "\x1b[31m" // red
    }
}

fn state_label_for(meta: Option<&Meta>, s: &Status) -> String {
    // A persisted Starting/Running state only reflects reality while the owning
    // babysit process is still alive. If the process is gone (crash, kill -9,
    // reboot, or an early spawn failure that bailed before writing a terminal
    // state) the on-disk value is stale — surface that instead.
    if matches!(s.state, State::Starting | State::Running) && !is_owner_alive_meta(meta) {
        return "dead".into();
    }
    match s.state {
        State::Starting => "starting".into(),
        State::Running => "running".into(),
        State::Exited => match s.exit_code {
            Some(c) => format!("exit:{c}"),
            None => "exited".into(),
        },
        State::Killed => "killed".into(),
    }
}

fn is_owner_alive_meta(meta: Option<&Meta>) -> bool {
    meta.map(|m| session::is_pid_alive(m.babysit_pid))
        .unwrap_or(false)
}

fn is_owner_alive(meta: &Meta, s: &Status) -> bool {
    session::is_owner_alive(meta, s)
}

fn format_age(then: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - then).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        clip_capture_rows, escape_complete, grep_filter, key_to_bytes, last_visible_line,
        safe_prefix_len, truncate_cols,
    };
    use regex::Regex;

    #[test]
    fn last_visible_line_takes_final_nonblank() {
        assert_eq!(
            last_visible_line("build\ncompiling\ndone\n").as_deref(),
            Some("done")
        );
        // Trailing blank lines are skipped.
        assert_eq!(last_visible_line("a\nb\n\n  \n").as_deref(), Some("b"));
        assert_eq!(last_visible_line("\n  \n").as_deref(), None);
    }

    #[test]
    fn last_visible_line_splits_on_carriage_return() {
        // TUI redraws separated by bare CR must not glue into one cell.
        let frames = "frame1\rframe2\rWorking... (3s)";
        assert_eq!(
            last_visible_line(frames).as_deref(),
            Some("Working... (3s)")
        );
    }

    #[test]
    fn truncate_cols_appends_ellipsis_when_clipped() {
        assert_eq!(truncate_cols("hello", 0), "hello"); // 0 = no limit
        assert_eq!(truncate_cols("hello", 10), "hello");
        assert_eq!(truncate_cols("hello", 5), "hello");
        assert_eq!(truncate_cols("hello", 4), "hel\u{2026}");
        // Counts chars, not bytes (multibyte safe).
        assert_eq!(truncate_cols("あいうえお", 3), "あい\u{2026}");
    }

    #[test]
    fn key_named_sequences() {
        assert_eq!(key_to_bytes("Enter").unwrap(), b"\r");
        assert_eq!(key_to_bytes("up").unwrap(), b"\x1b[A");
        assert_eq!(key_to_bytes("Esc").unwrap(), b"\x1b");
        assert_eq!(key_to_bytes("F5").unwrap(), b"\x1b[15~");
        assert!(key_to_bytes("nope").is_none());
    }

    #[test]
    fn key_ctrl_combinations() {
        assert_eq!(key_to_bytes("C-c").unwrap(), vec![0x03]);
        assert_eq!(key_to_bytes("Ctrl-d").unwrap(), vec![0x04]);
        assert_eq!(key_to_bytes("^a").unwrap(), vec![0x01]);
        // Case-insensitive: C-C is the same control byte as C-c.
        assert_eq!(key_to_bytes("C-C").unwrap(), vec![0x03]);
    }

    #[test]
    fn capture_rows_are_clipped_to_the_requested_raw_range() {
        let sidecar = "[0,5,100]\n[5,5,200]\nnot json\n[3,1,250]\n[10,5,300]\n[15,2";
        assert_eq!(
            clip_capture_rows(sidecar, 3, 12),
            vec![[3, 2, 100], [5, 5, 200], [10, 2, 300]]
        );
        assert!(clip_capture_rows(sidecar, 20, 30).is_empty());
    }

    #[test]
    fn grep_filter_keeps_matching_lines() {
        let re = Regex::new("err").unwrap();
        let out = grep_filter("ok\nerror here\nfine\nerr2\n".into(), Some(&re));
        assert_eq!(out, "error here\nerr2\n");
    }

    #[test]
    fn grep_filter_none_is_passthrough() {
        assert_eq!(grep_filter("a\nb\n".into(), None), "a\nb\n");
    }

    #[test]
    fn safe_prefix_holds_back_truncated_utf8() {
        // "héllo" where é (0xc3 0xa9) is split after the lead byte.
        let full = "héllo".as_bytes();
        let cut = full.len() - 4; // keep "h" + lead byte of é
        let bytes = &full[..cut];
        let safe = safe_prefix_len(bytes);
        // The lone lead byte 0xc3 is held back; only "h" is safe.
        assert_eq!(safe, 1);
        assert_eq!(&bytes[..safe], b"h");
    }

    #[test]
    fn safe_prefix_keeps_complete_utf8() {
        let bytes = "héllo".as_bytes();
        assert_eq!(safe_prefix_len(bytes), bytes.len());
    }

    #[test]
    fn safe_prefix_passes_invalid_bytes_through() {
        // A genuinely invalid byte (0xff) mid-stream is NOT held back — it
        // would never complete — so the whole slice is emitted (lossy later).
        let bytes = b"ab\xffcd";
        assert_eq!(safe_prefix_len(bytes), bytes.len());
    }

    #[test]
    fn safe_prefix_holds_back_partial_ansi() {
        // CSI without its final byte must be held back.
        let bytes = b"hi\x1b[31";
        assert_eq!(safe_prefix_len(bytes), 2);
        // Once the final byte arrives, the whole run is safe.
        let done = b"hi\x1b[31m";
        assert_eq!(safe_prefix_len(done), done.len());
    }

    #[test]
    fn escape_complete_classifies_common_forms() {
        assert!(!escape_complete(b"\x1b")); // lone ESC
        assert!(!escape_complete(b"\x1b[31")); // CSI, no final
        assert!(escape_complete(b"\x1b[31m")); // CSI complete
        assert!(!escape_complete(b"\x1b]0;title")); // OSC, no terminator
        assert!(escape_complete(b"\x1b]0;title\x07")); // OSC + BEL
        assert!(!escape_complete(b"\x1bO")); // SS3 prefix only
        assert!(escape_complete(b"\x1bOP")); // SS3 complete (F1)
    }
}
