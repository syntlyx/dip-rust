//! DDL for a PostgreSQL target: type mapping, defaults, tables, indexes, keys.

use anyhow::Result;

use super::ddl::{is_current_timestamp, shorten_ident};
use super::mysql_schema::{MysqlCol, MysqlIdx};
use super::schema::ForeignKey;
use super::sql::{mysql_ident, pg_ident, pg_string_literal};
use super::values::{is_bit_string, is_plain_number, is_zero_date};

/// `int unsigned` → `int`, `varchar(255)` → `varchar`, `DECIMAL(10,2)` → `decimal`.
pub(super) fn mysql_base_type(column_type: &str) -> String {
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

pub(super) fn mysql_type_to_pg(col: &MysqlCol) -> String {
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
pub(super) fn mysql_select_expr(col: &MysqlCol) -> String {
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
pub(super) fn mysql_default_to_pg(col: &MysqlCol, mariadb: bool) -> Result<Option<String>, String> {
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

pub(super) fn build_pg_create_table(table: &str, cols: &[MysqlCol], pk: &[String]) -> String {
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

/// PostgreSQL's limit for an identifier, in bytes.
pub(super) const PG_IDENT_MAX: usize = 63;

/// The name an index gets in PostgreSQL. MySQL names an index within its
/// table, PostgreSQL within the schema: `email` on two tables is one name
/// there, and `CREATE INDEX IF NOT EXISTS email` quietly skipped the second —
/// a UNIQUE index included. So the table goes into the name, unless it
/// already leads it (`users_email_unique`).
pub(super) fn pg_index_name(table: &str, index: &str) -> String {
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

pub(super) fn build_pg_index(table: &str, idx: &MysqlIdx) -> String {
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

pub(super) fn build_pg_fk(table: &str, fk: &ForeignKey) -> String {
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
