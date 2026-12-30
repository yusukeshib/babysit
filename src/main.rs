//! The babysit CLI — a thin dispatcher over the `babysit` library (see lib.rs).
//! All logic lives in the library; this binary only parses args, builds the
//! [`Babysit`] context (the ONE place the environment is consulted, via
//! `from_home`), and routes each subcommand to a method on it.

use anyhow::{Context, Result, bail};
use babysit::{Babysit, attach, cli, remote, session};
use clap::Parser;

fn main() -> Result<()> {
    // A caller can start us with signals blocked (posix_spawn keeps the
    // spawning thread's mask; GUI executor threads block most signals).
    // Inherited by every runtime thread, a blocked SIGCHLD means tokio never
    // reaps a child (a call waits forever on a process it started), and a
    // blocked SIGTERM/SIGHUP makes us unkillable. Clear the
    // mask before the runtime starts its threads; children inherit the
    // cleared mask too.
    #[cfg(unix)]
    let _ = nix::sys::signal::SigSet::empty().thread_set_mask();
    // Rust sets SIGPIPE to SIG_IGN at startup, which turns a closed pipe into
    // a panic on the next write (`babysit log | head`). Restore the default so
    // short-lived output commands exit quietly on a broken pipe. Long-lived
    // processes (the worker, `serve`, an attach client) switch to a no-op
    // handler below instead: a write to a closed pipe then fails with EPIPE
    // rather than killing them, and wrapped commands still start with the
    // default action (a caught signal resets to it across exec).
    #[cfg(unix)]
    unsafe {
        use nix::sys::signal::{SigHandler, Signal, signal};
        let _ = signal(Signal::SIGPIPE, SigHandler::SigDfl);
    }

    // Arguments are text: commands, ids and patterns are handled as UTF-8
    // throughout, so anything else is a usage error rather than a panic in
    // `std::env::args`.
    let raw = match utf8_args(std::env::args_os()) {
        Ok(raw) => raw,
        Err(arg) => {
            eprintln!("babysit: arguments must be valid UTF-8: {arg:?}");
            std::process::exit(2);
        }
    };
    // Short wrap forms `babysit [-d] -- <cmd> [args…]` are rewritten to
    // `run` and parsed like it, so they behave exactly the same. Recognized
    // only by their exact prefix, so that `babysit listt` (a typo of `list`)
    // still gets clap's "did you mean 'list'?" error instead of being treated
    // as a wrap of the non-existent command `listt`.
    let raw = match expand_shorthand(raw) {
        Ok(raw) => raw,
        Err(message) => {
            eprintln!("babysit: {message}");
            std::process::exit(2);
        }
    };

    let cli = cli::Cli::parse_from(&raw);

    // The worker outlives its caller: it drops every descriptor it inherited
    // while it is still single-threaded, before the runtime exists.
    if let cli::Command::Run {
        detached_id: Some(_),
        ..
    } = &cli.command
        && cli.host == "local"
    {
        // SAFETY: no other thread exists yet, and nothing in this process
        // has opened a descriptor above stderr that it uses.
        unsafe { babysit::run::close_inherited_fds() };
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the tokio runtime")?
        .block_on(run(raw, cli))
}

async fn run(raw: Vec<String>, cli: cli::Cli) -> Result<()> {
    // The Claude Code plugin's runtime: local only, and independent of the
    // babysit state root (it calls the babysit CLI like any client).
    if let cli::Command::Claude { action } = cli.command {
        if cli.host != "local" {
            bail!("this command cannot be routed with --host");
        }
        use babysit::claude::{hook, mcp, widget};
        let code = match action {
            cli::ClaudeAction::Mcp { plugin_root } => mcp::main(plugin_root).await?,
            cli::ClaudeAction::Hook { event } => hook::main(&event).await,
            cli::ClaudeAction::Widget => widget::main().await,
            cli::ClaudeAction::Reap {
                dir,
                pid,
                ms,
                token,
            } => hook::reap_main(dir, pid, ms, token).await,
        };
        std::process::exit(code);
    }
    if matches!(cli.command, cli::Command::RemoteInfo) {
        return remote::print_info();
    }
    if matches!(cli.command, cli::Command::HostInfo) {
        #[cfg(feature = "tailnet")]
        return babysit::tailnet::usage::print().await;
        #[cfg(not(feature = "tailnet"))]
        bail!("built without the tailnet feature");
    }

    // Route non-local operational commands over the tailnet (through the local
    // `babysit serve`). The remote worker itself is invoked without --host and
    // therefore uses its own local state root.
    if cli.host != "local" {
        let host = cli.host.clone();
        // Only `ts://<name>` hosts are remote; anything else fails here, before
        // anything is sent.
        remote::tailnet_name(&host)?;
        let bs = Babysit::from_home()?;
        match cli.command {
            cli::Command::Run {
                id,
                namespace,
                parent,
                no_parent,
                title,
                detach,
                detached_id,
                root,
                no_tty,
                tty,
                timeout,
                idle_timeout,
                size,
                view_cmd,
                json,
                cwd,
                env,
                cmd,
            } => {
                if detached_id.is_some() || root.is_some() {
                    bail!("internal worker flags cannot be routed remotely");
                }
                if !detach {
                    remote::verify(&bs, &host).await?;
                }
                let generated = id.is_none();
                let id = id.unwrap_or_else(session::new_id);
                // Every value uses the `=` form: one that starts with `-` (an
                // id, a namespace, a title, a view command) would otherwise
                // be parsed as a flag there.
                let mut args = vec![
                    "run".into(),
                    format!("--id={id}"),
                    "--detach".into(),
                    "--json".into(),
                ];
                // The remote side cannot see this environment, so forward the
                // inherited namespace explicitly.
                if let Some(namespace) = namespace.or_else(env_namespace) {
                    babysit::session::validate_namespace(&namespace)?;
                    args.push(format!("--namespace={namespace}"));
                }
                // So is the session it is started from. The remote side
                // records no parent unless one is forwarded (serve drops its
                // own $BABYSIT_SESSION_ID), so `--no-parent` needs no flag
                // there and works with any remote babysit.
                let parent = run_parent(parent, no_parent);
                if let Some(parent) = &parent {
                    session::validate_id(parent)?;
                    args.push(format!("--parent={parent}"));
                }
                // Titles are not inherited, so only an explicit --title is
                // forwarded.
                if let Some(title) = title {
                    let title = session::require_title(&title)?;
                    args.push(format!("--title={title}"));
                }
                if run_without_tty(no_tty, tty, detach) {
                    args.push("--no-tty".into());
                }
                if let Some(value) = timeout {
                    args.push(format!("--timeout={value}"));
                }
                if let Some(value) = idle_timeout {
                    args.push(format!("--idle-timeout={value}"));
                }
                if let Some(value) = size {
                    args.push(format!("--size={value}"));
                }
                if let Some(value) = view_cmd {
                    args.push(format!("--view-cmd={value}"));
                }
                if let Some(cwd) = cwd {
                    let cwd = cwd
                        .into_os_string()
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("remote --cwd must be valid UTF-8"))?;
                    args.push(format!("--cwd={cwd}"));
                }
                for (name, value) in env {
                    args.push(format!("--env={name}={value}"));
                }
                args.push("--".into());
                args.extend(cmd.clone());
                let mut output = remote::capture(&bs, &host, &args).await?;
                // A babysit there older than parents rejects the flag before
                // it starts anything: start the session without a parent.
                if let Some(parent) = &parent
                    && !output.success()
                    && rejects_parent_flag(&output.stderr)
                {
                    let flag = format!("--parent={parent}");
                    let at = args
                        .iter()
                        .position(|a| *a == flag)
                        .expect("--parent was added");
                    args.remove(at);
                    output = remote::capture(&bs, &host, &args).await?;
                }
                let created = if output.success() {
                    true
                } else if generated && output.code == remote::TRANSPORT_FAILURE {
                    remote::confirm_session(&bs, &host, &id).await?
                } else {
                    false
                };
                if !created {
                    let detail = String::from_utf8_lossy(&output.stderr);
                    if output.code == remote::TRANSPORT_FAILURE {
                        bail!(
                            "remote run outcome is unknown for session `{id}`; check with `babysit --host {} status -s {id}`\n{}",
                            host,
                            detail.trim()
                        );
                    }
                    bail!(
                        "remote run failed (exit {}): {}",
                        output.code,
                        detail.trim()
                    );
                }
                if json {
                    println!("{}", serde_json::json!({"id": id}));
                } else {
                    eprintln!("babysit: [{}] session {}: {}", host, id, cmd.join(" "));
                }
                if detach {
                    std::process::exit(0);
                }
                let code = remote::attach_in(&bs, &host, id, true, None, true).await?;
                std::process::exit(code);
            }
            cli::Command::Attach {
                sel,
                no_reconnect,
                since,
                from_now,
            } => {
                // No `$BABYSIT_SESSION_ID` fallback: it names a local session,
                // and no other remote command reads it either.
                let id = sel
                    .session
                    .context("remote attach requires --session <ID>")?;
                let since = match (since, from_now) {
                    (_, true) => Some(remote::output_end(&bs, &host, &id).await?),
                    (since, false) => since,
                };
                let code = remote::attach_in(&bs, &host, id, !no_reconnect, since, false).await?;
                std::process::exit(code);
            }
            cli::Command::Config { .. }
            | cli::Command::Pi { .. }
            | cli::Command::Plugin { .. }
            | cli::Command::Claude { .. }
            | cli::Command::RemoteInfo
            | cli::Command::HostInfo
            | cli::Command::MemoryGuard
            | cli::Command::RemoteBridge { .. }
            | cli::Command::TailnetExec { .. }
            | cli::Command::Serve { .. }
            | cli::Command::Tailnet { .. }
            | cli::Command::Hosts { .. }
            | cli::Command::List {
                all_hosts: true, ..
            } => {
                bail!("this command cannot be routed with --host");
            }
            cli::Command::Parent {
                parent: Some(_), ..
            } => {
                let args = remote::strip_host_args(&raw[1..])?;
                let code = remote::proxy(&bs, &host, &args).await?;
                // An older babysit there looks for the parent and its
                // ancestors on its own host only, and says no more than
                // that it found none.
                if code != 0
                    && code != remote::TRANSPORT_FAILURE
                    && let Ok(info) = remote::verify(&bs, &host).await
                    && version_before(&info.version, CROSS_HOST_PARENTS)
                {
                    eprintln!(
                        "babysit: {host} runs babysit {}; a parent or ancestor on another host needs babysit {CROSS_HOST_PARENTS} or later there",
                        info.version
                    );
                }
                std::process::exit(code);
            }
            cli::Command::Cat {
                session,
                offset,
                length: None,
                size: false,
                path,
            } => {
                let code = babysit::cat::cat_remote(&bs, &host, session, offset, &path).await?;
                std::process::exit(code);
            }
            _ => {
                let args = remote::strip_host_args(&raw[1..])?;
                let code = remote::proxy(&bs, &host, &args).await?;
                std::process::exit(code);
            }
        }
    }

    // Build the context once. The detached worker re-exec carries its root
    // explicitly via `--root` so it never depends on inherited env; every other
    // invocation uses `~/.babysit`.
    let root_override = match &cli.command {
        cli::Command::Run { root: Some(r), .. } => Some(r.clone()),
        _ => None,
    };
    // This is the `babysit` CLI binary, so mark the context cli_mode (the
    // --root branch is the detached-worker re-exec, still the CLI): it exposes
    // BABYSIT_SESSION_ID to wrapped commands and prints the attach banner.
    // Library embedders construct Babysit::new directly and stay invisible.
    let bs = match root_override {
        Some(r) => Babysit::new(r).cli_mode(),
        None => Babysit::from_home()?,
    };

    match cli.command {
        cli::Command::Run {
            id,
            namespace,
            parent,
            no_parent,
            title,
            detach,
            detached_id,
            no_tty,
            tty,
            timeout,
            idle_timeout,
            size,
            view_cmd,
            json,
            root: _,
            cwd,
            env,
            cmd,
        } => {
            // The worker supervises for the session's lifetime, and the
            // foreground form attaches.
            if detached_id.is_some() || !detach {
                babysit::run::catch_sigpipe();
            }
            // The detached worker records exactly the parent its starter
            // resolved and handed down: its environment is the starter's, so
            // falling back to $BABYSIT_SESSION_ID would undo `--no-parent`.
            let parent = if detached_id.is_some() {
                parent
            } else {
                run_parent(parent, no_parent)
            };
            // The worker (`detached_id`) gets the starter's resolved choice.
            let no_tty = no_tty || (detached_id.is_none() && run_without_tty(false, tty, detach));
            let code = bs
                .run_with_environment(
                    cmd,
                    id,
                    detach,
                    detached_id,
                    no_tty,
                    timeout,
                    idle_timeout,
                    size,
                    view_cmd,
                    json,
                    cwd,
                    env,
                    namespace.or_else(env_namespace),
                    parent,
                    title,
                )
                .await?;
            std::process::exit(code);
        }
        cli::Command::List {
            ns,
            recent,
            json,
            cmd_max,
            all_hosts: true,
            ..
        } => {
            #[cfg(feature = "tailnet")]
            {
                let mut args = Vec::new();
                if let Some(namespace) = ns.namespace {
                    args.extend(["--namespace".to_string(), namespace]);
                }
                if let Some(prefix) = ns.namespace_prefix {
                    args.extend(["--namespace-prefix".to_string(), prefix]);
                }
                if let Some(recent) = recent {
                    // Reject a bad age here rather than once per host.
                    session::parse_age(&recent)?;
                    args.extend(["--recent".to_string(), recent]);
                }
                // `--cmd-max` is applied to the merged rows here rather than
                // forwarded, so that hosts running an older babysit still list.
                babysit::tailnet::serve::list_all_hosts(&bs, args, json, cmd_max).await
            }
            #[cfg(not(feature = "tailnet"))]
            {
                let _ = (ns, recent, json, cmd_max);
                bail!("built without the tailnet feature");
            }
        }
        cli::Command::List {
            ns,
            recent,
            json,
            cmd_max,
            watch,
            interval,
            all_hosts: false,
        } => {
            bs.list(&ns.filter()?, recent, json, cmd_max, watch, interval)
                .await
        }
        cli::Command::Hosts {
            json,
            usage,
            include_self,
        } => {
            #[cfg(feature = "tailnet")]
            {
                babysit::tailnet::serve::hosts_command(&bs, json, usage, include_self).await
            }
            #[cfg(not(feature = "tailnet"))]
            {
                let _ = (json, usage, include_self);
                bail!("built without the tailnet feature");
            }
        }
        cli::Command::Events {
            ns,
            recent,
            cmd_max,
            interval,
        } => {
            bs.events(&ns.filter()?, recent.as_deref(), cmd_max, &interval)
                .await?;
            // tokio's stdin reader is a blocking thread that would keep the
            // process alive until the client closes stdin; a stream that ended
            // on its own (babysit was upgraded) must exit now.
            std::process::exit(0)
        }
        cli::Command::Status { sel, json } => bs.status(sel.session, json).await,
        cli::Command::Log {
            sel,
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
        } => {
            bs.log(
                sel.session,
                babysit::sub::LogOptions {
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
                },
            )
            .await
        }
        cli::Command::Screenshot { sel, format, trim } => {
            bs.screenshot(sel.session, format, trim).await
        }
        cli::Command::Cat {
            session,
            offset,
            length,
            size,
            path,
        } => {
            if size {
                babysit::cat::size(&bs, session, &path).await
            } else {
                babysit::cat::cat(&bs, session, offset, length, &path).await
            }
        }
        cli::Command::Digest {
            session,
            json,
            path,
        } => babysit::cat::digest(&bs, session, json, &path).await,
        cli::Command::Put { sel, name } => {
            // `-s`, else $BABYSIT_SESSION_ID, like every session command.
            let id = session::resolve(&bs, sel.session).await?;
            babysit::put::put(&bs, &id, &name).await
        }
        cli::Command::Restart { sel, json } => bs.restart(sel.session, json).await,
        cli::Command::Kill { sel, ns, json } => bs.kill(sel.session, &ns.filter()?, json).await,
        cli::Command::Send {
            sel,
            eof: true,
            json,
            ..
        } => bs.send_eof(sel.session, json).await,
        cli::Command::Send {
            sel,
            text,
            no_newline,
            json,
            key: None,
            ..
        } => {
            bs.send(sel.session, text.unwrap_or_default(), !no_newline, json)
                .await
        }
        cli::Command::Send {
            sel,
            text,
            no_newline,
            json,
            key: Some(key),
            ..
        } => {
            bs.send_keyed(
                sel.session,
                text.unwrap_or_default(),
                !no_newline,
                key,
                json,
            )
            .await
        }
        cli::Command::Key { sel, keys, json } => bs.key(sel.session, keys, json).await,
        cli::Command::Expect {
            sel,
            pattern,
            timeout,
            since,
            from_now,
            raw,
            screen,
            json,
        } => {
            let code = bs
                .expect(
                    sel.session,
                    pattern,
                    timeout,
                    since,
                    from_now,
                    raw,
                    screen,
                    json,
                )
                .await?;
            std::process::exit(code);
        }
        cli::Command::WaitIdle {
            sel,
            settle,
            timeout,
        } => {
            let code = bs.wait_idle(sel.session, settle, timeout).await?;
            std::process::exit(code);
        }
        cli::Command::Resize { sel, size, json } => bs.resize(sel.session, size, json).await,
        cli::Command::Flag { sel, message, json } => bs.flag(sel.session, message, json).await,
        cli::Command::Unflag { sel, json } => bs.unflag(sel.session, json).await,
        cli::Command::Parent {
            sel, parent, json, ..
        } => bs.parent(sel.session, parent, json).await,
        cli::Command::Title {
            sel,
            text,
            clear,
            json,
        } => bs.title(sel.session, text, clear, json).await,
        cli::Command::Activity {
            sel,
            activity,
            clear,
            json,
        } => bs.activity(sel.session, activity, clear, json).await,
        cli::Command::HostLabel { text, clear, json } => {
            babysit::host::command(&bs, babysit::host::Field::Label, text, clear, json)
        }
        cli::Command::HostDescription { text, clear, json } => {
            babysit::host::command(&bs, babysit::host::Field::Description, text, clear, json)
        }
        cli::Command::Wait { sel, timeout } => {
            let code = bs.wait(sel.session, timeout).await?;
            std::process::exit(code);
        }
        cli::Command::Attach {
            sel,
            no_reconnect: _,
            since,
            from_now,
        } => {
            babysit::run::catch_sigpipe();
            let start = match (since, from_now) {
                (_, true) => attach::Start::Now,
                (Some(offset), false) => attach::Start::Offset(offset),
                (None, false) => attach::Start::Backlog,
            };
            let code = attach::attach_from(&bs, sel.session, start).await?;
            std::process::exit(code);
        }
        cli::Command::Detach { sel, json } => attach::detach(&bs, sel.session, json).await,
        cli::Command::Prune {
            ns,
            older_than,
            dry_run,
            json,
        } => bs.prune(&ns.filter()?, older_than, dry_run, json).await,
        cli::Command::Upgrade => {
            #[cfg(feature = "upgrade")]
            {
                let code = babysit::upgrade::run(&bs)?;
                std::process::exit(code);
            }
            #[cfg(not(feature = "upgrade"))]
            {
                eprintln!("babysit: built without upgrade support");
                std::process::exit(1);
            }
        }
        cli::Command::Claude { .. } => unreachable!("handled at the start of run"),
        cli::Command::Plugin { action } => match action {
            cli::PluginAction::Install {
                integration,
                files_only,
                json,
            } => integration.install(&bs, files_only, json),
            cli::PluginAction::Uninstall { integration, json } => integration.uninstall(&bs, json),
            cli::PluginAction::Path { integration } => {
                println!("{}", integration.dir(&bs).display());
                Ok(())
            }
            cli::PluginAction::List { json } => babysit::plugin::list(&bs, json),
        },
        cli::Command::Pi { action } => match action {
            cli::PiAction::Install { files_only, json } => {
                babysit::pi::install(&bs, files_only, json)
            }
            cli::PiAction::Uninstall { json } => babysit::pi::uninstall(&bs, json),
            cli::PiAction::Path => {
                println!("{}", bs.pi_dir().display());
                Ok(())
            }
        },
        cli::Command::Config { shell } => {
            match shell {
                cli::Shell::Zsh => print!("{}", include_str!("completions/babysit.zsh")),
                cli::Shell::Bash => print!("{}", include_str!("completions/babysit.bash")),
            }
            Ok(())
        }
        cli::Command::RemoteBridge { sel } => remote::bridge(&bs, sel.session).await,
        cli::Command::TailnetExec {
            name,
            no_stdin,
            args,
        } => {
            #[cfg(feature = "tailnet")]
            {
                let code = babysit::tailnet::serve::exec_helper(&bs, &name, args, !no_stdin).await;
                std::process::exit(code);
            }
            #[cfg(not(feature = "tailnet"))]
            {
                let _ = (name, no_stdin, args);
                eprintln!("babysit: built without the tailnet feature");
                std::process::exit(255);
            }
        }
        cli::Command::Serve { hostname, action } => {
            #[cfg(feature = "tailnet")]
            {
                use babysit::tailnet::{serve, service};
                match action {
                    None => {
                        babysit::run::catch_sigpipe();
                        serve::run(&bs, hostname).await
                    }
                    Some(cli::ServeAction::Install) => service::install(&bs, hostname),
                    Some(action) if hostname.is_some() => {
                        bail!(
                            "--hostname applies to `serve` and `serve install`, not `serve {}`",
                            action.name()
                        )
                    }
                    Some(cli::ServeAction::Uninstall) => service::uninstall(),
                    Some(cli::ServeAction::Status) => service::status(&bs).await,
                }
            }
            #[cfg(not(feature = "tailnet"))]
            {
                let _ = (hostname, action);
                bail!("built without the tailnet feature");
            }
        }
        cli::Command::Tailnet { action } => {
            #[cfg(feature = "tailnet")]
            {
                use babysit::tailnet::serve;
                match action {
                    cli::TailnetAction::Status { json } => serve::status_command(&bs, json).await,
                    cli::TailnetAction::Login => serve::login_command(&bs).await,
                }
            }
            #[cfg(not(feature = "tailnet"))]
            {
                let _ = action;
                bail!("built without the tailnet feature");
            }
        }
        cli::Command::MemoryGuard => {
            #[cfg(target_os = "linux")]
            {
                babysit::memguard::run(&bs, |message| eprintln!("{message}")).await
            }
            #[cfg(not(target_os = "linux"))]
            bail!("only on Linux")
        }
        cli::Command::RemoteInfo | cli::Command::HostInfo => unreachable!(),
    }
}

/// The arguments as UTF-8, or the first one that is not.
fn utf8_args(
    args: impl IntoIterator<Item = std::ffi::OsString>,
) -> Result<Vec<String>, std::ffi::OsString> {
    args.into_iter().map(|arg| arg.into_string()).collect()
}

/// Rewrite `babysit [-d|--detach] -- <cmd>…` to `babysit run [--detach] --
/// <cmd>…`; other argument lists are returned as they are.
fn expand_shorthand(raw: Vec<String>) -> Result<Vec<String>, &'static str> {
    let (detach, start) = match raw.get(1).map(String::as_str) {
        Some("--") => (false, 2),
        Some("-d" | "--detach") if raw.get(2).map(String::as_str) == Some("--") => (true, 3),
        _ => return Ok(raw),
    };
    if raw.len() <= start {
        return Err("empty command after `--`");
    }
    let mut args = vec![raw[0].clone(), "run".to_string()];
    if detach {
        args.push("--detach".to_string());
    }
    args.push("--".to_string());
    args.extend_from_slice(&raw[start..]);
    Ok(args)
}

/// The first babysit whose `parent` command accepts a parent, or ancestors,
/// on another host.
const CROSS_HOST_PARENTS: &str = "0.55.0";

/// Whether `version` (`MAJOR.MINOR.PATCH`, maybe with a suffix) is older
/// than `min`. An unparsable version is not known to be older.
fn version_before(version: &str, min: &str) -> bool {
    fn parse(version: &str) -> Option<(u64, u64, u64)> {
        let core = version.split(['-', '+']).next()?;
        let mut parts = core.split('.').map(|part| part.parse::<u64>().ok());
        let version = (parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
    matches!((parse(version), parse(min)), (Some(v), Some(m)) if v < m)
}

/// Whether a remote `run` failed because that babysit predates `--parent`
/// (clap's error for an unknown flag).
fn rejects_parent_flag(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).contains("unexpected argument '--parent'")
}

/// The session `run` is started from: the inherited `$BABYSIT_SESSION_ID`
/// (babysit gives it to every command it wraps, and their children keep
/// it), if set and a valid id. Recorded as the new session's `parent`.
fn env_parent() -> Option<String> {
    std::env::var("BABYSIT_SESSION_ID")
        .ok()
        .filter(|id| session::validate_id(id).is_ok())
}

/// Whether a `run` uses pipes instead of a PTY: `--no-tty`, or a foreground
/// run whose stdin is not a terminal, unless `--tty`.
fn run_without_tty(no_tty: bool, tty: bool, detach: bool) -> bool {
    use std::io::IsTerminal;
    // A foreground run's piped or redirected stdin is the command's stdin,
    // so the command gets it as a pipe, as `cmd < file` would: it then
    // reads EOF reliably (a line editor on a PTY may not, see
    // `Pane::end_input`) and does not echo it.
    no_tty || (!tty && !detach && !std::io::stdin().is_terminal())
}

/// The parent a `run` records: `--parent`, else none with `--no-parent`,
/// else the inherited `$BABYSIT_SESSION_ID` (clap rejects `--parent` with
/// `--no-parent`).
fn run_parent(parent: Option<String>, no_parent: bool) -> Option<String> {
    resolve_parent(parent, no_parent, env_parent)
}

fn resolve_parent(
    parent: Option<String>,
    no_parent: bool,
    inherited: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if no_parent {
        None
    } else {
        parent.or_else(inherited)
    }
}

/// The inherited `$BABYSIT_NAMESPACE`, if set and non-empty. `run` uses it
/// when `--namespace` is absent, so sessions started inside a namespaced
/// session join the same namespace.
fn env_namespace() -> Option<String> {
    std::env::var("BABYSIT_NAMESPACE")
        .ok()
        .filter(|namespace| !namespace.is_empty())
}

#[cfg(test)]
mod tests {
    use super::{expand_shorthand, resolve_parent, utf8_args, version_before};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(version_before("0.54.0", "0.55.0"));
        assert!(version_before("0.9.9", "0.55.0"));
        assert!(!version_before("0.55.0", "0.55.0"));
        assert!(!version_before("0.100.0", "0.55.0"));
        assert!(!version_before("1.0.0-rc.1", "0.55.0"));
        assert!(version_before("0.54.1+dirty", "0.55.0"));
        assert!(!version_before("garbage", "0.55.0"));
        assert!(!version_before("0.54", "0.55.0"));
    }

    #[test]
    fn the_shorthand_is_rewritten_to_run() {
        assert_eq!(
            expand_shorthand(args(&["babysit", "--", "sh", "-c", "tty"])),
            Ok(args(&["babysit", "run", "--", "sh", "-c", "tty"]))
        );
        for detach in ["-d", "--detach"] {
            assert_eq!(
                expand_shorthand(args(&["babysit", detach, "--", "ls", "--"])),
                Ok(args(&["babysit", "run", "--detach", "--", "ls", "--"]))
            );
        }
        assert!(expand_shorthand(args(&["babysit", "--"])).is_err());
        assert!(expand_shorthand(args(&["babysit", "-d", "--"])).is_err());
        // Anything else is left to clap.
        for other in [
            &["babysit", "listt"][..],
            &["babysit", "-d", "ls"],
            &["babysit", "run", "--", "ls"],
            &["babysit"],
        ] {
            assert_eq!(expand_shorthand(args(other)), Ok(args(other)));
        }
    }

    #[test]
    fn non_utf8_arguments_are_reported() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(b"a\xffb".to_vec());
        assert_eq!(
            utf8_args([OsString::from("babysit"), bad.clone()]),
            Err(bad)
        );
        assert_eq!(
            utf8_args([OsString::from("babysit"), OsString::from("ls")]),
            Ok(args(&["babysit", "ls"]))
        );
    }

    #[test]
    fn no_parent_ignores_the_inherited_session() {
        let inherited = || Some("outer".to_string());
        assert_eq!(resolve_parent(None, false, inherited), Some("outer".into()));
        assert_eq!(
            resolve_parent(Some("given".into()), false, inherited),
            Some("given".into())
        );
        assert_eq!(resolve_parent(None, true, inherited), None);
        assert_eq!(resolve_parent(None, false, || None), None);
    }
}
