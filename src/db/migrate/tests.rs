//! Unit tests; they share the fixtures at the top.

use super::ddl::is_current_timestamp;
use super::ddl_to_mysql::{
    MYSQL_IDENT_MAX, build_mysql_create_table, build_mysql_fk, build_mysql_index,
    mysql_column_type, mysql_fk_names, pg_default_to_mysql, pg_quoted_literal, pg_select_expr,
    pg_type_to_mysql,
};
use super::ddl_to_pg::{
    PG_IDENT_MAX, build_pg_create_table, build_pg_fk, build_pg_index, mysql_default_to_pg,
    mysql_select_expr, mysql_type_to_pg, pg_index_name,
};
use super::mysql_schema::{MysqlCol, MysqlIdx, row_opt_str};
use super::mysql_to_pg::migrate_mysql_to_pg;
use super::pg_schema::{PgCol, PgIdx, PgIdxColumn, group_pg_index_columns, pg_fk_rule};
use super::pg_to_mysql::{PgTable, migrate_pg_to_mysql};
use super::schema::{FkColumn, ForeignKey, group_fk_columns};
use super::sql::{
    audited_sql, fmt_num, hex_encode, mysql_escape_str, mysql_ident, pg_ident, pg_string_literal,
};
use super::values::{
    CellValue, cell_to_mysql_literal, cell_to_pg_literal, is_plain_number, is_zero_date,
    parse_date, parse_datetime, parse_time,
};
use super::*;
use crate::utils::output::Output;
use anyhow::Result;
use sqlx::Row;
use sqlx::mysql::{MySqlConnectOptions, MySqlPool, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgPool, PgSslMode};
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

    let (ddl, left_out) = build_mysql_fk("members", "members_org_fkey", &fk("CASCADE", "SET NULL"));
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
#[path = "live_tests.rs"]
mod live;
