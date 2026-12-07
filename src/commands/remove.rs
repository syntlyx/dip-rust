use anyhow::Result;

use crate::commands::proxy;
use crate::hooks;
use crate::project::ProjectConfig;
use crate::runtime::Runtime;
use crate::utils::confirm;
use crate::utils::output::Output;

pub fn run(service: Option<String>, verbose: bool, no_color: bool) -> Result<()> {
    let out = Output::new(no_color);
    Runtime::check_daemon()?;
    // Before the prompt: outside a project there is nothing to confirm.
    let project = ProjectConfig::load()?;

    let target = match &service {
        Some(s) => format!("service '{s}'"),
        None => "all project containers".to_string(),
    };

    out.warning(&format!("This will remove {target}."));
    if !confirm("Continue? [y/N]: ")? {
        out.info("Aborted.");
        return Ok(());
    }

    let rt = Runtime::new(project, verbose, no_color);

    // Read the routes off the containers while they still exist; they are
    // dropped only once the removal has gone through.
    let domains = proxy::claimed_domains(&rt.project, service.as_deref(), verbose, no_color);

    if let Some(ref svc) = service {
        rt.compose_run(
            &["rm", "-f", "-s", svc.as_str()],
            &format!("Removing {target}..."),
        )?;
    } else {
        // Removing everything stops everything, so the stop hooks apply.
        hooks::run_pre_stop(&rt.project, verbose, no_color);
        rt.compose_run(
            &["down", "--remove-orphans"],
            &format!("Removing {target}..."),
        )?;
    }

    out.success(&format!("Removed {target}"));

    proxy::apply_unsync_domains(&domains, verbose, no_color);
    if service.is_none() {
        hooks::run_post_stop(&rt.project, verbose, no_color);
    }
    Ok(())
}
