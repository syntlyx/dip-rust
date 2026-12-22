use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::commands::ctx::Ctx;
use crate::utils::ensure_executable;

/// Split what followed `dip run` into the script name and its arguments.
///
/// A `--` straight after the name is dropped: it was the way to pass a
/// dash-argument while dip still parsed those itself, and scripts written
/// against that must not start receiving it.
pub fn split_script(script_and_args: &[String]) -> (Option<&str>, &[String]) {
    match script_and_args.split_first() {
        Some((script, args)) => {
            let args = match args.split_first() {
                Some((separator, rest)) if separator == "--" => rest,
                _ => args,
            };
            (Some(script.as_str()), args)
        }
        None => (None, &[]),
    }
}

pub fn run(script: Option<&str>, args: &[String], verbose: bool, no_color: bool) -> Result<()> {
    let ctx = Ctx::load(verbose, no_color)?;
    let commands_dir = ctx.rt.project.dip_dir.join("commands");

    // No script given — print table and exit
    let Some(script) = script else {
        return print_commands_table(&commands_dir, &ctx.out);
    };

    let script_path = resolve_script(&commands_dir, script)?;

    if verbose {
        ctx.out.info(&format!(
            "Running: {} {}",
            script_path.display(),
            args.join(" ")
        ));
    }

    let status = std::process::Command::new(&script_path)
        .args(args)
        .envs(ctx.rt.project.get_env())
        .status()?;

    if !status.success() {
        std::process::exit(crate::runtime::exit_code(&status));
    }

    Ok(())
}

/// The file `dip run <script>` runs, made executable if it was not.
pub fn resolve_script(commands_dir: &Path, script: &str) -> Result<PathBuf> {
    let script_path = commands_dir.join(script);

    if !script_path.exists() {
        let available = list_scripts(commands_dir);
        if available.is_empty() {
            anyhow::bail!(
                "Script '{}' not found. No scripts in {}",
                script,
                commands_dir.display()
            );
        } else {
            anyhow::bail!(
                "Script '{}' not found in {}.\nAvailable: {}",
                script,
                commands_dir.display(),
                available
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    // Guard against path traversal (e.g. "../../etc/passwd")
    let canonical = script_path
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("Script '{}' not found", script))?;
    let canonical_dir = commands_dir
        .canonicalize()
        .unwrap_or_else(|_| commands_dir.to_path_buf());
    if !canonical.starts_with(&canonical_dir) {
        anyhow::bail!("Script '{}' is outside the commands directory", script);
    }

    ensure_executable(&canonical)?;
    Ok(canonical)
}

// ─── table output ─────────────────────────────────────────────────────────────

fn print_commands_table(commands_dir: &Path, out: &crate::utils::output::Output) -> Result<()> {
    let scripts = list_scripts(commands_dir);

    if scripts.is_empty() {
        out.warning(&format!("No scripts found in {}", commands_dir.display()));
        return Ok(());
    }

    let name_width = scripts
        .iter()
        .map(|s| s.name.len())
        .max()
        .unwrap_or(0)
        .max(6);

    println!();
    println!("  {:<name_width$}  DESCRIPTION", "COMMAND");
    println!("  {}  {}", "─".repeat(name_width), "─".repeat(40));

    for s in &scripts {
        let desc = s.description.as_deref().unwrap_or("—");
        println!(
            "  {:<name_width$}  {}",
            s.name,
            desc,
            name_width = name_width
        );
    }

    println!();
    println!("  Run with: dip run <command> [args]");
    println!();

    Ok(())
}

// ─── script discovery ─────────────────────────────────────────────────────────

struct ScriptInfo {
    name: String,
    description: Option<String>,
}

/// Walk `commands_dir` recursively, collecting all executable-like files.
/// Subdirectories (e.g. `utils/`) are skipped — they're helpers, not commands.
fn list_scripts(commands_dir: &Path) -> Vec<ScriptInfo> {
    let Ok(entries) = fs::read_dir(commands_dir) else {
        return vec![];
    };

    let mut scripts: Vec<ScriptInfo> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|ft| ft.is_file()).unwrap_or(false))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            // Skip hidden files
            if name.starts_with('.') {
                return None;
            }
            let path = e.path();
            let description = read_description(&path);
            Some(ScriptInfo { name, description })
        })
        .collect();

    scripts.sort_by(|a, b| a.name.cmp(&b.name));
    scripts
}

/// Read the first `# Description:` comment from a script file.
fn read_description(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let reader = BufReader::new(file);

    for line in reader.lines().take(10).filter_map(|l| l.ok()) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("# Description:")
            .or_else(|| trimmed.strip_prefix("#Description:"))
        {
            let desc = rest.trim().to_string();
            if !desc.is_empty() {
                return Some(desc);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::split_script;
    use crate::cli::{Cli, Commands};

    /// What `dip <argv>` hands to the script, and whether dip took `-v` itself.
    fn parse(argv: &[&str]) -> (Option<String>, Vec<String>, bool) {
        let cli = Cli::try_parse_from(std::iter::once("dip").chain(argv.iter().copied()))
            .unwrap_or_else(|e| panic!("dip {argv:?} did not parse: {e}"));
        let Commands::Run {
            parallel,
            script_and_args,
        } = cli.command
        else {
            panic!("dip {argv:?} is not `dip run`");
        };
        assert!(!parallel, "dip {argv:?} took a script's --parallel");
        let (script, args) = split_script(&script_and_args);
        (script.map(str::to_string), args.to_vec(), cli.verbose)
    }

    #[test]
    fn options_after_the_script_name_belong_to_the_script() {
        for flag in [
            "-v",
            "--verbose",
            "-h",
            "--help",
            "--no-color",
            "-vvv",
            "--parallel",
        ] {
            let (script, args, verbose) = parse(&["run", "composer", flag, "install"]);
            assert_eq!(script.as_deref(), Some("composer"), "{flag}");
            assert_eq!(args, [flag, "install"], "{flag}");
            assert!(!verbose, "{flag} switched on dip's own verbose mode");
        }
    }

    #[test]
    fn options_before_the_script_name_are_dips_own() {
        for argv in [
            ["-v", "run", "composer", "install"],
            ["run", "-v", "composer", "install"],
        ] {
            let (script, args, verbose) = parse(&argv);
            assert_eq!(script.as_deref(), Some("composer"));
            assert_eq!(args, ["install"]);
            assert!(verbose);
        }
    }

    #[test]
    fn a_separator_after_the_script_name_is_still_dropped() {
        let (_, args, _) = parse(&["run", "composer", "--", "-v", "install"]);
        assert_eq!(args, ["-v", "install"]);

        let (_, args, _) = parse(&["run", "npm", "run", "build", "--", "--watch"]);
        assert_eq!(args, ["run", "build", "--", "--watch"]);
    }

    #[test]
    fn no_script_lists_them() {
        let (script, args, _) = parse(&["run"]);
        assert_eq!(script, None);
        assert!(args.is_empty());
    }

    #[test]
    fn parallel_before_the_names_is_dips_own() {
        let cli = Cli::try_parse_from(["dip", "run", "--parallel", "phpcs", "phpstan"]).unwrap();
        let Commands::Run {
            parallel,
            script_and_args,
        } = cli.command
        else {
            panic!("not `dip run`");
        };
        assert!(parallel);
        assert_eq!(script_and_args, ["phpcs", "phpstan"]);
    }
}
