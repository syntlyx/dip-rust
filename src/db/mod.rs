pub mod format;
pub mod migrate;
pub mod mysql;
pub mod postgres;

pub use format::{DumpFormat, gzip_output_requested};
pub use mysql::MySqlBackend;
pub use postgres::PostgresBackend;

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::process::Stdio;

use anyhow::Result;

use crate::project::ProjectConfig;
use crate::runtime::Runtime;
use crate::utils::output::Output;

// ─── config ──────────────────────────────────────────────────────────────────

pub struct DbConfig {
    pub db_name: String,
    pub password: String,
    pub user: String,
}

// ─── trait ───────────────────────────────────────────────────────────────────

pub trait DbBackend {
    fn name(&self) -> &str;
    /// Returns the argv for opening an interactive DB console inside the container.
    fn console_cmd(&self, config: &DbConfig) -> Vec<String>;
    /// Extra environment variables to pass via `docker exec -e` when opening a console.
    /// Backends use this to pass credentials without leaking them in command-line args.
    fn console_env(&self, _config: &DbConfig) -> Vec<(String, String)> {
        vec![]
    }
    fn dump(
        &self,
        runtime: &str,
        container_id: &str,
        config: &DbConfig,
        output_path: &Path,
        out: &Output,
    ) -> Result<()>;
    fn import(
        &self,
        runtime: &str,
        container_id: &str,
        config: &DbConfig,
        input_path: &Path,
        out: &Output,
    ) -> Result<()>;
}

// ─── label-based DB service ───────────────────────────────────────────────────

pub struct DbService {
    pub service_name: String,
    pub container_id: String,
    pub backend: Box<dyn DbBackend>,
    pub config: DbConfig,
}

/// Inspect all running compose containers and return those tagged with `dip.db` label.
/// Credentials are read directly from the container's environment, not from .env.
pub fn detect_by_labels(project: &ProjectConfig, verbose: bool) -> Result<Vec<DbService>> {
    Runtime::new(project.clone(), verbose, true).db_services()
}

// ─── shared execution helpers ────────────────────────────────────────────────

/// Run a dump command and write what it prints to `output_path`, gzipped when
/// the name asks for it.
///
/// `build_cmd` returns the dump command itself — `mysqldump …`, `pg_dump …` —
/// with nothing piped after it. Two things depend on that and on writing to a
/// file of its own first:
///
/// - The exit status is the dump's. Compressing inside the container
///   (`pg_dump | gzip`) reported gzip's, so a dump that failed outright still
///   "exported" a 20-byte archive.
/// - A dump that fails leaves `output_path` as it was. Yesterday's good
///   backup of the same name is not what a failed run should cost.
pub fn exec_dump(
    output_path: &Path,
    build_cmd: impl FnOnce() -> std::process::Command,
    out: &Output,
) -> Result<()> {
    let partial = partial_path(output_path);
    let written = dump_to(&partial, gzip_output_requested(output_path), build_cmd).and_then(|()| {
        std::fs::rename(&partial, output_path)
            .map_err(|e| anyhow::anyhow!("Cannot write output file {}: {e}", output_path.display()))
    });
    match written {
        Ok(()) => {
            out.success(&format!("Database exported to {}", output_path.display()));
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            Err(e)
        }
    }
}

/// Where a dump is written until it is known to be whole: next to its target,
/// so the final rename stays on one filesystem.
fn partial_path(output_path: &Path) -> std::path::PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(output_path.file_name().unwrap_or_default());
    name.push(".dip-partial");
    output_path.with_file_name(name)
}

fn dump_to(
    partial: &Path,
    gzip: bool,
    build_cmd: impl FnOnce() -> std::process::Command,
) -> Result<()> {
    use std::io::Write;

    let file = create_output_file(partial)?;
    let mut child = build_cmd().stdout(Stdio::piped()).spawn()?;
    let mut dump = child.stdout.take().expect("stdout is piped");

    let copied = (|| -> std::io::Result<()> {
        let file = std::io::BufWriter::new(file);
        if gzip {
            let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            std::io::copy(&mut dump, &mut encoder)?;
            encoder.finish()?.flush()
        } else {
            let mut file = file;
            std::io::copy(&mut dump, &mut file)?;
            file.flush()
        }
    })();

    if let Err(e) = copied {
        // Nowhere left to write to (a full disk, most likely): stop the dump
        // instead of leaving it blocked on a pipe nobody reads.
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!("Cannot write the dump: {e}");
    }

    if !child.wait()?.success() {
        anyhow::bail!(
            "Database dump failed — check that the container is running and credentials are correct"
        );
    }
    Ok(())
}

/// What an import sends around the dump itself.
#[derive(Default)]
pub struct ImportFraming {
    /// Sent before the dump.
    pub before: &'static str,
    /// Sent after it — only once the whole dump has gone through.
    pub after: &'static str,
    /// The client carries on after a failed statement and exits 0 all the
    /// same (psql does). Its error lines are then counted here, since its
    /// exit status says nothing.
    pub count_errors: bool,
}

/// Stream a dump file into the client `build_cmd` runs in the container.
///
/// The command reads SQL from stdin. This avoids runtime-specific `docker cp`
/// / `container cp` behavior and works for both Docker and Apple Container.
///
/// A gzipped dump is inflated here, not in the container: a stream that turns
/// out to be cut short is then an error dip sees, and the import stops
/// without `framing.after` — the COMMIT — ever being sent. Piped through
/// `gunzip` inside the container, the same file imported as far as it went
/// and was committed.
///
/// The format comes from the file's bytes, not its name — see [`format::detect`]
/// for why that distinction matters.
pub fn exec_import(
    input_path: &Path,
    framing: ImportFraming,
    build_cmd: impl FnOnce() -> std::process::Command,
    out: &Output,
) -> Result<()> {
    use std::io::Write;

    let dump_format = format::detect(input_path)?;
    let input = File::open(input_path)
        .map_err(|e| anyhow::anyhow!("Cannot open import file {}: {e}", input_path.display()))?;
    let input = std::io::BufReader::new(input);
    let mut dump: Box<dyn std::io::Read> = match dump_format {
        DumpFormat::GzipSql => Box::new(flate2::read::MultiGzDecoder::new(input)),
        DumpFormat::Sql => Box::new(input),
    };

    out.info(&format!(
        "Streaming dump file into container ({dump_format})..."
    ));

    let mut command = build_cmd();
    command.stdin(Stdio::piped());
    if framing.count_errors {
        command.stderr(Stdio::piped());
    }
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");

    // The client's stderr is shown as it comes, and its errors counted.
    let error_count = child.stderr.take().map(|stderr| {
        std::thread::spawn(move || {
            let mut errors = 0usize;
            for line in crate::utils::lossy_lines(stderr) {
                if is_client_error(&line) {
                    errors += 1;
                }
                eprintln!("{line}");
            }
            errors
        })
    });

    let fed = (|| -> std::io::Result<()> {
        stdin.write_all(framing.before.as_bytes())?;
        std::io::copy(&mut dump, &mut stdin)?;
        stdin.write_all(framing.after.as_bytes())
    })();

    let status = match fed {
        Ok(()) => {
            drop(stdin);
            child.wait()?
        }
        // The client went away first and has said why on its own stderr.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            drop(stdin);
            child.wait()?
        }
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!(
                "Cannot read {}: {e}\n  \
                 The import was stopped part-way. Check the database before relying on it.",
                input_path.display()
            );
        }
    };
    let errors = error_count
        .and_then(|thread| thread.join().ok())
        .unwrap_or(0);

    if !status.success() {
        anyhow::bail!("Database import failed");
    }
    if errors > 0 {
        anyhow::bail!(
            "Database import finished, but {errors} statement(s) failed (shown above) and \
             were skipped — the database does not match the dump"
        );
    }
    out.success("Database imported successfully");
    Ok(())
}

/// Whether a line of a database client's stderr reports a failed statement.
/// psql prints `ERROR:  …`, or `psql:<file>:<line>: ERROR:  …` with a file.
fn is_client_error(line: &str) -> bool {
    line.starts_with("ERROR:") || line.contains(": ERROR:") || line.starts_with("FATAL:")
}

// ─── compression helpers ──────────────────────────────────────────────────────

/// Create the local output file for a dump, returning an error with the path
/// in the message if it fails.
pub fn create_output_file(path: &Path) -> Result<std::fs::File> {
    std::fs::File::create(path)
        .map_err(|e| anyhow::anyhow!("Cannot create output file {}: {e}", path.display()))
}

// ─── legacy env-based detection ──────────────────────────────────────────────

/// Detect which database backend is configured from .env variables.
/// MySQL is checked first (MYSQL_DATABASE + MYSQL_ROOT_PASSWORD).
/// PostgreSQL is checked second (POSTGRES_DB + POSTGRES_PASSWORD, or PG* aliases).
pub fn detect(env: &HashMap<String, String>) -> Result<(Box<dyn DbBackend>, DbConfig)> {
    if let (Some(db_name), Some(password)) =
        (env.get("MYSQL_DATABASE"), env.get("MYSQL_ROOT_PASSWORD"))
    {
        return Ok((
            Box::new(MySqlBackend),
            DbConfig {
                db_name: db_name.clone(),
                password: password.clone(),
                user: "root".to_string(),
            },
        ));
    }

    if let (Some(db_name), Some(password)) = (
        env.get("POSTGRES_DB").or_else(|| env.get("PGDATABASE")),
        env.get("POSTGRES_PASSWORD")
            .or_else(|| env.get("PGPASSWORD")),
    ) {
        let user = env
            .get("POSTGRES_USER")
            .or_else(|| env.get("PGUSER"))
            .cloned()
            .unwrap_or_else(|| "postgres".to_string());
        return Ok((
            Box::new(PostgresBackend),
            DbConfig {
                db_name: db_name.clone(),
                password: password.clone(),
                user,
            },
        ));
    }

    anyhow::bail!(
        "No database credentials found in .env\n  \
         MySQL:      set MYSQL_DATABASE + MYSQL_ROOT_PASSWORD\n  \
         PostgreSQL: set POSTGRES_DB + POSTGRES_PASSWORD"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── exec_dump() / exec_import() ───────────────────────────────────────────

    fn quiet() -> Output {
        Output::new(true)
    }

    /// A stand-in for the command that would run in the container.
    fn sh(script: &str, args: &[&Path]) -> std::process::Command {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", script, "sh"]).args(args);
        command
    }

    fn gzipped(text: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(text).unwrap();
        encoder.finish().unwrap()
    }

    fn gunzipped(bytes: &[u8]) -> String {
        use std::io::Read;
        let mut text = String::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_string(&mut text)
            .unwrap();
        text
    }

    #[test]
    fn a_dump_is_written_plain_or_gzipped_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let dump = || sh("printf 'CREATE TABLE t (id int);\\n'", &[]);

        let plain = dir.path().join("backup.sql");
        exec_dump(&plain, dump, &quiet()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&plain).unwrap(),
            "CREATE TABLE t (id int);\n"
        );

        let gz = dir.path().join("backup.sql.gz");
        exec_dump(&gz, dump, &quiet()).unwrap();
        assert_eq!(
            gunzipped(&std::fs::read(&gz).unwrap()),
            "CREATE TABLE t (id int);\n"
        );

        // Nothing else is left lying next to them.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_failed_dump_is_an_error_and_keeps_the_file_that_was_there() {
        let dir = tempfile::tempdir().unwrap();
        // Prints half a dump, then fails — as mysqldump does on a broken view.
        let failing = || sh("printf 'half a dump'; exit 2", &[]);

        for name in ["backup.sql", "backup.sql.gz"] {
            let path = dir.path().join(name);
            std::fs::write(&path, "yesterday's good backup").unwrap();

            let error = exec_dump(&path, failing, &quiet()).unwrap_err().to_string();

            assert!(error.contains("Database dump failed"), "{name}: {error}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "yesterday's good backup",
                "{name}"
            );
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn an_import_sends_the_dump_inflated_and_framed() {
        let dir = tempfile::tempdir().unwrap();
        let received = dir.path().join("received");
        let framing = || ImportFraming {
            before: "BEGIN;\n",
            after: "COMMIT;\n",
            count_errors: false,
        };

        for (name, bytes) in [
            ("dump.sql", b"INSERT 1;\n".to_vec()),
            // Named .sql, gzip inside: the bytes decide.
            ("renamed.sql", gzipped(b"INSERT 1;\n")),
        ] {
            let input = dir.path().join(name);
            std::fs::write(&input, bytes).unwrap();

            exec_import(
                &input,
                framing(),
                || sh("cat > \"$1\"", &[&received]),
                &quiet(),
            )
            .unwrap_or_else(|e| panic!("{name}: {e}"));

            assert_eq!(
                std::fs::read_to_string(&received).unwrap(),
                "BEGIN;\nINSERT 1;\nCOMMIT;\n",
                "{name}"
            );
        }
    }

    #[test]
    fn a_gzip_dump_cut_short_is_an_error_and_is_never_committed() {
        let dir = tempfile::tempdir().unwrap();
        let received = dir.path().join("received");
        // Enough rows that the cut falls well past the part `format::detect`
        // inflates to recognise the file.
        let rows: String = (0..20_000)
            .map(|n| format!("INSERT INTO t VALUES ({n});\n"))
            .collect();
        let whole = gzipped(rows.as_bytes());
        let input = dir.path().join("dump.sql.gz");
        std::fs::write(&input, &whole[..whole.len() / 2]).unwrap();

        let framing = ImportFraming {
            before: "",
            after: "COMMIT;\n",
            count_errors: false,
        };
        let error = exec_import(
            &input,
            framing,
            || sh("cat > \"$1\"", &[&received]),
            &quiet(),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("stopped part-way"), "{error}");
        let received = std::fs::read_to_string(&received).unwrap_or_default();
        assert!(
            !received.contains("COMMIT"),
            "the partial import was committed"
        );
    }

    #[test]
    fn a_client_that_fails_fails_the_import() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("dump.sql");
        std::fs::write(&input, "INSERT 1;\n").unwrap();

        let error = exec_import(
            &input,
            ImportFraming::default(),
            || sh("cat > /dev/null; exit 1", &[]),
            &quiet(),
        )
        .unwrap_err()
        .to_string();

        assert_eq!(error, "Database import failed");
    }

    #[test]
    fn statements_psql_skipped_fail_the_import_even_though_it_exits_zero() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("dump.sql");
        std::fs::write(&input, "CREATE TABLE t ();\n").unwrap();
        let framing = || ImportFraming {
            count_errors: true,
            ..ImportFraming::default()
        };

        let complaining = || {
            sh(
                "cat > /dev/null; echo 'ERROR:  relation \"t\" already exists' >&2; \
                 echo 'NOTICE:  nothing to see' >&2; exit 0",
                &[],
            )
        };
        let error = exec_import(&input, framing(), complaining, &quiet())
            .unwrap_err()
            .to_string();
        assert!(error.contains("1 statement(s) failed"), "{error}");

        // Notices alone are not errors.
        let chatty = || {
            sh(
                "cat > /dev/null; echo 'NOTICE:  table \"t\" does not exist, skipping' >&2",
                &[],
            )
        };
        exec_import(&input, framing(), chatty, &quiet()).unwrap();
    }

    #[test]
    fn client_error_lines_are_told_from_the_rest() {
        assert!(is_client_error("ERROR:  relation \"t\" already exists"));
        assert!(is_client_error(
            "psql:dump.sql:12: ERROR:  syntax error at or near \"x\""
        ));
        assert!(is_client_error("FATAL:  terminating connection"));
        assert!(!is_client_error(
            "NOTICE:  table \"t\" does not exist, skipping"
        ));
        assert!(!is_client_error("WARNING:  no privileges could be revoked"));
        assert!(!is_client_error("DETAIL:  Key (id)=(1) already exists."));
    }

    // ── detect() ──────────────────────────────────────────────────────────────

    #[test]
    fn detects_mysql() {
        let env = HashMap::from([
            ("MYSQL_DATABASE".to_string(), "mydb".to_string()),
            ("MYSQL_ROOT_PASSWORD".to_string(), "secret".to_string()),
        ]);
        let (backend, cfg) = detect(&env).unwrap();
        assert_eq!(backend.name(), "mysql");
        assert_eq!(cfg.db_name, "mydb");
        assert_eq!(cfg.user, "root");
    }

    #[test]
    fn detects_postgres_primary_vars() {
        let env = HashMap::from([
            ("POSTGRES_DB".to_string(), "pgdb".to_string()),
            ("POSTGRES_PASSWORD".to_string(), "pgpass".to_string()),
            ("POSTGRES_USER".to_string(), "pguser".to_string()),
        ]);
        let (backend, cfg) = detect(&env).unwrap();
        assert_eq!(backend.name(), "postgres");
        assert_eq!(cfg.db_name, "pgdb");
        assert_eq!(cfg.user, "pguser");
    }

    #[test]
    fn detects_postgres_pg_aliases() {
        let env = HashMap::from([
            ("PGDATABASE".to_string(), "pgdb".to_string()),
            ("PGPASSWORD".to_string(), "pgpass".to_string()),
        ]);
        let (backend, cfg) = detect(&env).unwrap();
        assert_eq!(backend.name(), "postgres");
        assert_eq!(cfg.user, "postgres"); // default user
    }

    #[test]
    fn mysql_takes_priority_over_postgres() {
        let env = HashMap::from([
            ("MYSQL_DATABASE".to_string(), "mydb".to_string()),
            ("MYSQL_ROOT_PASSWORD".to_string(), "secret".to_string()),
            ("POSTGRES_DB".to_string(), "pgdb".to_string()),
            ("POSTGRES_PASSWORD".to_string(), "pgpass".to_string()),
        ]);
        let (backend, _) = detect(&env).unwrap();
        assert_eq!(backend.name(), "mysql");
    }

    #[test]
    fn empty_env_returns_error() {
        let env = HashMap::new();
        assert!(detect(&env).is_err());
    }
}
