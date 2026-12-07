use anyhow::Result;
use clap::CommandFactory;
use clap_complete::{Shell, generate};

use crate::cli::Cli;
use crate::dirs;

pub fn run(shell: Shell) -> Result<()> {
    let ext = match shell {
        Shell::Zsh => "zsh",
        Shell::Bash => "bash",
        Shell::Fish => "fish",
        _ => "sh",
    };

    let dir = dirs::config_dir().join("completions");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("dip.{ext}"));

    // Generate clap completions
    let mut buf = Vec::new();
    let mut cmd = Cli::command();
    let name = cmd.get_name().to_string();
    generate(shell, &mut cmd, name, &mut buf);

    // Append the dip shell hook (PATH auto-activation for .dip/commands/)
    let hook = shell_hook(shell, &path.to_string_lossy());
    buf.extend_from_slice(hook.as_bytes());

    std::fs::write(&path, &buf)?;

    println!("Completions saved to: {}", path.display());
    println!();

    // Determine which rc file to suggest / patch
    let rc_file = shell_rc(shell);

    let source_line = match shell {
        Shell::Fish => format!(
            "# Add to ~/.config/fish/config.fish:\n  source \"{}\"",
            path.display()
        ),
        _ => format!("source \"{}\"", path.display()),
    };

    println!("Add to {rc_file}:");
    println!("  {source_line}");
    println!();

    // Only offer auto-patching for zsh/bash (rc file is a simple text file)
    if matches!(shell, Shell::Zsh | Shell::Bash)
        && prompt_yes(&format!("Add to {} automatically? [y/N]", rc_file))
    {
        patch_rc(&rc_file, &format!("source \"{}\"", path.display()))?;
    }

    Ok(())
}

// ─── shell hook source ────────────────────────────────────────────────────────

fn shell_hook(shell: Shell, completion_path: &str) -> String {
    // What the three hooks have in common:
    //
    // - A script becomes an alias only if its file name is a plain word. The
    //   name ends up in shell code, and a file called `x; rm -rf ~` in a
    //   cloned repository must not.
    // - Shell builtins and reserved words are never shadowed: `test` is a
    //   script several templates ship, and an alias for it would also be
    //   expanded inside every function the shell defines afterwards.
    // - An alias of the user's own that a script's alias replaces is put back
    //   on leaving the project.
    match shell {
        Shell::Zsh => format!(
            r#"
# dip: create aliases for .dip/commands/ so `migrate` → `dip run migrate`
# Works from any subdirectory — uses `dip root` to find the project root.
autoload -U add-zsh-hook
typeset -ga _dip_active_aliases _dip_saved_aliases

_dip_activate() {{
  # Remove aliases registered for the previous project, restore the user's own
  local _dip_cmd _dip_def
  for _dip_cmd in "${{_dip_active_aliases[@]}}"; do
    unalias -- "$_dip_cmd" 2>/dev/null
  done
  for _dip_def in "${{_dip_saved_aliases[@]}}"; do
    eval "$_dip_def"
  done
  _dip_active_aliases=()
  _dip_saved_aliases=()

  # dip root exits 1 if not in a dip project — suppress error output
  local root
  root=$(dip root 2>/dev/null) || return

  local cmds_dir="$root/.dip/commands"
  [[ -d "$cmds_dir" ]] || return

  local f name
  for f in "$cmds_dir"/*(N); do
    [[ -f "$f" ]] || continue
    name="${{f:t}}"
    [[ "$name" =~ '^[A-Za-z0-9][A-Za-z0-9._-]*$' ]] || continue
    case "$(whence -w -- "$name" 2>/dev/null)" in
      *": builtin"|*": reserved") continue ;;
      *": alias") _dip_saved_aliases+=("$(alias -L -- "$name")") ;;
    esac
    alias -- "${{name}}=dip run ${{name}}"
    _dip_active_aliases+=("$name")
  done
}}
add-zsh-hook chpwd _dip_activate
_dip_activate  # run for the current directory right away
# completions file: {completion_path}
"#
        ),
        Shell::Bash => format!(
            r#"
# dip: create aliases for .dip/commands/ so `migrate` → `dip run migrate`
_dip_active_aliases=()
_dip_saved_aliases=()

_dip_activate() {{
  local _dip_cmd _dip_def
  for _dip_cmd in "${{_dip_active_aliases[@]}}"; do
    unalias "$_dip_cmd" 2>/dev/null
  done
  for _dip_def in "${{_dip_saved_aliases[@]}}"; do
    eval "$_dip_def"
  done
  _dip_active_aliases=()
  _dip_saved_aliases=()

  local root
  root=$(dip root 2>/dev/null) || return

  local cmds_dir="$root/.dip/commands"
  [[ -d "$cmds_dir" ]] || return

  local f name
  for f in "$cmds_dir"/*; do
    [[ -f "$f" ]] || continue
    name="${{f##*/}}"
    [[ "$name" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || continue
    case "$(type -t "$name" 2>/dev/null)" in
      builtin|keyword) continue ;;
      alias) _dip_saved_aliases+=("$(alias "$name")") ;;
    esac
    alias "${{name}}=dip run ${{name}}"
    _dip_active_aliases+=("$name")
  done
}}
PROMPT_COMMAND="_dip_activate${{PROMPT_COMMAND:+; $PROMPT_COMMAND}}"
_dip_activate  # run for the current directory right away
# completions file: {completion_path}
"#
        ),
        Shell::Fish => format!(
            r#"
# dip: create aliases for .dip/commands/ so `migrate` → `dip run migrate`
set -g _dip_active_aliases

function _dip_activate --on-variable PWD
  for _dip_cmd in $_dip_active_aliases
    functions --erase $_dip_cmd
  end
  set -g _dip_active_aliases

  set -l root (dip root 2>/dev/null) or return
  set -l cmds_dir "$root/.dip/commands"
  test -d $cmds_dir or return

  for f in $cmds_dir/*
    test -f $f or continue
    set -l name (basename $f)
    # The name goes through eval below: plain words only.
    string match -rq '^[A-Za-z0-9][A-Za-z0-9._-]*$' -- $name or continue
    builtin -q $name; and continue
    eval "function $name; dip run $name \$argv; end"
    set -ga _dip_active_aliases $name
  end
end
_dip_activate
# completions file: {completion_path}
"#
        ),
        _ => String::new(),
    }
}

// ─── rc file helpers ──────────────────────────────────────────────────────────

fn shell_rc(shell: Shell) -> String {
    let home = std::env::var("HOME").unwrap_or_else(|_| "~".to_string());
    match shell {
        Shell::Zsh => format!("{home}/.zshrc"),
        Shell::Bash => format!("{home}/.bashrc"),
        Shell::Fish => format!("{home}/.config/fish/config.fish"),
        _ => format!("{home}/.profile"),
    }
}

fn patch_rc(rc_path: &str, line: &str) -> Result<()> {
    let path = std::path::Path::new(rc_path);

    // Check if already present
    if path.exists() {
        let content = std::fs::read_to_string(path)?;
        if content.lines().any(|l| l.trim() == line) {
            println!("Already present in {rc_path} — nothing to do.");
            return Ok(());
        }
    }

    // Append with a blank line separator
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "\n{line}")?;

    println!("Added to {rc_path}.");
    println!("Restart your shell or run:  source \"{rc_path}\"");
    Ok(())
}

fn prompt_yes(question: &str) -> bool {
    use std::io::Write;
    print!("{question} ");
    let _ = std::io::stdout().flush();
    let mut input = String::new();
    if std::io::stdin().read_line(&mut input).is_err() {
        return false;
    }
    matches!(input.trim().to_lowercase().as_str(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Source the hook in a real `shell` with a stand-in `dip`, once inside a
    /// project and once after leaving it, and return the aliases seen each
    /// time. `None` when the shell is not installed.
    fn aliases_in_and_out_of_a_project(shell: Shell, binary: &str) -> Option<(String, String)> {
        let dir = tempfile::tempdir().unwrap();
        let commands = dir.path().join(".dip/commands");
        std::fs::create_dir_all(&commands).unwrap();
        for name in [
            "migrate",
            "artisan",
            "test",
            "x=echo INJECTED;:",
            "a b",
            "$(touch pwned)",
        ] {
            std::fs::write(commands.join(name), "#!/bin/sh\n").unwrap();
        }

        let hook_file = dir.path().join("hook");
        std::fs::write(&hook_file, shell_hook(shell, "unused")).unwrap();

        let script = r#"
dip() { [ "$1" = root ] && [ -n "$FAKE_ROOT" ] && echo "$FAKE_ROOT"; }
# As in the interactive shell the hook is written for: without it bash does
# not count aliases as commands, and `type` would not see the user's one.
[ -n "$BASH_VERSION" ] && shopt -s expand_aliases
alias artisan='php artisan'
FAKE_ROOT="$1"
. "$2"
alias
echo ---left---
FAKE_ROOT=
_dip_activate
alias
"#;
        let output = std::process::Command::new(binary)
            .args(["-c", script, "hook-test"])
            .arg(dir.path())
            .arg(&hook_file)
            .current_dir(dir.path())
            .output()
            .ok()?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{binary}: {stderr}\n{stdout}");
        assert!(stderr.trim().is_empty(), "{binary} complained: {stderr}");
        assert!(
            !dir.path().join("pwned").exists(),
            "{binary} ran a file name"
        );
        let (inside, outside) = stdout.split_once("---left---").expect(&stdout);
        Some((inside.to_string(), outside.to_string()))
    }

    fn check_hook(shell: Shell, binary: &str) {
        let Some((inside, outside)) = aliases_in_and_out_of_a_project(shell, binary) else {
            eprintln!("{binary} is not installed — hook not exercised");
            return;
        };

        // Scripts become aliases, the user's own alias of that name included.
        assert!(inside.contains("migrate='dip run migrate'"), "{inside}");
        assert!(inside.contains("artisan='dip run artisan'"), "{inside}");
        // A builtin is not shadowed, and odd file names stay out of the shell.
        assert!(!inside.contains("test="), "{inside}");
        assert!(!inside.contains("INJECTED"), "{inside}");
        assert!(!inside.contains("a b"), "{inside}");

        // Leaving the project takes the aliases away and puts the user's back.
        assert!(!outside.contains("dip run"), "{outside}");
        assert!(outside.contains("artisan='php artisan'"), "{outside}");
    }

    #[test]
    fn the_zsh_hook_aliases_scripts_and_cleans_up_after_itself() {
        check_hook(Shell::Zsh, "zsh");
    }

    #[test]
    fn the_bash_hook_aliases_scripts_and_cleans_up_after_itself() {
        check_hook(Shell::Bash, "bash");
    }

    #[test]
    fn the_zsh_hook_is_quiet_in_a_project_without_scripts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".dip/commands")).unwrap();
        let hook_file = dir.path().join("hook");
        std::fs::write(&hook_file, shell_hook(Shell::Zsh, "unused")).unwrap();

        let Ok(output) = std::process::Command::new("zsh")
            .args([
                "-c",
                r#"dip() { echo "$FAKE_ROOT"; }; FAKE_ROOT="$1"; . "$2""#,
                "t",
            ])
            .arg(dir.path())
            .arg(&hook_file)
            .output()
        else {
            return;
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.trim().is_empty(), "{stderr}");
    }
}
