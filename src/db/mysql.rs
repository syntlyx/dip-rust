use std::path::Path;

use anyhow::Result;

use super::{DbBackend, DbConfig, ImportFraming, exec_dump, exec_import};
use crate::runtime::container_exec_command;
use crate::utils::output::Output;

pub struct MySqlBackend;

/// The command that runs MySQL's client program `program` in the container,
/// or MariaDB's name for it where the MySQL one is missing.
///
/// MariaDB 11 images no longer ship `mysql` or `mysqldump`, only `mariadb`
/// and `mariadb-dump`; 10.x ships both, and MySQL images only the first. The
/// container's own shell picks: it is there in every one of those images.
fn client(program: &str, args: impl IntoIterator<Item = String>) -> Vec<String> {
    let mariadb = match program {
        "mysql" => "mariadb",
        "mysqldump" => "mariadb-dump",
        "mysqladmin" => "mariadb-admin",
        other => other,
    };
    let mut command = vec![
        "sh".to_string(),
        "-c".to_string(),
        r#"if command -v "$1" >/dev/null 2>&1; then p=$1; else p=$2; fi; shift 2; exec "$p" "$@""#
            .to_string(),
        "sh".to_string(),
        program.to_string(),
        mariadb.to_string(),
    ];
    command.extend(args);
    command
}

impl DbBackend for MySqlBackend {
    fn name(&self) -> &str {
        "mysql"
    }

    fn console_cmd(&self, config: &DbConfig) -> Vec<String> {
        // Password is NOT passed here — it comes via console_env() as MYSQL_PWD.
        client(
            "mysql",
            [
                "-u".to_string(),
                config.user.clone(),
                config.db_name.clone(),
            ],
        )
    }

    // MYSQL_PWD is passed via `docker exec -e`, so the password never appears in
    // command-line arguments (visible in `ps aux` / `/proc/*/cmdline`).
    fn console_env(&self, config: &DbConfig) -> Vec<(String, String)> {
        vec![("MYSQL_PWD".to_string(), config.password.clone())]
    }

    fn dump(
        &self,
        runtime: &str,
        container_id: &str,
        config: &DbConfig,
        output_path: &Path,
        out: &Output,
    ) -> Result<()> {
        out.info(&format!(
            "Exporting MySQL database '{}' → {}",
            config.db_name,
            output_path.display()
        ));

        let env_pairs = vec![("MYSQL_PWD".to_string(), config.password.clone())];
        let runtime = runtime.to_string();
        let cid = container_id.to_string();
        let user = config.user.clone();
        let db = config.db_name.clone();

        exec_dump(
            output_path,
            move || {
                let command_args = client("mysqldump", [format!("-u{user}"), db]);
                container_exec_command(&runtime, &cid, &env_pairs, false, &command_args)
            },
            out,
        )
    }

    fn import(
        &self,
        runtime: &str,
        container_id: &str,
        config: &DbConfig,
        input_path: &Path,
        out: &Output,
    ) -> Result<()> {
        out.info(&format!(
            "Importing into MySQL database '{}'...",
            config.db_name
        ));

        let env_pairs = vec![("MYSQL_PWD".to_string(), config.password.clone())];
        let runtime = runtime.to_string();
        let cid = container_id.to_string();
        let user = config.user.clone();
        let db = config.db_name.clone();

        // dip sends the session setup and the final COMMIT itself, around the
        // dump. The COMMIT goes out only after the whole dump did: with
        // autocommit off, an import that stops early — an SQL error, a gzip
        // file cut short — leaves its row changes uncommitted.
        let framing = ImportFraming {
            before: "SET SESSION autocommit=0; SET SESSION unique_checks=0; \
                     SET SESSION foreign_key_checks=0; SET SESSION sql_log_bin=0;\n",
            after: "\nCOMMIT;\n",
            count_errors: false,
        };

        exec_import(
            input_path,
            framing,
            move || {
                let command_args = client("mysql", [format!("-u{user}"), db]);
                container_exec_command(&runtime, &cid, &env_pairs, true, &command_args)
            },
            out,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_container_picks_mysql_or_mariadb_by_what_it_has() {
        let command = client("mysqldump", ["-uroot".to_string(), "shop".to_string()]);
        assert_eq!(command[..2], ["sh", "-c"]);
        assert_eq!(
            command[3..],
            ["sh", "mysqldump", "mariadb-dump", "-uroot", "shop"]
        );
    }

    /// Runs the wrapper in this machine's own shell, against stand-ins for
    /// the client programs. PATH holds nothing but them: a machine that has
    /// a real `mysqldump` — GitHub's Ubuntu runners do — would otherwise pick
    /// it over the stand-in.
    #[test]
    fn the_wrapper_takes_the_mysql_name_and_falls_back_to_the_mariadb_one() {
        let dir = tempfile::tempdir().unwrap();
        let install = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\necho \"{name} $*\"\n")).unwrap();
            crate::utils::ensure_executable(&path).unwrap();
        };
        let run = || {
            let command = client("mysqldump", ["-uroot".to_string(), "shop".to_string()]);
            assert_eq!(command[0], "sh");
            let out = std::process::Command::new("/bin/sh")
                .args(&command[1..])
                .env("PATH", dir.path())
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        // MariaDB 11: only MariaDB's name.
        install("mariadb-dump");
        assert_eq!(run(), "mariadb-dump -uroot shop\n");

        // MySQL, and MariaDB 10: the MySQL name is there and wins.
        install("mysqldump");
        assert_eq!(run(), "mysqldump -uroot shop\n");
    }
}
