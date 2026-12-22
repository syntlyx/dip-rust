use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::commands::update::compare_versions;
use crate::config;
use crate::utils::env;

#[derive(Clone)]
pub struct ProjectConfig {
    pub root_dir: PathBuf,
    pub dip_dir: PathBuf,
    pub env_file: PathBuf,
    pub compose_file: PathBuf,
    pub project_name: String,
    // Pre-built merged env: system env + .env vars + dip constants (uid/gid, paths).
    // Built once at load() so get_env() is a cheap clone with no subprocess calls.
    env: HashMap<String, String>,
}

impl ProjectConfig {
    /// The project around the current directory. Refuses one whose
    /// `min-version` is newer than this dip.
    pub fn load() -> Result<Self> {
        let (root_dir, dip_dir) = locate()?;
        check_min_version(&dip_dir, env!("CARGO_PKG_VERSION"))?;
        Self::load_from(root_dir, dip_dir)
    }

    /// `load` for the commands that have to answer in an outdated dip too:
    /// the shell hook's `dip root`, whose errors nobody sees, and `sysinfo`.
    pub fn load_any_version() -> Result<Self> {
        let (root_dir, dip_dir) = locate()?;
        Self::load_from(root_dir, dip_dir)
    }

    fn load_from(root_dir: PathBuf, dip_dir: PathBuf) -> Result<Self> {
        let env_file = dip_dir.join(".env");
        let default_env_file = dip_dir.join("default.env");
        let compose_file = dip_dir.join("docker-compose.yml");

        // Create .env from default.env if it doesn't exist yet
        if !env_file.exists() {
            if default_env_file.exists() {
                std::fs::copy(&default_env_file, &env_file)
                    .context("Failed to create .env from default.env")?;
            } else {
                anyhow::bail!("Env file not found: {}", env_file.display());
            }
        }

        let env_vars = env::parse_env_file(&env_file)?;

        let project_name = env_vars
            .get(config::ENV_PROJECT_NAME)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Env '{}' must be set in {}",
                    config::ENV_PROJECT_NAME,
                    env_file.display()
                )
            })?;

        // uid/gid: on Linux this spawns `id -u` / `id -g`, so do it once here.
        let (uid, gid) = get_uid_gid();

        // `vars_os`, converted leniently: `vars` panics on a variable that is
        // not valid Unicode, and one such variable anywhere in the shell
        // would take every project command down with it.
        let mut env: HashMap<String, String> = std::env::vars_os()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect();
        env.extend(env_vars);
        env.insert(
            config::ENV_PROJECT_ROOT.to_string(),
            root_dir.to_string_lossy().into_owned(),
        );
        env.insert(config::ENV_PROJECT_NAME.to_string(), project_name.clone());
        // Compose refuses a project name that is not already in its own
        // normal form ("MyApp", "client.com"), so that form is what it gets;
        // PROJECT_NAME stays as written, for the project's own files.
        let compose_name = crate::runtime::docker_api::normalize_project_name(&project_name);
        if compose_name.is_empty() {
            anyhow::bail!(
                "{}='{}' in {} has no letter or digit Compose could name the project by",
                config::ENV_PROJECT_NAME,
                project_name,
                env_file.display()
            );
        }
        env.insert(config::ENV_COMPOSE_NAME.to_string(), compose_name);
        env.insert(
            config::ENV_DIP_DIR.to_string(),
            dip_dir.to_string_lossy().into_owned(),
        );
        env.insert(
            config::ENV_FILE.to_string(),
            env_file.to_string_lossy().into_owned(),
        );
        env.insert(config::ENV_HOST_UID.to_string(), uid);
        env.insert(config::ENV_HOST_GID.to_string(), gid);

        Ok(Self {
            root_dir,
            dip_dir,
            env_file,
            compose_file,
            project_name,
            env,
        })
    }

    /// Merge additional variables into the project environment.
    /// Called after running hooks so hook output (e.g. AWS credentials) flows
    /// into every subsequent docker-compose invocation.
    pub fn merge_env(&mut self, vars: HashMap<String, String>) {
        self.env.extend(vars);
    }

    /// Returns the full environment for docker-compose invocations.
    pub fn get_env(&self) -> HashMap<String, String> {
        self.env.clone()
    }
}

/// The project's root and its `.dip` directory.
fn locate() -> Result<(PathBuf, PathBuf)> {
    let root_dir = find_project_root()
        .ok_or_else(|| anyhow::anyhow!("Not a dip project: '.dip' directory not found"))?;
    let dip_dir = root_dir.join(format!(".{}", config::BIN_NAME));
    Ok((root_dir, dip_dir))
}

/// The oldest dip a project works with, in a file of its own: `.dip/.env` is
/// not committed, and a copy made earlier would never hear of a new
/// requirement in `default.env`.
const MIN_VERSION_FILE: &str = "min-version";

fn check_min_version(dip_dir: &Path, current: &str) -> Result<()> {
    let path = dip_dir.join(MIN_VERSION_FILE);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("Cannot read {}", path.display())),
    };
    let required = content.trim();
    let required = required.strip_prefix('v').unwrap_or(required);
    match compare_versions(current, required) {
        Some(Ordering::Less) => anyhow::bail!(
            "This project needs dip v{required} or newer, and this is v{current} — run: dip update"
        ),
        Some(_) => Ok(()),
        None => anyhow::bail!(
            "{} has to hold a version such as {current}, not '{required}'",
            path.display()
        ),
    }
}

fn find_project_root() -> Option<PathBuf> {
    let dir_name = format!(".{}", config::BIN_NAME);
    let mut current = std::env::current_dir().ok()?;
    loop {
        if current.join(&dir_name).is_dir() {
            return Some(current);
        }
        let parent = current.parent()?.to_path_buf();
        if parent == current {
            return None;
        }
        current = parent;
    }
}

fn get_uid_gid() -> (String, String) {
    // macOS: Docker runs in a Linux VM, UID/GID matching not needed.
    // 1000:1000 avoids GID conflicts (e.g. macOS GID 20 = "staff" → "dialout" in Linux images).
    if cfg!(target_os = "macos") {
        return ("1000".to_string(), "1000".to_string());
    }
    // Linux: bind-mounts share the host kernel's filesystem — UID/GID must match.
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    (uid.to_string(), gid.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(content: &str, current: &str) -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(MIN_VERSION_FILE), content).unwrap();
        check_min_version(dir.path(), current)
    }

    #[test]
    fn a_project_without_a_min_version_takes_any_dip() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check_min_version(dir.path(), "0.0.1").is_ok());
    }

    #[test]
    fn the_required_version_and_newer_ones_are_accepted() {
        for current in ["0.3.0", "0.3.1", "0.10.0", "1.0.0"] {
            assert!(check("0.3.0\n", current).is_ok(), "{current}");
        }
        assert!(check("v0.3.0", "0.3.0").is_ok());
    }

    #[test]
    fn an_older_dip_is_told_to_update() {
        let error = check("0.10.0\n", "0.9.9").unwrap_err().to_string();
        assert!(error.contains("needs dip v0.10.0"), "{error}");
        assert!(error.contains("dip update"), "{error}");
    }

    #[test]
    fn a_min_version_that_is_not_a_version_is_an_error() {
        for content in ["", "latest", "0.3"] {
            let error = check(content, "0.3.0").unwrap_err().to_string();
            assert!(error.contains(MIN_VERSION_FILE), "{error}");
        }
    }
}
