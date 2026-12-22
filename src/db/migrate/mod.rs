//! Bidirectional MySQL ↔ PostgreSQL database migration.
//!
//! Streams rows in chunks of `CHUNK_SIZE` — memory usage is constant
//! regardless of table size, so it works where Python tools OOM.
//!
//! Usage: `dip db migrate --from <mysql-service> --to <postgres-service>`
//!
//! Two rules hold throughout. A value that cannot be carried over is an error
//! naming its table and column, never a NULL in its place. And whatever else
//! does not arrive as it was in the source — a foreign key or index the target
//! refuses, a default with no translation, zero dates — is a warning: shown
//! when it happens and counted in the last line, with or without `--verbose`.

mod ddl;
mod ddl_to_mysql;
mod ddl_to_pg;
mod mysql_schema;
mod mysql_to_pg;
mod pg_schema;
mod pg_to_mysql;
mod schema;
mod sql;
#[cfg(test)]
mod tests;
mod values;

use crate::db::{DbConfig, detect_by_labels};
use crate::project::ProjectConfig;
use crate::runtime::Runtime;
use crate::utils::output::Output;
use crate::utils::style::Stylize;
use anyhow::Result;
use sqlx::mysql::{MySqlConnectOptions, MySqlPool, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgPool, PgSslMode};

use mysql_to_pg::migrate_mysql_to_pg;
use pg_to_mysql::migrate_pg_to_mysql;
use sql::fmt_num;

const CHUNK_SIZE: usize = 500;

/// The exit status of a migration that finished with warnings: the data was
/// copied, but not everything arrived as it was in the source. A failed
/// migration exits 1, as every failed command does.
pub const EXIT_WITH_WARNINGS: i32 = 2;

// ─── public entry point ───────────────────────────────────────────────────────

/// Run a migration. Returns the number of warnings it finished with.
pub fn run_migrate(
    project: &ProjectConfig,
    from: &str,
    to: &str,
    tables: Option<&str>,
    verbose: bool,
    no_color: bool,
) -> Result<usize> {
    let out = Output::new(no_color);

    let mut services = detect_by_labels(project, verbose)?;
    if services.is_empty() {
        anyhow::bail!(
            "No database services found — add `dip.db: mysql` or `dip.db: postgres` \
             labels to your docker-compose.yml"
        );
    }

    let from_idx = services
        .iter()
        .position(|s| s.service_name == from)
        .ok_or_else(|| {
            let names: Vec<_> = services.iter().map(|s| s.service_name.as_str()).collect();
            anyhow::anyhow!(
                "Service '{}' not found. Available: {}\n  Run `dip db list` to see all services.",
                from,
                names.join(", ")
            )
        })?;

    let to_idx = services
        .iter()
        .position(|s| s.service_name == to)
        .ok_or_else(|| {
            let names: Vec<_> = services.iter().map(|s| s.service_name.as_str()).collect();
            anyhow::anyhow!(
                "Service '{}' not found. Available: {}",
                to,
                names.join(", ")
            )
        })?;

    if from_idx == to_idx {
        anyhow::bail!("--from and --to must be different services");
    }

    // Remove in reverse index order to preserve the lower index
    let (from_svc, to_svc) = if from_idx > to_idx {
        let f = services.swap_remove(from_idx);
        let t = services.swap_remove(to_idx);
        (f, t)
    } else {
        let t = services.swap_remove(to_idx);
        let f = services.swap_remove(from_idx);
        (f, t)
    };

    let from_type = from_svc.backend.name().to_string();
    let to_type = to_svc.backend.name().to_string();
    let rt_handle = Runtime::new(project.clone(), verbose, no_color);
    let from_ip = rt_handle.container_ip(&from_svc.container_id)?;
    let to_ip = rt_handle.container_ip(&to_svc.container_id)?;
    let from_db = from_svc.config.db_name.clone();

    let tables_filter: Option<Vec<String>> =
        tables.map(|t| t.split(',').map(|s| s.trim().to_string()).collect());

    out.info(&format!(
        "Migrating {} ({}) → {} ({})",
        from_svc.service_name.cyan(),
        from_type.yellow(),
        to_svc.service_name.cyan(),
        to_type.yellow(),
    ));

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        match (from_type.as_str(), to_type.as_str()) {
            ("mysql", "postgres") => {
                let src = connect_mysql(&from_svc.config, &from_ip).await?;
                let dst = connect_pg(&to_svc.config, &to_ip).await?;
                migrate_mysql_to_pg(src, dst, &from_db, tables_filter.as_deref(), &out, verbose)
                    .await
                    .map(|summary| summary.warnings.len())
            }
            ("postgres", "mysql") => {
                let src = connect_pg(&from_svc.config, &from_ip).await?;
                let dst = connect_mysql(&to_svc.config, &to_ip).await?;
                migrate_pg_to_mysql(src, dst, tables_filter.as_deref(), &out, verbose)
                    .await
                    .map(|summary| summary.warnings.len())
            }
            (a, b) => anyhow::bail!(
                "Unsupported direction: {} → {} (only mysql↔postgres supported)",
                a,
                b
            ),
        }
    })
}

// ─── outcome ──────────────────────────────────────────────────────────────────

/// What a migration did. `warnings` holds everything that did not arrive as it
/// was in the source; each has already been shown by the time it is recorded.
#[derive(Debug, Default)]
struct MigrateSummary {
    tables: usize,
    rows: u64,
    warnings: Vec<String>,
}

impl MigrateSummary {
    fn warn(&mut self, out: &Output, message: String) {
        out.warning(&message);
        self.warnings.push(message);
    }

    /// The last line. A run with warnings does not get to say "Done".
    fn report(&self, out: &Output, elapsed: std::time::Duration) {
        let totals = format!(
            "{} rows, {} tables, {:.1}s",
            fmt_num(self.rows),
            self.tables,
            elapsed.as_secs_f64()
        );
        if self.warnings.is_empty() {
            out.success(&format!("Done: {totals}"));
        } else {
            out.warning(&format!(
                "Finished with {} warning(s): {totals}",
                self.warnings.len()
            ));
        }
    }
}

async fn connect_mysql(config: &DbConfig, ip: &str) -> Result<MySqlPool> {
    let opts = MySqlConnectOptions::new()
        .host(ip)
        .port(3306)
        .username(&config.user)
        .password(&config.password)
        .database(&config.db_name)
        // TLS when the server offers it — MySQL 8 does out of the box — and
        // plain otherwise; the certificate is not checked either way. It is
        // not for secrecy on a local bridge: `caching_sha2_password`, MySQL
        // 8's default, completes a first login only over TLS or with an RSA
        // exchange, and dip is built without the latter. With TLS off, every
        // migration against a freshly started server failed with "RSA auth
        // backend disabled".
        .ssl_mode(MySqlSslMode::Preferred);
    MySqlPool::connect_with(opts)
        .await
        .map_err(|e| anyhow::anyhow!("Cannot connect to MySQL at {ip}: {e}"))
}

async fn connect_pg(config: &DbConfig, ip: &str) -> Result<PgPool> {
    let opts = PgConnectOptions::new()
        .host(ip)
        .port(5432)
        .username(&config.user)
        .password(&config.password)
        .database(&config.db_name)
        .ssl_mode(PgSslMode::Disable);
    PgPool::connect_with(opts)
        .await
        .map_err(|e| anyhow::anyhow!("Cannot connect to PostgreSQL at {ip}: {e}"))
}
