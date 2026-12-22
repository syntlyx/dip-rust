//! Values read from either server, their text forms and SQL literals.

use anyhow::Result;
use sqlx::Row;
use time::macros::format_description;
use time::{Date, Month, PrimitiveDateTime, Time};

use super::ddl_to_mysql::pg_bit_width;
use super::ddl_to_pg::mysql_base_type;
use super::mysql_schema::MysqlCol;
use super::pg_schema::PgCol;
use super::sql::{hex_encode, mysql_escape_str, pg_string_literal};

// ─── value extraction ─────────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
pub(super) enum CellValue {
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
pub(super) enum MysqlCell {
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

pub(super) fn extract_mysql_cell(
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

pub(super) fn extract_pg_cell(
    row: &sqlx::postgres::PgRow,
    idx: usize,
    col: &PgCol,
) -> Result<CellValue> {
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
pub(super) fn is_plain_number(s: &str) -> bool {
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

pub(super) fn is_bit_string(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b == b'0' || b == b'1')
}

/// MySQL's `0000-00-00`, alone or leading a `0000-00-00 00:00:00`.
pub(super) fn is_zero_date(s: &str) -> bool {
    s.starts_with("0000-00-00")
}

/// `YYYY-MM-DD`.
pub(super) fn parse_date(s: &str) -> Result<Date> {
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
pub(super) fn parse_time(s: &str) -> Result<Time> {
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
pub(super) fn parse_datetime(s: &str) -> Result<PrimitiveDateTime> {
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

pub(super) fn cell_to_pg_literal(val: &CellValue) -> String {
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

pub(super) fn cell_to_mysql_literal(val: &CellValue) -> String {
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
