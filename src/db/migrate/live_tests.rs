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
        let filter: Option<Vec<String>> = tables.map(|t| t.iter().map(|s| s.to_string()).collect());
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
        let filter: Option<Vec<String>> = tables.map(|t| t.iter().map(|s| s.to_string()).collect());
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
            summary.warnings[0].contains("`ft_bio`") && summary.warnings[0].contains("FULLTEXT"),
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
