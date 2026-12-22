//! PostgreSQL → MySQL: the order of the migration and the copying of rows.

use crate::utils::output::{Output, make_spinner};
use crate::utils::spinner::Spinner;
use crate::utils::style::Stylize;
use anyhow::Result;
use futures_util::TryStreamExt;
use sqlx::mysql::{MySqlConnection, MySqlPool};
use sqlx::postgres::PgPool;

use super::ddl_to_mysql::{
    build_mysql_create_table, build_mysql_fk, build_mysql_index, mysql_column_def,
    mysql_column_type, mysql_fk_names, pg_default_to_mysql, pg_select_expr,
};
use super::mysql_schema::{
    mysql_current_db, mysql_current_tables, mysql_get_fks, mysql_get_indexes,
};
use super::pg_schema::{
    PgCol, PgIdx, pg_get_columns, pg_get_fks, pg_get_indexes, pg_get_pk, pg_get_tables,
};
use super::schema::ForeignKey;
use super::sql::{audited_sql, fmt_num, mysql_ident, pg_ident};
use super::values::{CellValue, cell_to_mysql_literal, extract_pg_cell};
use super::{CHUNK_SIZE, MigrateSummary};

// ─── PostgreSQL → MySQL ───────────────────────────────────────────────────────

pub(super) struct PgTable {
    pub(super) name: String,
    pub(super) cols: Vec<PgCol>,
    pub(super) pk: Vec<String>,
    pub(super) indexes: Vec<PgIdx>,
    pub(super) fks: Vec<ForeignKey>,
}

impl PgTable {
    /// Whether MySQL has to hold this column whole in a key: it is in the
    /// primary key, in a UNIQUE index that will be created, or in a foreign
    /// key. A TEXT or BLOB column cannot be such a key at all (error 1170),
    /// and a prefix would change what the key means, so `mysql_column_type`
    /// gives these columns a bounded type instead.
    pub(super) fn is_keyed(&self, column: &str) -> bool {
        let named = |columns: &[String]| columns.iter().any(|c| c == column);
        named(&self.pk)
            || self
                .indexes
                .iter()
                .any(|idx| idx.is_unique && idx.unsupported().is_none() && named(&idx.columns))
            || self.fks.iter().any(|fk| named(&fk.columns))
    }
}

pub(super) async fn migrate_pg_to_mysql(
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
