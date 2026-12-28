//! `babysit` subcommand handlers (the "API" surface that agents use).
//!
//! Every handler is a method on [`Babysit`], so it operates on an explicit
//! state root rather than a process-global one. `list` is answered directly from
//! disk; the others open a short-lived connection to the session's control
//! socket and forward the request as a JSON line.

use crate::attach;
use crate::cli::ShotFormat;
use crate::control::{Request, RequestTooLarge, Response};
use crate::logfile::{decode, grep_filter};
use crate::paths::Babysit;
use crate::rawlog::{self, SkipRule};
use crate::session::{self, Meta, NamespaceFilter, State, Status};
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Local, Utc};
use regex::Regex;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// How many deletions `prune` tells the streams about at once.
const PRUNE_BATCH: usize = 500;

impl Babysit {
    /// List sessions matching `filter`. With `recent` (an age such as `1d`),
    /// only sessions [recent](session::is_recent) within it. With `cmd_max`,
    /// JSON rows carry a [shortened](session::truncate_cmd) `cmd`.
    pub async fn list(
        &self,
        filter: &NamespaceFilter,
        recent: Option<String>,
        json: bool,
        cmd_max: Option<usize>,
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
                             alive,
                             note,
                             title,
                             activity,
                         }| {
                            let mut cmd = m.cmd.clone();
                            if let Some(max) = cmd_max {
                                session::truncate_cmd(&mut cmd, max);
                            }
                            let alive = *alive;
                            let mut row = serde_json::json!({
                                "id": m.id,
                                "namespace": m.namespace,
                                "parent": m.parent,
                                "cwd": m.cwd,
                                "cmd": cmd,
                                "state": s.state,
                                "alive": alive,
                                "status": session::status_str(s.state, alive),
                                "exit_code": s.exit_code,
                                "started_at": m.started_at,
                                "last_change": s.last_change,
                                "note": note,
                                "title": title,
                            });
                            // Absent unless set and live, as in `events`.
                            if let Some(activity) = session::live_activity(*activity, alive) {
                                row["activity"] = serde_json::json!(activity);
                            }
                            row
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
        // One listener for the whole loop, so a Ctrl-C pressed while a redraw
        // runs is not lost.
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        // Redraws hide the cursor; show it again however the loop ends.
        let _cursor = ShowCursorOnDrop(std::io::stdout());
        loop {
            tokio::select! {
                _ = sigint.recv() => {
                    // Move below the cleared region.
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
        let StatusView {
            source,
            status: s,
            alive,
            meta,
        } = decide_status(
            async || session::read_meta(self, &id).await.ok(),
            session::is_worker_alive,
            // Prefer the live state via the control socket; fall back to
            // disk if the worker does not answer.
            async || match request(self, &id, &Request::Status).await {
                Ok(r) if r.ok => Some(r.data),
                _ => None,
            },
            async || session::read_status(self, &id).await,
        )
        .await?;
        let mut data = match source {
            StatusSource::Worker(data) => data,
            StatusSource::Disk => {
                // Keep the same shape an agent polls for: `output_bytes` from
                // the log size; `screen_seq` is live-only, so report it as
                // null.
                let mut obj = serde_json::to_value(&s)?;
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
        // Whether the worker is still there, in `list --json`'s terms: a
        // `running` state whose worker died is `dead`.
        if let serde_json::Value::Object(map) = &mut data {
            map.insert("alive".into(), alive.into());
            map.insert("status".into(), session::status_str(s.state, alive).into());
            // The current parent (`babysit parent` changes it at any time),
            // null when top-level. Absent when the meta could not be read, so
            // a reader can tell "no parent" from "unknown".
            if let Some(m) = meta.as_ref() {
                map.insert("parent".into(), m.parent.clone().into());
            }
        }
        if json {
            let mut out = serde_json::Map::new();
            out.insert("session".into(), serde_json::Value::String(id));
            out.insert("status".into(), data);
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!("session: {id}");
            if let Some(m) = meta.as_ref() {
                println!("cmd:     {}", m.cmd.join(" "));
            }
            println!("state:   {}", state_label_for(&s, alive));
            if let Some(c) = s.exit_code {
                println!("exit:    {c}");
            }
            if let Some(note) = session::read_note(self, &id).await {
                println!("flag:    ⚑ {note}");
            }
        }
        Ok(())
    }

    pub async fn log(&self, session: Option<String>, opts: LogOptions) -> Result<()> {
        let LogOptions {
            tail,
            grep,
            raw,
            since,
            until,
            skip_json,
            skip_partial,
            last_kept,
            follow,
            json,
            timestamps,
        } = opts;
        let id = session::resolve(self, session).await?;
        let path = self.output_log_path(&id);
        let re = grep
            .as_deref()
            .map(Regex::new)
            .transpose()
            .context("invalid --grep regex")?;
        anyhow::ensure!(
            skip_json.is_empty() || (raw && re.is_none() && tail.is_none() && !timestamps),
            "--skip-json requires --raw and cannot be combined with --grep, --tail or --timestamps"
        );
        anyhow::ensure!(
            !skip_partial
                || (raw && since.is_some() && re.is_none() && tail.is_none() && !timestamps),
            "--skip-partial requires --raw and --since and cannot be combined with --grep, --tail or --timestamps"
        );
        let lines = rawlog::LineOptions {
            skip_json,
            skip_partial,
        };
        anyhow::ensure!(
            until.is_none() || (since.is_some() && !follow && re.is_none() && tail.is_none()),
            "--until requires --since and cannot be combined with --follow, --grep or --tail"
        );
        anyhow::ensure!(
            last_kept.is_none()
                || (raw
                    && since.is_some()
                    && until.is_some()
                    && !follow
                    && re.is_none()
                    && tail.is_none()
                    && !timestamps),
            "--last-kept requires --raw, --since and --until and cannot be combined with --follow, --grep, --tail or --timestamps"
        );

        if follow {
            // `--tail N` starts at the last N (matching) lines, like `tail -f`.
            let start = match (since, tail) {
                (Some(off), _) => off,
                (None, Some(n)) => {
                    crate::logfile::tail_offset(path.clone(), n, raw, re.clone()).await?
                }
                (None, None) => 0,
            };
            return follow_log(self, &id, &path, raw, start, re.as_ref(), lines).await;
        }

        // Checked before reading: once the session has finished, its log is
        // complete, so a reader told `done` has seen everything.
        let done = is_finished(self, &id).await;
        if since.is_some() || !lines.skip_json.is_empty() {
            // A range read straight from the (append-only) log file, ending at
            // `--until` if given, without reading past it.
            let off = since.unwrap_or(0);
            let (mut bytes, mut offset) = match (last_kept, until) {
                // Only the end of the range; checked above to come with
                // --until.
                (Some(target), Some(until)) => {
                    rawlog::read_last_kept(&path, off, until, lines.skip_json, target, done).await?
                }
                _ => {
                    let mut reader = rawlog::RangeReader::open(&path, off, until, lines).await?;
                    let mut bytes = Vec::new();
                    reader.pump(&path, usize::MAX, done, &mut bytes).await?;
                    if !done {
                        // The output the log writer has not written yet.
                        read_behind_log(
                            self,
                            &id,
                            &path,
                            &mut reader,
                            ONE_SHOT_MEMORY_MAX,
                            &mut bytes,
                        )
                        .await?;
                    }
                    (bytes, reader.offset())
                }
            };
            if re.is_some() && !done {
                // With --grep, stop after the last complete line while the
                // session runs, so a line still being written is matched whole
                // on the next poll. (--grep excludes --skip-json and
                // --skip-partial, so the output bytes are the raw bytes.)
                let end = complete_lines_end(&bytes, usize::MAX);
                offset -= (bytes.len() - end) as u64;
                bytes.truncate(end);
            }
            if raw && re.is_none() && !json && !timestamps {
                // Byte for byte, not decoded.
                use std::io::Write as _;
                let mut out = std::io::stdout().lock();
                out.write_all(&bytes)?;
                out.flush()?;
                return Ok(());
            }
            let text = decode(&bytes, raw);
            if timestamps {
                // Rows for exactly the returned range [--since, offset).
                let rows = crate::logfile::capture_rows(
                    path.with_extension("timestamps.jsonl"),
                    off,
                    offset,
                )
                .await;
                let obj = serde_json::json!({ "text": text, "offset": offset, "done": done, "timestamps": rows });
                println!("{}", serde_json::to_string(&obj)?);
                return Ok(());
            }
            emit_log(grep_filter(text, re.as_ref()), offset, json, done)
        } else {
            // Whole log (or --tail, reading only the end of the file), straight
            // from disk. `offset` is the length that was read, so a poller that
            // continues with `--since offset` misses nothing.
            let (text, offset) = crate::logfile::read_log_text(path, tail, raw, re).await?;
            emit_log(text, offset, json, done)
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
                // Worker not running: render from the log on disk, at the
                // session's last terminal size.
                let bytes = tokio::fs::read(self.output_log_path(&id))
                    .await
                    .unwrap_or_default();
                let size = session::read_size(self, &id).await;
                let tty = session::read_tty(self, &id).await.unwrap_or(true);
                crate::render::render_log_sized(&bytes, size, tty, format, trim)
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
    /// So does the caller's own session (`$BABYSIT_SESSION_ID`): killing it
    /// would kill this command with it, before it got to the others.
    /// Fails (after reporting every session) if any kill failed.
    async fn kill_namespace(&self, filter: &NamespaceFilter, json: bool) -> Result<()> {
        let entries = gather_list_entries(self, filter, None).await?;
        let own = std::env::var("BABYSIT_SESSION_ID")
            .ok()
            .filter(|id| !id.is_empty());
        let mut results = Vec::new();
        let mut failed = 0usize;
        for entry in entries.iter().filter(|e| e.alive) {
            let id = &entry.meta.id;
            if own.as_deref() == Some(id.as_str()) {
                if !json {
                    println!("skipped session {id} (the calling session)");
                }
                results.push(serde_json::json!({ "id": id, "skipped": "self" }));
                continue;
            }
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

    /// `send --eof`: end the session's input (close a `--no-tty` session's
    /// stdin). JSON prints `{"eof": true}`.
    pub async fn send_eof(&self, session: Option<String>, json: bool) -> Result<()> {
        let id = session::resolve(self, session).await?;
        let data = operate(self, &id, &Request::EndInput, "send --eof").await?;
        if json {
            println!("{}", serde_json::to_string(&data)?);
        }
        Ok(())
    }

    /// `send --key`: send at most once per idempotency key. A repeat of the
    /// key writes nothing and reports the first send's outcome as a
    /// duplicate (`"duplicate": true` in the JSON, a note on stderr
    /// otherwise). With `json`, every outcome babysit decides prints one
    /// object: `{sent, offset, duplicate}`, `{error, written: "maybe",
    /// duplicate}` (recorded failure), `{error, written: "none"}` (nothing
    /// written, not recorded) or `{error, written: "none", unsupported:
    /// "key"}` (worker too old). Only a connection lost after the request
    /// was sent, or a worker that did not answer within its deadline, prints
    /// nothing.
    pub async fn send_keyed(
        &self,
        session: Option<String>,
        text: String,
        newline: bool,
        key: String,
        json: bool,
    ) -> Result<()> {
        let unwritten = |error: anyhow::Error, unsupported: bool| -> Result<()> {
            if json {
                let mut object = serde_json::json!({
                    "error": format!("{error:#}"),
                    "written": "none",
                });
                if unsupported {
                    object["unsupported"] = "key".into();
                }
                println!("{object}");
            }
            Err(error)
        };
        let id = match session::resolve(self, session).await {
            Ok(id) => id,
            Err(error) => return unwritten(error, false),
        };
        if let Err(error) = crate::send_keys::validate(&key) {
            return unwritten(anyhow!(error), false);
        }
        let req = Request::SendKeyed {
            text,
            newline,
            key: key.clone(),
        };
        // A request over the worker's limit is never sent.
        let line = match req.to_line() {
            Ok(line) => line,
            Err(error) => return unwritten(error, false),
        };
        // A worker that cannot be reached got nothing; once the request is
        // sent, a lost answer leaves the outcome unknown (no JSON).
        let stream = match attach::connect_session(self, &id, Duration::from_secs(1)).await {
            Ok(connected) => connected.stream(&id),
            Err(error) => Err(error),
        };
        let stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                let error = dead_worker_error(self, &id, "send", error).await;
                return unwritten(error, false);
            }
        };
        // A reply that does not come in time leaves the outcome unknown: no
        // JSON, as for a lost connection.
        let response = exchange(stream, &id, line, req.reply_timeout()).await?;
        let report = keyed_report(&id, &key, response);
        if json {
            println!("{}", report.json);
        }
        match report.result {
            Ok(note) => {
                if !json && let Some(note) = note {
                    eprintln!("babysit: {note}");
                }
                Ok(())
            }
            Err(error) => Err(anyhow!(error)),
        }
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

    /// Set the session's parent in the registry, or remove it (`None`,
    /// `--clear`).
    pub async fn parent(
        &self,
        session: Option<String>,
        parent: Option<String>,
        json: bool,
    ) -> Result<()> {
        let id = session::resolve(self, session).await?;
        let parent_host = session::write_parent(self, &id, parent.as_deref()).await?;
        emit_result(
            json,
            serde_json::json!({ "id": id, "parent": parent }),
            || match (&parent, &parent_host) {
                (Some(parent), Some(host)) => {
                    format!("set parent of session {id} to {parent} (on {host})")
                }
                (Some(parent), None) => format!("set parent of session {id} to {parent}"),
                (None, _) => format!("cleared parent of session {id}"),
            },
        )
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

    /// Set (`activity`) or remove (`clear`) a session's activity, as its
    /// program reports it. Stored whether or not the worker is alive, but
    /// `list --json` and `events` show it only while the session is live.
    pub async fn activity(
        &self,
        session: Option<String>,
        activity: Option<session::Activity>,
        clear: bool,
        json: bool,
    ) -> Result<()> {
        let id = session::resolve(self, session).await?;
        match (activity, clear) {
            (Some(activity), false) => {
                session::write_activity(self, &id, activity).await?;
                emit_result(
                    json,
                    serde_json::json!({ "id": id, "activity": activity }),
                    || format!("session {id} is {}", activity.as_str()),
                )
            }
            (None, true) => {
                session::clear_activity(self, &id).await?;
                emit_result(
                    json,
                    serde_json::json!({ "id": id, "activity": null }),
                    || format!("cleared activity of session {id}"),
                )
            }
            _ => Err(anyhow!("pass either busy, idle or --clear")),
        }
    }

    /// Block until `pattern` (a regex) appears in the output, or `timeout`
    /// elapses. Scans incrementally from `since` if given, else from the
    /// current end when `from_now`, else from the start of the log. With
    /// `screen`, matches against the rendered virtual-terminal grid instead of
    /// the raw stream (for full-screen TUIs). Returns 0 on match, 124 on
    /// timeout, 1 if the session ends (or its worker dies) before the pattern
    /// appears.
    ///
    /// The stream is read in bounded chunks and only the last 1 MiB of
    /// scanned text (extended back to the start of its first line, up to
    /// 64 MiB) is kept and searched, so a match must fit there.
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
        let off = match since {
            Some(o) => o,
            None if from_now => output_end(self, &id, &path).await,
            None => 0,
        };
        let mut reader =
            rawlog::RangeReader::open(&path, off, None, rawlog::LineOptions::default()).await?;
        let mut buf = String::new();

        loop {
            // Checked before reading: a session that had already finished has
            // its complete log on disk, so the reads below see all of it.
            let finished = finish_state(self, &id).await;
            loop {
                let mut bytes = Vec::new();
                let more = reader
                    .pump(&path, READ_CHUNK, finished.is_finished(), &mut bytes)
                    .await?;
                if !more && !finished.is_finished() {
                    read_behind_log(self, &id, &path, &mut reader, READ_CHUNK, &mut bytes).await?;
                }
                if !bytes.is_empty() {
                    buf.push_str(&decode(&bytes, raw));
                    if let Some(m) = re.find(&buf) {
                        print_match(json, m.as_str(), Some(reader.offset()))?;
                        return Ok(0);
                    }
                    keep_window(&mut buf, EXPECT_WINDOW, EXPECT_WINDOW_MAX);
                }
                if !more {
                    break;
                }
            }
            if let Some(why) = finished.reason() {
                eprintln!("babysit: session {id} {why} before matching /{pattern}/");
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

        let mut last_size = output_end(self, &id, &path).await;
        let mut quiet_since = std::time::Instant::now();

        loop {
            let size = output_end(self, &id, &path).await;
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
            match observe_finish(self, &id).await {
                Observed::Running => {}
                Observed::Ended(status) => return Ok(exit_code_of(&status)),
                // Owner gone without a terminal state ⇒ it crashed.
                Observed::WorkerDied => {
                    eprintln!("babysit: session {id} owner died before exiting");
                    return Ok(137);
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

    /// Take deleted sessions out of the index and tell the streams.
    async fn forget(&self, ids: Vec<String>) -> Result<()> {
        let bs = self.clone();
        let ids = tokio::task::spawn_blocking(move || {
            for id in &ids {
                // On failure the entry stays, which readers ignore.
                let _ = crate::index::settle(&bs, id);
            }
            ids
        })
        .await?;
        session::mark_sessions_removed(self, &ids).await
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
            // Checked before the status is read, so the status of a dead
            // worker is final, including the `last_change` that
            // `--older-than` compares (see `session::owner_alive`).
            let alive = session::is_worker_alive(&meta);
            let status = session::read_status(self, id).await.ok();
            if let Some(cutoff) = cutoff {
                let last_change = status
                    .as_ref()
                    .map_or(meta.started_at, |status| status.last_change);
                if last_change > cutoff {
                    continue;
                }
            }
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
        let mut failed = 0usize;
        // Even a failed removal may have deleted some of a session's files.
        let mut touched = Vec::new();
        for (id, meta) in &targets {
            let cmd = meta.cmd.join(" ");
            if dry_run {
                if !json {
                    println!("would delete {id}  {cmd}");
                }
                results.push(serde_json::json!({ "id": id, "cmd": cmd, "deleted": false }));
            } else {
                let dir = self.session_dir(id);
                if touched.len() >= PRUNE_BATCH {
                    self.forget(std::mem::take(&mut touched)).await?;
                }
                touched.push(id.clone());
                if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
                    failed += 1;
                    if !json {
                        eprintln!("babysit: failed to remove {}: {e}", dir.display());
                    }
                    results.push(serde_json::json!({
                        "id": id,
                        "cmd": cmd,
                        "deleted": false,
                        "error": format!("removing {}: {e}", dir.display()),
                    }));
                    continue;
                }
                let _ = tokio::fs::remove_file(self.control_socket_path(id)).await;
                let _ = tokio::fs::remove_file(self.legacy_control_socket_path(id)).await;
                if let Some(spill) = self.spill_control_socket_path(id) {
                    let _ = tokio::fs::remove_file(spill).await;
                }
                // The files `put` received for the session go with it, so a
                // later session with the same id starts without them.
                if let Err(e) = session::remove_uploads(self, id).await {
                    failed += 1;
                    let uploads = self.uploads_dir(id);
                    if !json {
                        eprintln!(
                            "babysit: deleted {id}, but failed to remove {}: {e}",
                            uploads.display()
                        );
                    }
                    results.push(serde_json::json!({
                        "id": id,
                        "cmd": cmd,
                        "deleted": true,
                        "error": format!("removing {}: {e}", uploads.display()),
                    }));
                    continue;
                }
                if !json {
                    println!("deleted {id}  {cmd}");
                }
                results.push(serde_json::json!({ "id": id, "cmd": cmd, "deleted": true }));
            }
        }
        self.forget(touched).await?;
        if !dry_run {
            let bs = self.clone();
            tokio::task::spawn_blocking(move || crate::index::drop_empty_hours(&bs)).await??;
        }
        if json {
            println!("{}", serde_json::to_string_pretty(&results)?);
        }
        anyhow::ensure!(
            failed == 0,
            "failed to delete {failed} session(s) or their uploads"
        );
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
    /// Whether its worker is alive and its status not terminal
    /// ([`session::owner_alive`]).
    alive: bool,
    note: Option<String>,
    title: Option<String>,
    /// Stored activity; reported only while the session is live.
    activity: Option<session::Activity>,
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
        .map(|files| {
            let status = session::status_or_starting(files.status, &files.meta);
            ListEntry {
                alive: session::owner_alive(&status, files.worker_alive),
                status,
                meta: files.meta,
                note: files.note,
                title: files.title,
                activity: files.activity,
            }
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
                 alive,
                 note,
                 title,
                 ..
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
                    state_label_for(s, *alive),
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

/// Writes the escape that shows the terminal cursor when dropped.
struct ShowCursorOnDrop<W: std::io::Write>(W);

impl<W: std::io::Write> Drop for ShowCursorOnDrop<W> {
    fn drop(&mut self) {
        let _ = self.0.write_all(b"\x1b[?25h");
        let _ = self.0.flush();
    }
}

/// Print log output, either as raw text or as JSON `{text, offset, done}`
/// (so a poller can resume from `offset` and stop when `done`). `done` must
/// have been checked before the text was read.
fn emit_log(text: String, offset: u64, json: bool, done: bool) -> Result<()> {
    if json {
        let obj = serde_json::json!({ "text": text, "offset": offset, "done": done });
        println!("{}", serde_json::to_string(&obj)?);
    } else {
        print!("{text}");
    }
    Ok(())
}

/// Largest chunk `expect` and `log --follow` read from the log at once.
const READ_CHUNK: usize = 1 << 20;

/// How much of the most recently scanned text `expect` keeps and searches, at
/// least: the window extends back to the start of its first line.
const EXPECT_WINDOW: usize = 1 << 20;

/// The most `expect` keeps for a window whose first line is long (a large
/// JSON record, or a TUI that never prints a newline). The same bound as the
/// longest escape run a log reader holds back, so the documented 64 MiB is
/// one value.
const EXPECT_WINDOW_MAX: usize = crate::rawlog::ESCAPE_HOLD_MAX;

/// Options of [`Babysit::log`]; see `babysit log --help`.
#[derive(Clone, Debug, Default)]
pub struct LogOptions {
    /// Last N lines.
    pub tail: Option<usize>,
    /// Only lines matching this regex.
    pub grep: Option<String>,
    /// Keep ANSI escapes (and, without `grep` and `json`, write the bytes of a
    /// `since` or `follow` read unchanged).
    pub raw: bool,
    /// Start at this raw-log offset.
    pub since: Option<u64>,
    /// With `since`: stop after the line that holds byte `until - 1`.
    pub until: Option<u64>,
    /// Replace matching JSONL lines by skip markers (requires `raw`).
    pub skip_json: Vec<SkipRule>,
    /// With `since` inside a line: replace that line's rest by one skip
    /// marker (requires `raw`).
    pub skip_partial: bool,
    /// With `since` and `until`: only the end of the range whose lines that
    /// are not skipped hold this many bytes, the rest as one skip marker.
    pub last_kept: Option<u64>,
    /// Stream until the session exits.
    pub follow: bool,
    /// Emit `{text, offset, done}`.
    pub json: bool,
    /// Add capture timestamps (with `since`, `raw`, `json`).
    pub timestamps: bool,
}

/// Where the complete lines of `bytes` end: just after its last `\n`. `--grep`
/// with `--since` or `--follow` matches whole lines only, so the rest of a
/// line still being written is left for the next read. A line that reaches
/// `piece` bytes without a `\n` is let through in pieces rather than never.
fn complete_lines_end(bytes: &[u8], piece: usize) -> usize {
    match bytes.iter().rposition(|&b| b == b'\n') {
        Some(i) => i + 1,
        None if bytes.len() >= piece => bytes.len(),
        None => 0,
    }
}

/// Whether a session's command is still running, as far as a reader that
/// waits for it can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Finish {
    Running,
    /// A terminal state is recorded. The worker writes it after the final
    /// output flush, so the log is complete.
    Ended,
    /// The worker is gone without recording one (killed, crashed, reboot):
    /// nothing will be written any more.
    WorkerDied,
}

impl Finish {
    fn is_finished(self) -> bool {
        self != Finish::Running
    }

    /// How the session finished, for an error message.
    fn reason(self) -> Option<&'static str> {
        match self {
            Finish::Running => None,
            Finish::Ended => Some("ended"),
            Finish::WorkerDied => Some("worker died"),
        }
    }
}

/// See [`Finish`] and [`observe_finish`].
async fn finish_state(bs: &Babysit, id: &str) -> Finish {
    match observe_finish(bs, id).await {
        Observed::Running => Finish::Running,
        Observed::Ended(_) => Finish::Ended,
        Observed::WorkerDied => Finish::WorkerDied,
    }
}

/// What one look at a session's files shows about whether it finished.
#[derive(Debug, Clone, PartialEq)]
enum Observed {
    /// Starting or running, with a live worker (or one that cannot be
    /// checked).
    Running,
    /// A terminal state is recorded.
    Ended(Status),
    /// The worker is gone without recording a terminal state.
    WorkerDied,
}

/// Whether session `id` finished, from its status and its worker's liveness
/// (see [`decide_finish`]).
async fn observe_finish(bs: &Babysit, id: &str) -> Observed {
    decide_finish(
        async || {
            let meta = session::read_meta(bs, id).await.ok()?;
            Some(session::is_worker_alive(&meta))
        },
        async || session::read_status(bs, id).await.ok(),
    )
    .await
}

/// Decide whether a session finished. `worker_alive` checks its worker
/// (`None` when its metadata cannot be read, so it cannot be checked), and
/// is called first; `read_status` then reads its status (`None` when absent
/// or unreadable).
///
/// A session without a status file is still starting while its worker
/// lives, and a session whose worker cannot be checked counts as running.
/// The worker records its terminal status and then exits, so a worker found
/// dead before the read had recorded whatever it was going to: a
/// non-terminal (or missing) status read after that is final, and the
/// session counts as dead (see `session::owner_alive`). Reading the status
/// first would report a clean exit between the two as a crash.
async fn decide_finish(
    worker_alive: impl AsyncFnOnce() -> Option<bool>,
    read_status: impl AsyncFnOnce() -> Option<Status>,
) -> Observed {
    let alive = worker_alive().await;
    match read_status().await {
        Some(status) if status.state.is_terminal() => Observed::Ended(status),
        _ if alive == Some(false) => Observed::WorkerDied,
        _ => Observed::Running,
    }
}

/// Where `status` took a session's state from.
#[derive(Debug, PartialEq)]
enum StatusSource {
    /// The worker's answer over its control socket, live fields included.
    Worker(serde_json::Value),
    /// `status.json`, or `starting` as of the start when it has none.
    Disk,
}

/// What `status` reports (see [`decide_status`]).
#[derive(Debug)]
struct StatusView {
    source: StatusSource,
    status: Status,
    /// Whether the session has a live owner ([`session::owner_alive`]).
    alive: bool,
    meta: Option<Meta>,
}

/// Decide what `status` reports. `read_meta` reads the session's metadata
/// (`None` when unreadable), `probe` checks its worker
/// ([`session::is_worker_alive`]), `ask_worker` asks the worker for its live
/// status (`None` when it does not answer), and `read_status` reads
/// `status.json`.
///
/// The worker is checked before the status is read, so a worker that records
/// its exit and exits in between is not shown `dead` (see
/// `session::owner_alive`). A starting worker writes its metadata before any
/// status, so metadata that cannot be read at first is read again after the
/// status; the worker is checked then, and a non-terminal status read before
/// a failed check is read again. A session without a readable status file is
/// `starting` as of its start, as `list` shows it, and a worker that cannot
/// be checked (no readable metadata) counts as alive, as in
/// [`decide_finish`]. Only a session with neither readable metadata nor a
/// status is an error.
async fn decide_status(
    mut read_meta: impl AsyncFnMut() -> Option<Meta>,
    probe: impl Fn(&Meta) -> bool,
    ask_worker: impl AsyncFnOnce() -> Option<serde_json::Value>,
    mut read_status: impl AsyncFnMut() -> Result<Status>,
) -> Result<StatusView> {
    let mut meta = read_meta().await;
    let mut worker_alive = meta.as_ref().map(&probe);
    let (mut source, mut status) = match ask_worker().await {
        Some(data) => {
            let status = serde_json::from_value::<Status>(data.clone())?;
            (StatusSource::Worker(data), Ok(status))
        }
        None => (StatusSource::Disk, read_status().await),
    };
    if worker_alive.is_none() {
        meta = read_meta().await;
        if let Some(m) = &meta {
            let alive = probe(m);
            worker_alive = Some(alive);
            if !alive && !status.as_ref().is_ok_and(|s| s.state.is_terminal()) {
                source = StatusSource::Disk;
                status = read_status().await;
            }
        }
    }
    let status = match (status, &meta) {
        (Ok(status), _) => status,
        (Err(_), Some(m)) => session::status_or_starting(None, m),
        (Err(error), None) => return Err(error),
    };
    let alive = session::owner_alive(&status, worker_alive.unwrap_or(true));
    Ok(StatusView {
        source,
        status,
        alive,
        meta,
    })
}

/// The exit code `wait` reports for a terminal `status`. An exit without a
/// code is never a success.
fn exit_code_of(status: &Status) -> i32 {
    match status.state {
        State::Killed => status.exit_code.unwrap_or(130),
        _ => status.exit_code.unwrap_or(1),
    }
}

/// How long the log must not have changed before a reader that reached its
/// end asks the worker for output the log writer has not written: the writer
/// is behind (a full or stalled disk). A writer keeping up writes within
/// milliseconds.
const LOG_STALL: std::time::Duration = std::time::Duration::from_millis(500);

/// The most a one-shot `log --since` takes from the worker's memory.
const ONE_SHOT_MEMORY_MAX: usize = 8 << 20;

/// Whether the log at `path` has not changed for [`LOG_STALL`] (or is
/// missing).
async fn log_stalled(path: &std::path::Path) -> bool {
    match tokio::fs::metadata(path).await.and_then(|m| m.modified()) {
        Ok(modified) => modified.elapsed().is_ok_and(|age| age >= LOG_STALL),
        Err(_) => true,
    }
}

/// The output end of a running session: the worker's, once the log has
/// stalled (its writer may be behind), else the log's length.
async fn output_end(bs: &Babysit, id: &str, path: &std::path::Path) -> u64 {
    let len = tokio::fs::metadata(path).await.map_or(0, |m| m.len());
    if !log_stalled(path).await {
        return len;
    }
    let req = Request::ReadOutput {
        since: u64::MAX,
        max: 0,
    };
    match request(bs, id, &req).await {
        Ok(r) if r.ok => r.data["end"].as_u64().unwrap_or(len),
        _ => len,
    }
}

/// When `reader` has read the log to its end and the log has stalled, take
/// up to `max` bytes the log writer has not written yet from the worker's
/// memory (lost output as a lost marker). Without an answer (a worker that
/// is gone or predates this), nothing.
async fn read_behind_log(
    bs: &Babysit,
    id: &str,
    path: &std::path::Path,
    reader: &mut rawlog::RangeReader,
    max: usize,
    out: &mut Vec<u8>,
) -> Result<()> {
    if reader.done() || !log_stalled(path).await {
        return Ok(());
    }
    let mut taken = 0usize;
    while taken < max && !reader.done() {
        let prev = reader.prev_byte_needed();
        let since = prev.unwrap_or(reader.read_pos());
        let want = (max - taken).min(crate::control::READ_OUTPUT_MAX) + usize::from(prev.is_some());
        let req = Request::ReadOutput { since, max: want };
        let data = match request(bs, id, &req).await {
            Ok(r) if r.ok => r.data,
            _ => return Ok(()),
        };
        let end = data["end"].as_u64().unwrap_or(0);
        if end < reader.read_pos() {
            // The worker's output ends before the read: the log was replaced.
            reader.resync(path).await?;
            return Ok(());
        }
        if let Some(lost) = data["lost_until"].as_u64() {
            if prev.is_some() {
                // The byte before the read was lost: not a line start.
                reader.set_prev_byte(0);
            }
            reader.skip_lost(path, lost, out).await?;
            continue;
        }
        let Some(mut bytes) = data["hex"].as_str().and_then(crate::control::unhex) else {
            // On disk after all (the writer caught up), or no answer.
            return Ok(());
        };
        if prev.is_some() {
            let Some(&first) = bytes.first() else {
                return Ok(());
            };
            reader.set_prev_byte(first);
            bytes.remove(0);
        }
        if bytes.is_empty() {
            return Ok(());
        }
        taken += bytes.len();
        let full = bytes.len() >= want - usize::from(prev.is_some());
        reader.take_from_memory(&bytes, out);
        if !full {
            return Ok(());
        }
    }
    Ok(())
}

async fn is_finished(bs: &Babysit, id: &str) -> bool {
    finish_state(bs, id).await.is_finished()
}

/// Stream log output from `start` to stdout until the session finishes or
/// its worker dies (tail -f style). With `re`, only matching lines; a line is
/// matched once it is complete (or the session finished), never in pieces.
/// With `lines`, matching JSONL lines (and with `skip_partial` the rest of a
/// line that `start` lies in) become skip markers. Without `re`, `--raw`
/// output is written byte for byte. The reader's state (a held-back tail, the
/// skipped line state) carries over between polls, so each
/// poll reads only the bytes appended since.
async fn follow_log(
    bs: &Babysit,
    id: &str,
    path: &std::path::Path,
    raw: bool,
    start: u64,
    re: Option<&Regex>,
    lines: rawlog::LineOptions,
) -> Result<()> {
    use std::io::Write as _;
    let mut reader = rawlog::RangeReader::open(path, start, None, lines).await?;
    // With `re`: the start of a line still being written.
    let mut pending = Vec::new();
    loop {
        // Checked before reading: the terminal status is written after the
        // final output flush, so the reads after seeing it get everything
        // and the stream can stop right after them.
        let finished = is_finished(bs, id).await;
        loop {
            let mut bytes = std::mem::take(&mut pending);
            let mut more = reader.pump(path, READ_CHUNK, finished, &mut bytes).await?;
            if !more && !finished {
                let before = reader.read_pos();
                read_behind_log(bs, id, path, &mut reader, READ_CHUNK, &mut bytes).await?;
                more = reader.read_pos() > before && !reader.done();
            }
            if re.is_some() && (more || !finished) {
                let end = complete_lines_end(&bytes, READ_CHUNK);
                pending = bytes.split_off(end);
            }
            if !bytes.is_empty() {
                let mut out = std::io::stdout();
                if raw && re.is_none() {
                    let _ = out.write_all(&bytes);
                } else {
                    let text = grep_filter(decode(&bytes, raw), re);
                    let _ = out.write_all(text.as_bytes());
                }
                let _ = out.flush();
            }
            if !more {
                break;
            }
        }
        if finished {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Print what `expect` matched: the text, or JSON `{matched, offset}`
/// (`offset` only for stream matches).
fn print_match(json: bool, matched: &str, offset: Option<u64>) -> Result<()> {
    if json {
        let mut obj = serde_json::json!({ "matched": matched });
        if let Some(offset) = offset {
            obj["offset"] = offset.into();
        }
        println!("{}", serde_json::to_string(&obj)?);
    } else {
        println!("{matched}");
    }
    Ok(())
}

/// Drop the front of `buf`, keeping its last `window` bytes and the rest of
/// the line they start in, but never more than `max` bytes.
fn keep_window(buf: &mut String, window: usize, max: usize) {
    if buf.len() <= window {
        return;
    }
    let cut = buf.len() - window;
    let line_start = buf.as_bytes()[..cut]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let mut cut = line_start.max(buf.len().saturating_sub(max));
    while !buf.is_char_boundary(cut) {
        cut += 1;
    }
    buf.drain(..cut);
}

/// Send a control request that needs a live worker, mapping failures to an
/// actionable message instead of a raw socket error.
async fn operate(bs: &Babysit, id: &str, req: &Request, action: &str) -> Result<serde_json::Value> {
    match request(bs, id, req).await {
        Ok(r) if r.ok => Ok(r.data),
        Ok(r) => Err(anyhow!(
            r.error.unwrap_or_else(|| format!("{action} failed"))
        )),
        // A worker that does not answer is not gone, and a request refused
        // before connecting says nothing about the worker: both keep their
        // type for library callers.
        Err(e) if e.is::<NoReply>() || e.is::<RequestTooLarge>() => {
            Err(e.context(format!("cannot {action}")))
        }
        Err(e) => Err(dead_worker_error(bs, id, action, e).await),
    }
}

/// What `send --key` reports for a worker's answer.
struct KeyedReport {
    /// The `--json` object.
    json: serde_json::Value,
    /// Success with an optional stderr note (plain output), or the error.
    result: std::result::Result<Option<String>, String>,
}

fn keyed_report(id: &str, key: &str, response: Response) -> KeyedReport {
    let duplicate = response.data.get("duplicate").and_then(|v| v.as_bool());
    if response.ok {
        let note = (duplicate == Some(true)).then(|| {
            let sent = response.data.get("sent").and_then(|v| v.as_u64());
            format!(
                "duplicate key `{key}`: its first send already wrote {} bytes; \
                 nothing was written again",
                sent.unwrap_or_default()
            )
        });
        return KeyedReport {
            json: response.data,
            result: Ok(note),
        };
    }
    let error = response.error.unwrap_or_else(|| "send failed".into());
    if worker_predates_send_keys(&error) {
        let error = worker_too_old_for_keys(id);
        return KeyedReport {
            json: serde_json::json!({
                "error": error,
                "written": "none",
                "unsupported": "key",
            }),
            result: Err(error),
        };
    }
    match duplicate {
        // The key recorded the failure: part of the input may be written.
        Some(duplicate) => KeyedReport {
            json: serde_json::json!({
                "error": error,
                "written": "maybe",
                "duplicate": duplicate,
            }),
            result: Err(if duplicate {
                format!(
                    "duplicate key `{key}`: its first send failed and nothing was written \
                     again: {error}"
                )
            } else {
                format!(
                    "{error} (part of the input may have been written; a retry with key \
                     `{key}` reports this failure)"
                )
            }),
        },
        // A failure that wrote nothing.
        None => KeyedReport {
            json: serde_json::json!({ "error": error, "written": "none" }),
            result: Err(error),
        },
    }
}

/// Whether a worker rejected a keyed send as an unknown op: it was started by
/// a babysit that predates `send --key`, and wrote nothing.
fn worker_predates_send_keys(error: &str) -> bool {
    error.starts_with("invalid request:") && error.contains("unknown variant `send_keyed`")
}

/// The error for a session whose worker predates `send --key`.
fn worker_too_old_for_keys(id: &str) -> String {
    format!(
        "the worker of session {id} is too old for `send --key` (it was started by an \
         older babysit); nothing was written. Send without --key instead"
    )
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
        // Checked before looking: the screen of a session that had already
        // finished is its final frame.
        let finished = finish_state(bs, id).await;
        // A worker that does not answer must not hold the poll past the
        // deadline: the screen is then rendered from the log.
        let left = deadline.map(|dl| dl.saturating_duration_since(std::time::Instant::now()));
        let text = current_screen_text(bs, id, left).await;
        if let Some(m) = re.find(&text) {
            print_match(json, m.as_str(), None)?;
            return Ok(0);
        }
        if let Some(why) = finished.reason() {
            eprintln!("babysit: session {id} {why} before matching /{pattern}/ on screen");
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

/// Fetch the current rendered screen as plain text. Prefers the live worker,
/// asked for at most `limit`; falls back to replaying the on-disk log through
/// a fresh parser when the worker is gone or does not answer in time.
async fn current_screen_text(bs: &Babysit, id: &str, limit: Option<Duration>) -> String {
    let req = Request::Screenshot {
        format: ShotFormat::Plain,
        trim: false,
    };
    let limit = limit.map_or(req.reply_timeout(), |limit| limit.min(req.reply_timeout()));
    let data = match request_within(bs, id, &req, limit).await {
        Ok(r) if r.ok => r.data,
        _ => {
            let bytes = tokio::fs::read(bs.output_log_path(id))
                .await
                .unwrap_or_default();
            let size = session::read_size(bs, id).await;
            let tty = session::read_tty(bs, id).await.unwrap_or(true);
            crate::render::render_log_sized(&bytes, size, tty, ShotFormat::Plain, false)
        }
    };
    data.get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Open a short-lived connection to the session's control socket, send a single
/// JSON request, and parse the JSON response. Bounded: a worker that does not
/// answer within [`Request::reply_timeout`] fails it with [`NoReply`].
pub(crate) async fn request(bs: &Babysit, id: &str, req: &Request) -> Result<Response> {
    // Refused before connecting: the worker would close the connection.
    let line = req.to_line()?;
    // ~1s: covers fork+exec+tokio+PTY spawn before the worker binds, without
    // hanging on a truly absent worker.
    let stream = attach::connect_session(bs, id, Duration::from_secs(1))
        .await?
        .stream(id)?;
    exchange(stream, id, line, req.reply_timeout()).await
}

/// [`request`], connection included, within `limit` (and its own bound).
async fn request_within(
    bs: &Babysit,
    id: &str,
    req: &Request,
    limit: Duration,
) -> Result<Response> {
    match tokio::time::timeout(limit, request(bs, id, req)).await {
        Ok(result) => result,
        Err(_) => Err(NoReply {
            id: id.to_string(),
            after: limit,
        }
        .into()),
    }
}

/// A worker that took the request (or may have) did not answer in time: it
/// may be stopped or wedged. Its outcome is unknown.
#[derive(Debug)]
pub(crate) struct NoReply {
    id: String,
    after: Duration,
}

impl std::fmt::Display for NoReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "session {} did not answer within {:.1}s (its worker may be stopped or \
             busy); the outcome is unknown",
            self.id,
            self.after.as_secs_f64()
        )
    }
}

impl std::error::Error for NoReply {}

/// Send one request line ([`Request::to_line`]) on a connected control
/// socket and read its response, within `limit` for both.
async fn exchange(
    mut stream: tokio::net::UnixStream,
    id: &str,
    line: Vec<u8>,
    limit: Duration,
) -> Result<Response> {
    let io = async {
        stream.write_all(&line).await?;
        stream.flush().await?;

        let mut br = BufReader::new(stream);
        let mut line = String::new();
        if br.read_line(&mut line).await? == 0 {
            return Err(anyhow!(
                "session {id} closed the connection without a response"
            ));
        }
        let resp: Response = serde_json::from_str(line.trim())
            .with_context(|| format!("invalid response from session {id}"))?;
        Ok(resp)
    };
    match tokio::time::timeout(limit, io).await {
        Ok(result) => result,
        Err(_) => Err(NoReply {
            id: id.to_string(),
            after: limit,
        }
        .into()),
    }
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

/// The `list` and `status` label for status `s`, where `alive` is
/// [`session::owner_alive`] for it.
fn state_label_for(s: &Status, alive: bool) -> String {
    // A persisted Starting/Running state only reflects reality while the owning
    // babysit process is still alive. If the process is gone (crash, kill -9,
    // reboot, or an early spawn failure that bailed before writing a terminal
    // state) the on-disk value is stale — surface that instead.
    if matches!(s.state, State::Starting | State::Running) && !alive {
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
        ShowCursorOnDrop, complete_lines_end, grep_filter, keep_window, key_to_bytes, keyed_report,
        last_visible_line, truncate_cols, worker_predates_send_keys,
    };
    use crate::control::{Request, Response};

    /// A worker that accepts the request but never answers (stopped,
    /// wedged) fails the exchange at its bound instead of hanging it.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_request_times_out() {
        let (client, _server) = tokio::net::UnixStream::pair().unwrap();
        let limit = std::time::Duration::from_secs(3);
        let started = tokio::time::Instant::now();
        let line = Request::Status.to_line().unwrap();
        let error = super::exchange(client, "s", line, limit).await.unwrap_err();
        assert!(error.is::<super::NoReply>(), "{error:#}");
        assert!(error.to_string().contains("did not answer"), "{error:#}");
        assert_eq!(started.elapsed(), limit);
    }

    /// A library caller's oversized `send` is refused before connecting and
    /// keeps the `RequestTooLarge` error: it is not reported as a gone
    /// worker (nothing about the worker was learned).
    #[tokio::test]
    async fn an_oversized_send_keeps_its_error_type() {
        let root =
            std::env::temp_dir().join(format!("babysit-oversized-send-{}", std::process::id()));
        let bs = crate::paths::Babysit::new(&root);
        std::fs::create_dir_all(bs.session_dir("s1")).unwrap();
        // Each control byte is escaped to six JSON bytes (`\u0001`), so the
        // line passes the limit with a text of a sixth of its size.
        let len = (crate::control::MAX_REQUEST_LINE / 6 + 1) as usize;
        let text = "\u{1}".repeat(len);
        let error = bs
            .send(Some("s1".into()), text, false, false)
            .await
            .unwrap_err();
        std::fs::remove_dir_all(&root).ok();
        assert!(error.is::<super::RequestTooLarge>(), "{error:#}");
        let message = format!("{error:#}");
        assert!(message.starts_with("cannot send: "), "{message}");
        assert!(!message.contains("not running"), "{message}");
    }

    /// Every answer a worker gives a keyed send maps to one JSON object.
    #[test]
    fn keyed_reports_follow_the_json_contract() {
        let report = |response: Response| keyed_report("s1", "k", response);
        let ok = report(Response::ok(
            serde_json::json!({ "sent": 3, "offset": 7, "duplicate": true }),
        ));
        assert_eq!(
            ok.json,
            serde_json::json!({ "sent": 3, "offset": 7, "duplicate": true })
        );
        assert!(ok.result.unwrap().unwrap().contains("duplicate key `k`"));

        let recorded = report(Response {
            ok: false,
            error: Some("timed out".into()),
            data: serde_json::json!({ "duplicate": false }),
        });
        assert_eq!(
            recorded.json,
            serde_json::json!({ "error": "timed out", "written": "maybe", "duplicate": false })
        );
        assert!(recorded.result.is_err());

        let unwritten = report(Response::err("writing to the command's input: Broken pipe"));
        assert_eq!(
            unwritten.json,
            serde_json::json!({
                "error": "writing to the command's input: Broken pipe",
                "written": "none",
            })
        );

        // What a worker that predates `send_keyed` answers.
        let old = report(Response::err(
            "invalid request: unknown variant `send_keyed`, expected one of `status`, `send` \
             at line 1 column 17",
        ));
        assert_eq!(old.json["written"], "none");
        assert_eq!(old.json["unsupported"], "key");
        assert!(old.json["error"].as_str().unwrap().contains("too old"));
        assert!(old.result.is_err());
    }
    use regex::Regex;

    /// A worker that predates `send --key` parses requests with an enum that
    /// lacks `send_keyed`; its "invalid request" error is recognized.
    #[test]
    fn a_worker_without_send_keyed_is_recognized() {
        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "op", rename_all = "snake_case")]
        #[allow(dead_code)]
        enum OldRequest {
            Status,
            Send { text: String, newline: bool },
        }
        let line = serde_json::to_string(&Request::SendKeyed {
            text: "hi".into(),
            newline: true,
            key: "k".into(),
        })
        .unwrap();
        let error = serde_json::from_str::<OldRequest>(&line).unwrap_err();
        // The old worker's control loop wraps it like this.
        assert!(
            worker_predates_send_keys(&format!("invalid request: {error}")),
            "{error}"
        );
        assert!(!worker_predates_send_keys("the key must not be empty"));
        assert!(!worker_predates_send_keys(
            "writing to the command's input: Broken pipe (os error 32)"
        ));
    }

    #[test]
    fn complete_lines_end_leaves_an_unfinished_line() {
        assert_eq!(complete_lines_end(b"one\ntwo", usize::MAX), 4);
        assert_eq!(complete_lines_end(b"one\ntwo\n", usize::MAX), 8);
        assert_eq!(complete_lines_end(b"two", usize::MAX), 0);
        assert_eq!(complete_lines_end(b"", usize::MAX), 0);
        // A line that reaches `piece` bytes is let through in pieces.
        assert_eq!(complete_lines_end(b"tw", 2), 2);
        assert_eq!(complete_lines_end(b"a\ntwo", 2), 2);
    }

    #[test]
    fn keep_window_keeps_the_end_at_a_char_or_line_boundary() {
        let mut buf = "abc".to_string();
        keep_window(&mut buf, 5, 10);
        assert_eq!(buf, "abc");
        // The window extends back to the start of its first line.
        let mut buf = "0123\n456\n789".to_string();
        keep_window(&mut buf, 5, 100);
        assert_eq!(buf, "456\n789");
        let mut buf = "0123456789".to_string();
        keep_window(&mut buf, 2, 100);
        assert_eq!(buf, "0123456789");
        // ... but not beyond `max`, and never into a character.
        keep_window(&mut buf, 2, 4);
        assert_eq!(buf, "6789");
        let mut buf = "aaあいう".to_string();
        keep_window(&mut buf, 3, 7);
        assert_eq!(buf, "いう");
    }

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
    fn cursor_guard_shows_the_cursor_on_an_early_return() {
        fn redraw(out: &mut Vec<u8>) -> anyhow::Result<()> {
            let _cursor = ShowCursorOnDrop(&mut *out);
            anyhow::bail!("listing failed")
        }
        let mut out = b"\x1b[?25l".to_vec();
        assert!(redraw(&mut out).is_err());
        assert_eq!(out, b"\x1b[?25l\x1b[?25h");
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
}

#[cfg(test)]
mod finish_tests {
    use super::{Observed, StatusSource, StatusView, decide_finish, decide_status, exit_code_of};
    use crate::session::{Meta, State, Status};
    use std::cell::RefCell;

    fn status(state: State, exit_code: Option<i32>) -> Status {
        Status {
            exit_code,
            state,
            ..Status::starting()
        }
    }

    /// Decide with a status file holding `before`. During the liveness check,
    /// which reports `alive`, the worker replaces it with `after` (if any)
    /// and exits, as a finishing worker does. Also returns the order of the
    /// calls.
    async fn decide(
        before: Option<Status>,
        after: Option<Status>,
        alive: Option<bool>,
    ) -> (Observed, Vec<&'static str>) {
        let file = RefCell::new(before);
        let calls = RefCell::new(Vec::new());
        let observed = decide_finish(
            async || {
                calls.borrow_mut().push("probe");
                if let Some(after) = after {
                    *file.borrow_mut() = Some(after);
                }
                alive
            },
            async || {
                calls.borrow_mut().push("status");
                file.borrow().clone()
            },
        )
        .await;
        (observed, calls.into_inner())
    }

    /// The worker is checked before the status is read, so a clean exit
    /// recorded right before the worker exits is never reported as a dead
    /// worker (`wait` 137, `expect` "worker died"), and a non-terminal
    /// status read after a failed check is final.
    #[tokio::test]
    async fn the_worker_is_checked_before_the_status_is_read() {
        let exited = status(State::Exited, Some(0));
        let running = status(State::Running, None);
        let ended = |status: &Status| (Observed::Ended(status.clone()), vec!["probe", "status"]);
        let only = |observed| (observed, vec!["probe", "status"]);
        // The worker records its exit and exits during the check.
        assert_eq!(
            decide(Some(running.clone()), Some(exited.clone()), Some(false)).await,
            ended(&exited)
        );
        // Also while no status file was written before.
        assert_eq!(
            decide(None, Some(exited.clone()), Some(false)).await,
            ended(&exited)
        );
        // A worker that is gone with a live state (or none) recorded died.
        assert_eq!(
            decide(Some(running.clone()), None, Some(false)).await,
            only(Observed::WorkerDied)
        );
        assert_eq!(
            decide(None, None, Some(false)).await,
            only(Observed::WorkerDied)
        );
        // A live worker, or one that cannot be checked, is running.
        assert_eq!(
            decide(Some(running.clone()), None, Some(true)).await,
            only(Observed::Running)
        );
        assert_eq!(
            decide(Some(running), None, None).await,
            only(Observed::Running)
        );
        assert_eq!(decide(None, None, None).await, only(Observed::Running));
        // A recorded terminal state wins whatever the check found.
        assert_eq!(
            decide(Some(exited.clone()), None, Some(true)).await,
            ended(&exited)
        );
        assert_eq!(
            decide(Some(exited.clone()), None, Some(false)).await,
            ended(&exited)
        );
    }

    /// A session as `status` sees it: the metadata reads (in order; the last
    /// repeats), the probe result, the worker's answer and the status reads
    /// (in order; the last repeats; `None` is a missing file).
    struct Scripted {
        metas: Vec<bool>,
        alive: bool,
        answer: Option<Status>,
        statuses: Vec<Option<Status>>,
    }

    /// Records the call `name` and takes the next of `list`.
    fn next<T: Clone>(
        calls: &RefCell<Vec<&'static str>>,
        name: &'static str,
        list: &mut Vec<T>,
    ) -> T {
        calls.borrow_mut().push(name);
        if list.len() > 1 {
            list.remove(0)
        } else {
            list[0].clone()
        }
    }

    async fn decide_status_of(script: Scripted) -> (anyhow::Result<StatusView>, Vec<&'static str>) {
        let Scripted {
            metas,
            alive,
            answer,
            statuses,
        } = script;
        let calls = &RefCell::new(Vec::new());
        let (mut metas, mut statuses) = (metas, statuses);
        let view = decide_status(
            async || {
                next(calls, "meta", &mut metas).then(|| Meta {
                    id: "s".into(),
                    cmd: vec!["cmd".into()],
                    babysit_pid: 1,
                    babysit_start: None,
                    started_at: "2025-01-01T00:00:00Z".parse().unwrap(),
                    namespace: None,
                    parent: None,
                    cwd: None,
                })
            },
            |_| {
                calls.borrow_mut().push("probe");
                alive
            },
            async move || {
                calls.borrow_mut().push("ask");
                answer.map(|s| serde_json::to_value(s).unwrap())
            },
            async || next(calls, "status", &mut statuses).ok_or_else(|| anyhow::anyhow!("missing")),
        )
        .await;
        (view, calls.take())
    }

    fn shown(view: &StatusView) -> (&'static str, bool) {
        (
            crate::session::status_str(view.status.state, view.alive),
            view.source == StatusSource::Disk,
        )
    }

    /// `status` checks the worker before it reads the status, and neither a
    /// starting session (no metadata yet) nor one without a status file is
    /// shown `dead` or fails unless its worker is gone.
    #[tokio::test]
    async fn status_checks_the_worker_before_the_status_and_never_guesses_dead() {
        let starting = status(State::Starting, None);
        let running = status(State::Running, None);
        let exited = status(State::Exited, Some(0));

        // Readable metadata: probe, then the worker, then disk.
        let (view, calls) = decide_status_of(Scripted {
            metas: vec![true],
            alive: false,
            answer: None,
            statuses: vec![Some(running.clone())],
        })
        .await;
        assert_eq!(shown(&view.unwrap()), ("dead", true));
        assert_eq!(calls, ["meta", "probe", "ask", "status"]);

        // A starting worker writes its metadata and status between the first
        // metadata read and the status read: alive, not dead.
        let (view, calls) = decide_status_of(Scripted {
            metas: vec![false, true],
            alive: true,
            answer: None,
            statuses: vec![Some(starting.clone())],
        })
        .await;
        let view = view.unwrap();
        assert_eq!(shown(&view), ("starting", true));
        assert!(view.meta.is_some());
        assert_eq!(calls, ["meta", "ask", "status", "meta", "probe"]);
        // Also when the worker answers by then.
        let (view, _) = decide_status_of(Scripted {
            metas: vec![false, true],
            alive: true,
            answer: Some(running.clone()),
            statuses: vec![None],
        })
        .await;
        assert_eq!(shown(&view.unwrap()), ("running", false));

        // Checked after the status was read and found gone: the status is
        // read again, so an exit recorded in between is not shown dead.
        let (view, calls) = decide_status_of(Scripted {
            metas: vec![false, true],
            alive: false,
            answer: None,
            statuses: vec![Some(running.clone()), Some(exited.clone())],
        })
        .await;
        assert_eq!(shown(&view.unwrap()), ("exited", true));
        assert_eq!(calls, ["meta", "ask", "status", "meta", "probe", "status"]);
        let (view, _) = decide_status_of(Scripted {
            metas: vec![false, true],
            alive: false,
            answer: Some(running.clone()),
            statuses: vec![Some(exited.clone())],
        })
        .await;
        assert_eq!(shown(&view.unwrap()), ("exited", true));
        // A terminal status needs no second read.
        let (view, calls) = decide_status_of(Scripted {
            metas: vec![false, true],
            alive: false,
            answer: None,
            statuses: vec![Some(exited.clone())],
        })
        .await;
        assert_eq!(shown(&view.unwrap()), ("exited", true));
        assert_eq!(calls, ["meta", "ask", "status", "meta", "probe"]);

        // No status file: `starting` as of the start, alive or dead as the
        // worker is.
        for (alive, expected) in [(true, "starting"), (false, "dead")] {
            let (view, _) = decide_status_of(Scripted {
                metas: vec![true],
                alive,
                answer: None,
                statuses: vec![None],
            })
            .await;
            let view = view.unwrap();
            assert_eq!(shown(&view), (expected, true));
            assert_eq!(view.status.last_change, view.meta.unwrap().started_at);
        }

        // Metadata that never becomes readable: the worker cannot be
        // checked, so it counts as alive; without a status it is an error.
        let (view, _) = decide_status_of(Scripted {
            metas: vec![false],
            alive: false,
            answer: None,
            statuses: vec![Some(running.clone())],
        })
        .await;
        assert_eq!(shown(&view.unwrap()), ("running", true));
        let (view, calls) = decide_status_of(Scripted {
            metas: vec![false],
            alive: false,
            answer: None,
            statuses: vec![None],
        })
        .await;
        assert!(view.is_err());
        assert_eq!(calls, ["meta", "ask", "status", "meta"]);
    }

    #[test]
    fn wait_exit_codes() {
        assert_eq!(exit_code_of(&status(State::Exited, Some(3))), 3);
        assert_eq!(exit_code_of(&status(State::Exited, None)), 1);
        assert_eq!(exit_code_of(&status(State::Killed, Some(143))), 143);
        assert_eq!(exit_code_of(&status(State::Killed, None)), 130);
    }
}
