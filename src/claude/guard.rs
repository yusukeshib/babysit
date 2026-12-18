//! The command guard (PreToolUse on Bash, and babysit_run's `command`): no
//! command may start an interactive (TUI) claude or pi, nor an agent through
//! `babysit run ... claude|pi`. Agents start only through babysit_run's
//! subagent profile. One-shot (`claude -p`, `pi -p`, `pi --mode json|rpc`),
//! informational and management invocations are allowed.

/// The simple commands of a shell command line, each as its words with
/// quotes removed. A heuristic, not a shell grammar: commands are split at
/// `;`, `&`, `|`, newlines, parentheses, braces, backticks and `$(`;
/// comments and redirection targets are dropped.
pub fn simple_commands(script: &str) -> Vec<Vec<String>> {
    let s: Vec<char> = script.chars().collect();
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut redirect = false;

    fn end_word(
        word: &mut String,
        in_word: &mut bool,
        redirect: &mut bool,
        words: &mut Vec<String>,
    ) {
        if *in_word {
            if *redirect {
                *redirect = false;
            } else {
                words.push(std::mem::take(word));
            }
        }
        word.clear();
        *in_word = false;
    }

    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if c == '\\' {
            if s.get(i + 1) == Some(&'\n') {
                i += 1;
            } else if i + 1 < s.len() {
                i += 1;
                word.push(s[i]);
                in_word = true;
            }
        } else if c == '\'' {
            let end = s[i + 1..]
                .iter()
                .position(|&x| x == '\'')
                .map(|p| p + i + 1);
            let stop = end.unwrap_or(s.len());
            word.extend(&s[i + 1..stop]);
            in_word = true;
            i = stop;
        } else if c == '"' {
            let mut j = i + 1;
            while j < s.len() && s[j] != '"' {
                if s[j] == '\\' && s.get(j + 1).is_some_and(|n| "\"\\$`".contains(*n)) {
                    j += 1;
                }
                word.push(s[j]);
                j += 1;
            }
            in_word = true;
            i = j;
        } else if c == '#' && !in_word {
            match s[i..].iter().position(|&x| x == '\n') {
                // Continue at the newline, which ends the command.
                Some(p) => {
                    i += p;
                    continue;
                }
                None => i = s.len(),
            }
        } else if c == ' ' || c == '\t' {
            end_word(&mut word, &mut in_word, &mut redirect, &mut words);
        } else if ";&|\n(){}`".contains(c) || (c == '$' && s.get(i + 1) == Some(&'(')) {
            if c == '$' {
                i += 1;
            }
            end_word(&mut word, &mut in_word, &mut redirect, &mut words);
            redirect = false;
            if !words.is_empty() {
                commands.push(std::mem::take(&mut words));
            }
        } else if c == '<' || c == '>' {
            if !word.is_empty() && word.chars().all(|d| d.is_ascii_digit()) {
                word.clear();
                in_word = false;
            }
            end_word(&mut word, &mut in_word, &mut redirect, &mut words);
            while matches!(s.get(i + 1), Some('>') | Some('<')) {
                i += 1;
            }
            if s.get(i + 1) == Some(&'&') {
                i += 1;
                while s
                    .get(i + 1)
                    .is_some_and(|n| n.is_ascii_digit() || *n == '-')
                {
                    i += 1;
                }
            } else {
                redirect = true;
            }
        } else {
            word.push(c);
            in_word = true;
        }
        i += 1;
    }
    end_word(&mut word, &mut in_word, &mut redirect, &mut words);
    if !words.is_empty() {
        commands.push(words);
    }
    commands
}

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish"];
const WRAPPERS: &[&str] = &[
    "env",
    "exec",
    "command",
    "builtin",
    "nohup",
    "setsid",
    "time",
    "nice",
    "sudo",
    "timeout",
    "stdbuf",
    "caffeinate",
];

fn basename(word: &str) -> &str {
    let trimmed = word.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A simple command's words without leading assignments and wrappers
/// (`FOO=1 env timeout 5 claude`).
pub fn command_words(words: &[String]) -> &[String] {
    let mut i = 0;
    while i < words.len() {
        if is_assignment(&words[i]) {
            i += 1;
            continue;
        }
        let base = basename(&words[i]);
        if !WRAPPERS.contains(&base) {
            break;
        }
        i += 1;
        while i < words.len()
            && (words[i].starts_with('-') || (base == "env" && words[i].contains('=')))
        {
            i += 1;
        }
        if base == "timeout" && i < words.len() {
            i += 1;
        }
    }
    &words[i..]
}

const CLAUDE_SUBCOMMANDS: &[&str] = &[
    "mcp",
    "plugin",
    "plugins",
    "config",
    "doctor",
    "update",
    "upgrade",
    "install",
    "migrate-installer",
    "setup-token",
    "auth",
    "agents",
];
const CLAUDE_INFO_FLAGS: &[&str] = &["-v", "--version", "-h", "--help"];
const CLAUDE_VALUE_OPTIONS: &[&str] = &[
    "--model",
    "--permission-mode",
    "--plugin-dir",
    "--append-system-prompt",
    "--system-prompt",
    "--allowedTools",
    "--allowed-tools",
    "--disallowedTools",
    "--disallowed-tools",
    "--tools",
    "--add-dir",
    "--mcp-config",
    "--settings",
    "--session-id",
    "--resume",
    "-r",
    "--output-format",
    "--input-format",
    "--agents",
    "--fallback-model",
    "--setting-sources",
    "--max-budget-usd",
    "--effort",
    "--name",
    "-n",
];

/// Whether `claude <args>` cannot open Claude's interactive UI.
pub fn claude_invocation_allowed(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "-p" || arg == "--print" || CLAUDE_INFO_FLAGS.contains(&arg) {
            return true;
        }
        if arg == "--" {
            return false;
        }
        if CLAUDE_VALUE_OPTIONS.contains(&arg) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return CLAUDE_SUBCOMMANDS.contains(&arg);
    }
    false
}

const PI_VALUE_OPTIONS: &[&str] = &[
    "--provider",
    "--model",
    "--api-key",
    "--thinking",
    "--models",
    "--session",
    "--session-id",
    "--fork",
    "--session-dir",
    "--agent-dir",
    "-n",
    "--name",
    "-t",
    "--tools",
    "-xt",
    "--exclude-tools",
    "-e",
    "--extension",
    "--skill",
    "--prompt-template",
    "--theme",
    "--use-theme",
    "--system-prompt",
    "--append-system-prompt",
    "--tui-mode",
];
const PI_INFO_FLAGS: &[&str] = &[
    "-h",
    "--help",
    "-v",
    "--version",
    "--list-models",
    "--export",
];
const PI_SUBCOMMANDS: &[&str] = &[
    "install",
    "remove",
    "uninstall",
    "update",
    "list",
    "config",
    "auth",
    "mcp",
];

/// Whether `pi <args>` cannot open pi's interactive UI.
pub fn pi_invocation_allowed(args: &[String]) -> bool {
    let mut first = true;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if arg == "-p" || arg == "--print" || PI_INFO_FLAGS.contains(&arg) {
            return true;
        }
        if arg == "--mode" {
            if matches!(
                args.get(i + 1).map(String::as_str),
                Some("rpc") | Some("json")
            ) {
                return true;
            }
            i += 2;
            continue;
        }
        if arg == "--mode=rpc" || arg == "--mode=json" {
            return true;
        }
        if arg.starts_with('-') {
            i += if PI_VALUE_OPTIONS.contains(&arg) {
                2
            } else {
                1
            };
            continue;
        }
        if first && PI_SUBCOMMANDS.contains(&arg) {
            return true;
        }
        first = false;
        i += 1;
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UseKind {
    Tui,
    BabysitRun,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Use {
    kind: UseKind,
    agent: &'static str,
}

fn agent_name(word: &str) -> Option<&'static str> {
    match basename(word) {
        "claude" => Some("claude"),
        "pi" => Some("pi"),
        _ => None,
    }
}

fn words_use(words: &[String], depth: usize) -> Option<Use> {
    if words.is_empty() || depth > 4 {
        return None;
    }
    let base = basename(&words[0]);
    if base == "claude" {
        return (!claude_invocation_allowed(&words[1..])).then_some(Use {
            kind: UseKind::Tui,
            agent: "claude",
        });
    }
    if base == "pi" {
        return (!pi_invocation_allowed(&words[1..])).then_some(Use {
            kind: UseKind::Tui,
            agent: "pi",
        });
    }
    if SHELLS.contains(&base) {
        let flag = words.iter().enumerate().skip(1).find(|(_, word)| {
            let Some(rest) = word.strip_prefix('-') else {
                return false;
            };
            !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphabetic()) && rest.contains('c')
        });
        return flag
            .and_then(|(index, _)| words.get(index + 1))
            .and_then(|script| script_use(script, depth + 1));
    }
    if base == "babysit" {
        let mut i = 1;
        while i < words.len() && words[i].starts_with('-') {
            i += if words[i] == "--host" || words[i] == "--dir" {
                2
            } else {
                1
            };
        }
        if words.get(i).map(String::as_str) != Some("run") {
            return None;
        }
        let rest = &words[i + 1..];
        if let Some(agent) = rest.iter().find_map(|w| agent_name(w)) {
            return Some(Use {
                kind: UseKind::BabysitRun,
                agent,
            });
        }
        let start = match rest.iter().position(|w| w == "--") {
            Some(separator) => Some(separator + 1),
            None => rest.iter().position(|w| !w.starts_with('-')),
        };
        let inner = start.and_then(|start| {
            words_use(
                command_words(rest.get(start..).unwrap_or_default()),
                depth + 1,
            )
        });
        return inner.map(|inner| Use {
            kind: UseKind::BabysitRun,
            agent: inner.agent,
        });
    }
    None
}

fn script_use(script: &str, depth: usize) -> Option<Use> {
    let mut found = None;
    for raw in simple_commands(script) {
        let found_here = words_use(command_words(&raw), depth);
        if found_here.is_some_and(|u| u.kind == UseKind::BabysitRun) {
            return found_here;
        }
        if found.is_none() {
            found = found_here;
        }
    }
    found
}

/// Why `command` is refused, or None when it may run.
pub fn tui_agent_violation(command: &str) -> Option<String> {
    let found = script_use(command, 0)?;
    Some(match (found.kind, found.agent) {
        (UseKind::BabysitRun, agent) => format!(
            "Do not start {agent} with `babysit run` inside a command: start agents with babysit_run {{ description, profile: \"subagent\", task }} so they are tracked, bounded and notified."
        ),
        (UseKind::Tui, "claude") => "This command would start an interactive (TUI) claude, which no tool may do. Use `claude -p` for a one-shot answer, or start an agent with babysit_run { description, profile: \"subagent\", task }.".to_string(),
        (UseKind::Tui, _) => "This command would start an interactive (TUI) pi, which no tool may do. Run pi one-shot with `--print`/`-p` or `--mode json`, or start a Claude agent with babysit_run { description, profile: \"subagent\", task }.".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_agents_are_refused() {
        for command in [
            "claude",
            "claude --model haiku",
            "cd x && claude",
            "bash -c 'pi'",
            "FOO=1 env claude",
            "pi --model x",
            "timeout 5 claude",
            "echo $(claude)",
        ] {
            assert!(tui_agent_violation(command).is_some(), "{command}");
        }
        for command in [
            "claude -p hi",
            "claude --version",
            "claude plugin list",
            "pi -p hi",
            "pi --mode json x",
            "pi install npm:x",
            "echo claude",
            "ls",
            "echo hi # claude",
            "claude --model haiku -p x 2>&1 > out",
        ] {
            assert!(tui_agent_violation(command).is_none(), "{command}");
        }
        assert!(
            tui_agent_violation("babysit run -d -- claude -p --input-format stream-json")
                .unwrap()
                .contains("babysit run")
        );
        assert!(
            tui_agent_violation("babysit --host ts://h run -- pi --mode rpc")
                .unwrap()
                .contains("babysit run")
        );
        assert!(
            tui_agent_violation("babysit run -- sh -c 'claude'")
                .unwrap()
                .contains("babysit run")
        );
    }

    #[test]
    fn simple_command_splitting() {
        let words = |list: &[&[&str]]| -> Vec<Vec<String>> {
            list.iter()
                .map(|c| c.iter().map(|w| w.to_string()).collect())
                .collect()
        };
        assert_eq!(
            simple_commands("a 'b c' | d \"e\" > out; f"),
            words(&[&["a", "b c"], &["d", "e"], &["f"]])
        );
        assert_eq!(
            simple_commands("x 2>&1 y\\ z # c\nw"),
            words(&[&["x", "y z"], &["w"]])
        );
        assert_eq!(
            simple_commands("echo \"a\\\"b\""),
            words(&[&["echo", "a\"b"]])
        );
    }
}
