#compdef babysit

# Return the host selected on the current command line: a `--host` after the
# subcommand (in `words`, a zsh completion-special array dynamically visible
# from helper functions), else one before it (captured by `_babysit` in
# `__bs_top_host`, because `*::` narrows `words` to the subcommand's
# arguments), else local.
__babysit_host() {
    local i
    for (( i = 1; i <= ${#words}; i++ )); do
        case "${words[$i]}" in
            --host)
                if (( i < ${#words} )); then
                    print -r -- "${words[$(( i + 1 ))]}"
                    return
                fi
                ;;
            --host=*)
                print -r -- "${words[$i]#--host=}"
                return
                ;;
        esac
    done
    print -r -- "${__bs_top_host:-local}"
}

# Complete known session ids. Local completion reads ~/.babysit directly so it
# stays fast; a selected remote host is queried through babysit's SSH routing.
#
# Each candidate carries a description mirroring `babysit ls`. This shows up as
# a second column in plain zsh completion and in the fzf-tab list/preview.
__babysit_sessions() {
    local -a sessions
    local __bs_host="$(__babysit_host)"
    local __bs_dir="$HOME/.babysit/sessions"
    if [[ "$__bs_host" != local ]]; then
        local line id desc
        while IFS= read -r line; do
            [[ -z "$line" || "$line" == ID[[:space:]]* || "$line" == \(no\ sessions\) ]] && continue
            # Last-output preview lines are indented and are not sessions.
            [[ "$line" == [[:space:]]* ]] && continue
            id="${line%%[[:space:]]*}"
            desc="${line#$id}"
            sessions+=("${id}:${desc}")
        done < <(command babysit --host "$__bs_host" list 2>/dev/null)
    elif [[ -d "$__bs_dir" ]]; then
        local sess id state code cmd flag desc
        for sess in "$__bs_dir"/*(N/); do
            id="${sess:t}"
            # State (and exit code) from status.json. exited+code -> exit:N,
            # mirroring the label `babysit ls` prints.
            state=""
            if [[ -r "$sess/status.json" ]]; then
                state=$(sed -n 's/.*"state"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$sess/status.json")
                if [[ "$state" == exited ]]; then
                    code=$(sed -n 's/.*"exit_code"[[:space:]]*:[[:space:]]*\(-\{0,1\}[0-9][0-9]*\).*/\1/p' "$sess/status.json")
                    [[ -n "$code" ]] && state="exit:$code"
                fi
            fi
            # Command from meta.json: join the quoted entries of the "cmd" array.
            cmd=""
            if [[ -r "$sess/meta.json" ]]; then
                cmd=$(sed -n '/"cmd"[[:space:]]*:[[:space:]]*\[/,/]/p' "$sess/meta.json" \
                    | sed -n 's/^[[:space:]]*"\(.*\)",\{0,1\}[[:space:]]*$/\1/p' \
                    | tr '\n' ' ')
                cmd="${cmd%% }"
            fi
            # A title (run --title, babysit title) replaces the command, as in ls.
            [[ -s "$sess/title" ]] && cmd="$(<"$sess/title")"
            # A flagged session (babysit flag) is prefixed with ⚑.
            flag=""
            [[ -e "$sess/note" ]] && flag="⚑ "
            desc="${state:+$state  }$flag$cmd"
            sessions+=("${id}:${desc}")
        done
    fi
    _describe -V 'session' sessions
}

_babysit() {
    # state/line/opt_args are populated and read by zsh's _arguments machinery;
    # the linter can't model that, so silence its unused-variable warnings.
    # shellcheck disable=SC2034
    local curcontext="$curcontext" state line
    # shellcheck disable=SC2034
    typeset -A opt_args

    # -A: options after the subcommand belong to it (a --host there stays in
    # `words` for __babysit_host instead of being taken here).
    _arguments -C -A '-*' \
        '--host=[Run on another host (SSH destination or ts://NAME)]:host:_hosts' \
        '1: :->subcmd' \
        '*:: :->args'

    # A --host given before the subcommand; read by __babysit_host. The inner
    # _arguments calls below replace opt_args, so keep it now.
    # shellcheck disable=SC2034
    local __bs_top_host="${(Q)opt_args[--host]}"
    # --host is global: it may also follow the subcommand.
    local __bs_host_spec='--host=[Run on another host (SSH destination or ts://NAME)]:host:_hosts'

    case $state in
        subcmd)
            # subcmds is consumed by `_describe` below.
            local -a subcmds
            # shellcheck disable=SC2034
            subcmds=(
                'run:Wrap a shell command in a PTY'
                'list:List all babysit sessions'
                'hosts:List babysit hosts on the tailnet'
                'host-label:Set, clear or show this host label'
                'host-description:Set, clear or show this host description'
                'events:Stream session changes as JSON lines'
                'status:Show status of a session'
                'log:Show recent output from the wrapped command'
                'screenshot:Capture the current visible screen'
                'cat:Print a file on the host'
                'digest:Print the SHA-256 and size of a file on the host'
                'put:Write stdin to a new file for a session'
                'wait:Block until the command exits and return its code'
                'restart:Restart the wrapped command'
                'kill:Terminate the wrapped command'
                'send:Send text to the wrapped command stdin'
                'key:Send named keys (Enter, Up, Esc, C-c, F1, …)'
                'expect:Block until a regex appears in the output'
                'wait-idle:Block until output has been quiet for a while'
                'resize:Resize the wrapped command terminal (COLSxROWS)'
                'flag:Flag a session for human attention'
                'unflag:Clear a session attention flag'
                'parent:Change a session parent'
                'title:Set or clear a session title'
                'activity:Report a session busy or idle, or clear it'
                'attach:Attach your terminal to a session (detach: Ctrl-\ Ctrl-\)'
                'detach:Detach any terminal attached to a session'
                'prune:Delete finished or dead sessions'
                'upgrade:Self-update to the latest version'
                'serve:Tailnet gateway for --host ts://NAME (install/uninstall/status)'
                'tailnet:Tailnet node status/login of the local serve'
                'plugin:Install the pi extension or the Claude Code plugin (install/uninstall/path/list)'
                'config:Output shell integration (eval "$(babysit config zsh)")'
                'help:Show help for a subcommand'
            )
            _describe 'subcommand' subcmds
            ;;
        args)
            case ${words[1]} in
                run)
                    _arguments \
                        "$__bs_host_spec" \
                        '--id=[Session id to assign]:id:' \
                        '--namespace=[Group the session under this namespace]:namespace:' \
                        '--title=[Human-readable session title]:title:' \
                        '--no-parent[Record no parent session (start a top-level session)]' \
                        '(-d --detach)'{-d,--detach}'[Run detached in the background]' \
                        '--no-tty[Use pipes instead of a PTY (clean line output)]' \
                        '--tty[Keep a PTY even when stdin is piped]' \
                        '--timeout=[Auto-terminate after e.g. 30s, 10m, 2h]:duration:' \
                        '--idle-timeout=[Auto-terminate after this long with no output]:duration:' \
                        '--size=[Initial terminal size COLSxROWS]:size:' \
                        '--view-cmd=[Pipe the attach view through this shell command]:command:' \
                        '--json[Print the session id as JSON]' \
                        '--cwd=[Working directory on the execution host]:directory:_directories' \
                        '*--env=[Environment variable for the command]:NAME=VALUE:' \
                        '(-)1:command:_command_names -e' \
                        '*::arguments:_normal'
                    ;;
                list|ls)
                    _arguments \
                        "$__bs_host_spec" \
                        '--json[Output as JSON]' \
                        '--cmd-max=[Shorten each cmd element longer than this many bytes]:bytes:' \
                        '(-w --watch)'{-w,--watch}'[Refresh the list in place]' \
                        '--interval=[Refresh interval for --watch]:duration:' \
                        '--all-hosts[Also list every tailnet host]' \
                        '--recent=[Only unfinished sessions or ones changed this recently]:duration:' \
                        '--namespace=[Only sessions in this namespace]:namespace:' \
                        '--namespace-prefix=[Only namespaces with this prefix]:prefix:'
                    ;;
                hosts)
                    _arguments \
                        '--json[Output as JSON]' \
                        '--usage[Also report specs and current usage]' \
                        '--include-self[Also list this machine]'
                    ;;
                host-label)
                    _arguments \
                        "$__bs_host_spec" \
                        '(1)--clear[Remove the label]' \
                        '--json[Emit a JSON result]' \
                        '(--clear)1:label:'
                    ;;
                host-description)
                    _arguments \
                        "$__bs_host_spec" \
                        '(1)--clear[Remove the description]' \
                        '--json[Emit a JSON result]' \
                        '(--clear)1:description:'
                    ;;
                events)
                    _arguments \
                        "$__bs_host_spec" \
                        '--namespace=[Only sessions in this namespace]:namespace:' \
                        '--namespace-prefix=[Only namespaces with this prefix]:prefix:' \
                        '--recent=[Only unfinished sessions or ones changed this recently]:duration:' \
                        '--cmd-max=[Shorten each cmd element longer than this many bytes]:bytes:' \
                        '--interval=[Registry scan interval]:duration:'
                    ;;
                status|st|info)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--json[Output as JSON]'
                    ;;
                log|logs)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--tail=[Show only the last N lines]:lines:' \
                        '--grep=[Only show lines matching this regex]:regex:' \
                        '--raw[Include raw ANSI escapes]' \
                        '--since=[Only output bytes after this raw-log offset]:bytes:' \
                        '--until=[With --since, stop after the line that holds byte BYTES-1]:bytes:' \
                        '*--skip-json=[Replace matching JSONL lines by a skip marker (with --raw)]:K=V[,K=V...]:' \
                        '--skip-partial[With --since inside a line, replace its rest by one skip marker (with --raw)]' \
                        '--last-kept=[Only the end of the --since/--until range whose kept lines hold BYTES]:bytes:' \
                        '(-f --follow)'{-f,--follow}'[Stream new output live until exit]' \
                        '--json[Emit JSON {text, offset, done}]' \
                        '--timestamps[With --since --raw --json, add capture times]'
                    ;;
                screenshot|shot)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--format=[Output format]:format:(plain ansi json)' \
                        '--trim[Drop trailing blank lines and whitespace]'
                    ;;
                cat)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Resolve a relative path in this session directory]:session:__babysit_sessions' \
                        '(--size)--offset=[Start at this byte]:bytes:' \
                        '(--size)--length=[Print at most this many bytes]:bytes:' \
                        '(--offset --length)--size[Print the file size instead]' \
                        ':file:_files'
                    ;;
                digest)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Resolve a relative path in this session directory]:session:__babysit_sessions' \
                        '--json[Output as JSON]' \
                        ':file:_files'
                    ;;
                put)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[The session the file is for]:session:__babysit_sessions' \
                        ':name: '
                    ;;
                wait)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--timeout=[Give up after e.g. 30s, 10m]:duration:'
                    ;;
                send|type)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '(-n --no-newline)'{-n,--no-newline}'[Do not append a trailing newline]' \
                        '--json[Emit JSON {sent, offset}]' \
                        '--key=[Idempotency key: a repeat writes nothing]:key: ' \
                        '--eof[End the input (close a --no-tty session stdin) instead of sending text]' \
                        ':text: '
                    ;;
                key)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--json[Emit JSON {sent, offset}]' \
                        '*:key:(Enter Tab Esc Space Backspace Up Down Left Right Home End Insert Delete PageUp PageDown F1 F2 F3 F4 F5 F6 F7 F8 F9 F10 F11 F12 C-c C-d C-z C-l)'
                    ;;
                kill|stop)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--namespace=[Kill every live session in this namespace]:namespace:' \
                        '--namespace-prefix=[Kill every live session under this prefix]:prefix:' \
                        '--json[Emit a JSON result]'
                    ;;
                parent)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--json[Emit a JSON result]' \
                        '(1)--clear[Remove the parent (make the session top-level)]' \
                        '(--clear)1:parent session (on any babysit host):__babysit_sessions'
                    ;;
                title)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '(1)--clear[Remove the title]' \
                        '--json[Emit a JSON result]' \
                        '(--clear)1:title:'
                    ;;
                activity)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '(1)--clear[Remove the activity]' \
                        '--json[Emit a JSON result]' \
                        '(--clear)1:activity:(busy idle)'
                    ;;
                restart|r|detach|resize|flag|unflag)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--json[Emit a JSON result]'
                    ;;
                attach|a)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--no-reconnect[With --host, return instead of reconnecting after connection loss]' \
                        '(--from-now)--since=[Start at this raw-log byte offset]:bytes:' \
                        '(--since)--from-now[Only output produced after attaching]'
                    ;;
                expect)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--timeout=[Give up after e.g. 30s, 2m; exits 124]:duration:' \
                        '(--from-now --screen)--since=[Start scanning from this raw-log byte offset]:bytes:' \
                        '(--since --screen)--from-now[Only match output produced from now on]' \
                        '(--screen)--raw[Match against raw output incl. ANSI escapes]' \
                        '(--since --from-now --raw)--screen[Match against the rendered TUI screen]' \
                        '--json[Emit JSON {matched, offset}]' \
                        ':regex: '
                    ;;
                wait-idle)
                    _arguments \
                        "$__bs_host_spec" \
                        '(-s --session)'{-s,--session}'[Session id]:session:__babysit_sessions' \
                        '--settle=[Required quiet period, e.g. 500ms, 2s]:duration:' \
                        '--timeout=[Give up after e.g. 30s; exits 124]:duration:'
                    ;;
                prune)
                    _arguments \
                        "$__bs_host_spec" \
                        '--namespace=[Only sessions in this namespace]:namespace:' \
                        '--namespace-prefix=[Only namespaces with this prefix]:prefix:' \
                        '--older-than=[Only sessions unchanged for this long]:duration:' \
                        '--dry-run[Print what would be deleted, but do not delete]' \
                        '--json[Emit the deleted/would-delete sessions as JSON]'
                    ;;
                serve)
                    _arguments \
                        '--hostname=[Tailnet node name suffix]:name:' \
                        '1:action:((install\:"Install the user service" uninstall\:"Remove the user service" status\:"Show service and node state"))'
                    ;;
                tailnet)
                    _arguments \
                        '1:action:((status\:"Show node state" login\:"Log the node in"))' \
                        '--json[Output as JSON (status)]'
                    ;;
                plugin)
                    if (( CURRENT == 2 )); then
                        local -a actions
                        # shellcheck disable=SC2034  # used by _describe below
                        actions=('install:Install and register a plugin' 'uninstall:Unregister and delete a plugin' 'path:Print a plugin directory' 'list:List the plugins')
                        _describe 'action' actions
                    else
                        case ${words[2]} in
                            install)
                                _arguments \
                                    '1:integration:(pi claude)' \
                                    '--files-only[Only rewrite the files]' \
                                    '--json[Emit a JSON result]'
                                ;;
                            uninstall)
                                _arguments '1:integration:(pi claude)' '--json[Emit a JSON result]'
                                ;;
                            path)
                                _arguments '1:integration:(pi claude)'
                                ;;
                            list)
                                _arguments '--json[Emit JSON]'
                                ;;
                        esac
                    fi
                    ;;
                config)
                    if (( CURRENT == 2 )); then
                        local -a shells
                        # shellcheck disable=SC2034  # used by _describe below
                        shells=('zsh:Zsh integration' 'bash:Bash integration')
                        _describe 'shell' shells
                    fi
                    ;;
                help)
                    if (( CURRENT == 2 )); then
                        # help takes a subcommand name as its argument.
                        local -a helpcmds
                        # shellcheck disable=SC2034  # used by _describe below
                        helpcmds=(
                            run list hosts host-label host-description events status log
                            screenshot cat digest put
                            wait restart kill send key expect wait-idle resize
                            flag unflag parent title activity attach detach prune upgrade serve
                            tailnet plugin config
                        )
                        _describe 'subcommand' helpcmds
                    fi
                    ;;
            esac
            ;;
    esac
}

compdef _babysit babysit
