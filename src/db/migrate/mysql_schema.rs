//! MySQL schema introspection.

use anyhow::Result;
use sqlx::Row;
use sqlx::mysql::MySqlPool;
use std::collections::HashSet;

use super::schema::{FkColumn, ForeignKey, group_fk_columns};

#[derive(Debug)]
pub(super) struct MysqlCol {
    pub(super) name: String,
    pub(super) column_type: String, // raw type: "varchar(255)", "tinyint(1)", "int unsigned"
    pub(super) is_nullable: bool,
    pub(super) is_auto_increment: bool,
    /// `COLUMN_DEFAULT` as the server reports it; `None` for no default.
    pub(super) default: Option<String>,
    /// MySQL 8 marks an expression default (`CURRENT_TIMESTAMP`, `(uuid())`)
    /// with `DEFAULT_GENERATED`; without it the default is a plain value.
    pub(super) default_is_expression: bool,
    /// `ON UPDATE CURRENT_TIMESTAMP`: MySQL refreshes the column itself.
    pub(super) on_update_now: bool,
}

#[derive(Debug)]
pub(super) struct MysqlIdx {
    pub(super) name: String,
    pub(super) columns: Vec<String>,
    pub(super) is_unique: bool,
    /// `INDEX_TYPE`: BTREE, HASH, FULLTEXT, SPATIAL.
    pub(super) kind: String,
}

impl MysqlIdx {
    /// Why PostgreSQL cannot be given this index as a plain column index.
    pub(super) fn unsupported(&self) -> Option<&'static str> {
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
pub(super) fn row_opt_str(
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
pub(super) async fn mysql_is_mariadb(pool: &MySqlPool) -> bool {
    match sqlx::query("SELECT VERSION()").fetch_one(pool).await {
        Ok(row) => row_str(&row, 0).to_lowercase().contains("mariadb"),
        Err(_) => false,
    }
}

pub(super) async fn mysql_get_tables(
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
pub(super) async fn mysql_current_db(pool: &MySqlPool) -> Result<String> {
    let row = sqlx::query("SELECT DATABASE()").fetch_one(pool).await?;
    Ok(row_str(&row, 0))
}

/// The tables of the database this pool is connected to.
pub(super) async fn mysql_current_tables(pool: &MySqlPool) -> Result<HashSet<String>> {
    let rows = sqlx::query(
        "SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLES \
         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'BASE TABLE'",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(|r| row_str(r, 0)).collect())
}

pub(super) async fn mysql_get_columns(
    pool: &MySqlPool,
    db: &str,
    table: &str,
) -> Result<Vec<MysqlCol>> {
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

pub(super) async fn mysql_get_pk(pool: &MySqlPool, db: &str, table: &str) -> Result<Vec<String>> {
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

pub(super) async fn mysql_get_indexes(
    pool: &MySqlPool,
    db: &str,
    table: &str,
) -> Result<Vec<MysqlIdx>> {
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

pub(super) async fn mysql_get_fks(
    pool: &MySqlPool,
    db: &str,
    table: &str,
) -> Result<Vec<ForeignKey>> {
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
