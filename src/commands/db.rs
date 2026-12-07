use std::path::Path;

use crate::utils::style::Stylize;
use anyhow::Result;

use crate::commands::ctx::Ctx;
use crate::db;
use crate::project::ProjectConfig;
use crate::runtime::Runtime;
use crate::utils::output::Output;

pub fn run_dump(
    output_path: &Path,
    service: Option<&str>,
    verbose: bool,
    no_color: bool,
) -> Result<()> {
    let out = Output::new(no_color);
    Runtime::check_daemon()?;

    let project = ProjectConfig::load()?;
    let project_name = project.project_name.clone();
    let runtime_name = Runtime::name_for_project(&project);

    // Try label-based detection first
    let labeled = db::detect_by_labels(&project, verbose)?;

    let result = if !labeled.is_empty() {
        let svc = resolve_service(labeled, service, "dump")?;
        out.info(&format!(
            "Detected backend: {} (service: {})",
            svc.backend.name(),
            svc.service_name
        ));
        svc.backend.dump(
            runtime_name,
            &svc.container_id,
            &svc.config,
            output_path,
            &out,
        )
    } else {
        // Fallback: legacy mode — service named "db", creds from .env
        out.info("No dip.db labels found — using legacy mode (service: db)");
        let env = project.get_env();
        let (backend, config) = db::detect(&env)?;
        let rt = Runtime::new(project, verbose, no_color);
        let container_id = rt.get_container_id("db")?;
        out.info(&format!("Detected backend: {}", backend.name()));
        backend.dump(rt.name(), &container_id, &config, output_path, &out)
    };

    crate::utils::notify::notify_result(result, &project_name, "db dump")
}

pub fn run_import(
    input_path: &Path,
    service: Option<&str>,
    verbose: bool,
    no_color: bool,
) -> Result<()> {
    let out = Output::new(no_color);
    Runtime::check_daemon()?;

    if !input_path.exists() {
        anyhow::bail!("File not found: {}", input_path.display());
    }

    let project = ProjectConfig::load()?;
    let project_name = project.project_name.clone();
    let runtime_name = Runtime::name_for_project(&project);

    // Try label-based detection first
    let labeled = db::detect_by_labels(&project, verbose)?;

    let result = if !labeled.is_empty() {
        let svc = resolve_service(labeled, service, "import")?;
        out.info(&format!(
            "Detected backend: {} (service: {})",
            svc.backend.name(),
            svc.service_name
        ));
        svc.backend.import(
            runtime_name,
            &svc.container_id,
            &svc.config,
            input_path,
            &out,
        )
    } else {
        // Fallback: legacy mode — service named "db", creds from .env
        out.info("No dip.db labels found — using legacy mode (service: db)");
        let env = project.get_env();
        let (backend, config) = db::detect(&env)?;
        let rt = Runtime::new(project, verbose, no_color);
        let container_id = rt.get_container_id("db")?;
        out.info(&format!("Detected backend: {}", backend.name()));
        backend.import(rt.name(), &container_id, &config, input_path, &out)
    };

    crate::utils::notify::notify_result(result, &project_name, "db import")
}

pub fn run_list(format: Option<&str>, verbose: bool, no_color: bool) -> Result<()> {
    let out = Output::new(no_color);
    Runtime::check_daemon()?;
    let project = ProjectConfig::load()?;
    let services = db::detect_by_labels(&project, verbose)?;

    if format == Some("json") {
        let env = project.get_env();

        // Collect labeled services; fall back to legacy detection if none found.
        let rows: Vec<serde_json::Value> = if services.is_empty() {
            match db::detect(&env) {
                Ok((backend, cfg)) => vec![serde_json::json!({
                    "service": "db",
                    "backend": backend.name(),
                    "database": cfg.db_name,
                    "user": cfg.user,
                    "legacy": true,
                })],
                Err(_) => vec![],
            }
        } else {
            services
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "service": s.service_name,
                        "backend": s.backend.name(),
                        "database": s.config.db_name,
                        "user": s.config.user,
                        "legacy": false,
                    })
                })
                .collect()
        };

        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    out.section("db services", || {
        if services.is_empty() {
            println!(
                "  {}",
                "No dip.db labels found — checking legacy mode…".dimmed()
            );
            let env = project.get_env();
            match db::detect(&env) {
                Ok((backend, cfg)) => println!(
                    "  {:20} {:10} db: {}  user: {}",
                    "db (legacy)".cyan(),
                    backend.name().yellow(),
                    cfg.db_name.dimmed(),
                    cfg.user.dimmed(),
                ),
                Err(_) => println!("  {}", "No database configuration found".yellow()),
            }
        } else {
            for svc in &services {
                println!(
                    "  {:20} {:10} db: {}  user: {}",
                    svc.service_name.cyan(),
                    svc.backend.name().yellow(),
                    svc.config.db_name.dimmed(),
                    svc.config.user.dimmed(),
                );
            }
        }
    });
    Ok(())
}

pub fn run_console(service: Option<&str>, verbose: bool, no_color: bool) -> Result<i32> {
    let ctx = Ctx::load(verbose, no_color)?;
    Runtime::check_daemon()?;

    let labeled = db::detect_by_labels(&ctx.rt.project, verbose)?;

    let svc = if !labeled.is_empty() {
        resolve_service(labeled, service, "console")?
    } else {
        anyhow::bail!(
            "No dip.db labels found — add a `dip.db: postgres` or `dip.db: mysql` label to your DB service"
        );
    };

    ctx.out.info(&format!(
        "Opening {} console in '{}'...",
        svc.backend.name(),
        svc.service_name
    ));

    let cmd = svc.backend.console_cmd(&svc.config);
    let env_pairs = svc.backend.console_env(&svc.config);

    // Build: ["exec", "-e", "KEY=VAL", ..., "-it", service, cmd...]
    // Credentials go via -e so they don't appear in `ps aux` output.
    let mut args: Vec<String> = vec!["exec".into()];
    for (k, v) in &env_pairs {
        args.push("-e".into());
        args.push(format!("{k}={v}"));
    }
    args.push("-it".into());
    args.push(svc.service_name.clone());
    args.extend_from_slice(&cmd);

    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    ctx.rt.compose_stream(&arg_refs, false)
}

/// Returns the exit status: 0 for a clean run, `EXIT_WITH_WARNINGS` for one
/// that copied the data but not everything as it was. A script running the
/// migration has to be able to tell the two apart without reading the output.
pub fn run_migrate(
    from: &str,
    to: &str,
    tables: Option<&str>,
    verbose: bool,
    no_color: bool,
) -> Result<i32> {
    Runtime::check_daemon()?;
    let project = ProjectConfig::load()?;
    let operation = format!("{} — migrate {from}→{to}", project.project_name);
    let (status, outcome) =
        match db::migrate::run_migrate(&project, from, to, tables, verbose, no_color) {
            Ok(0) => (Ok(0), "complete".to_string()),
            Ok(warnings) => (
                Ok(db::migrate::EXIT_WITH_WARNINGS),
                format!("finished with {warnings} warning(s)"),
            ),
            Err(e) => (Err(e), "failed".to_string()),
        };
    crate::utils::notify::send("dip", &format!("{operation} {outcome}"));
    status
}

/// Pick the right DbService from the list, honoring `--service` when there are multiple.
fn resolve_service(
    mut services: Vec<db::DbService>,
    service: Option<&str>,
    op: &str,
) -> Result<db::DbService> {
    // A named service is looked up even when there is only one to choose
    // from. Taking the only one regardless sent `--service db_test` to `db`
    // whenever `db_test` happened to be stopped — an import included.
    match service {
        None if services.len() == 1 => Ok(services.remove(0)),
        Some(name) => {
            let pos = services
                .iter()
                .position(|s| s.service_name == name)
                .ok_or_else(|| {
                    let names: Vec<&str> =
                        services.iter().map(|s| s.service_name.as_str()).collect();
                    anyhow::anyhow!(
                        "No running DB service '{}' — is it started? Running DB services: {}",
                        name,
                        names.join(", ")
                    )
                })?;
            Ok(services.remove(pos))
        }
        None => {
            let names: Vec<&str> = services.iter().map(|s| s.service_name.as_str()).collect();
            anyhow::bail!(
                "Multiple DB services found: {}\n  \
                 Use --service to specify which one, e.g.:\n  \
                 dip db {} <file> --service {}",
                names.join(", "),
                op,
                names[0],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn services(names: &[&str]) -> Vec<db::DbService> {
        names
            .iter()
            .map(|name| db::DbService {
                service_name: name.to_string(),
                container_id: format!("id-of-{name}"),
                backend: Box::new(db::MySqlBackend),
                config: db::DbConfig {
                    db_name: "app".to_string(),
                    password: "secret".to_string(),
                    user: "root".to_string(),
                },
            })
            .collect()
    }

    fn resolved(names: &[&str], service: Option<&str>) -> Result<String> {
        resolve_service(services(names), service, "import").map(|s| s.service_name)
    }

    #[test]
    fn the_only_db_service_needs_no_name() {
        assert_eq!(resolved(&["db"], None).unwrap(), "db");
        assert_eq!(resolved(&["db"], Some("db")).unwrap(), "db");
    }

    #[test]
    fn a_named_service_is_never_swapped_for_the_only_running_one() {
        // `db_test` is stopped, so only `db` was detected.
        let error = resolved(&["db"], Some("db_test")).unwrap_err().to_string();
        assert!(error.contains("No running DB service 'db_test'"), "{error}");
    }

    #[test]
    fn several_db_services_need_a_name() {
        assert_eq!(
            resolved(&["db", "db_test"], Some("db_test")).unwrap(),
            "db_test"
        );
        let error = resolved(&["db", "db_test"], None).unwrap_err().to_string();
        assert!(error.contains("--service"), "{error}");
    }
}
