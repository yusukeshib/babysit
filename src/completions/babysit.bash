# Bash completion for babysit. Source via: eval "$(babysit config bash)"

# Echo known session ids (directories under ~/.babysit/sessions). Read
# straight from disk so completion never spawns babysit.
__babysit_sessions() {
	local dir="$HOME/.babysit/sessions" out=""
	if [[ -d "$dir" ]]; then
		local sess
		for sess in "$dir"/*/; do
			[[ -d "$sess" ]] && out+=" $(basename "$sess")"
		done
	fi
	printf '%s' "$out"
}

_babysit() {
	local cur prev words cword
	_init_completion || return

	local subcommands="run list status log screenshot cat put send key expect wait-idle wait resize flag unflag title restart kill attach detach prune upgrade hosts serve tailnet pi config help"
	local subcmd_index=1
	if [[ "${words[1]}" == "--host" ]]; then
		subcmd_index=3
	elif [[ "${words[1]}" == --host=* ]]; then
		subcmd_index=2
	fi
	local subcmd="${words[$subcmd_index]}"

	if [[ $cword -eq 1 ]]; then
		COMPREPLY=($(compgen -W "--host $subcommands" -- "$cur"))
		return
	fi
	if [[ "$prev" == "--host" ]]; then
		COMPREPLY=($(compgen -A hostname -- "$cur"))
		return
	fi

	# `-s <id>` / `--session <id>` completes session ids for any subcommand.
	if [[ "$prev" == "-s" || "$prev" == "--session" ]]; then
		COMPREPLY=($(compgen -W "$(__babysit_sessions)" -- "$cur"))
		return
	fi

	case "$subcmd" in
	run)
		case "$cur" in
		-*) COMPREPLY=($(compgen -W "--id --namespace --title --detach --no-tty --timeout --idle-timeout --size --json" -- "$cur")) ;;
		*) COMPREPLY=($(compgen -c -- "$cur")) ;;
		esac
		;;
	wait)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --timeout" -- "$cur"))
		;;
	wait-idle)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --settle --timeout" -- "$cur"))
		;;
	expect)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --timeout --since --from-now --raw --screen --json" -- "$cur"))
		;;
	key | resize | flag | unflag)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --json" -- "$cur"))
		;;
	title)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --clear --json" -- "$cur"))
		;;
	list | ls)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--json --watch --all-hosts --interval --recent --namespace --namespace-prefix" -- "$cur"))
		;;
	status | st | info)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --json" -- "$cur"))
		;;
	log | logs)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --tail --grep --raw --since --follow --json" -- "$cur"))
		;;
	screenshot | shot)
		case "$prev" in
		--format)
			COMPREPLY=($(compgen -W "plain ansi json" -- "$cur"))
			return
			;;
		esac
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --format --trim" -- "$cur"))
		;;
	cat | put)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session" -- "$cur"))
		;;
	send | type)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --no-newline --json" -- "$cur"))
		;;
	restart | r | detach)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --json" -- "$cur"))
		;;
	kill | stop)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --namespace --namespace-prefix --json" -- "$cur"))
		;;
	attach | a)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--session --no-reconnect --since --from-now" -- "$cur"))
		;;
	prune)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--namespace --namespace-prefix --older-than --dry-run --json" -- "$cur"))
		;;
	serve)
		[[ $cword -eq 2 ]] && COMPREPLY=($(compgen -W "install uninstall status --hostname" -- "$cur"))
		;;
	tailnet)
		[[ $cword -eq 2 ]] && COMPREPLY=($(compgen -W "status login" -- "$cur"))
		;;
	pi)
		if [[ $cword -eq 2 ]]; then
			COMPREPLY=($(compgen -W "install uninstall path" -- "$cur"))
		elif [[ "$cur" == -* ]]; then
			case "${words[2]}" in
			install) COMPREPLY=($(compgen -W "--files-only --json" -- "$cur")) ;;
			uninstall) COMPREPLY=($(compgen -W "--json" -- "$cur")) ;;
			esac
		fi
		;;
	config)
		[[ $cword -eq 2 ]] && COMPREPLY=($(compgen -W "zsh bash" -- "$cur"))
		;;
	help)
		# help takes a subcommand name as its argument.
		[[ $cword -eq 2 ]] && COMPREPLY=($(compgen -W "run list status log screenshot cat put send key expect wait-idle wait resize flag unflag title restart kill attach detach prune upgrade hosts serve tailnet pi config" -- "$cur"))
		;;
	esac
}

complete -F _babysit babysit
