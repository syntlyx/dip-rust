use anyhow::Result;

use crate::commands::ctx::Ctx;

/// What the help promises: this project's *stopped* containers, and this
/// project's dangling images.
///
/// It used to do more than that on both counts. `rm --stop` stopped the
/// running containers first and removed those too, and a bare `image prune`
/// went through the dangling images of every project on the machine.
pub fn run(verbose: bool, no_color: bool) -> Result<()> {
    let ctx = Ctx::load(verbose, no_color)?;

    ctx.rt
        .compose_run(&["rm", "-f"], "Removing stopped containers...")?;

    // Compose labels the images it builds with the project they belong to.
    let filter = format!(
        "label=com.docker.compose.project={}",
        crate::runtime::docker_api::normalize_project_name(&ctx.rt.project.project_name)
    );
    ctx.rt
        .raw_stream(&["image", "prune", "-f", "--filter", &filter])?;
    ctx.out.success("Cleanup complete");
    Ok(())
}
