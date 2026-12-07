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

use std::collections::{HashMap, HashSet};

use crate::utils::style::Stylize;
use anyhow::Result;
use futures_util::TryStreamExt;
use sqlx::Row;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlPool, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgPool, PgSslMode};
use time::macros::format_description;
use time::{Date, Month, PrimitiveDateTime, Time};

use crate::db::{DbConfig, detect_by_labels};
use crate::project::ProjectConfig;
use crate::runtime::Runtime;
use crate::utils::output::{Output, make_spinner};
use crate::utils::spinner::Spinner;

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

// ─── MySQL → PostgreSQL ───────────────────────────────────────────────────────

struct MysqlTable {
    name: String,
    cols: Vec<MysqlCol>,
    pk: Vec<String>,
    indexes: Vec<MysqlIdx>,
    fks: Vec<ForeignKey>,
}

async fn migrate_mysql_to_pg(
    src: MySqlPool,
    dst: PgPool,
    src_db: &str,
    filter: Option<&[String]>,
    out: &Output,
    verbose: bool,
) -> Result<MigrateSummary> {
    let mut summary = MigrateSummary::default();

    let names = mysql_get_tables(&src, src_db, filter).await?;
    if names.is_empty() {
        out.warning("No tables found in source database");
        return Ok(summary);
    }
    out.info(&format!("Found {} table(s)", names.len()));

    let mariadb = mysql_is_mariadb(&src).await;

    // Introspect all tables
    let mut tables: Vec<MysqlTable> = Vec::with_capacity(names.len());
    for name in names {
        tables.push(MysqlTable {
            cols: mysql_get_columns(&src, src_db, &name).await?,
            pk: mysql_get_pk(&src, src_db, &name).await?,
            indexes: mysql_get_indexes(&src, src_db, &name).await?,
            fks: mysql_get_fks(&src, src_db, &name).await?,
            name,
        });
    }

    // A table that is already in the target keeps its definition; only one
    // created here is given the source's column defaults.
    let existing: HashSet<String> = pg_get_tables(&dst, None).await?.into_iter().collect();

    // Create tables (no FK constraints yet — added after data)
    for table in &tables {
        let ddl = build_pg_create_table(&table.name, &table.cols, &table.pk);
        if verbose {
            eprintln!("  DDL: {ddl}");
        }
        sqlx::query(audited_sql(&ddl))
            .execute(&dst)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to create table \"{}\": {e}", table.name))?;

        if existing.contains(&table.name) {
            continue;
        }
        // One statement per default: a default the target refuses then costs
        // that default, not the table.
        for col in &table.cols {
            let place = format!("{}.{}", pg_ident(&table.name), pg_ident(&col.name));
            match mysql_default_to_pg(col, mariadb) {
                Ok(None) => {}
                Ok(Some(default)) => {
                    let ddl = format!(
                        "ALTER TABLE {} ALTER COLUMN {} SET DEFAULT {default}",
                        pg_ident(&table.name),
                        pg_ident(&col.name)
                    );
                    if let Err(e) = sqlx::query(audited_sql(&ddl)).execute(&dst).await {
                        summary.warn(out, format!("default of {place} not set: {}", pg_error(&e)));
                    }
                }
                Err(why) => summary.warn(out, format!("default of {place} not migrated: {why}")),
            }
            if col.on_update_now {
                summary.warn(
                    out,
                    format!(
                        "{place}: ON UPDATE CURRENT_TIMESTAMP has no PostgreSQL counterpart, \
                         the column is no longer refreshed when a row changes"
                    ),
                );
            }
        }
    }

    // Foreign keys left by an earlier run would reject rows that are loaded
    // before their parents. They are put back after the data.
    for table in &tables {
        for fk in &table.fks {
            let ddl = format!(
                "ALTER TABLE {} DROP CONSTRAINT IF EXISTS {}",
                pg_ident(&table.name),
                pg_ident(&fk.name)
            );
            sqlx::query(audited_sql(&ddl))
                .execute(&dst)
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "Cannot drop foreign key {} on \"{}\" before reloading it: {}",
                        pg_ident(&fk.name),
                        table.name,
                        pg_error(&e)
                    )
                })?;
        }
    }

    // Empty the target tables (CREATE TABLE IF NOT EXISTS may leave rows from
    // a previous run) — all in one statement and without CASCADE. CASCADE
    // reaches every table with a foreign key to the one named: issued per
    // table, it emptied tables this run had already loaded and tables that
    // were never part of the migration.
    let truncate_sql = format!(
        "TRUNCATE TABLE {} RESTART IDENTITY",
        tables
            .iter()
            .map(|t| pg_ident(&t.name))
            .collect::<Vec<_>>()
            .join(", ")
    );
    sqlx::query(audited_sql(&truncate_sql))
        .execute(&dst)
        .await
        .map_err(|e| {
            let referenced = e
                .as_database_error()
                .is_some_and(|db| db.code().as_deref() == Some("0A000"));
            let hint = if referenced {
                "\n  A table outside this migration references one of them. \
                 Migrate it as well (--tables), or drop that constraint first."
            } else {
                ""
            };
            anyhow::anyhow!("Cannot empty the target tables: {}{hint}", pg_error(&e))
        })?;

    // Stream data table by table
    let start = std::time::Instant::now();

    for table in &tables {
        let pb = make_spinner(&table.name);
        let (count, notes) = transfer_mysql_to_pg(&src, &dst, table, &pb)
            .await
            .inspect_err(|_| pb.abandon())?;
        pb.finish_with_message(format!("{} — {} rows", table.name.green(), fmt_num(count)));
        for note in notes {
            summary.warn(out, note);
        }
        summary.rows += count;
    }
    summary.tables = tables.len();

    // Add indexes
    for table in &tables {
        let present = pg_index_names(&dst, &table.name).await?;
        for idx in &table.indexes {
            let label = format!("index {} on \"{}\"", mysql_ident(&idx.name), table.name);
            if let Some(why) = idx.unsupported() {
                summary.warn(out, format!("{label} not created: {why}"));
                continue;
            }
            // Already there: under this name from an earlier run, or under the
            // source's own name in a schema the application created.
            if present.contains(&pg_index_name(&table.name, &idx.name))
                || present.contains(&idx.name)
            {
                continue;
            }
            let ddl = build_pg_index(&table.name, idx);
            if let Err(e) = sqlx::query(audited_sql(&ddl)).execute(&dst).await {
                summary.warn(out, format!("{label} not created: {}", pg_error(&e)));
            }
        }
    }

    // Reset sequences for serial/auto-increment columns
    for table in &tables {
        for col in &table.cols {
            if col.is_auto_increment {
                let table_regclass = pg_string_literal(&pg_ident(&table.name));
                let col_name = pg_string_literal(&col.name);
                let col_ident = pg_ident(&col.name);
                let table_ident = pg_ident(&table.name);
                let sql = format!(
                    "SELECT setval(\
                       pg_get_serial_sequence({table_regclass}, {col_name}), \
                       COALESCE(MAX({col_ident}), 1), MAX({col_ident}) IS NOT NULL) \
                     FROM {table_ident}"
                );
                if let Err(e) = sqlx::query(audited_sql(&sql)).execute(&dst).await {
                    summary.warn(
                        out,
                        format!(
                            "sequence of {table_ident}.{col_ident} not advanced: {}",
                            pg_error(&e)
                        ),
                    );
                }
            }
        }
    }

    // Add foreign key constraints
    for table in &tables {
        for fk in &table.fks {
            let ddl = build_pg_fk(&table.name, fk);
            if let Err(e) = sqlx::query(audited_sql(&ddl)).execute(&dst).await {
                summary.warn(
                    out,
                    format!(
                        "foreign key {} on \"{}\" not created: {}",
                        pg_ident(&fk.name),
                        table.name,
                        pg_error(&e)
                    ),
                );
            }
        }
    }

    summary.report(out, start.elapsed());
    Ok(summary)
}

// ─── PostgreSQL → MySQL ───────────────────────────────────────────────────────

struct PgTable {
    name: String,
    cols: Vec<PgCol>,
    pk: Vec<String>,
    indexes: Vec<PgIdx>,
    fks: Vec<ForeignKey>,
}

impl PgTable {
    /// Whether MySQL has to hold this column whole in a key: it is in the
    /// primary key, in a UNIQUE index that will be created, or in a foreign
    /// key. A TEXT or BLOB column cannot be such a key at all (error 1170),
    /// and a prefix would change what the key means, so `mysql_column_type`
    /// gives these columns a bounded type instead.
    fn is_keyed(&self, column: &str) -> bool {
        let named = |columns: &[String]| columns.iter().any(|c| c == column);
        named(&self.pk)
            || self
                .indexes
                .iter()
                .any(|idx| idx.is_unique && idx.unsupported().is_none() && named(&idx.columns))
            || self.fks.iter().any(|fk| named(&fk.columns))
    }
}

async fn migrate_pg_to_mysql(
    src: PgPool,
    dst: MySqlPool,
    filter: Option<&[String]>,
    out: &Output,
    verbose: bool,
) -> Result<MigrateSummary> {
    let mut summary = MigrateSummary::default();

    let names = pg_get_tables(&src, filter).await?;
    if names.is_empty() {
        out.warning("No tables found in source database");
        return Ok(summary);
    }
    out.info(&format!("Found {} table(s)", names.len()));

    let mut tables: Vec<PgTable> = Vec::with_capacity(names.len());
    for name in names {
        tables.push(PgTable {
            cols: pg_get_columns(&src, &name).await?,
            pk: pg_get_pk(&src, &name).await?,
            indexes: pg_get_indexes(&src, &name).await?,
            fks: pg_get_fks(&src, &name).await?,
            name,
        });
    }

    // As in the other direction: only a table created here gets the source's
    // defaults, and MODIFY — which restates the whole column — is only ever
    // applied to a column this run defined.
    let existing = mysql_current_tables(&dst).await?;

    // Create tables
    for table in &tables {
        let ddl = build_mysql_create_table(table);
        if verbose {
            eprintln!("  DDL: {ddl}");
        }
        sqlx::query(audited_sql(&ddl))
            .execute(&dst)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to create table `{}`: {e}", table.name))?;

        if existing.contains(&table.name) {
            continue;
        }
        for col in &table.cols {
            let place = format!("{}.{}", mysql_ident(&table.name), mysql_ident(&col.name));
            let in_key = table.is_keyed(&col.name);
            match pg_default_to_mysql(col, &mysql_column_type(col, in_key)) {
                Ok(None) => {}
                Ok(Some(default)) => {
                    let ddl = format!(
                        "ALTER TABLE {} MODIFY COLUMN {} DEFAULT {default}",
                        mysql_ident(&table.name),
                        mysql_column_def(col, in_key)
                    );
                    if let Err(e) = sqlx::query(audited_sql(&ddl)).execute(&dst).await {
                        summary.warn(out, format!("default of {place} not set: {e}"));
                    }
                }
                Err(why) => summary.warn(out, format!("default of {place} not migrated: {why}")),
            }
        }
    }

    // FOREIGN_KEY_CHECKS belongs to a session. Sent through the pool, the
    // switch, the TRUNCATE and the INSERTs each took whichever connection was
    // free, so the setting covered none of them. One connection carries all.
    let mut conn = dst.acquire().await?;
    sqlx::query("SET FOREIGN_KEY_CHECKS=0")
        .execute(&mut *conn)
        .await
        .map_err(|e| anyhow::anyhow!("Cannot suspend foreign key checks in MySQL: {e}"))?;

    // Stream data
    let start = std::time::Instant::now();

    let loaded: Result<()> = async {
        for table in &tables {
            let pb = make_spinner(&table.name);
            let count = transfer_pg_to_mysql(&src, &mut conn, table, &pb)
                .await
                .inspect_err(|_| pb.abandon())?;
            pb.finish_with_message(format!("{} — {} rows", table.name.green(), fmt_num(count)));
            summary.rows += count;
        }
        Ok(())
    }
    .await;

    // Also after a failed load: the connection goes back to the pool.
    let restored = sqlx::query("SET FOREIGN_KEY_CHECKS=1")
        .execute(&mut *conn)
        .await;
    loaded?;
    restored.map_err(|e| anyhow::anyhow!("Cannot restore foreign key checks in MySQL: {e}"))?;
    drop(conn);
    summary.tables = tables.len();

    let db = mysql_current_db(&dst).await?;

    // Add indexes
    for table in &tables {
        let present = mysql_get_indexes(&dst, &db, &table.name).await?;
        for idx in &table.indexes {
            let label = format!("index {} on `{}`", pg_ident(&idx.name), table.name);
            if let Some(why) = idx.unsupported() {
                summary.warn(out, format!("{label} not created: {why}"));
                continue;
            }
            // Already there: under this name from an earlier run, or as an
            // index over the same columns in a schema the application created
            // (a UNIQUE one serves for a plain one too).
            if present.iter().any(|p| {
                p.name == idx.name || (p.columns == idx.columns && (p.is_unique || !idx.is_unique))
            }) {
                continue;
            }
            let ddl = build_mysql_index(table, idx);
            if verbose {
                eprintln!("  DDL: {ddl}");
            }
            match sqlx::query(audited_sql(&ddl)).execute(&dst).await {
                Ok(_) if idx.has_include => summary.warn(
                    out,
                    format!(
                        "{label} created without its INCLUDE columns, which MySQL has no place for"
                    ),
                ),
                Ok(_) => {}
                Err(e) => summary.warn(out, format!("{label} not created: {e}")),
            }
        }
    }

    // Add foreign keys: after the indexes, since MySQL wants the columns a
    // key references indexed, and over a connection that checks them, so a
    // key the copied rows do not satisfy is refused rather than accepted
    // unchecked.
    let fk_names = mysql_fk_names(&tables);
    for table in &tables {
        let present = mysql_get_fks(&dst, &db, &table.name).await?;
        for fk in &table.fks {
            let name = &fk_names[&(table.name.clone(), fk.name.clone())];
            let label = format!("foreign key {} on `{}`", pg_ident(&fk.name), table.name);
            // Already there: from an earlier run, or in the application's own
            // schema under a name of its own.
            if present.iter().any(|p| {
                &p.name == name
                    || (p.columns == fk.columns
                        && p.ref_table == fk.ref_table
                        && p.ref_columns == fk.ref_columns)
            }) {
                continue;
            }
            let (ddl, left_out) = build_mysql_fk(&table.name, name, fk);
            if verbose {
                eprintln!("  DDL: {ddl}");
            }
            match sqlx::query(audited_sql(&ddl)).execute(&dst).await {
                Ok(_) => {
                    for rule in left_out {
                        summary.warn(out, format!("{label}: {rule}"));
                    }
                }
                Err(e) => summary.warn(out, format!("{label} not created: {e}")),
            }
        }
    }

    summary.report(out, start.elapsed());
    Ok(summary)
}

// ─── MySQL schema introspection ───────────────────────────────────────────────

#[derive(Debug)]
struct MysqlCol {
    name: String,
    column_type: String, // raw type: "varchar(255)", "tinyint(1)", "int unsigned"
    is_nullable: bool,
    is_auto_increment: bool,
    /// `COLUMN_DEFAULT` as the server reports it; `None` for no default.
    default: Option<String>,
    /// MySQL 8 marks an expression default (`CURRENT_TIMESTAMP`, `(uuid())`)
    /// with `DEFAULT_GENERATED`; without it the default is a plain value.
    default_is_expression: bool,
    /// `ON UPDATE CURRENT_TIMESTAMP`: MySQL refreshes the column itself.
    on_update_now: bool,
}

#[derive(Debug)]
struct MysqlIdx {
    name: String,
    columns: Vec<String>,
    is_unique: bool,
    /// `INDEX_TYPE`: BTREE, HASH, FULLTEXT, SPATIAL.
    kind: String,
}

impl MysqlIdx {
    /// Why PostgreSQL cannot be given this index as a plain column index.
    fn unsupported(&self) -> Option<&'static str> {
        if self.kind.eq_ignore_ascii_case("FULLTEXT") {
            Some("a FULLTEXT index has no direct PostgreSQL equivalent")
        } else if self.kind.eq_ignore_ascii_case("SPATIAL") {
            Some("a SPATIAL index has no direct PostgreSQL equivalent")
        } else if self.columns.iter().any(String::is_empty) {
            // A functional key part has an expression where the column name is.
            Some("an index on an expression has to be recreated by hand")
        } else {
            None
        }
    }
}

/// A foreign key, read from either server.
#[derive(Debug, PartialEq)]
struct ForeignKey {
    name: String,
    columns: Vec<String>,
    ref_table: String,
    ref_columns: Vec<String>,
    /// As MySQL's `UPDATE_RULE` / `DELETE_RULE` spell them: CASCADE,
    /// SET NULL, SET DEFAULT, RESTRICT or NO ACTION. PostgreSQL's one-letter
    /// codes are translated on the way in (`pg_fk_rule`).
    on_update: String,
    on_delete: String,
}

/// A single column of a foreign key: one row of MySQL's `KEY_COLUMN_USAGE`,
/// or of the `pg_constraint` query in `pg_get_fks`.
struct FkColumn {
    constraint: String,
    column: String,
    ref_table: String,
    ref_column: String,
    on_update: String,
    on_delete: String,
}

/// MySQL INFORMATION_SCHEMA columns may come back as VARBINARY (binary collation).
/// Try String first; fall back to bytes → lossy UTF-8.
fn row_str(
    row: &sqlx::mysql::MySqlRow,
    index: impl sqlx::ColumnIndex<sqlx::mysql::MySqlRow> + Copy,
) -> String {
    if let Ok(s) = row.try_get::<String, _>(index) {
        return s;
    }
    row.try_get::<Vec<u8>, _>(index)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

/// Like `row_str`, but keeps SQL NULL apart from the empty string.
fn row_opt_str(
    row: &sqlx::mysql::MySqlRow,
    index: impl sqlx::ColumnIndex<sqlx::mysql::MySqlRow> + Copy,
) -> Option<String> {
    if let Ok(s) = row.try_get::<Option<String>, _>(index) {
        return s;
    }
    row.try_get::<Option<Vec<u8>>, _>(index)
        .ok()
        .flatten()
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// MariaDB reports column defaults in another notation than MySQL (see
/// `mysql_default_to_pg`), so the two have to be told apart.
async fn mysql_is_mariadb(pool: &MySqlPool) -> bool {
    match sqlx::query("SELECT VERSION()").fetch_one(pool).await {
        Ok(row) => row_str(&row, 0).to_lowercase().contains("mariadb"),
        Err(_) => false,
    }
}

async fn mysql_get_tables(
    pool: &MySqlPool,
    db: &str,
    filter: Option<&[String]>,
) -> Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES \
         WHERE TABLE_SCHEMA = ? AND TABLE_TYPE = 'BASE TABLE' ORDER BY TABLE_NAME",
    )
    .bind(db)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .iter()
        .map(|r| row_str(r, 0))
        .filter(|t| !t.is_empty())
        .filter(|t| match filter {
            Some(f) => f.iter().any(|x| x == t),
            None => true,
        })
        .collect())
}

/// The database this pool is connected to.
async fn mysql_current_db(pool: &MySqlPool) -> Result<String> {
    let row = sqlx::query("SELECT DATABASE()").fetch_one(pool).await?;
    Ok(row_str(&row, 0))
}

/// The tables of the database this pool is connected to.
async fn mysql_current_tables(pool: &MySqlPool) -> Result<HashSet<String>> {
    let rows = sqlx::query(
        "SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(|r| row_str(r, 0)).collect())
}

async fn mysql_get_columns(pool: &MySqlPool, db: &str, table: &str) -> Result<Vec<MysqlCol>> {
    let rows = sqlx::query(
        "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, EXTRA, COLUMN_KEY, COLUMN_DEFAULT \
         FROM INFORMATION_SCHEMA.COLUMNS \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
         ORDER BY ORDINAL_POSITION",
    )
    .bind(db)
    .bind(table)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .iter()
        .map(|r| {
            let extra = row_str(r, "EXTRA").to_lowercase();
            let nullable = row_str(r, "IS_NULLABLE");
            MysqlCol {
                name: row_str(r, "COLUMN_NAME"),
                column_type: row_str(r, "COLUMN_TYPE"),
                is_nullable: nullable.eq_ignore_ascii_case("YES"),
                is_auto_increment: extra.contains("auto_increment"),
                default: row_opt_str(r, "COLUMN_DEFAULT"),
                default_is_expression: extra.contains("default_generated"),
                on_update_now: extra.contains("on update"),
            }
        })
        .collect())
}

async fn mysql_get_pk(pool: &MySqlPool, db: &str, table: &str) -> Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT COLUMN_NAME FROM INFORMATION_SCHEMA.COLUMNS \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND COLUMN_KEY = 'PRI' \
         ORDER BY ORDINAL_POSITION",
    )
    .bind(db)
    .bind(table)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| row_str(r, 0))
        .filter(|s| !s.is_empty())
        .collect())
}

async fn mysql_get_indexes(pool: &MySqlPool, db: &str, table: &str) -> Result<Vec<MysqlIdx>> {
    let rows = sqlx::query(
        "SELECT INDEX_NAME, COLUMN_NAME, NON_UNIQUE, SEQ_IN_INDEX, INDEX_TYPE \
         FROM INFORMATION_SCHEMA.STATISTICS \
         WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND INDEX_NAME != 'PRIMARY' \
         ORDER BY INDEX_NAME, SEQ_IN_INDEX",
    )
    .bind(db)
    .bind(table)
    .fetch_all(pool)
    .await?;

    let mut indexes: Vec<MysqlIdx> = vec![];
    for row in &rows {
        let name = row_str(row, "INDEX_NAME");
        let col = row_str(row, "COLUMN_NAME");
        let non_unique: i64 = row.try_get::<i64, _>("NON_UNIQUE").unwrap_or(1);
        if let Some(idx) = indexes.iter_mut().find(|i| i.name == name) {
            idx.columns.push(col);
        } else {
            indexes.push(MysqlIdx {
                name,
                columns: vec![col],
                is_unique: non_unique == 0,
                kind: row_str(row, "INDEX_TYPE"),
            });
        }
    }
    Ok(indexes)
}

async fn mysql_get_fks(pool: &MySqlPool, db: &str, table: &str) -> Result<Vec<ForeignKey>> {
    let rows = sqlx::query(
        "SELECT k.CONSTRAINT_NAME, k.COLUMN_NAME, k.REFERENCED_TABLE_NAME, \
                k.REFERENCED_COLUMN_NAME, r.UPDATE_RULE, r.DELETE_RULE \
         FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE k \
         JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS r \
           ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
          AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
          AND r.TABLE_NAME = k.TABLE_NAME \
         WHERE k.TABLE_SCHEMA = ? AND k.TABLE_NAME = ? AND k.REFERENCED_TABLE_NAME IS NOT NULL \
         ORDER BY k.CONSTRAINT_NAME, k.ORDINAL_POSITION",
    )
    .bind(db)
    .bind(table)
    .fetch_all(pool)
    .await?;

    Ok(group_fk_columns(rows.iter().map(|r| FkColumn {
        constraint: row_str(r, "CONSTRAINT_NAME"),
        column: row_str(r, "COLUMN_NAME"),
        ref_table: row_str(r, "REFERENCED_TABLE_NAME"),
        ref_column: row_str(r, "REFERENCED_COLUMN_NAME"),
        on_update: row_str(r, "UPDATE_RULE"),
        on_delete: row_str(r, "DELETE_RULE"),
    })))
}

/// `KEY_COLUMN_USAGE` has one row per column, so a key over two columns comes
/// as two rows with one name. Taken row by row they became two single-column
/// constraints, neither of which is the key. `rows` come in key order.
fn group_fk_columns(rows: impl Iterator<Item = FkColumn>) -> Vec<ForeignKey> {
    let mut fks: Vec<ForeignKey> = vec![];
    for row in rows {
        match fks.iter_mut().find(|fk| fk.name == row.constraint) {
            Some(fk) => {
                fk.columns.push(row.column);
                fk.ref_columns.push(row.ref_column);
            }
            None => fks.push(ForeignKey {
                name: row.constraint,
                columns: vec![row.column],
                ref_table: row.ref_table,
                ref_columns: vec![row.ref_column],
                on_update: row.on_update,
                on_delete: row.on_delete,
            }),
        }
    }
    fks
}

// ─── PostgreSQL schema introspection ─────────────────────────────────────────

#[derive(Debug)]
struct PgCol {
    name: String,
    data_type: String, // from information_schema: "integer", "character varying", etc.
    /// Length of a character type, and of `bit`/`bit varying`.
    char_max_len: Option<i32>,
    numeric_precision: Option<i32>,
    numeric_scale: Option<i32>,
    /// Fractional-second digits of a time or timestamp type.
    datetime_precision: Option<i32>,
    is_nullable: bool,
    /// `serial` (a `nextval` default) or an identity column.
    is_serial: bool,
    /// `column_default` as PostgreSQL prints it, e.g. `'draft'::character varying`.
    default: Option<String>,
}

async fn pg_get_tables(pool: &PgPool, filter: Option<&[String]>) -> Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT table_name FROM information_schema.tables \
         WHERE table_schema = 'public' AND table_type = 'BASE TABLE' ORDER BY table_name",
    )
    .fetch_all(pool)
    .await?;

    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<String, _>(0).ok())
        .filter(|t| !t.is_empty())
        .filter(|t| match filter {
            Some(f) => f.iter().any(|x| x == t),
            None => true,
        })
        .collect())
}

async fn pg_get_pk(pool: &PgPool, table: &str) -> Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT kcu.column_name \
         FROM information_schema.table_constraints tc \
         JOIN information_schema.key_column_usage kcu \
           ON tc.constraint_name = kcu.constraint_name \
          AND tc.table_schema = kcu.table_schema \
         WHERE tc.table_schema = 'public' AND tc.table_name = $1 \
           AND tc.constraint_type = 'PRIMARY KEY' \
         ORDER BY kcu.ordinal_position",
    )
    .bind(table)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<String, _>(0).ok())
        .filter(|s| !s.is_empty())
        .collect())
}

async fn pg_get_columns(pool: &PgPool, table: &str) -> Result<Vec<PgCol>> {
    let rows = sqlx::query(
        "SELECT column_name, data_type, character_maximum_length, \
                numeric_precision, numeric_scale, datetime_precision, \
                is_nullable, column_default, is_identity \
         FROM information_schema.columns \
         WHERE table_schema = 'public' AND table_name = $1 \
         ORDER BY ordinal_position",
    )
    .bind(table)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .iter()
        .map(|r| {
            let name: String = r.try_get("column_name").unwrap_or_default();
            let nullable: String = r.try_get("is_nullable").unwrap_or_default();
            let identity: String = r.try_get("is_identity").unwrap_or_default();
            let default: Option<String> = r
                .try_get::<Option<String>, _>("column_default")
                .unwrap_or(None);
            // An identity column (`GENERATED … AS IDENTITY`) has no default at
            // all; it says what it is in `is_identity`.
            let is_serial = identity.eq_ignore_ascii_case("YES")
                || default.as_deref().is_some_and(|d| d.contains("nextval("));
            PgCol {
                name,
                data_type: r.try_get("data_type").unwrap_or_default(),
                char_max_len: r
                    .try_get::<Option<i32>, _>("character_maximum_length")
                    .unwrap_or(None),
                numeric_precision: r
                    .try_get::<Option<i32>, _>("numeric_precision")
                    .unwrap_or(None),
                numeric_scale: r.try_get::<Option<i32>, _>("numeric_scale").unwrap_or(None),
                datetime_precision: r
                    .try_get::<Option<i32>, _>("datetime_precision")
                    .unwrap_or(None),
                is_nullable: nullable.eq_ignore_ascii_case("YES"),
                is_serial,
                default,
            }
        })
        .collect())
}

/// An index of a PostgreSQL table, other than its primary key.
#[derive(Debug, PartialEq)]
struct PgIdx {
    name: String,
    /// The key columns in order. An empty name stands for an expression.
    columns: Vec<String>,
    is_unique: bool,
    /// The access method: btree, hash, gin, gist, brin, spgist.
    method: String,
    /// `WHERE …`: the index covers only some of the rows.
    is_partial: bool,
    /// `INCLUDE (…)`: columns stored in the index without being keys.
    has_include: bool,
}

impl PgIdx {
    /// Why MySQL cannot be given this index as it is.
    fn unsupported(&self) -> Option<String> {
        if self.is_partial {
            // Over every row instead, a UNIQUE one would refuse rows the
            // source holds side by side.
            Some("a partial index (WHERE …) has no MySQL equivalent".to_string())
        } else if !matches!(self.method.as_str(), "btree" | "hash") {
            // HASH is taken as an ordinary index: InnoDB has only B-trees,
            // and one finds every row a hash index finds.
            Some(format!("a {} index has no MySQL equivalent", self.method))
        } else if self.columns.iter().any(String::is_empty) {
            Some("an index on an expression has to be recreated by hand".to_string())
        } else {
            None
        }
    }
}

/// One key column of an index, as `pg_get_indexes` lists them.
struct PgIdxColumn {
    index: String,
    /// Empty for an expression.
    column: String,
    is_unique: bool,
    method: String,
    is_partial: bool,
    has_include: bool,
}

/// The query lists an index once per key column; these are put back
/// together here, in key order.
fn group_pg_index_columns(rows: impl Iterator<Item = PgIdxColumn>) -> Vec<PgIdx> {
    let mut indexes: Vec<PgIdx> = vec![];
    for row in rows {
        match indexes.iter_mut().find(|idx| idx.name == row.index) {
            Some(idx) => idx.columns.push(row.column),
            None => indexes.push(PgIdx {
                name: row.index,
                columns: vec![row.column],
                is_unique: row.is_unique,
                method: row.method,
                is_partial: row.is_partial,
                has_include: row.has_include,
            }),
        }
    }
    indexes
}

/// The indexes of one table, except its primary key. `information_schema`
/// has no indexes, so this reads the catalog.
async fn pg_get_indexes(pool: &PgPool, table: &str) -> Result<Vec<PgIdx>> {
    let rows = sqlx::query(
        "SELECT i.relname::text AS index_name, \
                COALESCE(a.attname::text, '') AS column_name, \
                ix.indisunique AS is_unique, \
                am.amname::text AS method, \
                (ix.indpred IS NOT NULL) AS is_partial, \
                (ix.indnatts > ix.indnkeyatts) AS has_include \
         FROM pg_index ix \
         JOIN pg_class t ON t.oid = ix.indrelid \
         JOIN pg_namespace n ON n.oid = t.relnamespace \
         JOIN pg_class i ON i.oid = ix.indexrelid \
         JOIN pg_am am ON am.oid = i.relam \
         CROSS JOIN LATERAL unnest(ix.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) \
         LEFT JOIN pg_attribute a \
           ON a.attrelid = t.oid AND a.attnum = k.attnum AND k.attnum > 0 \
         WHERE n.nspname = 'public' AND t.relname = $1 \
           AND NOT ix.indisprimary AND ix.indisvalid AND k.ord <= ix.indnkeyatts \
         ORDER BY i.relname, k.ord",
    )
    .bind(table)
    .fetch_all(pool)
    .await?;

    let columns = rows
        .iter()
        .map(|r| {
            Ok(PgIdxColumn {
                index: r.try_get("index_name")?,
                column: r.try_get("column_name")?,
                is_unique: r.try_get("is_unique")?,
                method: r.try_get("method")?,
                is_partial: r.try_get("is_partial")?,
                has_include: r.try_get("has_include")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(group_pg_index_columns(columns.into_iter()))
}

/// The foreign keys of one table, a row per column in key order.
async fn pg_get_fks(pool: &PgPool, table: &str) -> Result<Vec<ForeignKey>> {
    let rows = sqlx::query(
        "SELECT con.conname::text AS constraint_name, \
                a.attname::text AS column_name, \
                ref.relname::text AS ref_table, \
                fa.attname::text AS ref_column, \
                con.confupdtype::text AS on_update, \
                con.confdeltype::text AS on_delete \
         FROM pg_constraint con \
         JOIN pg_class t ON t.oid = con.conrelid \
         JOIN pg_namespace n ON n.oid = t.relnamespace \
         JOIN pg_class ref ON ref.oid = con.confrelid \
         CROSS JOIN LATERAL unnest(con.conkey, con.confkey) \
           WITH ORDINALITY AS k(attnum, refattnum, ord) \
         JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum \
         JOIN pg_attribute fa ON fa.attrelid = con.confrelid AND fa.attnum = k.refattnum \
         WHERE con.contype = 'f' AND n.nspname = 'public' AND t.relname = $1 \
         ORDER BY con.conname, k.ord",
    )
    .bind(table)
    .fetch_all(pool)
    .await?;

    let columns = rows
        .iter()
        .map(|r| {
            Ok(FkColumn {
                constraint: r.try_get("constraint_name")?,
                column: r.try_get("column_name")?,
                ref_table: r.try_get("ref_table")?,
                ref_column: r.try_get("ref_column")?,
                on_update: pg_fk_rule(&r.try_get::<String, _>("on_update")?),
                on_delete: pg_fk_rule(&r.try_get::<String, _>("on_delete")?),
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    Ok(group_fk_columns(columns.into_iter()))
}

/// `pg_constraint.confupdtype`/`confdeltype` as the words MySQL uses.
fn pg_fk_rule(code: &str) -> String {
    match code {
        "c" => "CASCADE",
        "n" => "SET NULL",
        "d" => "SET DEFAULT",
        "r" => "RESTRICT",
        _ => "NO ACTION",
    }
    .to_string()
}

/// Names of the indexes on one table of the target.
async fn pg_index_names(pool: &PgPool, table: &str) -> Result<HashSet<String>> {
    let rows = sqlx::query(
        "SELECT indexname::text FROM pg_indexes \
         WHERE schemaname = 'public' AND tablename = $1",
    )
    .bind(table)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .filter_map(|r| r.try_get::<String, _>(0).ok())
        .collect())
}

// ─── DDL builders ─────────────────────────────────────────────────────────────

/// `int unsigned` → `int`, `varchar(255)` → `varchar`, `DECIMAL(10,2)` → `decimal`.
fn mysql_base_type(column_type: &str) -> String {
    let without_paren = column_type
        .find('(')
        .map(|i| &column_type[..i])
        .unwrap_or(column_type);
    without_paren
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase()
}

/// MySQL's spatial types. They are copied as WKT text.
const MYSQL_GEOMETRY_TYPES: [&str; 9] = [
    "geometry",
    "point",
    "linestring",
    "polygon",
    "multipoint",
    "multilinestring",
    "multipolygon",
    "geometrycollection",
    "geomcollection",
];

fn mysql_type_to_pg(col: &MysqlCol) -> String {
    let ct = col.column_type.as_str();

    // Boolean special case
    if ct == "tinyint(1)" {
        return "BOOLEAN".to_string();
    }

    let base = mysql_base_type(ct);
    let unsigned = ct.contains("unsigned");

    // The integers. An unsigned type takes the next wider signed one, except
    // BIGINT UNSIGNED: it stays BIGINT, the type every key that references it
    // has too. (It used to be NUMERIC(20,0) — but BIGSERIAL when it was the
    // auto-increment key, and PostgreSQL will not build a foreign key from a
    // numeric column to a bigint one, which is the id/foreign-id pair of every
    // Laravel schema.) A value above 2^63-1 is refused by name when copied.
    let integer = match base.as_str() {
        "tinyint" => Some("SMALLINT"),
        "smallint" if unsigned => Some("INTEGER"),
        "smallint" => Some("SMALLINT"),
        "mediumint" | "int" | "integer" if unsigned => Some("BIGINT"),
        "mediumint" | "int" | "integer" => Some("INTEGER"),
        "bigint" => Some("BIGINT"),
        _ => None,
    };
    if let Some(integer) = integer {
        // Auto-increment → serial, as wide as the column would otherwise be
        return match (col.is_auto_increment, integer) {
            (true, "BIGINT") => "BIGSERIAL",
            (true, _) => "SERIAL",
            (false, plain) => plain,
        }
        .to_string();
    }

    // Preserve (p,s) for decimal / bit / char / varchar
    let paren_part: Option<&str> = ct.find('(').zip(ct.find(')')).map(|(s, e)| &ct[s..=e]);

    match base.as_str() {
        "float" => "REAL".to_string(),
        "double" | "real" => "DOUBLE PRECISION".to_string(),
        "decimal" | "numeric" => paren_part
            .map(|p| format!("NUMERIC{p}"))
            .unwrap_or_else(|| "NUMERIC".to_string()),
        "char" => paren_part
            .map(|p| format!("CHAR{p}"))
            .unwrap_or_else(|| "CHAR".to_string()),
        "varchar" => paren_part
            .map(|p| format!("VARCHAR{p}"))
            .unwrap_or_else(|| "TEXT".to_string()),
        "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set" => "TEXT".to_string(),
        "tinyblob" | "blob" | "mediumblob" | "longblob" | "binary" | "varbinary" => {
            "BYTEA".to_string()
        }
        "bit" => paren_part
            .map(|p| format!("BIT{p}"))
            .unwrap_or_else(|| "BIT".to_string()),
        "date" => "DATE".to_string(),
        "time" => "TIME".to_string(),
        "datetime" => "TIMESTAMP".to_string(),
        "timestamp" => "TIMESTAMPTZ".to_string(),
        "year" => "SMALLINT".to_string(),
        "json" => "JSONB".to_string(),
        _ => "TEXT".to_string(),
    }
}

/// How a MySQL column is read. Most are selected as they are and decoded by
/// their own type. The rest are asked for as text, because the driver's
/// decoding loses something: a DECIMAL beyond 96 bits, a zero date (reported
/// as NULL), a TIME that is a duration, BIT and spatial values (not decodable
/// at all). Text carries every one of them exactly or fails by name.
fn mysql_select_expr(col: &MysqlCol) -> String {
    let ident = mysql_ident(&col.name);
    let base = mysql_base_type(&col.column_type);
    match base.as_str() {
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "float"
        | "double" | "real" | "year" | "varchar" | "char" | "tinytext" | "text" | "mediumtext"
        | "longtext" | "enum" | "set" | "json" | "tinyblob" | "blob" | "mediumblob"
        | "longblob" | "binary" | "varbinary" => ident,
        "bit" => format!(
            "LPAD(BIN({ident}), {}, '0')",
            mysql_bit_width(&col.column_type)
        ),
        geometry if MYSQL_GEOMETRY_TYPES.contains(&geometry) => format!("ST_AsText({ident})"),
        // decimal, date, time, datetime, timestamp — and any type not known here
        _ => format!("CAST({ident} AS CHAR)"),
    }
}

/// `bit(8)` → 8. A bare `bit` is one bit.
fn mysql_bit_width(column_type: &str) -> u32 {
    column_type
        .find('(')
        .zip(column_type.find(')'))
        .and_then(|(open, close)| column_type[open + 1..close].trim().parse().ok())
        .unwrap_or(1)
}

/// The column's default as a PostgreSQL expression. `Ok(None)`: it has none.
/// `Err`: it has one that does not translate, with the reason.
///
/// MySQL 8 reports a plain default bare (`draft`, `5`) and flags an expression
/// (`CURRENT_TIMESTAMP`, `uuid()`) with `DEFAULT_GENERATED`. MariaDB reports
/// SQL: a string quoted (`'draft'`), no default as the word `NULL`, and
/// `current_timestamp()`.
fn mysql_default_to_pg(col: &MysqlCol, mariadb: bool) -> Result<Option<String>, String> {
    let Some(raw) = col.default.as_deref() else {
        return Ok(None);
    };
    if col.is_auto_increment {
        return Ok(None);
    }
    let untranslatable = || Err(format!("`{raw}` has no PostgreSQL translation"));

    let literal: Option<String> = if mariadb {
        if raw.eq_ignore_ascii_case("NULL") {
            return Ok(None);
        }
        match mariadb_quoted(raw) {
            Some(text) => Some(text),
            None if is_plain_number(raw) => Some(raw.to_string()),
            None => None,
        }
    } else if col.default_is_expression {
        None
    } else {
        Some(raw.to_string())
    };

    let Some(value) = literal else {
        return if is_current_timestamp(raw) {
            Ok(Some("CURRENT_TIMESTAMP".to_string()))
        } else {
            untranslatable()
        };
    };

    if col.column_type == "tinyint(1)" {
        return match value.as_str() {
            "0" => Ok(Some("FALSE".to_string())),
            "1" => Ok(Some("TRUE".to_string())),
            _ => untranslatable(),
        };
    }

    match mysql_base_type(&col.column_type).as_str() {
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "float"
        | "double" | "real" | "decimal" | "numeric" | "year" => {
            if is_plain_number(&value) {
                Ok(Some(value))
            } else {
                untranslatable()
            }
        }
        "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set" => {
            Ok(Some(pg_string_literal(&value)))
        }
        "date" | "time" | "datetime" | "timestamp" => {
            // MySQL 5.7 reports CURRENT_TIMESTAMP without flagging it.
            if is_current_timestamp(&value) {
                Ok(Some("CURRENT_TIMESTAMP".to_string()))
            } else if is_zero_date(&value) {
                Err(format!(
                    "the zero date `{raw}` does not exist in PostgreSQL"
                ))
            } else {
                Ok(Some(pg_string_literal(&value)))
            }
        }
        "bit" => match value.strip_prefix("b'").and_then(|v| v.strip_suffix('\'')) {
            Some(bits) if is_bit_string(bits) => Ok(Some(format!("B'{bits}'"))),
            _ => untranslatable(),
        },
        _ => untranslatable(),
    }
}

/// The text of a MariaDB string default, `'it\'s'` → `it's`; `None` if `raw`
/// is not one quoted string.
fn mariadb_quoted(raw: &str) -> Option<String> {
    let mut chars = raw.strip_prefix('\'')?.chars().peekable();
    let mut text = String::new();
    loop {
        match chars.next()? {
            '\\' => text.push(chars.next()?),
            '\'' if chars.peek() == Some(&'\'') => {
                chars.next();
                text.push('\'');
            }
            '\'' => break,
            c => text.push(c),
        }
    }
    chars.next().is_none().then_some(text)
}

/// `CURRENT_TIMESTAMP`, `current_timestamp()`, `now()`, `CURRENT_TIMESTAMP(6)`
/// and the other spellings of "the time of the insert" in either server.
fn is_current_timestamp(expr: &str) -> bool {
    let expr = expr.trim().to_ascii_lowercase();
    let name = match expr.split_once('(') {
        Some((name, args)) => match args.strip_suffix(')') {
            Some(precision) if precision.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => return false,
        },
        None => expr.as_str(),
    };
    matches!(
        name,
        "current_timestamp"
            | "now"
            | "localtimestamp"
            | "transaction_timestamp"
            | "statement_timestamp"
            | "clock_timestamp"
    )
}

fn pg_type_to_mysql(col: &PgCol) -> String {
    if col.is_serial {
        return match col.data_type.as_str() {
            "bigint" => "BIGINT AUTO_INCREMENT".to_string(),
            _ => "INT AUTO_INCREMENT".to_string(),
        };
    }

    // Fractional seconds: PostgreSQL keeps six digits unless told otherwise,
    // MySQL none unless told otherwise — and rounds what does not fit, which
    // moved `23:59:59.6` into the next day.
    let fraction = match col.datetime_precision.unwrap_or(6).clamp(0, 6) {
        0 => String::new(),
        digits => format!("({digits})"),
    };

    match col.data_type.as_str() {
        "boolean" => "TINYINT(1)".to_string(),
        "smallint" => "SMALLINT".to_string(),
        "integer" | "int" => "INT".to_string(),
        "bigint" => "BIGINT".to_string(),
        "real" => "FLOAT".to_string(),
        "double precision" => "DOUBLE".to_string(),
        "numeric" | "decimal" => match (col.numeric_precision, col.numeric_scale) {
            (Some(p), Some(s)) => format!("DECIMAL({},{})", p.min(65), s.min(30)),
            (Some(p), None) => format!("DECIMAL({})", p.min(65)),
            // An unconstrained numeric holds any number. Bare DECIMAL is
            // DECIMAL(10,0) in MySQL, which rounded 19.99 to 20; this is the
            // widest MySQL has.
            _ => "DECIMAL(65,30)".to_string(),
        },
        "character" | "char" => col
            .char_max_len
            .map(|n| format!("CHAR({n})"))
            .unwrap_or_else(|| "CHAR(1)".to_string()),
        "character varying" => col
            .char_max_len
            .map(|n| format!("VARCHAR({n})"))
            .unwrap_or_else(|| "LONGTEXT".to_string()),
        "text" => "LONGTEXT".to_string(),
        "bytea" => "LONGBLOB".to_string(),
        "date" => "DATE".to_string(),
        // A time with a zone is read at UTC, like a timestamp with one.
        "time without time zone" | "time with time zone" => format!("TIME{fraction}"),
        "timestamp without time zone" => format!("DATETIME{fraction}"),
        "timestamp with time zone" => format!("DATETIME{fraction}"), // TZ info dropped
        "json" | "jsonb" => "JSON".to_string(),
        "uuid" => "CHAR(36)".to_string(),
        "bit" | "bit varying" => match pg_bit_width(col) {
            Some(width) => format!("BIT({width})"),
            None => "LONGTEXT".to_string(), // the bits, as a string of 0 and 1
        },
        "ARRAY" => "LONGTEXT".to_string(), // JSON-encoded
        _ => "LONGTEXT".to_string(),
    }
}

/// The type a column is created with. In a key MySQL takes no TEXT or BLOB —
/// error 1170, "used in key specification without a key length" — so there an
/// unbounded type becomes a bounded one that a key can hold (`in_key`, see
/// `PgTable::is_keyed`).
fn mysql_column_type(col: &PgCol, in_key: bool) -> String {
    let mapped = pg_type_to_mysql(col);
    match (in_key, mapped.as_str()) {
        (true, "LONGTEXT") => "VARCHAR(255)".to_string(),
        (true, "LONGBLOB") => "VARBINARY(255)".to_string(),
        _ => mapped,
    }
}

/// The width of a bit column, when MySQL has a BIT that wide (1 to 64).
fn pg_bit_width(col: &PgCol) -> Option<i32> {
    col.char_max_len.filter(|width| (1..=64).contains(width))
}

/// How a PostgreSQL column is read: by its own type where the driver has one,
/// as text otherwise — numeric (exact at any size), uuid, enums, inet,
/// interval, bit strings and whatever else. An array is asked for as JSON.
fn pg_select_expr(col: &PgCol) -> String {
    let ident = pg_ident(&col.name);
    match col.data_type.as_str() {
        "boolean"
        | "smallint"
        | "integer"
        | "int"
        | "bigint"
        | "real"
        | "double precision"
        | "character"
        | "character varying"
        | "text"
        | "bytea"
        | "date"
        | "time without time zone"
        | "timestamp without time zone"
        | "timestamp with time zone"
        | "json"
        | "jsonb" => ident,
        // MySQL's TIME has no zone: the time of day at UTC, as for timestamptz.
        "time with time zone" => format!("({ident} AT TIME ZONE 'UTC')::time"),
        "ARRAY" => format!("to_json({ident})::text"),
        // The one type whose cast to text is not what it prints as: the cast
        // never leaves out the netmask, so a plain address would arrive as
        // `10.0.0.1/32`.
        "inet" => format!("abbrev({ident})"),
        _ => format!("{ident}::text"),
    }
}

/// The column's default as a MySQL expression, for a column of `mysql_type`.
/// `Ok(None)`: it has none. `Err`: it has one that does not translate.
///
/// PostgreSQL prints a default as an expression: `0`, `true`, `now()`,
/// `'draft'::character varying`, `'-1'::integer`, `gen_random_uuid()`.
fn pg_default_to_mysql(col: &PgCol, mysql_type: &str) -> Result<Option<String>, String> {
    let Some(raw) = col.default.as_deref().map(str::trim) else {
        return Ok(None);
    };
    if col.is_serial || raw.is_empty() {
        return Ok(None);
    }
    let untranslatable = || Err(format!("`{raw}` has no MySQL translation"));

    // TEXT, BLOB and JSON columns take a default only as an expression.
    let expression_only = ["LONGTEXT", "LONGBLOB", "JSON"].contains(&mysql_type);
    let quoted = |text: &str| {
        let literal = format!("'{}'", mysql_escape_str(text));
        if expression_only {
            format!("({literal})")
        } else {
            literal
        }
    };

    if let Some(text) = pg_quoted_literal(raw) {
        return match col.data_type.as_str() {
            "smallint" | "integer" | "int" | "bigint" | "real" | "double precision" | "numeric"
            | "decimal" => {
                if is_plain_number(&text) {
                    Ok(Some(text))
                } else {
                    untranslatable()
                }
            }
            "boolean" => match text.as_str() {
                "t" | "true" => Ok(Some("1".to_string())),
                "f" | "false" => Ok(Some("0".to_string())),
                _ => untranslatable(),
            },
            "bit" | "bit varying" if mysql_type.starts_with("BIT") && is_bit_string(&text) => {
                Ok(Some(format!("b'{text}'")))
            }
            // An array literal is `{a,b}`; the column is copied as JSON.
            "bytea" | "ARRAY" | "bit" | "bit varying" => untranslatable(),
            _ => Ok(Some(quoted(&text))),
        };
    }

    let numeric = matches!(
        col.data_type.as_str(),
        "smallint"
            | "integer"
            | "int"
            | "bigint"
            | "real"
            | "double precision"
            | "numeric"
            | "decimal"
    );
    let timestamp = matches!(
        col.data_type.as_str(),
        "timestamp without time zone" | "timestamp with time zone"
    );
    match raw.to_ascii_lowercase().as_str() {
        _ if numeric && is_plain_number(raw) => Ok(Some(raw.to_string())),
        "true" if col.data_type == "boolean" => Ok(Some("1".to_string())),
        "false" if col.data_type == "boolean" => Ok(Some("0".to_string())),
        // MySQL wants the default's precision to be the column's.
        _ if timestamp && is_current_timestamp(raw) => Ok(Some(format!(
            "CURRENT_TIMESTAMP{}",
            mysql_type.strip_prefix("DATETIME").unwrap_or("")
        ))),
        _ => untranslatable(),
    }
}

/// The text of a PostgreSQL string constant, alone or under one type cast:
/// `'it''s'::text` → `it's`. `None` for anything else, including the `E'…'`
/// form PostgreSQL uses for a string with backslashes.
fn pg_quoted_literal(raw: &str) -> Option<String> {
    let mut chars = raw.strip_prefix('\'')?.chars().peekable();
    let mut text = String::new();
    loop {
        match chars.next()? {
            '\'' if chars.peek() == Some(&'\'') => {
                chars.next();
                text.push('\'');
            }
            '\'' => break,
            c => text.push(c),
        }
    }
    let rest: String = chars.collect();
    let only_a_cast = rest.is_empty()
        || rest.strip_prefix("::").is_some_and(|ty| {
            !ty.is_empty()
                && ty
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || " _()[],.\"".contains(c))
        });
    only_a_cast.then_some(text)
}

fn build_pg_create_table(table: &str, cols: &[MysqlCol], pk: &[String]) -> String {
    let mut lines = vec![];
    for col in cols {
        let pg_type = mysql_type_to_pg(col);
        let null_part = if col.is_nullable { "" } else { " NOT NULL" };
        lines.push(format!(
            "  {} {}{}",
            pg_ident(&col.name),
            pg_type,
            null_part
        ));
    }
    if !pk.is_empty() {
        let pk_cols = pk
            .iter()
            .map(|c| pg_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("  PRIMARY KEY ({pk_cols})"));
    }
    format!(
        "CREATE TABLE IF NOT EXISTS {} (\n{}\n)",
        pg_ident(table),
        lines.join(",\n")
    )
}

/// `` `name` TYPE [NOT NULL] `` — a column as CREATE TABLE and MODIFY state it.
fn mysql_column_def(col: &PgCol, in_key: bool) -> String {
    let null_part = if col.is_nullable { "" } else { " NOT NULL" };
    format!(
        "{} {}{}",
        mysql_ident(&col.name),
        mysql_column_type(col, in_key),
        null_part
    )
}

fn build_mysql_create_table(table: &PgTable) -> String {
    let mut lines = vec![];
    for col in &table.cols {
        lines.push(format!(
            "  {}",
            mysql_column_def(col, table.is_keyed(&col.name))
        ));
    }
    if !table.pk.is_empty() {
        let pk_cols = table
            .pk
            .iter()
            .map(|c| mysql_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("  PRIMARY KEY ({pk_cols})"));
    }
    format!(
        "CREATE TABLE IF NOT EXISTS {} (\n{}\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4",
        mysql_ident(&table.name),
        lines.join(",\n")
    )
}

/// The prefix, in characters (bytes for a BLOB), of a TEXT or BLOB column in
/// a plain MySQL index — which cannot hold such a column whole. InnoDB keys
/// take at most 3072 bytes and a utf8mb4 character up to four: 191 characters
/// is 764 bytes, so four such columns still fit in one index. A prefix finds
/// the same rows, only less selectively, so a plain index loses nothing by it.
/// A UNIQUE index would: it would be unique over the prefix alone and refuse
/// rows the source holds. Its columns get a bounded type instead.
const MYSQL_TEXT_PREFIX: u32 = 191;

fn build_mysql_index(table: &PgTable, idx: &PgIdx) -> String {
    let unique = if idx.is_unique { "UNIQUE " } else { "" };
    let parts = idx
        .columns
        .iter()
        .map(|name| {
            let unbounded = table
                .cols
                .iter()
                .find(|c| &c.name == name)
                .is_some_and(|c| {
                    matches!(
                        mysql_column_type(c, table.is_keyed(name)).as_str(),
                        "LONGTEXT" | "LONGBLOB"
                    )
                });
            if unbounded {
                format!("{}({MYSQL_TEXT_PREFIX})", mysql_ident(name))
            } else {
                mysql_ident(name)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE {unique}INDEX {} ON {} ({parts})",
        mysql_ident(&idx.name),
        mysql_ident(&table.name)
    )
}

/// MySQL's limit for an identifier, in characters. Counted here in bytes,
/// which are never fewer.
const MYSQL_IDENT_MAX: usize = 64;

/// The name each foreign key gets in MySQL, by (table, name in PostgreSQL).
/// PostgreSQL names a constraint within its table, MySQL a foreign key within
/// the database: `fk_user` on two tables is one name there, and the second
/// ADD CONSTRAINT would be refused. Such a name gets its table in front.
fn mysql_fk_names(tables: &[PgTable]) -> HashMap<(String, String), String> {
    let mut uses: HashMap<&str, usize> = HashMap::new();
    for fk in tables.iter().flat_map(|t| &t.fks) {
        *uses.entry(fk.name.as_str()).or_default() += 1;
    }
    tables
        .iter()
        .flat_map(|t| t.fks.iter().map(move |fk| (t, fk)))
        .map(|(table, fk)| {
            let name = if uses[fk.name.as_str()] > 1 {
                format!("{}_{}", table.name, fk.name)
            } else {
                fk.name.clone()
            };
            (
                (table.name.clone(), fk.name.clone()),
                shorten_ident(&name, MYSQL_IDENT_MAX),
            )
        })
        .collect()
}

/// The statement that adds `fk` to `table` in MySQL under `name`, and what of
/// the key had to be left out of it. InnoDB parses SET DEFAULT and then
/// refuses the table that has it; the key is created without that rule
/// rather than not at all. NO ACTION is what a key does unasked.
fn build_mysql_fk(table: &str, name: &str, fk: &ForeignKey) -> (String, Vec<String>) {
    let idents = |names: &[String]| {
        names
            .iter()
            .map(|c| mysql_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut ddl = format!(
        "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
        mysql_ident(table),
        mysql_ident(name),
        idents(&fk.columns),
        mysql_ident(&fk.ref_table),
        idents(&fk.ref_columns)
    );
    let mut left_out = vec![];
    for (event, rule) in [("UPDATE", &fk.on_update), ("DELETE", &fk.on_delete)] {
        let rule = rule.to_ascii_uppercase();
        match rule.as_str() {
            "CASCADE" | "SET NULL" | "RESTRICT" => ddl.push_str(&format!(" ON {event} {rule}")),
            "SET DEFAULT" => left_out.push(format!(
                "ON {event} SET DEFAULT has no InnoDB counterpart, the key was created without it"
            )),
            _ => {}
        }
    }
    (ddl, left_out)
}

/// PostgreSQL's limit for an identifier, in bytes.
const PG_IDENT_MAX: usize = 63;

/// The name an index gets in PostgreSQL. MySQL names an index within its
/// table, PostgreSQL within the schema: `email` on two tables is one name
/// there, and `CREATE INDEX IF NOT EXISTS email` quietly skipped the second —
/// a UNIQUE index included. So the table goes into the name, unless it
/// already leads it (`users_email_unique`).
fn pg_index_name(table: &str, index: &str) -> String {
    if index.starts_with(&format!("{table}_")) {
        shorten_pg_ident(index)
    } else {
        shorten_pg_ident(&format!("{table}_{index}"))
    }
}

/// Fit a name into `PG_IDENT_MAX` bytes. PostgreSQL would cut a longer one
/// itself, and two names that differ only past the cut would become one; the
/// tail is therefore replaced by a hash of the whole name.
fn shorten_pg_ident(name: &str) -> String {
    shorten_ident(name, PG_IDENT_MAX)
}

/// Fit a name into `max` bytes, the tail replaced by a hash of the whole name
/// when it does not.
fn shorten_ident(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.to_string();
    }
    // FNV-1a
    let hash = name.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    let mut cut = max - 9;
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}_{hash:08x}", &name[..cut])
}

fn build_pg_index(table: &str, idx: &MysqlIdx) -> String {
    let unique = if idx.is_unique { "UNIQUE " } else { "" };
    let cols = idx
        .columns
        .iter()
        .map(|c| pg_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "CREATE {}INDEX {} ON {} ({})",
        unique,
        pg_ident(&pg_index_name(table, &idx.name)),
        pg_ident(table),
        cols
    )
}

fn build_pg_fk(table: &str, fk: &ForeignKey) -> String {
    let idents = |names: &[String]| {
        names
            .iter()
            .map(|c| pg_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut ddl = format!(
        "ALTER TABLE {} ADD CONSTRAINT {} \
         FOREIGN KEY ({}) REFERENCES {} ({})",
        pg_ident(table),
        pg_ident(&fk.name),
        idents(&fk.columns),
        pg_ident(&fk.ref_table),
        idents(&fk.ref_columns)
    );
    for (event, rule) in [("UPDATE", &fk.on_update), ("DELETE", &fk.on_delete)] {
        // NO ACTION is what a key does unasked. Only rules both servers know
        // are passed on.
        let rule = rule.to_ascii_uppercase();
        if matches!(
            rule.as_str(),
            "CASCADE" | "SET NULL" | "SET DEFAULT" | "RESTRICT"
        ) {
            ddl.push_str(&format!(" ON {event} {rule}"));
        }
    }
    ddl
}

// ─── data transfer: MySQL → PostgreSQL ───────────────────────────────────────

/// Copy one table. Returns the row count and what there is to warn about.
async fn transfer_mysql_to_pg(
    src: &MySqlPool,
    dst: &PgPool,
    table: &MysqlTable,
    pb: &Spinner,
) -> Result<(u64, Vec<String>)> {
    let name = table.name.as_str();
    let cols = &table.cols;

    let col_list = cols
        .iter()
        .map(|c| pg_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");

    let select_sql = format!(
        "SELECT {} FROM {}",
        cols.iter()
            .map(mysql_select_expr)
            .collect::<Vec<_>>()
            .join(", "),
        mysql_ident(name)
    );
    let mut stream = sqlx::query(audited_sql(&select_sql)).fetch(src);
    let mut batch: Vec<Vec<CellValue>> = Vec::with_capacity(CHUNK_SIZE);
    let mut total = 0u64;
    let mut zero_dates = vec![0u64; cols.len()];

    while let Some(row) = stream.try_next().await? {
        let mut cells: Vec<CellValue> = Vec::with_capacity(cols.len());
        for (i, col) in cols.iter().enumerate() {
            let place = || format!("{}.{}", mysql_ident(name), mysql_ident(&col.name));
            let cell = extract_mysql_cell(&row, i, col).map_err(|e| {
                anyhow::anyhow!("Cannot copy {} ({}): {e}", place(), col.column_type)
            })?;
            cells.push(match cell {
                MysqlCell::Value(value) => value,
                MysqlCell::ZeroDate => {
                    // PostgreSQL has no zero date. NULL is the only thing it
                    // can be, so a NOT NULL column has to give that up.
                    if zero_dates[i] == 0 && !col.is_nullable {
                        let ddl = format!(
                            "ALTER TABLE {} ALTER COLUMN {} DROP NOT NULL",
                            pg_ident(name),
                            pg_ident(&col.name)
                        );
                        sqlx::query(audited_sql(&ddl))
                            .execute(dst)
                            .await
                            .map_err(|e| {
                                anyhow::anyhow!(
                                    "{} holds zero dates ('0000-00-00'), which PostgreSQL \
                                     can only store as NULL, and the column cannot be made \
                                     nullable: {}",
                                    place(),
                                    pg_error(&e)
                                )
                            })?;
                    }
                    zero_dates[i] += 1;
                    CellValue::Null
                }
            });
        }
        batch.push(cells);

        if batch.len() >= CHUNK_SIZE {
            insert_pg_batch(dst, name, &col_list, &batch).await?;
            total += batch.len() as u64;
            batch.clear();
            pb.set_message(format!("{}... {}", name, fmt_num(total)));
        }
    }

    if !batch.is_empty() {
        insert_pg_batch(dst, name, &col_list, &batch).await?;
        total += batch.len() as u64;
    }

    let notes = cols
        .iter()
        .zip(&zero_dates)
        .filter(|(_, count)| **count > 0)
        .map(|(col, count)| {
            format!(
                "{}.{}: {} zero date(s) ('0000-00-00') stored as NULL{}",
                pg_ident(name),
                pg_ident(&col.name),
                fmt_num(*count),
                if col.is_nullable {
                    ""
                } else {
                    ", NOT NULL dropped"
                }
            )
        })
        .collect();

    Ok((total, notes))
}

async fn insert_pg_batch(
    dst: &PgPool,
    table: &str,
    col_list: &str,
    batch: &[Vec<CellValue>],
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let values: Vec<String> = batch
        .iter()
        .map(|row| {
            format!(
                "({})",
                row.iter()
                    .map(cell_to_pg_literal)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .collect();
    let sql = format!(
        "INSERT INTO {} ({}) VALUES {}",
        pg_ident(table),
        col_list,
        values.join(", ")
    );
    sqlx::query(audited_sql(&sql))
        .execute(dst)
        .await
        .map_err(|e| anyhow::anyhow!("INSERT into \"{table}\" failed: {e}"))?;
    Ok(())
}

// ─── data transfer: PostgreSQL → MySQL ───────────────────────────────────────

/// Copy one table over `dst`, the connection that has foreign key checks off.
async fn transfer_pg_to_mysql(
    src: &PgPool,
    dst: &mut MySqlConnection,
    table: &PgTable,
    pb: &Spinner,
) -> Result<u64> {
    let name = table.name.as_str();
    let cols = &table.cols;

    let truncate_sql = format!("TRUNCATE TABLE {}", mysql_ident(name));
    sqlx::query(audited_sql(&truncate_sql))
        .execute(&mut *dst)
        .await
        .map_err(|e| anyhow::anyhow!("Cannot empty `{name}` in the target: {e}"))?;

    let col_list = cols
        .iter()
        .map(|c| mysql_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");

    let select_sql = format!(
        "SELECT {} FROM {}",
        cols.iter()
            .map(pg_select_expr)
            .collect::<Vec<_>>()
            .join(", "),
        pg_ident(name)
    );
    let mut stream = sqlx::query(audited_sql(&select_sql)).fetch(src);
    let mut batch: Vec<Vec<CellValue>> = Vec::with_capacity(CHUNK_SIZE);
    let mut total = 0u64;

    while let Some(row) = stream.try_next().await? {
        let mut cells: Vec<CellValue> = Vec::with_capacity(cols.len());
        for (i, col) in cols.iter().enumerate() {
            cells.push(extract_pg_cell(&row, i, col).map_err(|e| {
                anyhow::anyhow!(
                    "Cannot copy {}.{} ({}): {e}",
                    pg_ident(name),
                    pg_ident(&col.name),
                    col.data_type
                )
            })?);
        }
        batch.push(cells);

        if batch.len() >= CHUNK_SIZE {
            insert_mysql_batch(&mut *dst, name, &col_list, &batch).await?;
            total += batch.len() as u64;
            batch.clear();
            pb.set_message(format!("{}... {}", name, fmt_num(total)));
        }
    }

    if !batch.is_empty() {
        insert_mysql_batch(&mut *dst, name, &col_list, &batch).await?;
        total += batch.len() as u64;
    }

    Ok(total)
}

async fn insert_mysql_batch(
    dst: &mut MySqlConnection,
    table: &str,
    col_list: &str,
    batch: &[Vec<CellValue>],
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let values: Vec<String> = batch
        .iter()
        .map(|row| {
            format!(
                "({})",
                row.iter()
                    .map(cell_to_mysql_literal)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .collect();
    let sql = format!(
        "INSERT INTO {} ({}) VALUES {}",
        mysql_ident(table),
        col_list,
        values.join(", ")
    );
    sqlx::query(audited_sql(&sql))
        .execute(&mut *dst)
        .await
        .map_err(|e| anyhow::anyhow!("INSERT into `{table}` failed: {e}"))?;
    Ok(())
}

// ─── value extraction ─────────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
enum CellValue {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    /// A decimal number as the source printed it (`is_plain_number`). Kept as
    /// text end to end, so no digit is lost at any precision.
    Number(String),
    Text(String),
    Bytes(Vec<u8>),
    /// A bit string, most significant bit first: `00000101`.
    Bits(String),
    Date(Date),
    Time(Time),
    DateTime(PrimitiveDateTime),
    Json(serde_json::Value),
}

/// A value read from MySQL — or a zero date, which only MySQL has.
enum MysqlCell {
    Value(CellValue),
    ZeroDate,
}

/// A column selected as text (see `mysql_select_expr`).
fn mysql_text(row: &sqlx::mysql::MySqlRow, idx: usize) -> Result<Option<String>> {
    if let Ok(text) = row.try_get::<Option<String>, _>(idx) {
        return Ok(text);
    }
    Ok(row
        .try_get::<Option<Vec<u8>>, _>(idx)?
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
}

fn extract_mysql_cell(
    row: &sqlx::mysql::MySqlRow,
    idx: usize,
    col: &MysqlCol,
) -> Result<MysqlCell> {
    let ct = col.column_type.as_str();

    // Boolean special case
    if ct == "tinyint(1)" {
        let v: Option<i8> = row.try_get(idx)?;
        return Ok(MysqlCell::Value(
            v.map(|n| CellValue::Bool(n != 0))
                .unwrap_or(CellValue::Null),
        ));
    }

    let base = mysql_base_type(ct);
    let unsigned = ct.contains("unsigned");

    let value = match base.as_str() {
        "tinyint" | "smallint" if unsigned => row
            .try_get::<Option<u16>, _>(idx)?
            .map(|v| CellValue::Int(v as i64))
            .unwrap_or(CellValue::Null),
        "tinyint" | "smallint" => row
            .try_get::<Option<i16>, _>(idx)?
            .map(|v| CellValue::Int(v as i64))
            .unwrap_or(CellValue::Null),
        "mediumint" | "int" | "integer" if unsigned => row
            .try_get::<Option<u32>, _>(idx)?
            .map(|v| CellValue::Int(v as i64))
            .unwrap_or(CellValue::Null),
        "mediumint" | "int" | "integer" => row
            .try_get::<Option<i32>, _>(idx)?
            .map(|v| CellValue::Int(v as i64))
            .unwrap_or(CellValue::Null),
        "bigint" if unsigned => match row.try_get::<Option<u64>, _>(idx)? {
            Some(v) if v > i64::MAX as u64 => {
                anyhow::bail!("{v} is beyond PostgreSQL's BIGINT, the type of the target column")
            }
            Some(v) => CellValue::UInt(v),
            None => CellValue::Null,
        },
        "bigint" => row
            .try_get::<Option<i64>, _>(idx)?
            .map(CellValue::Int)
            .unwrap_or(CellValue::Null),
        "float" => row
            .try_get::<Option<f32>, _>(idx)?
            .map(|v| CellValue::Float(v as f64))
            .unwrap_or(CellValue::Null),
        "double" | "real" => row
            .try_get::<Option<f64>, _>(idx)?
            .map(CellValue::Float)
            .unwrap_or(CellValue::Null),
        "decimal" | "numeric" => match mysql_text(row, idx)? {
            Some(number) if is_plain_number(&number) => CellValue::Number(number),
            Some(other) => anyhow::bail!("'{other}' is not a number"),
            None => CellValue::Null,
        },
        "year" => row
            .try_get::<Option<u16>, _>(idx)?
            .map(|v| CellValue::Int(v as i64))
            .unwrap_or(CellValue::Null),
        "varchar" | "char" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set" => {
            // Binary-collation tables return text as VARBINARY; try String first, then bytes→UTF-8.
            mysql_text(row, idx)?
                .map(CellValue::Text)
                .unwrap_or(CellValue::Null)
        }
        "json" => row
            .try_get::<Option<serde_json::Value>, _>(idx)?
            .map(CellValue::Json)
            .unwrap_or(CellValue::Null),
        "tinyblob" | "blob" | "mediumblob" | "longblob" | "binary" | "varbinary" => row
            .try_get::<Option<Vec<u8>>, _>(idx)?
            .map(CellValue::Bytes)
            .unwrap_or(CellValue::Null),
        "bit" => match mysql_text(row, idx)? {
            Some(bits) if is_bit_string(&bits) => CellValue::Bits(bits),
            Some(other) => anyhow::bail!("'{other}' is not a bit string"),
            None => CellValue::Null,
        },
        "date" => match mysql_text(row, idx)? {
            Some(text) if is_zero_date(&text) => return Ok(MysqlCell::ZeroDate),
            Some(text) => CellValue::Date(parse_date(&text)?),
            None => CellValue::Null,
        },
        "datetime" | "timestamp" => match mysql_text(row, idx)? {
            Some(text) if is_zero_date(&text) => return Ok(MysqlCell::ZeroDate),
            Some(text) => CellValue::DateTime(parse_datetime(&text)?),
            None => CellValue::Null,
        },
        "time" => match mysql_text(row, idx)? {
            // MySQL TIME is also a duration, from -838:59:59 to 838:59:59.
            Some(text) => CellValue::Time(parse_time(&text).map_err(|e| {
                anyhow::anyhow!("{e} — PostgreSQL's TIME holds a time of day only")
            })?),
            None => CellValue::Null,
        },
        // Spatial values as WKT, and any type not known here as MySQL prints it.
        _ => mysql_text(row, idx)?
            .map(CellValue::Text)
            .unwrap_or(CellValue::Null),
    };
    Ok(MysqlCell::Value(value))
}

fn extract_pg_cell(row: &sqlx::postgres::PgRow, idx: usize, col: &PgCol) -> Result<CellValue> {
    Ok(match col.data_type.as_str() {
        "boolean" => row
            .try_get::<Option<bool>, _>(idx)?
            .map(CellValue::Bool)
            .unwrap_or(CellValue::Null),
        "smallint" => row
            .try_get::<Option<i16>, _>(idx)?
            .map(|v| CellValue::Int(v as i64))
            .unwrap_or(CellValue::Null),
        "integer" | "int" => row
            .try_get::<Option<i32>, _>(idx)?
            .map(|v| CellValue::Int(v as i64))
            .unwrap_or(CellValue::Null),
        "bigint" => row
            .try_get::<Option<i64>, _>(idx)?
            .map(CellValue::Int)
            .unwrap_or(CellValue::Null),
        "real" => match row.try_get::<Option<f32>, _>(idx)? {
            Some(v) => finite_float(v as f64)?,
            None => CellValue::Null,
        },
        "double precision" => match row.try_get::<Option<f64>, _>(idx)? {
            Some(v) => finite_float(v)?,
            None => CellValue::Null,
        },
        "numeric" | "decimal" => match row.try_get::<Option<String>, _>(idx)? {
            Some(number) if is_plain_number(&number) => CellValue::Number(number),
            Some(other) => anyhow::bail!("MySQL has no {other}"),
            None => CellValue::Null,
        },
        "character" | "character varying" | "text" => row
            .try_get::<Option<String>, _>(idx)?
            .map(CellValue::Text)
            .unwrap_or(CellValue::Null),
        "bytea" => row
            .try_get::<Option<Vec<u8>>, _>(idx)?
            .map(CellValue::Bytes)
            .unwrap_or(CellValue::Null),
        "date" => row
            .try_get::<Option<Date>, _>(idx)?
            .map(CellValue::Date)
            .unwrap_or(CellValue::Null),
        "time without time zone" | "time with time zone" => row
            .try_get::<Option<Time>, _>(idx)?
            .map(CellValue::Time)
            .unwrap_or(CellValue::Null),
        "timestamp without time zone" => row
            .try_get::<Option<PrimitiveDateTime>, _>(idx)?
            .map(CellValue::DateTime)
            .unwrap_or(CellValue::Null),
        "timestamp with time zone" => {
            // Read as UTC, drop the offset (TZ info is lost in MySQL DATETIME anyway)
            row.try_get::<Option<time::OffsetDateTime>, _>(idx)?
                .map(|dt| {
                    let utc = dt.to_offset(time::UtcOffset::UTC);
                    CellValue::DateTime(PrimitiveDateTime::new(utc.date(), utc.time()))
                })
                .unwrap_or(CellValue::Null)
        }
        "json" | "jsonb" => row
            .try_get::<Option<serde_json::Value>, _>(idx)?
            .map(CellValue::Json)
            .unwrap_or(CellValue::Null),
        "bit" | "bit varying" => match row.try_get::<Option<String>, _>(idx)? {
            Some(bits) if pg_bit_width(col).is_some() && is_bit_string(&bits) => {
                CellValue::Bits(bits)
            }
            Some(bits) => CellValue::Text(bits),
            None => CellValue::Null,
        },
        // Selected as text (see `pg_select_expr`): uuid, enums, arrays as
        // JSON, inet, interval and every other type.
        _ => row
            .try_get::<Option<String>, _>(idx)?
            .map(CellValue::Text)
            .unwrap_or(CellValue::Null),
    })
}

/// PostgreSQL's floats include NaN and the infinities; MySQL's do not.
fn finite_float(value: f64) -> Result<CellValue> {
    if value.is_finite() {
        Ok(CellValue::Float(value))
    } else {
        anyhow::bail!("MySQL has no {value}")
    }
}

// ─── text forms of values ─────────────────────────────────────────────────────

/// A decimal number as both servers print one: sign, digits, fraction,
/// exponent. It goes into the INSERT unquoted, so nothing else may pass — not
/// `NaN`, not `Infinity`.
fn is_plain_number(s: &str) -> bool {
    let unsigned = s.strip_prefix(['-', '+']).unwrap_or(s);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (unsigned, None),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let exponent_ok = exponent.is_none_or(|e| {
        let e = e.strip_prefix(['-', '+']).unwrap_or(e);
        !e.is_empty() && digits(e)
    });
    !(int.is_empty() && frac.is_empty()) && digits(int) && digits(frac) && exponent_ok
}

fn is_bit_string(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b == b'0' || b == b'1')
}

/// MySQL's `0000-00-00`, alone or leading a `0000-00-00 00:00:00`.
fn is_zero_date(s: &str) -> bool {
    s.starts_with("0000-00-00")
}

/// `YYYY-MM-DD`.
fn parse_date(s: &str) -> Result<Date> {
    let mut parts = s.splitn(3, '-');
    let year = parts.next().and_then(|p| p.parse::<i32>().ok());
    let month = parts
        .next()
        .and_then(|p| p.parse::<u8>().ok())
        .and_then(|m| Month::try_from(m).ok());
    let day = parts.next().and_then(|p| p.parse::<u8>().ok());
    match (year, month, day) {
        (Some(year), Some(month), Some(day)) => Date::from_calendar_date(year, month, day).ok(),
        _ => None,
    }
    .ok_or_else(|| anyhow::anyhow!("'{s}' is not a date"))
}

/// `HH:MM:SS` with an optional fraction, within one day.
fn parse_time(s: &str) -> Result<Time> {
    let (clock, fraction) = s.split_once('.').unwrap_or((s, ""));
    let mut parts = clock.splitn(3, ':');
    let mut next = || parts.next().and_then(|p| p.parse::<u8>().ok());
    let nanos = match fraction.len() {
        0 => Some(0),
        1..=9 if fraction.bytes().all(|b| b.is_ascii_digit()) => fraction
            .parse::<u32>()
            .ok()
            .map(|n| n * 10u32.pow(9 - fraction.len() as u32)),
        _ => None,
    };
    match (next(), next(), next(), nanos) {
        (Some(hour), Some(minute), Some(second), Some(nanos)) => {
            Time::from_hms_nano(hour, minute, second, nanos).ok()
        }
        _ => None,
    }
    .ok_or_else(|| anyhow::anyhow!("'{s}' is not a time of day"))
}

/// `YYYY-MM-DD HH:MM:SS` with an optional fraction.
fn parse_datetime(s: &str) -> Result<PrimitiveDateTime> {
    let (date, time) = s
        .split_once(' ')
        .ok_or_else(|| anyhow::anyhow!("'{s}' is not a date and time"))?;
    Ok(PrimitiveDateTime::new(parse_date(date)?, parse_time(time)?))
}

// ─── cell → SQL literal ───────────────────────────────────────────────────────

const DATE_FMT: &[time::format_description::BorrowedFormatItem<'static>] =
    format_description!("[year]-[month]-[day]");
const TIME_FMT: &[time::format_description::BorrowedFormatItem<'static>] =
    format_description!("[hour]:[minute]:[second]");
const DATETIME_FMT: &[time::format_description::BorrowedFormatItem<'static>] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");

/// `YYYY-MM-DD`.
fn date_literal(d: &Date) -> String {
    d.format(DATE_FMT).expect("date formatting is infallible")
}

/// `HH:MM:SS` plus an optional fractional-seconds suffix.
fn time_literal(t: &Time) -> String {
    let mut s = t.format(TIME_FMT).expect("time formatting is infallible");
    push_subsecond(&mut s, t.nanosecond());
    s
}

/// `YYYY-MM-DD HH:MM:SS` plus an optional fractional-seconds suffix.
fn datetime_literal(dt: &PrimitiveDateTime) -> String {
    let mut s = dt
        .format(DATETIME_FMT)
        .expect("datetime formatting is infallible");
    push_subsecond(&mut s, dt.nanosecond());
    s
}

/// Append fractional seconds: nothing when the fraction is zero, otherwise a
/// dot followed by 3, 6 or 9 digits depending on the actual precision of the
/// value (millis, micros or nanos).
fn push_subsecond(out: &mut String, nanos: u32) {
    use std::fmt::Write;
    if nanos == 0 {
        return;
    }
    if nanos.is_multiple_of(1_000_000) {
        let _ = write!(out, ".{:03}", nanos / 1_000_000);
    } else if nanos.is_multiple_of(1_000) {
        let _ = write!(out, ".{:06}", nanos / 1_000);
    } else {
        let _ = write!(out, ".{nanos:09}");
    }
}

fn cell_to_pg_literal(val: &CellValue) -> String {
    match val {
        CellValue::Null => "NULL".into(),
        CellValue::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        CellValue::Int(n) => n.to_string(),
        CellValue::UInt(n) => n.to_string(),
        CellValue::Float(f) => {
            if f.is_nan() || f.is_infinite() {
                "NULL".into()
            } else {
                format!("{f}")
            }
        }
        CellValue::Number(n) => n.clone(),
        CellValue::Text(s) => pg_string_literal(s),
        CellValue::Bytes(b) => format!("'\\x{}'", hex_encode(b)),
        CellValue::Bits(bits) => format!("B'{bits}'"),
        CellValue::Date(d) => format!("'{}'", date_literal(d)),
        CellValue::Time(t) => format!("'{}'", time_literal(t)),
        CellValue::DateTime(dt) => format!("'{}'", datetime_literal(dt)),
        CellValue::Json(j) => pg_string_literal(&j.to_string()),
    }
}

fn cell_to_mysql_literal(val: &CellValue) -> String {
    match val {
        CellValue::Null => "NULL".into(),
        CellValue::Bool(b) => if *b { "1" } else { "0" }.into(),
        CellValue::Int(n) => n.to_string(),
        CellValue::UInt(n) => n.to_string(),
        // Finite: `extract_pg_cell` refuses the rest by column name.
        CellValue::Float(f) => format!("{f}"),
        CellValue::Number(n) => n.clone(),
        CellValue::Text(s) => format!("'{}'", mysql_escape_str(s)),
        CellValue::Bytes(b) => format!("X'{}'", hex_encode(b)),
        CellValue::Bits(bits) => format!("b'{bits}'"),
        CellValue::Date(d) => format!("'{}'", date_literal(d)),
        CellValue::Time(t) => format!("'{}'", time_literal(t)),
        CellValue::DateTime(dt) => format!("'{}'", datetime_literal(dt)),
        CellValue::Json(j) => format!("'{}'", mysql_escape_str(&j.to_string())),
    }
}

// ─── helpers ──────────────────────────────────────────────────────────────────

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

fn fmt_num(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn audited_sql(sql: &str) -> sqlx::AssertSqlSafe<&str> {
    sqlx::AssertSqlSafe(sql)
}

/// A PostgreSQL error with its DETAIL line, which is where it says which
/// table or which two types were the problem.
fn pg_error(e: &sqlx::Error) -> String {
    let Some(db) = e.as_database_error() else {
        return e.to_string();
    };
    match db
        .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
        .and_then(|pg| pg.detail())
    {
        Some(detail) => format!("{} ({detail})", db.message()),
        None => db.message().to_string(),
    }
}

fn pg_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn pg_string_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn mysql_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn mysql_escape_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\0', "\\0")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

// ─── tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::{date, datetime, time};

    // ── helpers ───────────────────────────────────────────────────────────────

    #[test]
    fn fmt_num_small() {
        assert_eq!(fmt_num(0), "0");
        assert_eq!(fmt_num(999), "999");
    }

    #[test]
    fn fmt_num_thousands() {
        assert_eq!(fmt_num(1_000), "1.0K");
        assert_eq!(fmt_num(1_500), "1.5K");
        assert_eq!(fmt_num(999_999), "1000.0K");
    }

    #[test]
    fn fmt_num_millions() {
        assert_eq!(fmt_num(1_000_000), "1.0M");
        assert_eq!(fmt_num(2_500_000), "2.5M");
    }

    #[test]
    fn hex_encode_basic() {
        assert_eq!(hex_encode(&[0xde, 0xad, 0xbe, 0xef]), "deadbeef");
        assert_eq!(hex_encode(&[0x00, 0xff]), "00ff");
        assert_eq!(hex_encode(&[]), "");
    }

    #[test]
    fn mysql_escape_str_special_chars() {
        assert_eq!(mysql_escape_str("it's"), "it\\'s");
        assert_eq!(mysql_escape_str("a\\b"), "a\\\\b");
        assert_eq!(mysql_escape_str("line\nnext"), "line\\nnext");
        assert_eq!(mysql_escape_str("cr\rend"), "cr\\rend");
        assert_eq!(mysql_escape_str("nul\0byte"), "nul\\0byte");
        assert_eq!(mysql_escape_str("plain"), "plain");
    }

    #[test]
    fn dynamic_sql_helpers_escape_identifiers_and_literals() {
        assert_eq!(pg_ident("user\"data"), "\"user\"\"data\"");
        assert_eq!(pg_string_literal("it's"), "'it''s'");
        assert_eq!(mysql_ident("user`data"), "`user``data`");
    }

    // ── mysql_type_to_pg ──────────────────────────────────────────────────────

    fn mysql_col(column_type: &str) -> MysqlCol {
        MysqlCol {
            name: "col".into(),
            column_type: column_type.into(),
            is_nullable: true,
            is_auto_increment: false,
            default: None,
            default_is_expression: false,
            on_update_now: false,
        }
    }

    fn mysql_col_ai(column_type: &str) -> MysqlCol {
        MysqlCol {
            name: "id".into(),
            column_type: column_type.into(),
            is_nullable: false,
            is_auto_increment: true,
            default: None,
            default_is_expression: false,
            on_update_now: false,
        }
    }

    #[test]
    fn mysql_to_pg_tinyint1_is_boolean() {
        assert_eq!(mysql_type_to_pg(&mysql_col("tinyint(1)")), "BOOLEAN");
    }

    #[test]
    fn mysql_to_pg_int_auto_increment() {
        assert_eq!(mysql_type_to_pg(&mysql_col_ai("int(11)")), "SERIAL");
        assert_eq!(mysql_type_to_pg(&mysql_col_ai("bigint(20)")), "BIGSERIAL");
    }

    #[test]
    fn mysql_to_pg_integers() {
        assert_eq!(mysql_type_to_pg(&mysql_col("tinyint")), "SMALLINT");
        assert_eq!(mysql_type_to_pg(&mysql_col("smallint")), "SMALLINT");
        assert_eq!(mysql_type_to_pg(&mysql_col("mediumint")), "INTEGER");
        assert_eq!(mysql_type_to_pg(&mysql_col("int")), "INTEGER");
        assert_eq!(mysql_type_to_pg(&mysql_col("bigint")), "BIGINT");
    }

    #[test]
    fn mysql_to_pg_unsigned_integers() {
        assert_eq!(mysql_type_to_pg(&mysql_col("int unsigned")), "BIGINT");
        assert_eq!(mysql_type_to_pg(&mysql_col("bigint unsigned")), "BIGINT");
        // SMALLINT stops at 32767, half of what the unsigned type holds.
        assert_eq!(mysql_type_to_pg(&mysql_col("smallint unsigned")), "INTEGER");
        assert_eq!(mysql_type_to_pg(&mysql_col("tinyint unsigned")), "SMALLINT");
    }

    #[test]
    fn mysql_to_pg_floats() {
        assert_eq!(mysql_type_to_pg(&mysql_col("float")), "REAL");
        assert_eq!(mysql_type_to_pg(&mysql_col("double")), "DOUBLE PRECISION");
    }

    #[test]
    fn mysql_to_pg_decimal_preserves_precision() {
        assert_eq!(
            mysql_type_to_pg(&mysql_col("decimal(10,2)")),
            "NUMERIC(10,2)"
        );
        assert_eq!(mysql_type_to_pg(&mysql_col("decimal")), "NUMERIC");
    }

    #[test]
    fn mysql_to_pg_varchar_preserves_length() {
        assert_eq!(mysql_type_to_pg(&mysql_col("varchar(255)")), "VARCHAR(255)");
        assert_eq!(mysql_type_to_pg(&mysql_col("char(10)")), "CHAR(10)");
    }

    #[test]
    fn mysql_to_pg_text_types() {
        for t in &["tinytext", "text", "mediumtext", "longtext"] {
            assert_eq!(mysql_type_to_pg(&mysql_col(t)), "TEXT", "failed for {t}");
        }
    }

    #[test]
    fn mysql_to_pg_blob_types() {
        for t in &[
            "blob",
            "tinyblob",
            "mediumblob",
            "longblob",
            "binary",
            "varbinary",
        ] {
            assert_eq!(mysql_type_to_pg(&mysql_col(t)), "BYTEA", "failed for {t}");
        }
    }

    #[test]
    fn mysql_to_pg_datetime_types() {
        assert_eq!(mysql_type_to_pg(&mysql_col("date")), "DATE");
        assert_eq!(mysql_type_to_pg(&mysql_col("time")), "TIME");
        assert_eq!(mysql_type_to_pg(&mysql_col("datetime")), "TIMESTAMP");
        assert_eq!(mysql_type_to_pg(&mysql_col("timestamp")), "TIMESTAMPTZ");
        assert_eq!(mysql_type_to_pg(&mysql_col("year")), "SMALLINT");
    }

    #[test]
    fn mysql_to_pg_json() {
        assert_eq!(mysql_type_to_pg(&mysql_col("json")), "JSONB");
    }

    #[test]
    fn mysql_to_pg_unknown_falls_back_to_text() {
        assert_eq!(mysql_type_to_pg(&mysql_col("geometry")), "TEXT");
    }

    // ── pg_type_to_mysql ──────────────────────────────────────────────────────

    fn pg_col(data_type: &str) -> PgCol {
        PgCol {
            name: "col".into(),
            data_type: data_type.into(),
            char_max_len: None,
            numeric_precision: None,
            numeric_scale: None,
            datetime_precision: None,
            is_nullable: true,
            is_serial: false,
            default: None,
        }
    }

    fn pg_table(name: &str, cols: Vec<PgCol>, pk: Vec<String>) -> PgTable {
        PgTable {
            name: name.into(),
            cols,
            pk,
            indexes: vec![],
            fks: vec![],
        }
    }

    fn named(name: &str, col: PgCol) -> PgCol {
        PgCol {
            name: name.into(),
            ..col
        }
    }

    fn pg_idx(name: &str, columns: &[&str], is_unique: bool) -> PgIdx {
        PgIdx {
            name: name.into(),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            is_unique,
            method: "btree".into(),
            is_partial: false,
            has_include: false,
        }
    }

    fn pg_col_serial(data_type: &str) -> PgCol {
        PgCol {
            is_serial: true,
            ..pg_col(data_type)
        }
    }

    fn pg_col_varchar(len: i32) -> PgCol {
        PgCol {
            data_type: "character varying".into(),
            char_max_len: Some(len),
            ..pg_col("character varying")
        }
    }

    fn pg_col_numeric(p: i32, s: i32) -> PgCol {
        PgCol {
            data_type: "numeric".into(),
            numeric_precision: Some(p),
            numeric_scale: Some(s),
            ..pg_col("numeric")
        }
    }

    #[test]
    fn pg_to_mysql_serial_types() {
        assert_eq!(
            pg_type_to_mysql(&pg_col_serial("integer")),
            "INT AUTO_INCREMENT"
        );
        assert_eq!(
            pg_type_to_mysql(&pg_col_serial("bigint")),
            "BIGINT AUTO_INCREMENT"
        );
    }

    #[test]
    fn pg_to_mysql_integers() {
        assert_eq!(pg_type_to_mysql(&pg_col("boolean")), "TINYINT(1)");
        assert_eq!(pg_type_to_mysql(&pg_col("smallint")), "SMALLINT");
        assert_eq!(pg_type_to_mysql(&pg_col("integer")), "INT");
        assert_eq!(pg_type_to_mysql(&pg_col("bigint")), "BIGINT");
    }

    #[test]
    fn pg_to_mysql_floats() {
        assert_eq!(pg_type_to_mysql(&pg_col("real")), "FLOAT");
        assert_eq!(pg_type_to_mysql(&pg_col("double precision")), "DOUBLE");
    }

    #[test]
    fn pg_to_mysql_numeric_preserves_precision() {
        assert_eq!(pg_type_to_mysql(&pg_col_numeric(10, 2)), "DECIMAL(10,2)");
        assert_eq!(pg_type_to_mysql(&pg_col("numeric")), "DECIMAL(65,30)");
    }

    #[test]
    fn pg_to_mysql_varchar_preserves_length() {
        assert_eq!(pg_type_to_mysql(&pg_col_varchar(100)), "VARCHAR(100)");
        assert_eq!(pg_type_to_mysql(&pg_col("text")), "LONGTEXT");
    }

    #[test]
    fn pg_to_mysql_temporal_types() {
        assert_eq!(pg_type_to_mysql(&pg_col("date")), "DATE");
        assert_eq!(
            pg_type_to_mysql(&pg_col("time without time zone")),
            "TIME(6)"
        );
        assert_eq!(
            pg_type_to_mysql(&pg_col("timestamp without time zone")),
            "DATETIME(6)"
        );
        assert_eq!(
            pg_type_to_mysql(&pg_col("timestamp with time zone")),
            "DATETIME(6)"
        );
        let whole_seconds = PgCol {
            datetime_precision: Some(0),
            ..pg_col("timestamp without time zone")
        };
        assert_eq!(pg_type_to_mysql(&whole_seconds), "DATETIME");
        let millis = PgCol {
            datetime_precision: Some(3),
            ..pg_col("time without time zone")
        };
        assert_eq!(pg_type_to_mysql(&millis), "TIME(3)");
    }

    #[test]
    fn pg_to_mysql_misc_types() {
        assert_eq!(pg_type_to_mysql(&pg_col("jsonb")), "JSON");
        assert_eq!(pg_type_to_mysql(&pg_col("json")), "JSON");
        assert_eq!(pg_type_to_mysql(&pg_col("uuid")), "CHAR(36)");
        assert_eq!(pg_type_to_mysql(&pg_col("bytea")), "LONGBLOB");
    }

    // ── DDL builders ──────────────────────────────────────────────────────────

    #[test]
    fn build_pg_create_table_no_pk() {
        let cols = vec![
            mysql_col_ai("int"),
            MysqlCol {
                name: "name".into(),
                ..mysql_col("varchar(100)")
            },
        ];
        let ddl = build_pg_create_table("users", &cols, &[]);
        assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS \"users\""));
        assert!(ddl.contains("\"id\" SERIAL NOT NULL"));
        assert!(ddl.contains("\"name\" VARCHAR(100)"));
        assert!(!ddl.contains("PRIMARY KEY"));
    }

    #[test]
    fn build_pg_create_table_with_pk() {
        let cols = vec![MysqlCol {
            name: "id".into(),
            is_nullable: false,
            ..mysql_col("int")
        }];
        let pk = vec!["id".to_string()];
        let ddl = build_pg_create_table("items", &cols, &pk);
        assert!(ddl.contains("PRIMARY KEY (\"id\")"));
    }

    #[test]
    fn build_mysql_create_table_with_pk() {
        let cols = vec![PgCol {
            name: "id".into(),
            is_nullable: false,
            ..pg_col_serial("integer")
        }];
        let pk = vec!["id".to_string()];
        let ddl = build_mysql_create_table(&pg_table("orders", cols, pk));
        assert!(ddl.starts_with("CREATE TABLE IF NOT EXISTS `orders`"));
        assert!(ddl.contains("`id` INT AUTO_INCREMENT NOT NULL"));
        assert!(ddl.contains("PRIMARY KEY (`id`)"));
        assert!(ddl.contains("ENGINE=InnoDB"));
    }

    #[test]
    fn build_pg_index_unique() {
        let idx = MysqlIdx {
            name: "uq_email".into(),
            columns: vec!["email".into()],
            is_unique: true,
            kind: "BTREE".into(),
        };
        let ddl = build_pg_index("users", &idx);
        assert_eq!(
            ddl,
            "CREATE UNIQUE INDEX \"users_uq_email\" ON \"users\" (\"email\")"
        );
    }

    #[test]
    fn build_pg_index_non_unique_multi_col() {
        let idx = MysqlIdx {
            name: "idx_name_age".into(),
            columns: vec!["last_name".into(), "age".into()],
            is_unique: false,
            kind: "BTREE".into(),
        };
        let ddl = build_pg_index("users", &idx);
        assert_eq!(
            ddl,
            "CREATE INDEX \"users_idx_name_age\" ON \"users\" (\"last_name\", \"age\")"
        );
    }

    #[test]
    fn build_pg_fk_basic() {
        let fk = ForeignKey {
            name: "fk_order_user".into(),
            columns: vec!["user_id".into()],
            ref_table: "users".into(),
            ref_columns: vec!["id".into()],
            on_update: "NO ACTION".into(),
            on_delete: "NO ACTION".into(),
        };
        let ddl = build_pg_fk("orders", &fk);
        assert_eq!(
            ddl,
            "ALTER TABLE \"orders\" ADD CONSTRAINT \"fk_order_user\" \
             FOREIGN KEY (\"user_id\") REFERENCES \"users\" (\"id\")"
        );
    }

    // ── cell_to_pg_literal ────────────────────────────────────────────────────

    #[test]
    fn pg_literal_null() {
        assert_eq!(cell_to_pg_literal(&CellValue::Null), "NULL");
    }

    #[test]
    fn pg_literal_bool() {
        assert_eq!(cell_to_pg_literal(&CellValue::Bool(true)), "TRUE");
        assert_eq!(cell_to_pg_literal(&CellValue::Bool(false)), "FALSE");
    }

    #[test]
    fn pg_literal_integers() {
        assert_eq!(cell_to_pg_literal(&CellValue::Int(42)), "42");
        assert_eq!(cell_to_pg_literal(&CellValue::Int(-1)), "-1");
        assert_eq!(
            cell_to_pg_literal(&CellValue::UInt(u64::MAX)),
            u64::MAX.to_string()
        );
    }

    #[test]
    fn pg_literal_text_escapes_single_quotes() {
        assert_eq!(
            cell_to_pg_literal(&CellValue::Text("it's".into())),
            "'it''s'"
        );
        assert_eq!(
            cell_to_pg_literal(&CellValue::Text("plain".into())),
            "'plain'"
        );
    }

    #[test]
    fn pg_literal_bytes_hex() {
        assert_eq!(
            cell_to_pg_literal(&CellValue::Bytes(vec![0xca, 0xfe])),
            "'\\xcafe'"
        );
    }

    #[test]
    fn pg_literal_date() {
        let d = date!(2024 - 06 - 15);
        assert_eq!(cell_to_pg_literal(&CellValue::Date(d)), "'2024-06-15'");
    }

    #[test]
    fn pg_literal_time_fraction_only_when_nonzero() {
        let t = time!(13:05:07);
        assert_eq!(cell_to_pg_literal(&CellValue::Time(t)), "'13:05:07'");
        let t = time!(13:05:07.5);
        assert_eq!(cell_to_pg_literal(&CellValue::Time(t)), "'13:05:07.500'");
        let t = time!(13:05:07.000123);
        assert_eq!(cell_to_pg_literal(&CellValue::Time(t)), "'13:05:07.000123'");
    }

    #[test]
    fn pg_literal_datetime() {
        let dt = datetime!(2024-06-15 13:05:07);
        assert_eq!(
            cell_to_pg_literal(&CellValue::DateTime(dt)),
            "'2024-06-15 13:05:07'"
        );
        let dt = datetime!(2024-06-15 13:05:07.25);
        assert_eq!(
            cell_to_pg_literal(&CellValue::DateTime(dt)),
            "'2024-06-15 13:05:07.250'"
        );
    }

    #[test]
    fn pg_literal_float_nan_becomes_null() {
        assert_eq!(cell_to_pg_literal(&CellValue::Float(f64::NAN)), "NULL");
        assert_eq!(cell_to_pg_literal(&CellValue::Float(f64::INFINITY)), "NULL");
    }

    // ── cell_to_mysql_literal ─────────────────────────────────────────────────

    #[test]
    fn mysql_literal_null() {
        assert_eq!(cell_to_mysql_literal(&CellValue::Null), "NULL");
    }

    #[test]
    fn mysql_literal_bool_as_int() {
        assert_eq!(cell_to_mysql_literal(&CellValue::Bool(true)), "1");
        assert_eq!(cell_to_mysql_literal(&CellValue::Bool(false)), "0");
    }

    #[test]
    fn mysql_literal_text_escapes() {
        assert_eq!(
            cell_to_mysql_literal(&CellValue::Text("it's".into())),
            "'it\\'s'"
        );
        assert_eq!(
            cell_to_mysql_literal(&CellValue::Text("a\\b".into())),
            "'a\\\\b'"
        );
    }

    #[test]
    fn mysql_literal_bytes_hex() {
        assert_eq!(
            cell_to_mysql_literal(&CellValue::Bytes(vec![0xde, 0xad])),
            "X'dead'"
        );
    }

    #[test]
    fn mysql_literal_date() {
        let d = date!(2024 - 01 - 01);
        assert_eq!(cell_to_mysql_literal(&CellValue::Date(d)), "'2024-01-01'");
    }

    #[test]
    fn mysql_literal_float() {
        assert_eq!(cell_to_mysql_literal(&CellValue::Float(1.5)), "1.5");
    }

    // ── exact numbers and bit strings ─────────────────────────────────────────

    #[test]
    fn numbers_and_bits_are_written_as_they_were_read() {
        let big = CellValue::Number("123456789012345678901234567890.0123456789".into());
        assert_eq!(
            cell_to_pg_literal(&big),
            "123456789012345678901234567890.0123456789"
        );
        assert_eq!(
            cell_to_mysql_literal(&big),
            "123456789012345678901234567890.0123456789"
        );

        let bits = CellValue::Bits("00000101".into());
        assert_eq!(cell_to_pg_literal(&bits), "B'00000101'");
        assert_eq!(cell_to_mysql_literal(&bits), "b'00000101'");
    }

    #[test]
    fn only_a_plain_number_goes_into_sql_unquoted() {
        for good in ["0", "19.99", "-0.5", "+3", ".5", "1e10", "1.5E-3", "007"] {
            assert!(is_plain_number(good), "{good}");
        }
        for bad in [
            "",
            "-",
            ".",
            "NaN",
            "Infinity",
            "-Infinity",
            "1e",
            "1,5",
            "0x10",
            "1 OR 1",
            "1;",
            "1.2.3",
        ] {
            assert!(!is_plain_number(bad), "{bad:?}");
        }
    }

    // ── dates and times read as text ──────────────────────────────────────────

    #[test]
    fn parses_what_mysql_prints_for_a_date_or_time() {
        assert_eq!(parse_date("2024-06-15").unwrap(), date!(2024 - 06 - 15));
        assert_eq!(parse_time("13:05:07").unwrap(), time!(13:05:07));
        assert_eq!(parse_time("13:05:07.5").unwrap(), time!(13:05:07.5));
        assert_eq!(
            parse_time("13:05:07.000123").unwrap(),
            time!(13:05:07.000123)
        );
        assert_eq!(
            parse_datetime("2024-06-15 13:05:07.250").unwrap(),
            datetime!(2024-06-15 13:05:07.25)
        );
    }

    #[test]
    fn refuses_dates_and_times_postgres_has_no_place_for() {
        // Partly zero, or not on the calendar (ALLOW_INVALID_DATES).
        for bad in ["2024-00-15", "2024-06-00", "2024-02-30", "2024-13-01", "x"] {
            assert!(parse_date(bad).is_err(), "{bad}");
        }
        // MySQL's TIME is also a duration.
        for bad in [
            "100:00:00",
            "838:59:59",
            "-01:00:00",
            "24:00:00",
            "12:60:00",
        ] {
            let err = parse_time(bad).unwrap_err().to_string();
            assert!(err.contains(bad), "{err}");
        }
        assert!(parse_datetime("2024-06-15").is_err());
    }

    #[test]
    fn a_zero_date_is_told_from_a_date() {
        assert!(is_zero_date("0000-00-00"));
        assert!(is_zero_date("0000-00-00 00:00:00"));
        assert!(!is_zero_date("2024-01-01"));
        assert!(!is_zero_date("0001-01-01 00:00:00"));
    }

    // ── which columns are read as text ────────────────────────────────────────

    #[test]
    fn mysql_reads_as_text_what_the_driver_would_lose() {
        let expr = |column_type: &str| mysql_select_expr(&mysql_col(column_type));

        assert_eq!(expr("int unsigned"), "`col`");
        assert_eq!(expr("varchar(255)"), "`col`");
        assert_eq!(expr("json"), "`col`");
        assert_eq!(expr("tinyint(1)"), "`col`");

        assert_eq!(expr("decimal(40,10)"), "CAST(`col` AS CHAR)");
        assert_eq!(expr("timestamp"), "CAST(`col` AS CHAR)");
        assert_eq!(expr("datetime(6)"), "CAST(`col` AS CHAR)");
        assert_eq!(expr("date"), "CAST(`col` AS CHAR)");
        assert_eq!(expr("time"), "CAST(`col` AS CHAR)");
        assert_eq!(expr("bit(8)"), "LPAD(BIN(`col`), 8, '0')");
        assert_eq!(expr("bit"), "LPAD(BIN(`col`), 1, '0')");
        assert_eq!(expr("point"), "ST_AsText(`col`)");
        assert_eq!(expr("geometry"), "ST_AsText(`col`)");
        assert_eq!(expr("vector(3)"), "CAST(`col` AS CHAR)");
    }

    #[test]
    fn postgres_reads_as_text_what_has_no_decoder() {
        let expr = |data_type: &str| pg_select_expr(&pg_col(data_type));

        assert_eq!(expr("integer"), "\"col\"");
        assert_eq!(expr("text"), "\"col\"");
        assert_eq!(expr("timestamp with time zone"), "\"col\"");
        assert_eq!(expr("jsonb"), "\"col\"");

        assert_eq!(expr("numeric"), "\"col\"::text");
        assert_eq!(expr("uuid"), "\"col\"::text");
        assert_eq!(expr("USER-DEFINED"), "\"col\"::text");
        assert_eq!(expr("inet"), "abbrev(\"col\")");
        assert_eq!(expr("cidr"), "\"col\"::text");
        assert_eq!(expr("interval"), "\"col\"::text");
        assert_eq!(expr("bit"), "\"col\"::text");
        assert_eq!(expr("ARRAY"), "to_json(\"col\")::text");
        assert_eq!(
            expr("time with time zone"),
            "(\"col\" AT TIME ZONE 'UTC')::time"
        );
    }

    // ── keys ──────────────────────────────────────────────────────────────────

    #[test]
    fn a_key_and_the_columns_that_reference_it_get_one_type() {
        // Laravel's id() and foreignId(). PostgreSQL builds no foreign key
        // from a numeric column to a bigint one.
        assert_eq!(
            mysql_type_to_pg(&mysql_col_ai("bigint unsigned")),
            "BIGSERIAL"
        );
        assert_eq!(mysql_type_to_pg(&mysql_col("bigint unsigned")), "BIGINT");
        // increments() and unsignedInteger().
        assert_eq!(mysql_type_to_pg(&mysql_col_ai("int unsigned")), "BIGSERIAL");
        assert_eq!(mysql_type_to_pg(&mysql_col("int unsigned")), "BIGINT");
        assert_eq!(mysql_type_to_pg(&mysql_col_ai("smallint")), "SERIAL");
    }

    fn fk_column(constraint: &str, column: &str, ref_column: &str) -> FkColumn {
        FkColumn {
            constraint: constraint.into(),
            column: column.into(),
            ref_table: "pairs".into(),
            ref_column: ref_column.into(),
            on_update: "NO ACTION".into(),
            on_delete: "CASCADE".into(),
        }
    }

    #[test]
    fn a_foreign_key_over_two_columns_stays_one_key() {
        let fks = group_fk_columns(
            [
                fk_column("pn_pair", "a", "x"),
                fk_column("pn_pair", "b", "y"),
                fk_column("pn_other", "c", "x"),
            ]
            .into_iter(),
        );

        assert_eq!(fks.len(), 2);
        assert_eq!(fks[0].name, "pn_pair");
        assert_eq!(fks[0].columns, ["a", "b"]);
        assert_eq!(fks[0].ref_columns, ["x", "y"]);
        assert_eq!(fks[1].columns, ["c"]);

        assert_eq!(
            build_pg_fk("pair_notes", &fks[0]),
            "ALTER TABLE \"pair_notes\" ADD CONSTRAINT \"pn_pair\" \
             FOREIGN KEY (\"a\", \"b\") REFERENCES \"pairs\" (\"x\", \"y\") ON DELETE CASCADE"
        );
    }

    #[test]
    fn a_foreign_key_keeps_its_rules() {
        let fk = |on_update: &str, on_delete: &str| ForeignKey {
            name: "fk".into(),
            columns: vec!["user_id".into()],
            ref_table: "users".into(),
            ref_columns: vec!["id".into()],
            on_update: on_update.into(),
            on_delete: on_delete.into(),
        };
        let rules = |on_update: &str, on_delete: &str| {
            let ddl = build_pg_fk("orders", &fk(on_update, on_delete));
            ddl.split_once("(\"id\")").unwrap().1.to_string()
        };

        assert_eq!(rules("NO ACTION", "NO ACTION"), "");
        assert_eq!(rules("NO ACTION", "CASCADE"), " ON DELETE CASCADE");
        assert_eq!(
            rules("CASCADE", "SET NULL"),
            " ON UPDATE CASCADE ON DELETE SET NULL"
        );
        assert_eq!(
            rules("RESTRICT", "restrict"),
            " ON UPDATE RESTRICT ON DELETE RESTRICT"
        );
        // Not a rule: nothing of it reaches the statement.
        assert_eq!(rules("NO ACTION", "CASCADE; DROP TABLE users"), "");
    }

    // ── index names ───────────────────────────────────────────────────────────

    #[test]
    fn one_index_name_on_two_tables_becomes_two_names() {
        assert_eq!(pg_index_name("users", "email"), "users_email");
        assert_eq!(pg_index_name("admins", "email"), "admins_email");
        // Already led by its table, as frameworks name them.
        assert_eq!(
            pg_index_name("users", "users_email_unique"),
            "users_email_unique"
        );
    }

    #[test]
    fn a_long_index_name_is_cut_without_merging_with_its_neighbour() {
        let table = "t".repeat(40);
        let first = pg_index_name(&table, &format!("{}_one", "i".repeat(40)));
        let second = pg_index_name(&table, &format!("{}_two", "i".repeat(40)));

        assert_eq!(first.len(), PG_IDENT_MAX);
        assert_eq!(second.len(), PG_IDENT_MAX);
        assert_ne!(first, second);
        // The same name always shortens the same way: a second run finds it.
        assert_eq!(
            first,
            pg_index_name(&table, &format!("{}_one", "i".repeat(40)))
        );

        // Never cut inside a character.
        let wide = pg_index_name("таблиця", &"ї".repeat(60));
        assert!(wide.len() <= PG_IDENT_MAX);
    }

    #[test]
    fn indexes_postgres_cannot_take_as_they_are_say_why() {
        let idx = |kind: &str, column: &str| MysqlIdx {
            name: "i".into(),
            columns: vec![column.into()],
            is_unique: false,
            kind: kind.into(),
        };
        assert_eq!(idx("BTREE", "email").unsupported(), None);
        assert!(
            idx("FULLTEXT", "bio")
                .unsupported()
                .unwrap()
                .contains("FULLTEXT")
        );
        assert!(
            idx("SPATIAL", "pos")
                .unsupported()
                .unwrap()
                .contains("SPATIAL")
        );
        // A functional key part has no column name.
        assert!(
            idx("BTREE", "")
                .unsupported()
                .unwrap()
                .contains("expression")
        );
    }

    // ── column defaults ───────────────────────────────────────────────────────

    fn mysql_default(column_type: &str, default: &str, expression: bool) -> MysqlCol {
        MysqlCol {
            default: Some(default.into()),
            default_is_expression: expression,
            on_update_now: false,
            ..mysql_col(column_type)
        }
    }

    #[test]
    fn mysql_defaults_become_postgres_defaults() {
        let pg = |column_type: &str, default: &str| {
            mysql_default_to_pg(&mysql_default(column_type, default, false), false)
        };

        assert_eq!(pg("varchar(20)", "draft"), Ok(Some("'draft'".into())));
        assert_eq!(pg("varchar(20)", "it's"), Ok(Some("'it''s'".into())));
        assert_eq!(pg("varchar(20)", ""), Ok(Some("''".into())));
        assert_eq!(pg("int", "5"), Ok(Some("5".into())));
        assert_eq!(pg("decimal(5,2)", "0.50"), Ok(Some("0.50".into())));
        assert_eq!(pg("tinyint(1)", "1"), Ok(Some("TRUE".into())));
        assert_eq!(pg("tinyint(1)", "0"), Ok(Some("FALSE".into())));
        assert_eq!(pg("enum('a','b')", "a"), Ok(Some("'a'".into())));
        assert_eq!(pg("date", "2024-01-01"), Ok(Some("'2024-01-01'".into())));
        assert_eq!(pg("bit(3)", "b'101'"), Ok(Some("B'101'".into())));
        // MySQL 5.7 does not flag it as an expression.
        assert_eq!(
            pg("timestamp", "CURRENT_TIMESTAMP"),
            Ok(Some("CURRENT_TIMESTAMP".into()))
        );

        assert_eq!(mysql_default_to_pg(&mysql_col("int"), false), Ok(None));
        // A serial column has its own default.
        let serial = MysqlCol {
            default: Some("0".into()),
            ..mysql_col_ai("int")
        };
        assert_eq!(mysql_default_to_pg(&serial, false), Ok(None));
    }

    #[test]
    fn mysql_expression_defaults_translate_only_when_they_are_the_clock() {
        let pg = |column_type: &str, default: &str| {
            mysql_default_to_pg(&mysql_default(column_type, default, true), false)
        };

        assert_eq!(
            pg("timestamp", "CURRENT_TIMESTAMP"),
            Ok(Some("CURRENT_TIMESTAMP".into()))
        );
        assert_eq!(
            pg("datetime(3)", "CURRENT_TIMESTAMP(3)"),
            Ok(Some("CURRENT_TIMESTAMP".into()))
        );
        assert!(pg("char(36)", "uuid()").unwrap_err().contains("uuid()"));
        // An expression that is a string is not that string.
        assert!(pg("varchar(20)", "concat('a','b')").is_err());
    }

    #[test]
    fn mysql_defaults_that_do_not_translate_are_reported_not_guessed() {
        let pg = |column_type: &str, default: &str| {
            mysql_default_to_pg(&mysql_default(column_type, default, false), false)
        };

        assert!(
            pg("datetime", "0000-00-00 00:00:00")
                .unwrap_err()
                .contains("zero date")
        );
        assert!(pg("int", "1; DROP TABLE users").is_err());
        assert!(pg("tinyint(1)", "2").is_err());
        assert!(pg("bit(3)", "b'1x1'").is_err());
        assert!(pg("blob", "abc").is_err());
    }

    #[test]
    fn mariadb_defaults_are_read_in_its_own_notation() {
        let pg = |column_type: &str, default: &str| {
            mysql_default_to_pg(&mysql_default(column_type, default, false), true)
        };

        // The word NULL is "no default"; a string is quoted; an expression is bare.
        assert_eq!(pg("varchar(20)", "NULL"), Ok(None));
        assert_eq!(pg("varchar(20)", "'draft'"), Ok(Some("'draft'".into())));
        assert_eq!(pg("varchar(20)", "'it\\'s'"), Ok(Some("'it''s'".into())));
        assert_eq!(pg("varchar(20)", "'NULL'"), Ok(Some("'NULL'".into())));
        assert_eq!(pg("int", "5"), Ok(Some("5".into())));
        assert_eq!(
            pg("timestamp", "current_timestamp()"),
            Ok(Some("CURRENT_TIMESTAMP".into()))
        );
        assert!(pg("char(36)", "uuid()").is_err());
    }

    fn pg_default(data_type: &str, default: &str) -> PgCol {
        PgCol {
            default: Some(default.into()),
            ..pg_col(data_type)
        }
    }

    #[test]
    fn postgres_defaults_become_mysql_defaults() {
        let mysql = |data_type: &str, default: &str| {
            let col = pg_default(data_type, default);
            pg_default_to_mysql(&col, &pg_type_to_mysql(&col))
        };

        assert_eq!(mysql("integer", "0"), Ok(Some("0".into())));
        // PostgreSQL prints a negative default as a quoted constant.
        assert_eq!(mysql("integer", "'-1'::integer"), Ok(Some("-1".into())));
        assert_eq!(mysql("numeric", "0.5"), Ok(Some("0.5".into())));
        assert_eq!(mysql("boolean", "true"), Ok(Some("1".into())));
        assert_eq!(mysql("boolean", "false"), Ok(Some("0".into())));
        assert_eq!(
            mysql("uuid", "'6f1c2a8e-7d0b-4b56-9a43-0d5e6f7a8b9c'::uuid"),
            Ok(Some("'6f1c2a8e-7d0b-4b56-9a43-0d5e6f7a8b9c'".into()))
        );
        assert_eq!(
            mysql("date", "'2024-01-01'::date"),
            Ok(Some("'2024-01-01'".into()))
        );
        // TEXT and JSON columns take a default only as an expression.
        assert_eq!(
            mysql("text", "'it''s'::text"),
            Ok(Some("('it\\'s')".into()))
        );
        assert_eq!(mysql("jsonb", "'{}'::jsonb"), Ok(Some("('{}')".into())));
        // The precision of the default has to be the column's.
        assert_eq!(
            mysql("timestamp without time zone", "now()"),
            Ok(Some("CURRENT_TIMESTAMP(6)".into()))
        );
        assert_eq!(
            mysql("timestamp with time zone", "CURRENT_TIMESTAMP"),
            Ok(Some("CURRENT_TIMESTAMP(6)".into()))
        );

        let bounded = PgCol {
            char_max_len: Some(20),
            ..pg_default("character varying", "'draft'::character varying")
        };
        assert_eq!(
            pg_default_to_mysql(&bounded, &pg_type_to_mysql(&bounded)),
            Ok(Some("'draft'".into()))
        );
        let bits = PgCol {
            char_max_len: Some(3),
            ..pg_default("bit", "'101'::\"bit\"")
        };
        assert_eq!(
            pg_default_to_mysql(&bits, &pg_type_to_mysql(&bits)),
            Ok(Some("b'101'".into()))
        );

        assert_eq!(pg_default_to_mysql(&pg_col("integer"), "INT"), Ok(None));
        let serial = PgCol {
            default: Some("nextval('t_id_seq'::regclass)".into()),
            ..pg_col_serial("integer")
        };
        assert_eq!(pg_default_to_mysql(&serial, "INT AUTO_INCREMENT"), Ok(None));
    }

    #[test]
    fn postgres_defaults_that_do_not_translate_are_reported_not_guessed() {
        let mysql = |data_type: &str, default: &str| {
            let col = pg_default(data_type, default);
            pg_default_to_mysql(&col, &pg_type_to_mysql(&col))
        };

        assert!(
            mysql("uuid", "gen_random_uuid()")
                .unwrap_err()
                .contains("gen_random_uuid()")
        );
        assert!(mysql("integer", "(1 + 2)").is_err());
        assert!(mysql("date", "CURRENT_DATE").is_err());
        assert!(mysql("ARRAY", "'{}'::text[]").is_err());
        // `now()` in a column that is not a timestamp, a number in one that is not numeric.
        assert!(mysql("text", "now()").is_err());
        assert!(mysql("text", "5").is_err());
        // A string with backslashes comes in the E'' form, which is left alone.
        assert!(mysql("text", "E'a\\\\b'::text").is_err());
    }

    #[test]
    fn a_postgres_string_constant_is_read_only_when_it_is_all_there_is() {
        assert_eq!(pg_quoted_literal("'draft'"), Some("draft".into()));
        assert_eq!(pg_quoted_literal("'it''s'::text"), Some("it's".into()));
        assert_eq!(
            pg_quoted_literal("'x'::character varying(20)"),
            Some("x".into())
        );
        assert_eq!(pg_quoted_literal("'a::b'::text"), Some("a::b".into()));
        assert_eq!(pg_quoted_literal("''::text"), Some(String::new()));

        assert_eq!(pg_quoted_literal("now()"), None);
        assert_eq!(pg_quoted_literal("'a'::text || 'b'::text"), None);
        assert_eq!(pg_quoted_literal("('now'::text)::date"), None);
        assert_eq!(pg_quoted_literal("'unterminated"), None);
    }

    #[test]
    fn the_clock_is_recognised_in_either_dialect() {
        for clock in [
            "CURRENT_TIMESTAMP",
            "current_timestamp()",
            "CURRENT_TIMESTAMP(6)",
            "now()",
            "LOCALTIMESTAMP",
            "transaction_timestamp()",
        ] {
            assert!(is_current_timestamp(clock), "{clock}");
        }
        for other in [
            "CURRENT_DATE",
            "uuid()",
            "now() + interval '1 day'",
            "now(x)",
            "",
        ] {
            assert!(!is_current_timestamp(other), "{other:?}");
        }
    }

    // ── PostgreSQL → MySQL types ──────────────────────────────────────────────

    #[test]
    fn a_text_primary_key_gets_a_length_mysql_can_index() {
        let cols = vec![
            PgCol {
                name: "slug".into(),
                is_nullable: false,
                ..pg_col("text")
            },
            PgCol {
                name: "body".into(),
                ..pg_col("text")
            },
        ];
        let ddl = build_mysql_create_table(&pg_table("pages", cols, vec!["slug".to_string()]));

        assert!(ddl.contains("`slug` VARCHAR(255) NOT NULL"), "{ddl}");
        // Outside the key the column keeps all its room.
        assert!(ddl.contains("`body` LONGTEXT"), "{ddl}");
        assert_eq!(mysql_column_type(&pg_col("bytea"), true), "VARBINARY(255)");
        assert_eq!(mysql_column_type(&pg_col("uuid"), true), "CHAR(36)");
    }

    #[test]
    fn pg_to_mysql_numeric_stays_within_what_mysql_has() {
        assert_eq!(pg_type_to_mysql(&pg_col_numeric(100, 40)), "DECIMAL(65,30)");
    }

    #[test]
    fn pg_to_mysql_bit_keeps_its_width() {
        let bit = |width: Option<i32>| PgCol {
            char_max_len: width,
            ..pg_col("bit")
        };
        assert_eq!(pg_type_to_mysql(&bit(Some(8))), "BIT(8)");
        assert_eq!(pg_type_to_mysql(&bit(Some(64))), "BIT(64)");
        // Wider than MySQL's BIT, or unbounded: the bits as a string.
        assert_eq!(pg_type_to_mysql(&bit(Some(65))), "LONGTEXT");
        assert_eq!(pg_type_to_mysql(&bit(None)), "LONGTEXT");
    }

    // ── PostgreSQL → MySQL indexes and foreign keys ──────────────────────────

    fn pg_idx_column(index: &str, column: &str) -> PgIdxColumn {
        PgIdxColumn {
            index: index.into(),
            column: column.into(),
            is_unique: index.ends_with("_key"),
            method: "btree".into(),
            is_partial: false,
            has_include: false,
        }
    }

    #[test]
    fn an_index_over_two_columns_stays_one_index_in_key_order() {
        let indexes = group_pg_index_columns(
            [
                pg_idx_column("members_org_code_key", "org_id"),
                pg_idx_column("members_org_code_key", "code"),
                pg_idx_column("members_name_idx", "name"),
            ]
            .into_iter(),
        );

        assert_eq!(
            indexes,
            [
                pg_idx("members_org_code_key", &["org_id", "code"], true),
                pg_idx("members_name_idx", &["name"], false),
            ]
        );
    }

    #[test]
    fn indexes_mysql_cannot_take_as_they_are_say_why() {
        let plain = pg_idx("i", &["a"], true);
        assert_eq!(plain.unsupported(), None);
        // InnoDB has only B-trees, and one finds what a hash index finds.
        let hash = PgIdx {
            method: "hash".into(),
            ..pg_idx("i", &["a"], false)
        };
        assert_eq!(hash.unsupported(), None);

        let partial = PgIdx {
            is_partial: true,
            ..pg_idx("i", &["a"], true)
        };
        assert!(partial.unsupported().unwrap().contains("partial"));
        let gin = PgIdx {
            method: "gin".into(),
            ..pg_idx("i", &["tags"], false)
        };
        assert!(gin.unsupported().unwrap().contains("a gin index"));
        let expression = pg_idx("i", &["a", ""], false);
        assert!(expression.unsupported().unwrap().contains("expression"));
    }

    #[test]
    fn postgres_foreign_key_rules_are_spelled_as_mysql_spells_them() {
        assert_eq!(pg_fk_rule("a"), "NO ACTION");
        assert_eq!(pg_fk_rule("r"), "RESTRICT");
        assert_eq!(pg_fk_rule("c"), "CASCADE");
        assert_eq!(pg_fk_rule("n"), "SET NULL");
        assert_eq!(pg_fk_rule("d"), "SET DEFAULT");
    }

    #[test]
    fn a_text_column_in_a_unique_index_or_a_foreign_key_gets_a_length() {
        let mut table = pg_table(
            "members",
            vec![
                named("email", pg_col("text")),
                named("bio", pg_col("text")),
                named("org_code", pg_col("text")),
                named("avatar", pg_col("bytea")),
            ],
            vec![],
        );
        table.indexes = vec![
            pg_idx("members_email_key", &["email"], true),
            pg_idx("members_bio_idx", &["bio"], false),
            pg_idx("members_avatar_idx", &["avatar"], false),
        ];
        table.fks = vec![ForeignKey {
            name: "members_org_code_fkey".into(),
            columns: vec!["org_code".into()],
            ref_table: "orgs".into(),
            ref_columns: vec!["code".into()],
            on_update: "NO ACTION".into(),
            on_delete: "NO ACTION".into(),
        }];

        let ddl = build_mysql_create_table(&table);
        assert!(ddl.contains("`email` VARCHAR(255)"), "{ddl}");
        assert!(ddl.contains("`org_code` VARCHAR(255)"), "{ddl}");
        // A plain index keeps the column whole and indexes a prefix of it.
        assert!(ddl.contains("`bio` LONGTEXT"), "{ddl}");
        assert_eq!(
            build_mysql_index(&table, &table.indexes[0]),
            "CREATE UNIQUE INDEX `members_email_key` ON `members` (`email`)"
        );
        assert_eq!(
            build_mysql_index(&table, &table.indexes[1]),
            "CREATE INDEX `members_bio_idx` ON `members` (`bio`(191))"
        );
        assert_eq!(
            build_mysql_index(&table, &table.indexes[2]),
            "CREATE INDEX `members_avatar_idx` ON `members` (`avatar`(191))"
        );

        // A partial UNIQUE index will not be created, so it asks nothing of
        // the column.
        table.indexes = vec![PgIdx {
            is_partial: true,
            ..pg_idx("members_email_key", &["email"], true)
        }];
        assert!(!table.is_keyed("email"));
    }

    #[test]
    fn a_mysql_index_over_two_columns_keeps_their_order() {
        let mut table = pg_table(
            "members",
            vec![
                named("org_id", pg_col("integer")),
                named("code", pg_col_varchar(20)),
            ],
            vec![],
        );
        table.indexes = vec![pg_idx("members_org_code", &["org_id", "code"], true)];
        assert_eq!(
            build_mysql_index(&table, &table.indexes[0]),
            "CREATE UNIQUE INDEX `members_org_code` ON `members` (`org_id`, `code`)"
        );
    }

    #[test]
    fn a_mysql_foreign_key_keeps_its_columns_and_rules() {
        let fk = |on_update: &str, on_delete: &str| ForeignKey {
            name: "members_org_fkey".into(),
            columns: vec!["org_id".into(), "code".into()],
            ref_table: "accounts".into(),
            ref_columns: vec!["org_id".into(), "code".into()],
            on_update: on_update.into(),
            on_delete: on_delete.into(),
        };

        let (ddl, left_out) =
            build_mysql_fk("members", "members_org_fkey", &fk("CASCADE", "SET NULL"));
        assert_eq!(
            ddl,
            "ALTER TABLE `members` ADD CONSTRAINT `members_org_fkey` \
             FOREIGN KEY (`org_id`, `code`) REFERENCES `accounts` (`org_id`, `code`) \
             ON UPDATE CASCADE ON DELETE SET NULL"
        );
        assert!(left_out.is_empty());

        let (ddl, _) = build_mysql_fk("members", "k", &fk("NO ACTION", "RESTRICT"));
        assert!(
            ddl.ends_with("(`org_id`, `code`) ON DELETE RESTRICT"),
            "{ddl}"
        );

        // InnoDB refuses SET DEFAULT: the key comes without it, and says so.
        let (ddl, left_out) = build_mysql_fk("members", "k", &fk("NO ACTION", "SET DEFAULT"));
        assert!(!ddl.contains("SET DEFAULT"), "{ddl}");
        assert_eq!(left_out.len(), 1);
        assert!(
            left_out[0].contains("ON DELETE SET DEFAULT"),
            "{}",
            left_out[0]
        );

        // Not a rule: nothing of it reaches the statement.
        let (ddl, _) = build_mysql_fk("members", "k", &fk("CASCADE; DROP TABLE x", "NO ACTION"));
        assert!(!ddl.contains("DROP"), "{ddl}");
    }

    #[test]
    fn a_foreign_key_name_used_on_two_tables_becomes_two_names() {
        let fk = |name: &str| ForeignKey {
            name: name.into(),
            columns: vec!["user_id".into()],
            ref_table: "users".into(),
            ref_columns: vec!["id".into()],
            on_update: "NO ACTION".into(),
            on_delete: "NO ACTION".into(),
        };
        let mut orders = pg_table("orders", vec![], vec![]);
        orders.fks = vec![fk("fk_user"), fk("orders_coupon_fkey")];
        let mut posts = pg_table("posts", vec![], vec![]);
        posts.fks = vec![fk("fk_user")];
        let mut long = pg_table(&"t".repeat(40), vec![], vec![]);
        long.fks = vec![fk(&format!("{}_fk", "f".repeat(40)))];
        let mut long_too = pg_table(&"u".repeat(40), vec![], vec![]);
        long_too.fks = vec![fk(&format!("{}_fk", "f".repeat(40)))];

        let names = mysql_fk_names(&[orders, posts, long, long_too]);
        let name = |table: &str, fk: &str| names[&(table.to_string(), fk.to_string())].clone();

        assert_eq!(name("orders", "fk_user"), "orders_fk_user");
        assert_eq!(name("posts", "fk_user"), "posts_fk_user");
        assert_eq!(name("orders", "orders_coupon_fkey"), "orders_coupon_fkey");
        let first = name(&"t".repeat(40), &format!("{}_fk", "f".repeat(40)));
        let second = name(&"u".repeat(40), &format!("{}_fk", "f".repeat(40)));
        assert!(first.len() <= MYSQL_IDENT_MAX && second.len() <= MYSQL_IDENT_MAX);
        assert_ne!(first, second);
    }

    // ── against real servers ──────────────────────────────────────────────────

    /// The migration against a real MySQL and a real PostgreSQL.
    ///
    /// These are `#[ignore]`d, so `cargo test` passes on a machine without
    /// databases. To run them, give both servers a port on the host, point two
    /// variables at administrative connections, and ask for the ignored tests:
    ///
    /// ```text
    /// docker run -d --name dipmig-mysql -e MYSQL_ROOT_PASSWORD=pw -p 127.0.0.1:33306:3306 mysql:8
    /// docker run -d --name dipmig-pg -e POSTGRES_PASSWORD=pw -p 127.0.0.1:35432:5432 postgres:18-alpine
    /// DIP_TEST_MYSQL=mysql://root:pw@127.0.0.1:33306 \
    /// DIP_TEST_PG=postgres://postgres:pw@127.0.0.1:35432/postgres \
    ///   cargo test db::migrate -- --ignored
    /// ```
    ///
    /// Every test drops and creates its own database, `dipmig_<test>`, on both
    /// servers, so they can run side by side and be repeated.
    mod live {
        use super::*;
        use std::str::FromStr;

        struct Servers {
            mysql: MySqlPool,
            pg: PgPool,
            /// The name of both databases.
            db: String,
        }

        async fn servers(test: &str) -> Servers {
            let db = format!("dipmig_{test}");
            let url = |var: &str| {
                std::env::var(var).unwrap_or_else(|_| panic!("{var} is not set — see `mod live`"))
            };

            // The connection options of `connect_mysql` and `connect_pg`.
            let mysql = MySqlConnectOptions::from_str(&url("DIP_TEST_MYSQL"))
                .expect("DIP_TEST_MYSQL is not a MySQL URL")
                .ssl_mode(MySqlSslMode::Preferred);
            let admin = MySqlPool::connect_with(mysql.clone()).await.unwrap();
            run_mysql(
                &admin,
                &[
                    &format!("DROP DATABASE IF EXISTS `{db}`"),
                    &format!("CREATE DATABASE `{db}`"),
                ],
            )
            .await;

            let pg = PgConnectOptions::from_str(&url("DIP_TEST_PG"))
                .expect("DIP_TEST_PG is not a PostgreSQL URL")
                .ssl_mode(PgSslMode::Disable);
            let admin = PgPool::connect_with(pg.clone()).await.unwrap();
            run_pg(
                &admin,
                &[
                    &format!("DROP DATABASE IF EXISTS \"{db}\""),
                    &format!("CREATE DATABASE \"{db}\""),
                ],
            )
            .await;

            Servers {
                mysql: MySqlPool::connect_with(mysql.database(&db)).await.unwrap(),
                pg: PgPool::connect_with(pg.database(&db)).await.unwrap(),
                db,
            }
        }

        impl Servers {
            async fn mysql_to_pg(&self, tables: Option<&[&str]>) -> Result<MigrateSummary> {
                let filter: Option<Vec<String>> =
                    tables.map(|t| t.iter().map(|s| s.to_string()).collect());
                migrate_mysql_to_pg(
                    self.mysql.clone(),
                    self.pg.clone(),
                    &self.db,
                    filter.as_deref(),
                    &Output::new(false),
                    false,
                )
                .await
            }

            async fn pg_to_mysql(&self, tables: Option<&[&str]>) -> Result<MigrateSummary> {
                let filter: Option<Vec<String>> =
                    tables.map(|t| t.iter().map(|s| s.to_string()).collect());
                migrate_pg_to_mysql(
                    self.pg.clone(),
                    self.mysql.clone(),
                    filter.as_deref(),
                    &Output::new(false),
                    false,
                )
                .await
            }
        }

        async fn run_mysql(pool: &MySqlPool, statements: &[&str]) {
            // One connection, so that a `SET` holds for what follows it.
            let mut conn = pool.acquire().await.unwrap();
            for sql in statements {
                sqlx::query(audited_sql(sql))
                    .execute(&mut *conn)
                    .await
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
        }

        async fn run_pg(pool: &PgPool, statements: &[&str]) {
            for sql in statements {
                sqlx::query(audited_sql(sql))
                    .execute(pool)
                    .await
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
        }

        /// The rows of a query whose columns are all text (`col::text`).
        async fn pg_rows(pool: &PgPool, sql: &str) -> Vec<Vec<Option<String>>> {
            let rows = sqlx::query(audited_sql(sql))
                .fetch_all(pool)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            rows.iter()
                .map(|r| (0..r.len()).map(|i| r.get(i)).collect())
                .collect()
        }

        /// The rows of a query whose columns are all strings (`CAST(col AS CHAR)`).
        async fn mysql_rows(pool: &MySqlPool, sql: &str) -> Vec<Vec<Option<String>>> {
            let rows = sqlx::query(audited_sql(sql))
                .fetch_all(pool)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
            rows.iter()
                .map(|r| (0..r.len()).map(|i| row_opt_str(r, i)).collect())
                .collect()
        }

        fn row(values: &[&str]) -> Vec<Option<String>> {
            values.iter().map(|v| Some(v.to_string())).collect()
        }

        fn error_of(result: Result<MigrateSummary>) -> String {
            match result {
                Ok(summary) => panic!("the migration went through: {summary:?}"),
                Err(e) => e.to_string(),
            }
        }

        // ── MySQL → PostgreSQL ────────────────────────────────────────────────

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn mysql_to_pg_carries_every_type() {
            let s = servers("m2p_types").await;
            run_mysql(
                &s.mysql,
                &[
                    "CREATE TABLE vals (id INT PRIMARY KEY, ts TIMESTAMP(6) NULL, \
                     dt DATETIME(3) NULL, d DATE, t TIME(3), b8 BIT(8), b1 BIT(1), \
                     dc DECIMAL(40,10), price DECIMAL(10,2), g POINT, y YEAR, \
                     e ENUM('a','b'), st SET('x','y'), j JSON, bl BLOB, vb VARBINARY(4), \
                     u BIGINT UNSIGNED, su SMALLINT UNSIGNED, tu TINYINT UNSIGNED, tn TINYINT, \
                     flag TINYINT(1), f FLOAT, db DOUBLE, txt TEXT, vc VARCHAR(20))",
                    // A TIMESTAMP is an instant: written at +02:00, it has to
                    // arrive as the same instant, not the same wall clock.
                    "SET time_zone = '+02:00'",
                    "INSERT INTO vals VALUES (1, '2024-06-15 15:05:07.123456', \
                     '2024-06-15 13:05:07.250', '2024-06-15', '13:05:07.500', b'00000101', b'1', \
                     123456789012345678901234567890.0123456789, 19.99, \
                     ST_GeomFromText('POINT(1 2)'), 2024, 'b', 'x,y', '{\"a\": 1}', x'cafe', \
                     x'00ff', 9223372036854775807, 40000, 255, -5, 1, 1.5, 2.25, 'it''s', 'héllo')",
                    "INSERT INTO vals (id) VALUES (2)",
                ],
            )
            .await;

            let summary = s.mysql_to_pg(None).await.unwrap();
            assert_eq!(summary.warnings, Vec::<String>::new());
            assert_eq!(summary.rows, 2);

            let rows = pg_rows(
                &s.pg,
                "SELECT ts::text, dt::text, d::text, t::text, b8::text, b1::text, dc::text, \
                 price::text, g::text, y::text, e::text, st::text, j::text, bl::text, vb::text, \
                 u::text, su::text, tu::text, tn::text, flag::text, f::text, db::text, txt::text, \
                 vc::text FROM vals ORDER BY id",
            )
            .await;
            assert_eq!(
                rows[0],
                row(&[
                    "2024-06-15 13:05:07.123456+00",
                    "2024-06-15 13:05:07.25",
                    "2024-06-15",
                    "13:05:07.5",
                    "00000101",
                    "1",
                    "123456789012345678901234567890.0123456789",
                    "19.99",
                    "POINT(1 2)",
                    "2024",
                    "b",
                    "x,y",
                    "{\"a\": 1}",
                    "\\xcafe",
                    "\\x00ff",
                    "9223372036854775807",
                    "40000",
                    "255",
                    "-5",
                    "true",
                    "1.5",
                    "2.25",
                    "it's",
                    "héllo",
                ])
            );
            // A NULL in the source is the only thing that is NULL in the target.
            assert_eq!(rows[1], vec![None; 24]);
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn mysql_to_pg_names_the_column_it_cannot_copy() {
            let s = servers("m2p_refuse").await;
            run_mysql(
                &s.mysql,
                &[
                    "CREATE TABLE shifts (id INT PRIMARY KEY, worked TIME)",
                    "INSERT INTO shifts VALUES (1, '100:30:00')",
                    "CREATE TABLE hashes (id INT PRIMARY KEY, h BIGINT UNSIGNED)",
                    "INSERT INTO hashes VALUES (1, 18446744073709551615)",
                ],
            )
            .await;

            let err = error_of(s.mysql_to_pg(Some(&["shifts"])).await);
            assert!(err.contains("`shifts`.`worked`"), "{err}");
            assert!(err.contains("100:30:00"), "{err}");

            let err = error_of(s.mysql_to_pg(Some(&["hashes"])).await);
            assert!(err.contains("`hashes`.`h`"), "{err}");
            assert!(err.contains("18446744073709551615"), "{err}");
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn mysql_to_pg_stores_zero_dates_as_null_and_says_so() {
            let s = servers("m2p_zero").await;
            run_mysql(
                &s.mysql,
                &[
                    "SET SESSION sql_mode = ''",
                    "CREATE TABLE posts (id INT PRIMARY KEY, \
                     gmt DATETIME NOT NULL DEFAULT '0000-00-00 00:00:00', seen DATE NULL)",
                    "INSERT INTO posts VALUES (1, '0000-00-00 00:00:00', '0000-00-00'), \
                     (2, '2024-01-02 03:04:05', NULL), (3, '0000-00-00 00:00:00', NULL)",
                ],
            )
            .await;

            let summary = s.mysql_to_pg(None).await.unwrap();

            assert_eq!(
                pg_rows(&s.pg, "SELECT gmt::text, seen::text FROM posts ORDER BY id").await,
                [
                    vec![None, None],
                    vec![Some("2024-01-02 03:04:05".to_string()), None],
                    vec![None, None],
                ]
            );
            let warnings = summary.warnings.join("\n");
            assert!(
                warnings.contains("\"posts\".\"gmt\": 2 zero date(s)")
                    && warnings.contains("NOT NULL dropped"),
                "{warnings}"
            );
            assert!(
                warnings.contains("\"posts\".\"seen\": 1 zero date(s)"),
                "{warnings}"
            );
            // The zero date was also the column's default.
            assert!(
                warnings.contains("default of \"posts\".\"gmt\" not migrated"),
                "{warnings}"
            );
            assert_eq!(summary.warnings.len(), 3, "{warnings}");
        }

        const USERS_AND_ORDERS: [&str; 4] = [
            "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(50))",
            "CREATE TABLE orders (id INT AUTO_INCREMENT PRIMARY KEY, user_id INT NOT NULL, \
             CONSTRAINT orders_user FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE)",
            "INSERT INTO users (email) VALUES ('a@x'), ('b@x')",
            "INSERT INTO orders (user_id) VALUES (1), (2), (2)",
        ];

        async fn count(pool: &PgPool, table: &str) -> Option<String> {
            pg_rows(pool, &format!("SELECT count(*)::text FROM \"{table}\"")).await[0][0].clone()
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn mysql_to_pg_a_second_run_keeps_every_row() {
            let s = servers("m2p_rerun").await;
            run_mysql(&s.mysql, &USERS_AND_ORDERS).await;

            for run in 1..=2 {
                let summary = s.mysql_to_pg(None).await.unwrap();
                assert_eq!(summary.warnings, Vec::<String>::new(), "run {run}");
                assert_eq!(summary.rows, 5, "run {run}");
                // `users` is emptied after `orders` was loaded only if the
                // TRUNCATE cascades along the key the first run created.
                assert_eq!(
                    count(&s.pg, "orders").await.as_deref(),
                    Some("3"),
                    "run {run}"
                );
                assert_eq!(
                    count(&s.pg, "users").await.as_deref(),
                    Some("2"),
                    "run {run}"
                );
                assert_eq!(
                    pg_rows(
                        &s.pg,
                        "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE contype = 'f'"
                    )
                    .await,
                    [row(&[
                        "FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE"
                    ])],
                    "run {run}"
                );
            }
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn mysql_to_pg_leaves_tables_outside_the_migration_alone() {
            let s = servers("m2p_outside").await;
            run_mysql(&s.mysql, &USERS_AND_ORDERS).await;
            s.mysql_to_pg(None).await.unwrap();
            // A table of the application's own, not in the source at all.
            run_pg(
                &s.pg,
                &[
                    "CREATE TABLE audit (id INT PRIMARY KEY, user_id INT REFERENCES users (id))",
                    "INSERT INTO audit VALUES (1, 1)",
                ],
            )
            .await;

            let err = error_of(s.mysql_to_pg(Some(&["users"])).await);

            // `users` cannot be reloaded under rows that point at it, and the
            // migration says which table that is instead of emptying it.
            assert!(err.contains("Cannot empty the target tables"), "{err}");
            assert!(err.contains("--tables"), "{err}");
            assert_eq!(count(&s.pg, "audit").await.as_deref(), Some("1"));
            assert_eq!(count(&s.pg, "orders").await.as_deref(), Some("3"));
            assert_eq!(count(&s.pg, "users").await.as_deref(), Some("2"));
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn mysql_to_pg_builds_the_foreign_keys_of_the_source() {
            let s = servers("m2p_fks").await;
            run_mysql(
                &s.mysql,
                &[
                    // Laravel's id() and foreignId().
                    "CREATE TABLE users (id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY, \
                     name VARCHAR(20))",
                    "CREATE TABLE posts (id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY, \
                     user_id BIGINT UNSIGNED NOT NULL, editor_id BIGINT UNSIGNED NULL, \
                     CONSTRAINT posts_user FOREIGN KEY (user_id) REFERENCES users (id) \
                       ON DELETE CASCADE ON UPDATE CASCADE, \
                     CONSTRAINT posts_editor FOREIGN KEY (editor_id) REFERENCES users (id) \
                       ON DELETE SET NULL)",
                    "CREATE TABLE pairs (a INT NOT NULL, b INT NOT NULL, PRIMARY KEY (a, b))",
                    "CREATE TABLE pair_notes (id INT PRIMARY KEY, a INT NOT NULL, b INT NOT NULL, \
                     CONSTRAINT pn_pair FOREIGN KEY (a, b) REFERENCES pairs (a, b))",
                    "INSERT INTO users (name) VALUES ('ann'), ('bob')",
                    "INSERT INTO posts (user_id, editor_id) VALUES (1, 2), (2, NULL)",
                    "INSERT INTO pairs VALUES (1, 2)",
                    "INSERT INTO pair_notes VALUES (1, 1, 2)",
                ],
            )
            .await;

            let summary = s.mysql_to_pg(None).await.unwrap();
            assert_eq!(summary.warnings, Vec::<String>::new());

            assert_eq!(
                pg_rows(
                    &s.pg,
                    "SELECT conname::text, pg_get_constraintdef(oid) FROM pg_constraint \
                     WHERE contype = 'f' ORDER BY conname"
                )
                .await,
                [
                    row(&["pn_pair", "FOREIGN KEY (a, b) REFERENCES pairs(a, b)"]),
                    row(&[
                        "posts_editor",
                        "FOREIGN KEY (editor_id) REFERENCES users(id) ON DELETE SET NULL"
                    ]),
                    row(&[
                        "posts_user",
                        "FOREIGN KEY (user_id) REFERENCES users(id) ON UPDATE CASCADE \
                         ON DELETE CASCADE"
                    ]),
                ]
            );

            // The rules do what they did in MySQL, and the sequence continues
            // after the copied rows.
            run_pg(&s.pg, &["DELETE FROM users WHERE id = 1"]).await;
            assert_eq!(count(&s.pg, "posts").await.as_deref(), Some("1"));
            assert_eq!(
                pg_rows(
                    &s.pg,
                    "INSERT INTO users (name) VALUES ('cy') RETURNING id::text"
                )
                .await,
                [row(&["3"])]
            );
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn mysql_to_pg_reports_what_the_target_refused() {
            let s = servers("m2p_refused_ddl").await;
            run_mysql(&s.mysql, &USERS_AND_ORDERS).await;

            // Without `users` there is nothing for the key to reference.
            let summary = s.mysql_to_pg(Some(&["orders"])).await.unwrap();

            assert_eq!(summary.rows, 3);
            assert_eq!(summary.warnings.len(), 1, "{:?}", summary.warnings);
            assert!(
                summary.warnings[0].contains("foreign key \"orders_user\" on \"orders\""),
                "{:?}",
                summary.warnings
            );
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn mysql_to_pg_keeps_an_index_name_used_on_two_tables() {
            let s = servers("m2p_indexes").await;
            run_mysql(
                &s.mysql,
                &[
                    "CREATE TABLE admins (id INT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(50), \
                     UNIQUE KEY email (email))",
                    "CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(50), \
                     name VARCHAR(50), bio TEXT, UNIQUE KEY email (email), \
                     KEY users_name_index (name), FULLTEXT KEY ft_bio (bio))",
                    "INSERT INTO admins (email) VALUES ('root@x')",
                    "INSERT INTO users (email, name) VALUES ('a@x', 'ann')",
                ],
            )
            .await;

            for run in 1..=2 {
                let summary = s.mysql_to_pg(None).await.unwrap();

                assert_eq!(
                    pg_rows(
                        &s.pg,
                        "SELECT tablename::text, indexname::text FROM pg_indexes \
                         WHERE schemaname = 'public' AND indexname NOT LIKE '%_pkey' \
                         ORDER BY 1, 2"
                    )
                    .await,
                    [
                        row(&["admins", "admins_email"]),
                        row(&["users", "users_email"]),
                        row(&["users", "users_name_index"]),
                    ],
                    "run {run}"
                );
                // The one index PostgreSQL has no counterpart for is named.
                assert_eq!(summary.warnings.len(), 1, "{:?}", summary.warnings);
                assert!(
                    summary.warnings[0].contains("`ft_bio`")
                        && summary.warnings[0].contains("FULLTEXT"),
                    "{:?}",
                    summary.warnings
                );
            }

            // `users.email` is still unique, which is what went missing.
            let duplicate = sqlx::query("INSERT INTO users (email) VALUES ('a@x')")
                .execute(&s.pg)
                .await;
            assert!(duplicate.is_err());
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn mysql_to_pg_carries_column_defaults() {
            let s = servers("m2p_defaults").await;
            run_mysql(
                &s.mysql,
                &["CREATE TABLE things (id INT AUTO_INCREMENT PRIMARY KEY, \
                     status VARCHAR(20) NOT NULL DEFAULT 'draft', qty INT NOT NULL DEFAULT 5, \
                     ratio DECIMAL(5,2) DEFAULT 0.50, active TINYINT(1) NOT NULL DEFAULT 1, \
                     created TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, \
                     note VARCHAR(10) DEFAULT 'it''s', token CHAR(36) DEFAULT (uuid()), \
                     touched TIMESTAMP NULL DEFAULT NULL ON UPDATE CURRENT_TIMESTAMP)"],
            )
            .await;

            let summary = s.mysql_to_pg(None).await.unwrap();

            // What does not translate is said, by column: an expression
            // default, and a column MySQL refreshes on every update.
            assert_eq!(summary.warnings.len(), 2, "{:?}", summary.warnings);
            assert!(
                summary.warnings[0].contains("\"things\".\"token\"")
                    && summary.warnings[0].contains("uuid()"),
                "{:?}",
                summary.warnings
            );
            assert!(
                summary.warnings[1].contains("\"things\".\"touched\"")
                    && summary.warnings[1].contains("ON UPDATE CURRENT_TIMESTAMP"),
                "{:?}",
                summary.warnings
            );
            run_pg(&s.pg, &["INSERT INTO things DEFAULT VALUES"]).await;
            assert_eq!(
                pg_rows(
                    &s.pg,
                    "SELECT id::text, status::text, qty::text, ratio::text, active::text, \
                     (created > now() - interval '1 minute')::text, note::text, token::text \
                     FROM things"
                )
                .await,
                [vec![
                    Some("1".to_string()),
                    Some("draft".to_string()),
                    Some("5".to_string()),
                    Some("0.50".to_string()),
                    Some("true".to_string()),
                    Some("true".to_string()),
                    Some("it's".to_string()),
                    None,
                ]]
            );
        }

        // ── PostgreSQL → MySQL ────────────────────────────────────────────────

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn pg_to_mysql_carries_every_type() {
            let s = servers("p2m_types").await;
            run_pg(
                &s.pg,
                &[
                    "CREATE TYPE mood AS ENUM ('sad', 'happy')",
                    "CREATE DOMAIN email AS VARCHAR(50)",
                    "CREATE TABLE vals (id INT PRIMARY KEY, u UUID, m mood, tags TEXT[], \
                     nums INT[], ip INET, iv INTERVAL, tz TIME WITH TIME ZONE, t TIME, \
                     bits BIT(8), vbits BIT VARYING(16), wide BIT VARYING, price NUMERIC, \
                     exact NUMERIC(40,10), ts TIMESTAMP, tstz TIMESTAMPTZ, f8 FLOAT8, b BOOLEAN, \
                     j JSONB, bin BYTEA, c CHAR(5), txt TEXT, mail email)",
                    "INSERT INTO vals VALUES (1, '6f1c2a8e-7d0b-4b56-9a43-0d5e6f7a8b9c', 'happy', \
                     '{a,b}', '{1,2}', '10.0.0.1', '1 day 02:00:00', '13:05:07+02', \
                     '13:05:07.123456', B'00000101', B'101', B'1010', 19.99, \
                     123456789012345678901234567890.0123456789, '2024-12-31 23:59:59.600', \
                     '2024-06-15 15:05:07.5+02', 1.5, true, '{\"a\": 1}', '\\xcafe', 'ab', \
                     'it''s', 'a@x')",
                    "INSERT INTO vals (id) VALUES (2)",
                ],
            )
            .await;

            let summary = s.pg_to_mysql(None).await.unwrap();
            assert_eq!(summary.warnings, Vec::<String>::new());
            assert_eq!(summary.rows, 2);

            let rows = mysql_rows(
                &s.mysql,
                "SELECT u, m, tags, nums, ip, iv, CAST(tz AS CHAR), CAST(t AS CHAR), \
                 LPAD(BIN(bits), 8, '0'), LPAD(BIN(vbits), 16, '0'), wide, \
                 CAST(price = 19.99 AS CHAR), CAST(exact AS CHAR), CAST(ts AS CHAR), \
                 CAST(tstz AS CHAR), CAST(f8 AS CHAR), CAST(b AS CHAR), CAST(j AS CHAR), \
                 HEX(bin), c, txt, mail FROM vals ORDER BY id",
            )
            .await;
            assert_eq!(
                rows[0],
                row(&[
                    "6f1c2a8e-7d0b-4b56-9a43-0d5e6f7a8b9c",
                    "happy",
                    "[\"a\",\"b\"]",
                    "[1,2]",
                    "10.0.0.1",
                    "1 day 02:00:00",
                    // 13:05:07+02 is 11:05:07 at UTC, like the timestamptz below.
                    "11:05:07.000000",
                    "13:05:07.123456",
                    "00000101",
                    "0000000000000101",
                    "1010",
                    "1",
                    "123456789012345678901234567890.0123456789",
                    // Not rounded into the next year.
                    "2024-12-31 23:59:59.600000",
                    "2024-06-15 13:05:07.500000",
                    "1.5",
                    "1",
                    "{\"a\": 1}",
                    "CAFE",
                    "ab",
                    "it's",
                    "a@x",
                ])
            );
            assert_eq!(rows[1], vec![None; 22]);
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn pg_to_mysql_names_the_column_it_cannot_copy() {
            let s = servers("p2m_refuse").await;
            run_pg(
                &s.pg,
                &[
                    "CREATE TABLE readings (id INT PRIMARY KEY, level FLOAT8)",
                    "INSERT INTO readings VALUES (1, 'NaN')",
                    "CREATE TABLE prices (id INT PRIMARY KEY, amount NUMERIC)",
                    "INSERT INTO prices VALUES (1, 'NaN')",
                    "CREATE TABLE leases (id INT PRIMARY KEY, until TIMESTAMP)",
                    "INSERT INTO leases VALUES (1, 'infinity')",
                ],
            )
            .await;

            for (table, column) in [
                ("readings", "level"),
                ("prices", "amount"),
                ("leases", "until"),
            ] {
                let err = error_of(s.pg_to_mysql(Some(&[table])).await);
                assert!(
                    err.contains(&format!("\"{table}\".\"{column}\"")),
                    "{table}: {err}"
                );
                // Refused, not written as NULL.
                assert_eq!(
                    mysql_rows(
                        &s.mysql,
                        &format!("SELECT CAST(COUNT(*) AS CHAR) FROM `{table}`")
                    )
                    .await,
                    [row(&["0"])],
                    "{table}"
                );
            }
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn pg_to_mysql_carries_identity_columns_and_defaults() {
            let s = servers("p2m_defaults").await;
            run_pg(
                &s.pg,
                &[
                    "CREATE TABLE things (id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, \
                     status VARCHAR(20) NOT NULL DEFAULT 'draft', qty INT NOT NULL DEFAULT -1, \
                     body TEXT DEFAULT 'it''s', meta JSONB DEFAULT '{}', \
                     active BOOLEAN NOT NULL DEFAULT true, created TIMESTAMP NOT NULL DEFAULT now(), \
                     stamp TIMESTAMPTZ(3) DEFAULT CURRENT_TIMESTAMP, \
                     token UUID DEFAULT gen_random_uuid())",
                    "INSERT INTO things (status) VALUES ('x'), ('y')",
                ],
            )
            .await;

            let summary = s.pg_to_mysql(None).await.unwrap();

            assert_eq!(summary.warnings.len(), 1, "{:?}", summary.warnings);
            assert!(
                summary.warnings[0].contains("`things`.`token`")
                    && summary.warnings[0].contains("gen_random_uuid()"),
                "{:?}",
                summary.warnings
            );
            // The identity column goes on counting, and every default applies.
            run_mysql(&s.mysql, &["INSERT INTO things () VALUES ()"]).await;
            assert_eq!(
                mysql_rows(
                    &s.mysql,
                    "SELECT CAST(id AS CHAR), status, CAST(qty AS CHAR), body, CAST(meta AS CHAR), \
                     CAST(active AS CHAR), CAST(created > NOW() - INTERVAL 1 MINUTE AS CHAR), \
                     CAST(stamp IS NOT NULL AS CHAR), token FROM things ORDER BY id DESC LIMIT 1"
                )
                .await,
                [vec![
                    Some("3".to_string()),
                    Some("draft".to_string()),
                    Some("-1".to_string()),
                    Some("it's".to_string()),
                    Some("{}".to_string()),
                    Some("1".to_string()),
                    Some("1".to_string()),
                    Some("1".to_string()),
                    None,
                ]]
            );
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn pg_to_mysql_loads_into_a_schema_that_has_foreign_keys() {
            let s = servers("p2m_fk_checks").await;
            run_pg(
                &s.pg,
                &[
                    // `a_children` sorts, and so loads, before `parents`.
                    "CREATE TABLE parents (id INT PRIMARY KEY, name TEXT)",
                    "CREATE TABLE a_children (id INT PRIMARY KEY, parent_id INT NOT NULL)",
                    "INSERT INTO parents VALUES (1, 'new'), (2, 'other')",
                    "INSERT INTO a_children VALUES (1, 1), (2, 2)",
                ],
            )
            .await;
            // The schema as the application's own migrations left it, with
            // rows from before.
            run_mysql(
                &s.mysql,
                &[
                    "CREATE TABLE parents (id INT PRIMARY KEY, name LONGTEXT)",
                    "CREATE TABLE a_children (id INT PRIMARY KEY, parent_id INT NOT NULL, \
                     CONSTRAINT child_parent FOREIGN KEY (parent_id) REFERENCES parents (id))",
                    "INSERT INTO parents VALUES (1, 'old')",
                    "INSERT INTO a_children VALUES (9, 1)",
                ],
            )
            .await;

            let summary = s.pg_to_mysql(None).await.unwrap();

            assert_eq!(summary.warnings, Vec::<String>::new());
            assert_eq!(
                mysql_rows(
                    &s.mysql,
                    "SELECT CAST(id AS CHAR), name FROM parents ORDER BY id"
                )
                .await,
                [row(&["1", "new"]), row(&["2", "other"])]
            );
            assert_eq!(
                mysql_rows(
                    &s.mysql,
                    "SELECT CAST(id AS CHAR) FROM a_children ORDER BY id"
                )
                .await,
                [row(&["1"]), row(&["2"])]
            );
            // The checks are back on for whoever uses the connection next.
            let mut conn = s.mysql.acquire().await.unwrap();
            for _ in 0..3 {
                let checks: i64 = sqlx::query_scalar("SELECT @@SESSION.foreign_key_checks")
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap();
                assert_eq!(checks, 1);
            }
        }

        /// MySQL's indexes on the migrated tables, other than primary keys:
        /// table, name, unique (0/1), and the columns with any prefix length.
        async fn mysql_indexes(pool: &MySqlPool) -> Vec<Vec<Option<String>>> {
            mysql_rows(
                pool,
                "SELECT TABLE_NAME, INDEX_NAME, CAST(1 - NON_UNIQUE AS CHAR), \
                 GROUP_CONCAT(CONCAT(COLUMN_NAME, IFNULL(CONCAT('(', SUB_PART, ')'), '')) \
                   ORDER BY SEQ_IN_INDEX) \
                 FROM INFORMATION_SCHEMA.STATISTICS \
                 WHERE TABLE_SCHEMA = DATABASE() AND INDEX_NAME <> 'PRIMARY' \
                 GROUP BY TABLE_NAME, INDEX_NAME, NON_UNIQUE ORDER BY TABLE_NAME, INDEX_NAME",
            )
            .await
        }

        /// MySQL's foreign keys: name, table, referenced table, columns →
        /// referenced columns, and both rules.
        async fn mysql_fks(pool: &MySqlPool) -> Vec<Vec<Option<String>>> {
            mysql_rows(
                pool,
                "SELECT r.CONSTRAINT_NAME, r.TABLE_NAME, r.REFERENCED_TABLE_NAME, \
                 GROUP_CONCAT(CONCAT(k.COLUMN_NAME, '->', k.REFERENCED_COLUMN_NAME) \
                   ORDER BY k.ORDINAL_POSITION), \
                 r.UPDATE_RULE, r.DELETE_RULE \
                 FROM INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS r \
                 JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE k \
                   ON k.CONSTRAINT_SCHEMA = r.CONSTRAINT_SCHEMA \
                  AND k.CONSTRAINT_NAME = r.CONSTRAINT_NAME AND k.TABLE_NAME = r.TABLE_NAME \
                 WHERE r.CONSTRAINT_SCHEMA = DATABASE() \
                 GROUP BY r.CONSTRAINT_NAME, r.TABLE_NAME, r.REFERENCED_TABLE_NAME, \
                   r.UPDATE_RULE, r.DELETE_RULE \
                 ORDER BY r.CONSTRAINT_NAME",
            )
            .await
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn pg_to_mysql_carries_indexes_and_foreign_keys() {
            let s = servers("p2m_keys").await;
            run_pg(
                &s.pg,
                &[
                    "CREATE TABLE accounts (org_id INT, code TEXT, name TEXT, \
                     PRIMARY KEY (org_id, code))",
                    "CREATE TABLE users (id SERIAL PRIMARY KEY, email TEXT NOT NULL UNIQUE, bio TEXT)",
                    "CREATE INDEX users_bio_idx ON users (bio)",
                    // `members` sorts, and so loads, before `users`.
                    "CREATE TABLE members (id INT PRIMARY KEY, org_id INT, code TEXT, \
                     user_id INT NOT NULL REFERENCES users (id) ON DELETE CASCADE, \
                     CONSTRAINT members_account_fkey FOREIGN KEY (org_id, code) \
                       REFERENCES accounts (org_id, code) ON UPDATE CASCADE ON DELETE SET NULL)",
                    "CREATE INDEX members_code_org_idx ON members (code, org_id)",
                    "INSERT INTO accounts VALUES (1, 'acme', 'Acme')",
                    "INSERT INTO users (email, bio) VALUES ('a@x', 'hi'), ('b@x', NULL)",
                    "INSERT INTO members VALUES (1, 1, 'acme', 1), (2, 1, 'acme', 2)",
                ],
            )
            .await;

            let summary = s.pg_to_mysql(None).await.unwrap();
            assert_eq!(summary.warnings, Vec::<String>::new());

            let indexes = mysql_indexes(&s.mysql).await;
            for expected in [
                row(&["users", "users_email_key", "1", "email"]),
                // A plain index on a TEXT column: a prefix of it.
                row(&["users", "users_bio_idx", "0", "bio(191)"]),
                row(&["members", "members_code_org_idx", "0", "code,org_id"]),
            ] {
                assert!(
                    indexes.contains(&expected),
                    "{expected:?} not in {indexes:?}"
                );
            }
            assert_eq!(
                mysql_fks(&s.mysql).await,
                [
                    row(&[
                        "members_account_fkey",
                        "members",
                        "accounts",
                        "org_id->org_id,code->code",
                        "CASCADE",
                        "SET NULL",
                    ]),
                    row(&[
                        "members_user_id_fkey",
                        "members",
                        "users",
                        "user_id->id",
                        "NO ACTION",
                        "CASCADE",
                    ]),
                ]
            );

            // The keys are live: deleting a user takes its membership along.
            run_mysql(&s.mysql, &["DELETE FROM users WHERE id = 1"]).await;
            assert_eq!(
                mysql_rows(&s.mysql, "SELECT CAST(id AS CHAR) FROM members ORDER BY id").await,
                [row(&["2"])]
            );
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn pg_to_mysql_says_what_it_cannot_carry() {
            let s = servers("p2m_unsupported").await;
            run_pg(
                &s.pg,
                &[
                    "CREATE TABLE authors (id INT PRIMARY KEY)",
                    "CREATE TABLE posts (id INT PRIMARY KEY, title TEXT, tags TEXT[], \
                     published BOOLEAN, author_id INT DEFAULT 0)",
                    "CREATE UNIQUE INDEX posts_published_title ON posts (title) WHERE published",
                    "CREATE INDEX posts_tags ON posts USING gin (tags)",
                    "CREATE INDEX posts_lower_title ON posts (lower(title))",
                    "CREATE INDEX posts_title ON posts (title)",
                    "ALTER TABLE posts ADD CONSTRAINT posts_author_fkey FOREIGN KEY (author_id) \
                     REFERENCES authors (id) ON DELETE SET DEFAULT",
                    "INSERT INTO authors VALUES (0), (1)",
                    "INSERT INTO posts VALUES (1, 'a', '{x,y}', true, 1), (2, 'a', '{}', false, 1)",
                ],
            )
            .await;

            let summary = s.pg_to_mysql(None).await.unwrap();

            assert_eq!(summary.rows, 4);
            let warned = |needle: &str| summary.warnings.iter().any(|w| w.contains(needle));
            assert_eq!(summary.warnings.len(), 4, "{:?}", summary.warnings);
            assert!(warned(
                "\"posts_published_title\" on `posts` not created: a partial index"
            ));
            assert!(warned("\"posts_tags\" on `posts` not created: a gin index"));
            assert!(warned(
                "\"posts_lower_title\" on `posts` not created: an index on an expression"
            ));
            assert!(warned(
                "\"posts_author_fkey\" on `posts`: ON DELETE SET DEFAULT"
            ));

            // What could be carried was.
            let indexes = mysql_indexes(&s.mysql).await;
            assert!(
                indexes.contains(&row(&["posts", "posts_title", "0", "title(191)"])),
                "{indexes:?}"
            );
            assert_eq!(
                mysql_fks(&s.mysql).await,
                [row(&[
                    "posts_author_fkey",
                    "posts",
                    "authors",
                    "author_id->id",
                    "NO ACTION",
                    "NO ACTION",
                ])]
            );
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn pg_to_mysql_a_second_run_keeps_one_of_each_key() {
            let s = servers("p2m_rerun_keys").await;
            run_pg(
                &s.pg,
                &[
                    "CREATE TABLE users (id SERIAL PRIMARY KEY, email TEXT NOT NULL UNIQUE)",
                    // `orders` sorts, and so loads, before the `users` it references.
                    "CREATE TABLE orders (id SERIAL PRIMARY KEY, \
                     user_id INT NOT NULL REFERENCES users (id) ON DELETE CASCADE)",
                    "CREATE INDEX orders_user_idx ON orders (user_id)",
                    "INSERT INTO users (email) VALUES ('a@x'), ('b@x')",
                    "INSERT INTO orders (user_id) VALUES (1), (2), (2)",
                ],
            )
            .await;

            let first = s.pg_to_mysql(None).await.unwrap();
            assert_eq!(first.warnings, Vec::<String>::new());
            let indexes = mysql_indexes(&s.mysql).await;
            let fks = mysql_fks(&s.mysql).await;

            let second = s.pg_to_mysql(None).await.unwrap();

            assert_eq!(second.warnings, Vec::<String>::new());
            assert_eq!(second.rows, 5);
            assert_eq!(mysql_indexes(&s.mysql).await, indexes);
            assert_eq!(mysql_fks(&s.mysql).await, fks);
            assert_eq!(fks.len(), 1);
            assert_eq!(
                mysql_rows(&s.mysql, "SELECT CAST(COUNT(*) AS CHAR) FROM orders").await,
                [row(&["3"])]
            );
        }

        #[tokio::test]
        #[ignore = "needs DIP_TEST_MYSQL and DIP_TEST_PG"]
        async fn pg_to_mysql_takes_a_text_primary_key() {
            let s = servers("p2m_text_pk").await;
            run_pg(
                &s.pg,
                &[
                    "CREATE TABLE pages (slug TEXT PRIMARY KEY, body TEXT)",
                    "INSERT INTO pages VALUES ('home', 'welcome')",
                ],
            )
            .await;

            let summary = s.pg_to_mysql(None).await.unwrap();

            assert_eq!(summary.warnings, Vec::<String>::new());
            assert_eq!(
                mysql_rows(&s.mysql, "SELECT slug, body FROM pages").await,
                [row(&["home", "welcome"])]
            );
            assert_eq!(
                mysql_rows(
                    &s.mysql,
                    "SELECT COLUMN_NAME, COLUMN_TYPE FROM INFORMATION_SCHEMA.COLUMNS \
                     WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'pages' \
                     ORDER BY ORDINAL_POSITION"
                )
                .await,
                [row(&["slug", "varchar(255)"]), row(&["body", "longtext"])]
            );
        }
    }
}
