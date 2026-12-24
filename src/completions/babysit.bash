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

	local subcommands="run list hosts host-label host-description events status log screenshot cat digest put wait restart kill send key expect wait-idle resize flag unflag parent title activity attach detach prune upgrade serve tailnet plugin config help"
	local keys="Enter Tab Esc Space Backspace Up Down Left Right Home End Insert Delete PageUp PageDown F1 F2 F3 F4 F5 F6 F7 F8 F9 F10 F11 F12 C-c C-d C-z C-l"

	# The subcommand follows an optional `--host H` (or `--host=H`, which
	# bash may split into `--host`, `=`, `H`).
	local subcmd_index=1
	if [[ "${words[1]}" == "--host" ]]; then
		if [[ "${words[2]}" == "=" ]]; then
			subcmd_index=4
		else
			subcmd_index=3
		fi
	elif [[ "${words[1]}" == --host=* ]]; then
		subcmd_index=2
	fi
	local subcmd="${words[$subcmd_index]}"

	if [[ "$prev" == "--host" || ("$prev" == "=" && "${words[cword - 2]}" == "--host") ]]; then
		COMPREPLY=($(compgen -A hostname -- "$cur"))
		return
	fi
	if [[ $cword -le $subcmd_index ]]; then
		if [[ $cword -eq 1 ]]; then
			COMPREPLY=($(compgen -W "--host $subcommands" -- "$cur"))
		else
			COMPREPLY=($(compgen -W "$subcommands" -- "$cur"))
		fi
		return
	fi

	# `-s <id>` / `--session <id>` completes session ids for any subcommand.
	if [[ "$prev" == "-s" || "$prev" == "--session" ]]; then
		COMPREPLY=($(compgen -W "$(__babysit_sessions)" -- "$cur"))
		return
	fi
	# Values of other flags: offer what fits, never subcommand arguments.
	case "$prev" in
	--cwd)
		COMPREPLY=($(compgen -d -- "$cur"))
		return
		;;
	--format)
		COMPREPLY=($(compgen -W "plain ansi json" -- "$cur"))
		return
		;;
	--id | --namespace | --namespace-prefix | --title | --timeout | --idle-timeout | --size | --view-cmd | --env | --interval | --recent | --cmd-max | --tail | --grep | --since | --until | --skip-json | --last-kept | --settle | --older-than | --hostname)
		return
		;;
	esac

	# The action of a subcommand that has actions (serve, tailnet, plugin, config).
	local action="${words[subcmd_index + 1]}"
	local first_arg=$((cword == subcmd_index + 1))

	case "$subcmd" in
	run)
		case "$cur" in
		-*) COMPREPLY=($(compgen -W "--id --namespace --title --no-parent -d --detach --no-tty --tty --timeout --idle-timeout --size --view-cmd --json --cwd --env" -- "$cur")) ;;
		*) COMPREPLY=($(compgen -c -- "$cur")) ;;
		esac
		;;
	list | ls)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--json --cmd-max -w --watch --interval --all-hosts --recent --namespace --namespace-prefix" -- "$cur"))
		;;
	hosts)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--json --usage --include-self" -- "$cur"))
		;;
	host-label|host-description)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--clear --json" -- "$cur"))
		;;
	events)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--namespace --namespace-prefix --recent --cmd-max --interval" -- "$cur"))
		;;
	status | st | info)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session --json" -- "$cur"))
		;;
	log | logs)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session --tail --grep --raw --since --until --skip-json --skip-partial --last-kept -f --follow --json --timestamps" -- "$cur"))
		;;
	screenshot | shot)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session --format --trim" -- "$cur"))
		;;
	cat)
		if [[ "$cur" == -* ]]; then
			COMPREPLY=($(compgen -W "-s --session --offset --length --size" -- "$cur"))
		else
			COMPREPLY=($(compgen -f -- "$cur"))
		fi
		;;
	digest)
		if [[ "$cur" == -* ]]; then
			COMPREPLY=($(compgen -W "-s --session --json" -- "$cur"))
		else
			COMPREPLY=($(compgen -f -- "$cur"))
		fi
		;;
	put)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session" -- "$cur"))
		;;
	wait)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session --timeout" -- "$cur"))
		;;
	send | type)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session -n --no-newline --json --key --eof" -- "$cur"))
		;;
	key)
		if [[ "$cur" == -* ]]; then
			COMPREPLY=($(compgen -W "-s --session --json" -- "$cur"))
		else
			COMPREPLY=($(compgen -W "$keys" -- "$cur"))
		fi
		;;
	expect)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session --timeout --since --from-now --raw --screen --json" -- "$cur"))
		;;
	wait-idle)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session --settle --timeout" -- "$cur"))
		;;
	restart | r | resize | flag | unflag | detach)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session --json" -- "$cur"))
		;;
	parent)
		case "$cur" in
		-*) COMPREPLY=($(compgen -W "-s --session --clear --json" -- "$cur")) ;;
		*) COMPREPLY=($(compgen -W "$(__babysit_sessions)" -- "$cur")) ;;
		esac
		;;
	title)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session --clear --json" -- "$cur"))
		;;
	activity)
		if [[ "$cur" == -* ]]; then
			COMPREPLY=($(compgen -W "-s --session --clear --json" -- "$cur"))
		else
			COMPREPLY=($(compgen -W "busy idle" -- "$cur"))
		fi
		;;
	kill | stop)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session --namespace --namespace-prefix --json" -- "$cur"))
		;;
	attach | a)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "-s --session --no-reconnect --since --from-now" -- "$cur"))
		;;
	prune)
		[[ "$cur" == -* ]] && COMPREPLY=($(compgen -W "--namespace --namespace-prefix --older-than --dry-run --json" -- "$cur"))
		;;
	serve)
		if [[ "$cur" == -* ]]; then
			COMPREPLY=($(compgen -W "--hostname" -- "$cur"))
		else
			COMPREPLY=($(compgen -W "install uninstall status" -- "$cur"))
		fi
		;;
	tailnet)
		if ((first_arg)); then
			COMPREPLY=($(compgen -W "status login" -- "$cur"))
		elif [[ "$action" == status && "$cur" == -* ]]; then
			COMPREPLY=($(compgen -W "--json" -- "$cur"))
		fi
		;;
	plugin)
		if ((first_arg)); then
			COMPREPLY=($(compgen -W "install uninstall path list" -- "$cur"))
		elif [[ "$cur" == -* ]]; then
			case "$action" in
			install) COMPREPLY=($(compgen -W "--files-only --json" -- "$cur")) ;;
			uninstall | list) COMPREPLY=($(compgen -W "--json" -- "$cur")) ;;
			esac
		elif [[ "$action" == install || "$action" == uninstall || "$action" == path ]]; then
			COMPREPLY=($(compgen -W "pi claude" -- "$cur"))
		fi
		;;
	config)
		((first_arg)) && COMPREPLY=($(compgen -W "zsh bash" -- "$cur"))
		;;
	help)
		# help takes a subcommand name as its argument.
		((first_arg)) && COMPREPLY=($(compgen -W "$subcommands" -- "$cur"))
		;;
	esac
}

complete -F _babysit babysit
