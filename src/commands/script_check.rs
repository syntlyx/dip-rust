//! Finding project scripts that break the arguments they pass on.
//!
//! `dip exec app "pnpm $*"` works until an argument has a space, a quote or a
//! `*` in it: `$*` joins them all into one string, and the container's shell
//! takes that string apart again its own way. `dip exec app pnpm "$@"` passes
//! each argument as it was typed. The first form runs fine in every simple
//! case, so nothing but a check like this one brings it up.

use std::path::{Path, PathBuf};

/// A `dip exec` that does not pass its arguments on one by one.
#[derive(Debug, PartialEq)]
pub struct Finding {
    /// Where the command starts, counted from 1.
    pub line: usize,
    /// The expansion as it is written: `$*`, `${@}`, ...
    pub expansion: String,
}

/// Every shell script under `dir`, by path, with what was found in it.
pub fn check_dir(dir: &Path) -> Vec<(PathBuf, Vec<Finding>)> {
    let mut checked = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => dirs.push(path),
                Ok(kind) if kind.is_file() => {
                    if let Ok(script) = std::fs::read_to_string(&path)
                        && is_shell(&script)
                    {
                        checked.push((path, joined_arguments(&script)));
                    }
                }
                _ => {}
            }
        }
    }
    checked.sort_by(|a, b| a.0.cmp(&b.0));
    checked
}

/// Whether the first line names a shell: `#!/bin/sh`, `#!/usr/bin/env bash`.
fn is_shell(script: &str) -> bool {
    script
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("#!"))
        .is_some_and(|line| line.split_whitespace().any(|word| word.ends_with("sh")))
}

/// The `dip exec` commands in a shell script whose arguments get joined.
pub fn joined_arguments(script: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    let mut lines = script.lines().enumerate();
    while let Some((index, line)) = lines.next() {
        // A command goes on over lines that end in a backslash.
        let mut command = line.to_string();
        while command.ends_with('\\') {
            command.pop();
            match lines.next() {
                Some((_, next)) => command.push_str(next),
                None => break,
            }
        }
        if let Some(expansion) = joined_in(&command) {
            findings.push(Finding {
                line: index + 1,
                expansion: expansion.to_string(),
            });
        }
    }
    findings
}

#[derive(Clone, Copy, PartialEq)]
enum Quote {
    None,
    Single,
    /// With the position just after the opening quote.
    Double(usize),
}

/// The first `$*` or `$@` that a `dip exec` in `line` joins or splits.
///
/// Reads quotes, comments, command separators and `$(...)`, which is as much
/// shell as it takes to tell `"$@"` from `"pnpm $@"`, and an argument of
/// `dip exec` from one of the `echo` after it.
fn joined_in(line: &str) -> Option<&str> {
    let mut quote = Quote::None;
    let mut in_exec = false;
    let mut word_start = true;
    // What to go back to when a `$(...)` closes.
    let mut outer = Vec::new();

    let mut at = 0;
    while let Some(c) = line[at..].chars().next() {
        let rest = &line[at..];
        let next = at + c.len_utf8();

        if quote == Quote::Single {
            if c == '\'' {
                quote = Quote::None;
            }
            at = next;
            continue;
        }
        if c == '\\' {
            at = next + line[next..].chars().next().map_or(0, char::len_utf8);
            word_start = false;
            continue;
        }
        if rest.starts_with("$(") {
            outer.push((quote, in_exec));
            (quote, in_exec, word_start) = (Quote::None, false, true);
            at += 2;
            continue;
        }
        if in_exec && let Some(expansion) = all_arguments(rest) {
            let end = at + expansion.len();
            let alone = matches!(quote, Quote::Double(start) if start == at)
                && line[end..].starts_with('"');
            // `"$@"` is the one form that keeps the arguments apart.
            if !(alone && expansion.contains('@')) {
                return Some(expansion);
            }
            at = end;
            continue;
        }

        if let Quote::Double(_) = quote {
            if c == '"' {
                quote = Quote::None;
            }
            at = next;
            continue;
        }

        let started_word = word_start;
        word_start = c.is_whitespace();
        match c {
            '#' if started_word => return None,
            '\'' => quote = Quote::Single,
            '"' => quote = Quote::Double(next),
            // `2>&1` is a redirect, not the end of the command.
            '&' if line[..at].ends_with('>') => {}
            ')' if !outer.is_empty() => {
                (quote, in_exec) = outer.pop().unwrap_or((Quote::None, false));
            }
            ';' | '&' | '|' | '(' | ')' | '`' => {
                in_exec = false;
                word_start = true;
            }
            'd' if started_word && is_dip_exec(rest) => in_exec = true,
            _ => {}
        }
        at = next;
    }
    None
}

fn is_dip_exec(rest: &str) -> bool {
    let mut words = rest.split_whitespace();
    words.next() == Some("dip") && words.next() == Some("exec")
}

/// `$*`, `$@`, `${*}`, `${@:2}` and the like at the start of `rest`.
fn all_arguments(rest: &str) -> Option<&str> {
    if rest.starts_with("$*") || rest.starts_with("$@") {
        return Some(&rest[..2]);
    }
    if rest.starts_with("${*") || rest.starts_with("${@") {
        return rest.find('}').map(|end| &rest[..=end]);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_or_split_arguments_are_found() {
        for (line, expansion) in [
            (r#"dip exec app "pnpm $*""#, "$*"),
            (r#"dip exec app "pnpm $@""#, "$@"),
            (r#"dip exec app "$*""#, "$*"),
            (r#"dip exec app pnpm $@"#, "$@"),
            (r#"dip exec app pnpm $*"#, "$*"),
            (r#"dip exec app "pnpm ${@:2}""#, "${@:2}"),
            (r#"dip exec app bash -c "phpstan -n $*""#, "$*"),
            (r#"  dip exec app -w "${DIR}" "sass $*""#, "$*"),
            (r#"cd / && dip exec app "ls $*""#, "$*"),
            (r#"out="$(dip exec app "ls $*")""#, "$*"),
            (r#"dip exec app 2>&1 "ls $*""#, "$*"),
        ] {
            assert_eq!(joined_in(line), Some(expansion), "{line}");
        }
    }

    #[test]
    fn arguments_passed_one_by_one_are_fine() {
        for line in [
            r#"dip exec app pnpm "$@""#,
            r#"dip exec app pnpm "${@}""#,
            r#"dip exec app python manage.py migrate "${@:2}""#,
            r#"dip exec app sh -c 'cd /srv && "$@"' sh "$@""#,
            r#"dip exec app sh -c 'echo $*'"#,
            r#"dip exec app sh -c "echo \$*""#,
            r#"dip exec app "go test -v $PACKAGES""#,
            r#"msg "[pnpm] $*""#,
            r#"dip exec app pnpm "$@" || msg "failed: $*""#,
            r#"dip exec app pnpm "$@"; echo $*"#,
            r#"# dip exec app "pnpm $*""#,
            r#"dip exec app ls # not "$*""#,
            r#"msg "use dip exec app $*""#,
        ] {
            assert_eq!(joined_in(line), None, "{line}");
        }
    }

    #[test]
    fn a_command_over_several_lines_is_named_by_its_first() {
        let script = "#!/bin/sh\n\ndip exec app \"ts-node -r paths \\\n  cli.ts $*\"\necho done\n";
        assert_eq!(
            joined_arguments(script),
            [Finding {
                line: 3,
                expansion: "$*".to_string()
            }]
        );
    }

    #[test]
    fn only_shell_scripts_are_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("utils")).unwrap();
        let body = "dip exec app \"pnpm $*\"\n";
        for (name, shebang) in [
            ("pnpm", "#!/usr/bin/env bash"),
            ("utils/helper", "#!/bin/sh"),
            ("tool", "#!/usr/bin/env python3"),
            ("notes", "no shebang"),
        ] {
            std::fs::write(dir.path().join(name), format!("{shebang}\n{body}")).unwrap();
        }

        let checked = check_dir(dir.path());

        let names: Vec<_> = checked
            .iter()
            .map(|(path, _)| path.strip_prefix(dir.path()).unwrap().to_str().unwrap())
            .collect();
        assert_eq!(names, ["pnpm", "utils/helper"]);
        assert!(checked.iter().all(|(_, found)| found.len() == 1));
    }

    #[test]
    fn the_templates_pass_their_arguments_on() {
        let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/templates");
        let mut scripts = 0;
        for template in std::fs::read_dir(templates).unwrap() {
            for (path, findings) in check_dir(&template.unwrap().path().join("commands")) {
                scripts += 1;
                assert_eq!(findings, [], "{}", path.display());
            }
        }
        assert!(scripts > 30, "only {scripts} template scripts were read");
    }
}
