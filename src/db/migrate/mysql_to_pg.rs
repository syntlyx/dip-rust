//! MySQL → PostgreSQL: the order of the migration and the copying of rows.

use crate::utils::output::{Output, make_spinner};
use crate::utils::spinner::Spinner;
use crate::utils::style::Stylize;
use anyhow::Result;
use futures_util::TryStreamExt;
use sqlx::mysql::MySqlPool;
use sqlx::postgres::PgPool;
use std::collections::HashSet;

use super::ddl_to_pg::{
    build_pg_create_table, build_pg_fk, build_pg_index, mysql_default_to_pg, mysql_select_expr,
    pg_index_name,
};
use super::mysql_schema::{
    MysqlCol, MysqlIdx, mysql_get_columns, mysql_get_fks, mysql_get_indexes, mysql_get_pk,
    mysql_get_tables, mysql_is_mariadb,
};
use super::pg_schema::{pg_get_tables, pg_index_names};
use super::schema::ForeignKey;
use super::sql::{audited_sql, fmt_num, mysql_ident, pg_error, pg_ident, pg_string_literal};
use super::values::{CellValue, MysqlCell, cell_to_pg_literal, extract_mysql_cell};
use super::{CHUNK_SIZE, MigrateSummary};

// ─── MySQL → PostgreSQL ───────────────────────────────────────────────────────

struct MysqlTable {
    name: String,
    cols: Vec<MysqlCol>,
    pk: Vec<String>,
    indexes: Vec<MysqlIdx>,
    fks: Vec<ForeignKey>,
}

pub(super) async fn migrate_mysql_to_pg(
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
