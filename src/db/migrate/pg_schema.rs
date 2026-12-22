//! PostgreSQL schema introspection.

use anyhow::Result;
use sqlx::Row;
use sqlx::postgres::PgPool;
use std::collections::HashSet;

use super::schema::{FkColumn, ForeignKey, group_fk_columns};

#[derive(Debug)]
pub(super) struct PgCol {
    pub(super) name: String,
    pub(super) data_type: String, // from information_schema: "integer", "character varying", etc.
    /// Length of a character type, and of `bit`/`bit varying`.
    pub(super) char_max_len: Option<i32>,
    pub(super) numeric_precision: Option<i32>,
    pub(super) numeric_scale: Option<i32>,
    /// Fractional-second digits of a time or timestamp type.
    pub(super) datetime_precision: Option<i32>,
    pub(super) is_nullable: bool,
    /// `serial` (a `nextval` default) or an identity column.
    pub(super) is_serial: bool,
    /// `column_default` as PostgreSQL prints it, e.g. `'draft'::character varying`.
    pub(super) default: Option<String>,
}

pub(super) async fn pg_get_tables(pool: &PgPool, filter: Option<&[String]>) -> Result<Vec<String>> {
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

pub(super) async fn pg_get_pk(pool: &PgPool, table: &str) -> Result<Vec<String>> {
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

pub(super) async fn pg_get_columns(pool: &PgPool, table: &str) -> Result<Vec<PgCol>> {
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
pub(super) struct PgIdx {
    pub(super) name: String,
    /// The key columns in order. An empty name stands for an expression.
    pub(super) columns: Vec<String>,
    pub(super) is_unique: bool,
    /// The access method: btree, hash, gin, gist, brin, spgist.
    pub(super) method: String,
    /// `WHERE …`: the index covers only some of the rows.
    pub(super) is_partial: bool,
    /// `INCLUDE (…)`: columns stored in the index without being keys.
    pub(super) has_include: bool,
}

impl PgIdx {
    /// Why MySQL cannot be given this index as it is.
    pub(super) fn unsupported(&self) -> Option<String> {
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
pub(super) struct PgIdxColumn {
    pub(super) index: String,
    /// Empty for an expression.
    pub(super) column: String,
    pub(super) is_unique: bool,
    pub(super) method: String,
    pub(super) is_partial: bool,
    pub(super) has_include: bool,
}

/// The query lists an index once per key column; these are put back
/// together here, in key order.
pub(super) fn group_pg_index_columns(rows: impl Iterator<Item = PgIdxColumn>) -> Vec<PgIdx> {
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
pub(super) async fn pg_get_indexes(pool: &PgPool, table: &str) -> Result<Vec<PgIdx>> {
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
pub(super) async fn pg_get_fks(pool: &PgPool, table: &str) -> Result<Vec<ForeignKey>> {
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
pub(super) fn pg_fk_rule(code: &str) -> String {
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
pub(super) async fn pg_index_names(pool: &PgPool, table: &str) -> Result<HashSet<String>> {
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
