use anyhow::Result;

use crate::commands::ctx::Ctx;
use crate::commands::proxy;
use crate::hooks;

/// Stop, remove and start again: a restart that also throws the containers
/// away, so it runs the same hooks and re-syncs the proxy like one. The new
/// containers get new addresses, which the routes have to follow.
pub fn run(verbose: bool, no_color: bool) -> Result<()> {
    let mut ctx = Ctx::load(verbose, no_color)?;

    hooks::run_pre_stop(&ctx.rt.project, verbose, no_color);
    ctx.rt.compose_run(&["stop"], "Stopping containers...")?;
    ctx.out.info("Stopped");
    ctx.rt
        .compose_run(&["rm", "-f"], "Removing containers...")?;
    ctx.out.info("Removed");
    hooks::run_post_stop(&ctx.rt.project, verbose, no_color);

    hooks::apply_pre_start(&mut ctx.rt.project, &ctx.out, verbose, no_color)?;
    ctx.rt
        .compose_run(&["up", "-d"], "Starting containers...")?;
    ctx.out.success("Reset complete — containers are running");

    proxy::apply_sync(&ctx.rt.project, verbose, no_color);
    hooks::run_post_start(&ctx.rt.project, verbose, no_color);
    Ok(())
}
