mod cli;
mod commands;
mod config;
mod db;
mod dirs;
mod dns;
mod hooks;
mod project;
mod proxy;
mod runtime;
mod templates;
mod tunnel;
mod update_check;
mod utils;

use crate::utils::style::Stylize;
use clap::Parser;
use cli::{BenchCommands, Cli, Commands, DbCommands, EnvCommands, ExplainCommands, ProxyCommands};

/// Adopt a container command's exit code as our own.
///
/// Anything that runs a command inside a container is a pass-through: the
/// caller — a shell, a `dip run` script, CI — has to be able to tell that the
/// command failed. Exiting here rather than returning keeps the error printer
/// below for real dip errors only, so a failing command does not also get an
/// "✗" line it never produced.
fn exit_with(result: anyhow::Result<i32>) -> anyhow::Result<()> {
    match result {
        Ok(0) => Ok(()),
        Ok(code) => std::process::exit(code),
        Err(e) => Err(e),
    }
}

fn main() {
    let cli = Cli::parse();
    let v = cli.verbose;
    let nc = cli.no_color;

    let update_check = update_check::begin(&cli.command);

    let result = match cli.command {
        Commands::Init { template } => commands::init::run(template.as_deref(), nc),
        Commands::Ls { root } => commands::ls::run(root, nc),
        Commands::Env { command } => match command {
            Some(EnvCommands::Diff { show_values }) => commands::env::run_diff(show_values, nc),
            None => commands::env::run(nc),
        },
        Commands::Validate { fix } => commands::validate::run(fix, v, nc),
        Commands::Explain(sub) => match sub {
            ExplainCommands::Build { service } => commands::explain::run_build(service, v, nc),
        },
        Commands::Bench(sub) => match sub {
            BenchCommands::Runtime {
                iterations,
                warmup,
                image,
                path,
                size_mb,
                json,
            } => commands::bench::run_runtime(iterations, warmup, image, path, size_mb, json, nc),
            BenchCommands::ProjectIo {
                iterations,
                warmup,
                image,
                path,
                size_mb,
                json,
            } => {
                commands::bench::run_project_io(iterations, warmup, image, path, size_mb, json, nc)
            }
            BenchCommands::Steady {
                iterations,
                warmup,
                image,
                path,
                project_io,
                size_mb,
                json,
            } => commands::bench::run_steady(commands::bench::SteadyBenchOptions {
                iterations,
                warmup,
                image,
                path,
                project_io,
                size_mb,
                json,
                no_color: nc,
            }),
        },
        #[cfg(target_os = "macos")]
        Commands::Use {
            runtime,
            project,
            global,
        } => commands::use_runtime::run(runtime, project, global, nc),
        Commands::Open { service } => commands::open::run(service.as_deref(), nc),
        Commands::Completions { shell } => commands::completions::run(shell),
        Commands::Root => commands::root::run(),
        Commands::Sysinfo => commands::sysinfo::run(v, nc),
        Commands::Cert => commands::cert::run(nc),
        Commands::Doctor => {
            commands::doctor::run(nc);
            Ok(())
        }

        // Lifecycle
        Commands::Start { service } => commands::start::run(service, v, nc),
        Commands::Stop { service } => commands::stop::run(service, v, nc),
        Commands::Restart { service } => commands::restart::run(service, v, nc),
        Commands::Build { service } => commands::build::run(service, v, nc),
        Commands::Pull => commands::pull::run(v, nc),
        Commands::Reset => commands::reset::run(v, nc),
        Commands::Remove { service } => commands::remove::run(service, v, nc),
        Commands::Cleanup => commands::cleanup::run(v, nc),

        // Info
        Commands::Status {
            format,
            watch,
            interval,
        }
        | Commands::Ps {
            format,
            watch,
            interval,
        } => commands::status::run(format.as_deref(), watch, interval, v, nc),
        Commands::Logs {
            service,
            since,
            grep,
            errors,
            warn,
            sql,
            http,
            slow,
        } => commands::logs::run(service, since, grep, errors, warn, sql, http, slow, v, nc),
        Commands::Stats { service } => commands::stats::run(service, v, nc),
        Commands::Top { service } => commands::top::run(service, v, nc),
        Commands::Health => commands::health::run(v, nc),

        // Shell — the container command's exit code is ours to return, so a
        // failing `dip exec app phpunit` fails the script that called it.
        Commands::Shell {
            service,
            shell_type,
        } => exit_with(commands::shell::run_shell(&service, &shell_type, v, nc)),
        Commands::Bash { service } => {
            exit_with(commands::shell::run_shell(&service, "bash", v, nc))
        }
        Commands::Exec {
            service,
            workdir,
            command,
        } => exit_with(commands::shell::run_exec(
            &service,
            workdir.as_deref(),
            &command,
            v,
            nc,
        )),

        // Custom scripts
        Commands::Run {
            parallel: true,
            script_and_args,
        } => exit_with(commands::run_parallel::run(&script_and_args, v, nc)),
        Commands::Run {
            parallel: false,
            script_and_args,
        } => {
            let (script, args) = commands::run::split_script(&script_and_args);
            commands::run::run(script, args, v, nc)
        }
        Commands::UpdateCommands { template, dry_run } => {
            commands::update_commands::run(template.as_deref(), dry_run, nc)
        }

        // Built-in proxy
        Commands::Proxy(sub) => match sub {
            ProxyCommands::Init => commands::proxy::run_init(nc),
            ProxyCommands::Start => commands::proxy::run_start(v, nc),
            ProxyCommands::Stop => commands::proxy::run_stop(nc),
            ProxyCommands::Restart => {
                commands::proxy::run_stop(nc).and_then(|_| commands::proxy::run_start(v, nc))
            }
            ProxyCommands::Status => commands::proxy::run_status(nc),
            ProxyCommands::Logs { lines } => commands::proxy::run_logs(lines, nc),
            ProxyCommands::Routes => commands::proxy::run_routes(nc),
            ProxyCommands::Sync => commands::proxy::run_sync(nc),
            ProxyCommands::Add { domain, upstream } => {
                commands::proxy::run_add(&domain, &upstream, nc)
            }
            ProxyCommands::Remove { domain } => commands::proxy::run_remove(&domain, nc),
            ProxyCommands::Config { tld, dns_port } => {
                commands::proxy::run_config(tld.as_deref(), dns_port, nc)
            }
            ProxyCommands::Serve => commands::proxy::run_serve(nc),
        },

        // Database
        Commands::Db(sub) => match sub {
            DbCommands::List { format } => commands::db::run_list(format.as_deref(), v, nc),
            DbCommands::Dump {
                output_path,
                service,
            } => commands::db::run_dump(&output_path, service.as_deref(), v, nc),
            DbCommands::Import {
                input_path,
                service,
            } => commands::db::run_import(&input_path, service.as_deref(), v, nc),
            DbCommands::Migrate { from, to, tables } => exit_with(commands::db::run_migrate(
                &from,
                &to,
                tables.as_deref(),
                v,
                nc,
            )),
            DbCommands::Console { service } => {
                exit_with(commands::db::run_console(service.as_deref(), v, nc))
            }
        },

        // Tunnel
        Commands::Share { port, service } => commands::share::run(port, service.as_deref(), v, nc),

        // System
        Commands::Prune { volumes, all } => commands::prune::run(volumes, all, nc),
        Commands::Update { force } => commands::update::run(force, nc),
        Commands::UpdateCheck => update_check::run_check(),
    };

    let failed = match result {
        Ok(()) => false,
        Err(e) => {
            eprintln!("{} {e}", "✗".red());
            true
        }
    };
    if let Some(check) = update_check {
        check.finish();
    }
    if failed {
        std::process::exit(1);
    }
}
