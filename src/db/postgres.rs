use std::path::Path;

use anyhow::Result;

use super::{DbBackend, DbConfig, ImportFraming, exec_dump, exec_import};
use crate::runtime::container_exec_command;
use crate::utils::output::Output;

pub struct PostgresBackend;

impl DbBackend for PostgresBackend {
    fn name(&self) -> &str {
        "postgres"
    }

    fn console_cmd(&self, config: &DbConfig) -> Vec<String> {
        vec![
            "psql".into(),
            "-U".into(),
            config.user.clone(),
            "-d".into(),
            config.db_name.clone(),
        ]
    }

    fn console_env(&self, config: &DbConfig) -> Vec<(String, String)> {
        vec![("PGPASSWORD".to_string(), config.password.clone())]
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
            "Exporting PostgreSQL database '{}' → {}",
            config.db_name,
            output_path.display()
        ));

        let env_pairs = vec![("PGPASSWORD".to_string(), config.password.clone())];
        let runtime = runtime.to_string();
        let cid = container_id.to_string();
        let user = config.user.clone();
        let db = config.db_name.clone();

        exec_dump(
            output_path,
            move || {
                // --clean --if-exists: the dump drops what it is about to
                // create, as a mysqldump does. Without it a dump can only be
                // imported into an empty database; into the one it came from,
                // every CREATE fails and the data stays what it was.
                let command_args = vec![
                    "pg_dump".to_string(),
                    "--clean".to_string(),
                    "--if-exists".to_string(),
                    "-U".to_string(),
                    user,
                    db,
                ];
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
            "Importing into PostgreSQL database '{}'...",
            config.db_name
        ));

        let env_pairs = vec![("PGPASSWORD".to_string(), config.password.clone())];
        let runtime = runtime.to_string();
        let cid = container_id.to_string();
        let user = config.user.clone();
        let db = config.db_name.clone();

        // psql carries on after a failed statement and exits 0 whatever
        // happened, so its errors are counted instead (`count_errors`).
        // Stopping at the first one (ON_ERROR_STOP) would be simpler, but a
        // dump from another environment routinely has a few that do not
        // matter — `OWNER TO` a role that does not exist here — and its data
        // should still load.
        let framing = ImportFraming {
            count_errors: true,
            ..ImportFraming::default()
        };

        exec_import(
            input_path,
            framing,
            move || {
                let command_args = vec![
                    "psql".to_string(),
                    // No ~/.psqlrc: it could change how errors are reported.
                    "-X".to_string(),
                    "-U".to_string(),
                    user,
                    "-d".to_string(),
                    db,
                ];
                container_exec_command(&runtime, &cid, &env_pairs, true, &command_args)
            },
            out,
        )
    }
}
