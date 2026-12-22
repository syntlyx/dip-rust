//! DDL for a MySQL target: type mapping, defaults, tables, indexes, keys.

use anyhow::Result;
use std::collections::HashMap;

use super::ddl::{is_current_timestamp, shorten_ident};
use super::pg_schema::{PgCol, PgIdx};
use super::pg_to_mysql::PgTable;
use super::schema::ForeignKey;
use super::sql::{mysql_escape_str, mysql_ident, pg_ident};
use super::values::{is_bit_string, is_plain_number};

pub(super) fn pg_type_to_mysql(col: &PgCol) -> String {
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
pub(super) fn mysql_column_type(col: &PgCol, in_key: bool) -> String {
    let mapped = pg_type_to_mysql(col);
    match (in_key, mapped.as_str()) {
        (true, "LONGTEXT") => "VARCHAR(255)".to_string(),
        (true, "LONGBLOB") => "VARBINARY(255)".to_string(),
        _ => mapped,
    }
}

/// The width of a bit column, when MySQL has a BIT that wide (1 to 64).
pub(super) fn pg_bit_width(col: &PgCol) -> Option<i32> {
    col.char_max_len.filter(|width| (1..=64).contains(width))
}

/// How a PostgreSQL column is read: by its own type where the driver has one,
/// as text otherwise — numeric (exact at any size), uuid, enums, inet,
/// interval, bit strings and whatever else. An array is asked for as JSON.
pub(super) fn pg_select_expr(col: &PgCol) -> String {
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
pub(super) fn pg_default_to_mysql(col: &PgCol, mysql_type: &str) -> Result<Option<String>, String> {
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
pub(super) fn pg_quoted_literal(raw: &str) -> Option<String> {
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

/// `` `name` TYPE [NOT NULL] `` — a column as CREATE TABLE and MODIFY state it.
pub(super) fn mysql_column_def(col: &PgCol, in_key: bool) -> String {
    let null_part = if col.is_nullable { "" } else { " NOT NULL" };
    format!(
        "{} {}{}",
        mysql_ident(&col.name),
        mysql_column_type(col, in_key),
        null_part
    )
}

pub(super) fn build_mysql_create_table(table: &PgTable) -> String {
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

pub(super) fn build_mysql_index(table: &PgTable, idx: &PgIdx) -> String {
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
pub(super) const MYSQL_IDENT_MAX: usize = 64;

/// The name each foreign key gets in MySQL, by (table, name in PostgreSQL).
/// PostgreSQL names a constraint within its table, MySQL a foreign key within
/// the database: `fk_user` on two tables is one name there, and the second
/// ADD CONSTRAINT would be refused. Such a name gets its table in front.
pub(super) fn mysql_fk_names(tables: &[PgTable]) -> HashMap<(String, String), String> {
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
pub(super) fn build_mysql_fk(table: &str, name: &str, fk: &ForeignKey) -> (String, Vec<String>) {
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
