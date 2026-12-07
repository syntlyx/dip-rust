use crate::utils::style::Stylize;
use anyhow::Result;

use crate::commands::ctx::Ctx;
use crate::utils::log_filter::LogFilter;
use crate::utils::output::service_color;

// ─── predefined filter keyword sets ──────────────────────────────────────────

const ERRORS: &[&str] = &["error", "exception", "fatal", "panic", "critical"];
const WARN: &[&str] = &["warn", "warning"];
const SQL: &[&str] = &["select ", "insert ", "update ", "delete ", "query "];
const HTTP: &[&str] = &[
    "get /", "post /", "put /", "delete /", "patch /", " 200 ", " 201 ", " 204 ", " 301 ", " 302 ",
    " 400 ", " 401 ", " 403 ", " 404 ", " 422 ", " 500 ", " 502 ", " 503 ",
];
const SLOW: &[&str] = &["slow", "timeout", "exceeded", "deadline", "timed out"];

// ─── public entry point ───────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub fn run(
    service: Option<String>,
    since: Option<String>,
    grep: Option<String>,
    errors: bool,
    warn: bool,
    sql: bool,
    http: bool,
    slow: bool,
    verbose: bool,
    no_color: bool,
) -> Result<()> {
    let ctx = Ctx::load(verbose, no_color)?;

    let header = match &service {
        Some(s) => format!("  {} {}", "logs".dimmed(), s.color(service_color(s)).bold()),
        None => format!(
            "  {} {}",
            "logs".dimmed(),
            ctx.rt.project.project_name.bold()
        ),
    };
    // The whole header is decoration around the log stream, so it goes to
    // stderr: `dip logs app > app.log` and `dip logs app | grep ERROR` have to
    // see container output and nothing else.
    eprintln!("{}", "─".repeat(50));
    eprintln!("{header}");
    eprintln!("{}", "─".repeat(50));

    // Show available services if no specific one requested.
    #[allow(clippy::collapsible_if)]
    if service.is_none() && !no_color {
        if let Ok(raw) = ctx.rt.compose_capture(&["config", "--services"]) {
            let services: Vec<&str> = raw
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if !services.is_empty() {
                let colored: Vec<String> = services
                    .iter()
                    .map(|s| s.color(service_color(s)).bold().to_string())
                    .collect();
                eprintln!("  {}", colored.join("  "));
                eprintln!("{}", "─".repeat(50));
            }
        }
    }

    // Build compose args.
    let mut args = vec!["logs", "-f", "--tail=100"];
    let since_arg;
    if let Some(ref s) = since {
        since_arg = format!("--since={s}");
        args.push(since_arg.as_str());
    }
    if let Some(ref svc) = service {
        args.push(svc.as_str());
    }

    let filter = resolve_filter(grep.as_deref(), errors, warn, sql, http, slow);

    if let Some(ref filter) = filter {
        // Print active filters in the header.
        let active = active_label(grep.as_deref(), errors, warn, sql, http, slow);
        eprintln!("  {} {}", "filter:".dimmed(), active.yellow().bold());
        eprintln!("{}", "─".repeat(50));
        ctx.out.info("Ctrl+C to exit");
        ctx.rt.compose_stream_grep(&args, filter)?;
    } else {
        ctx.out.info("Ctrl+C to exit");
        ctx.rt.compose_stream(&args, false)?;
    }

    Ok(())
}

// ─── helpers ─────────────────────────────────────────────────────────────────

/// The filter the flags ask for; `None` when they ask for none.
fn resolve_filter(
    grep: Option<&str>,
    errors: bool,
    warn: bool,
    sql: bool,
    http: bool,
    slow: bool,
) -> Option<LogFilter> {
    let mut words: Vec<String> = Vec::new();
    for (chosen, set) in [
        (errors, ERRORS),
        (warn, WARN),
        (sql, SQL),
        (http, HTTP),
        (slow, SLOW),
    ] {
        if chosen {
            words.extend(set.iter().map(|w| w.to_string()));
        }
    }
    let filter = LogFilter::new(grep, words);
    (!filter.is_empty()).then_some(filter)
}

fn active_label(
    grep: Option<&str>,
    errors: bool,
    warn: bool,
    sql: bool,
    http: bool,
    slow: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if errors {
        parts.push("--errors".into());
    }
    if warn {
        parts.push("--warn".into());
    }
    if sql {
        parts.push("--sql".into());
    }
    if http {
        parts.push("--http".into());
    }
    if slow {
        parts.push("--slow".into());
    }
    let categories = parts.join(" + ");
    match grep.filter(|p| !p.is_empty()) {
        Some(p) if categories.is_empty() => format!("\"{p}\""),
        Some(p) => format!("\"{p}\" in {categories}"),
        None => categories,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_says_grep_narrows_the_categories() {
        let label = |grep, errors, warn| active_label(grep, errors, warn, false, false, false);
        assert_eq!(
            label(Some("api"), true, true),
            "\"api\" in --errors + --warn"
        );
        assert_eq!(label(Some("api"), false, false), "\"api\"");
        assert_eq!(label(None, true, false), "--errors");
    }

    #[test]
    fn no_flags_means_no_filter() {
        assert!(resolve_filter(None, false, false, false, false, false).is_none());
        let filter = resolve_filter(Some("api"), true, false, false, false, false).unwrap();
        assert!(filter.matches("api: fatal"));
        assert!(!filter.matches("web: fatal"));
    }
}
