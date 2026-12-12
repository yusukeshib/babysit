//! The hand-written shell completions must know every subcommand and flag of
//! the CLI definition. Session ids are completed dynamically, which is why
//! the scripts are not generated.

use clap::CommandFactory;

const ZSH: &str = include_str!("../src/completions/babysit.zsh");
const BASH: &str = include_str!("../src/completions/babysit.bash");

/// The visible subcommands of `command` with their long and short flags
/// (excluding help/version and global flags).
fn subcommands(command: &clap::Command) -> Vec<(String, Vec<String>, Vec<clap::Command>)> {
    command
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set())
        .map(|sub| {
            let flags = sub
                .get_arguments()
                .filter(|arg| !arg.is_hide_set() && !arg.is_global_set())
                .filter(|arg| !matches!(arg.get_id().as_str(), "help" | "version"))
                .flat_map(|arg| {
                    let mut flags = Vec::new();
                    if let Some(long) = arg.get_long() {
                        flags.push(format!("--{long}"));
                    }
                    if let Some(short) = arg.get_short() {
                        flags.push(format!("-{short}"));
                    }
                    flags
                })
                .collect();
            let nested = sub
                .get_subcommands()
                .filter(|s| !s.is_hide_set())
                .cloned()
                .collect();
            (sub.get_name().to_string(), flags, nested)
        })
        .collect()
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// The body of the `case` arm for `name` in `script`: from the arm's pattern
/// line (`name)` or `name | alias)` …) to the `;;` that closes it.
fn arm(script: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = script.lines().collect();
    let start = lines.iter().position(|line| {
        let trimmed = line.trim();
        trimmed.ends_with(')')
            && !trimmed.starts_with('#')
            && trimmed[..trimmed.len() - 1]
                .split('|')
                .any(|pattern| pattern.trim() == name)
    })?;
    let body_indent = indent(lines.get(start + 1)?);
    let end = lines[start + 1..]
        .iter()
        .position(|line| line.trim() == ";;" && indent(line) < body_indent + 1)?;
    Some(lines[start + 1..start + 1 + end].join("\n"))
}

/// Whether `flag` appears in `text` as a whole word (not as part of a longer
/// flag such as `-s` inside `--session`).
fn mentions(text: &str, flag: &str) -> bool {
    text.match_indices(flag).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + flag.len()..].chars().next();
        !before.is_some_and(|c| c == '-' || c.is_alphanumeric())
            && !after.is_some_and(|c| c == '-' || c == '_' || c.is_alphanumeric())
    })
}

/// The text of `script` from `start` up to the next `end` after it.
fn between<'a>(script: &'a str, start: &str, end: &str) -> &'a str {
    let from = script
        .find(start)
        .unwrap_or_else(|| panic!("no `{start}` in script"))
        + start.len();
    let to = script[from..]
        .find(end)
        .unwrap_or_else(|| panic!("no `{end}` after `{start}`"));
    &script[from..from + to]
}

/// Check `script`; `lists` are the parts that must name every subcommand
/// (the subcommand list, and `help`'s if it has its own).
fn check(script: &str, shell: &str, lists: &[&str]) {
    let cli = babysit::cli::Cli::command();
    let mut missing = Vec::new();
    for (name, flags, nested) in subcommands(&cli) {
        for (i, list) in lists.iter().enumerate() {
            if !mentions(list, &name) {
                missing.push(format!("subcommand {name} in list {i}"));
            }
        }
        let needs_arm = !flags.is_empty() || !nested.is_empty();
        let Some(body) = arm(script, &name) else {
            if needs_arm {
                missing.push(format!("case arm for {name}"));
            }
            continue;
        };
        for flag in &flags {
            if !mentions(&body, flag) {
                missing.push(format!("{name} {flag}"));
            }
        }
        for sub in &nested {
            if !mentions(&body, sub.get_name()) {
                missing.push(format!("{name} {}", sub.get_name()));
            }
            for (flag, _) in sub
                .get_arguments()
                .filter(|a| !a.is_hide_set() && !a.is_global_set())
                .filter_map(|a| a.get_long().map(|l| (format!("--{l}"), ())))
            {
                if !mentions(&body, &flag) {
                    missing.push(format!("{name} {} {flag}", sub.get_name()));
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "{shell} completion is missing: {missing:#?}"
    );
}

#[test]
fn zsh_completion_covers_the_cli() {
    check(
        ZSH,
        "zsh",
        &[
            between(ZSH, "subcmds=(", "\n            )"),
            between(ZSH, "helpcmds=(", "\n                        )"),
        ],
    );
}

#[test]
fn bash_completion_covers_the_cli() {
    check(BASH, "bash", &[between(BASH, "local subcommands=\"", "\"")]);
}

#[test]
fn arm_finds_case_bodies() {
    let script =
        "case $x in\n\tlog | logs)\n\t\techo --tail\n\t\t;;\n\tkey)\n\t\tfoo\n\t\t;;\nesac\n";
    assert_eq!(arm(script, "logs").as_deref(), Some("\t\techo --tail"));
    assert_eq!(arm(script, "key").as_deref(), Some("\t\tfoo"));
    assert!(arm(script, "nope").is_none());
    assert!(mentions("'(-s --session)'{-s,--session}", "-s"));
    assert!(!mentions("--session", "-s"));
    assert!(!mentions("--follow-up", "--follow"));
}
