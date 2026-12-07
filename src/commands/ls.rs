use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::utils::style::Stylize;
use anyhow::Result;

use crate::utils::output::Output;

// ─── types ────────────────────────────────────────────────────────────────────

struct DipProject {
    name: String,
    root: PathBuf,
}

struct ProjectStatus {
    project: DipProject,
    /// Number of running containers (0 = stopped)
    running: usize,
}

// ─── entry point ─────────────────────────────────────────────────────────────

pub fn run(root: Option<PathBuf>, no_color: bool) -> Result<()> {
    let out = Output::new(no_color);

    let search_root = root.unwrap_or_else(home_dir);
    out.info(&format!("Scanning {}…", search_root.display()));

    // 1. Discover projects (fast, single-threaded with pruning)
    let projects = scan(&search_root);

    // One sweep for every running container, instead of a `docker ps` per
    // project. `None` falls each project back to its own lookup.
    let counts = crate::runtime::docker_api::running_counts_by_project().ok();

    if projects.is_empty() {
        out.report("No dip projects found");
        return Ok(());
    }

    // 2. Check Docker status for all projects in parallel
    let mut statuses: Vec<ProjectStatus> = std::thread::scope(|s| {
        projects
            .iter()
            .map(|p| s.spawn(|| check_status(p, counts.as_ref())))
            .collect::<Vec<_>>()
            .into_iter()
            .filter_map(|h| h.join().ok())
            .collect()
    });

    // 3. Sort: running first, then alphabetical
    statuses.sort_by(|a, b| {
        b.running
            .cmp(&a.running)
            .then(a.project.name.cmp(&b.project.name))
    });

    // 4. Display
    let home = home_dir();
    let running_count = statuses.iter().filter(|s| s.running > 0).count();

    // Pre-compute display strings (plain, no color) to measure column widths.
    struct Row {
        name: String,
        path: String,
        status: String,
        running: bool,
    }

    let rows: Vec<Row> = statuses
        .iter()
        .map(|s| {
            let path = s
                .project
                .root
                .strip_prefix(&home)
                .map(|p| format!("~/{}", p.display()))
                .unwrap_or_else(|_| s.project.root.display().to_string());

            let status = if s.running > 0 {
                format!(
                    "{} container{}",
                    s.running,
                    if s.running == 1 { "" } else { "s" }
                )
            } else {
                "stopped".to_string()
            };

            Row {
                name: s.project.name.clone(),
                path,
                status,
                running: s.running > 0,
            }
        })
        .collect();

    let name_w = rows.iter().map(|r| r.name.len()).max().unwrap_or(10);
    let path_w = rows.iter().map(|r| r.path.len()).max().unwrap_or(20);

    out.section(
        &format!(
            "dip projects  ({} found, {} running)",
            statuses.len(),
            running_count
        ),
        || {
            for row in &rows {
                let bullet = if row.running {
                    "●".green().to_string()
                } else {
                    "○".dimmed().to_string()
                };

                // Pad plain strings BEFORE colorizing so ANSI codes don't skew widths.
                let name_padded = format!("{:<name_w$}", row.name);
                let path_padded = format!("{:<path_w$}", row.path);

                let name_col = name_padded.cyan().to_string();
                let path_col = path_padded.dimmed().to_string();
                let status_col = if row.running {
                    row.status.green().to_string()
                } else {
                    row.status.dimmed().to_string()
                };

                println!("  {bullet}  {name_col}  {path_col}  {status_col}");
            }
        },
    );

    Ok(())
}

// ─── filesystem scan ──────────────────────────────────────────────────────────

/// Skipped wherever they are: dependencies, never a project of anyone's.
/// (Hidden directories — `.git`, `.cargo`, `.cache` and the rest — are skipped
/// by their dot.)
const PRUNE_ANYWHERE: &[&str] = &["node_modules"];

/// Skipped only directly in the home directory. Most are the system's, and
/// macOS asks the user before a program reads Desktop, Downloads, Music,
/// Pictures or Movies — a prompt `dip ls` has no business causing. `go` there
/// is Go's default GOPATH. Elsewhere a folder with one of these names is an
/// ordinary folder, and `~/Projects/go/shop` used to be passed over because of
/// its parent's name.
const PRUNE_IN_HOME: &[&str] = &[
    "Library",
    "Applications",
    "Music",
    "Pictures",
    "Movies",
    "Desktop",
    "Downloads",
    "Public",
    "OrbStack",
    "go",
];

const MAX_DEPTH: usize = 7;

fn scan(root: &Path) -> Vec<DipProject> {
    scan_from(root, &home_dir())
}

fn scan_from(root: &Path, home: &Path) -> Vec<DipProject> {
    let mut found = Vec::new();
    let gopaths: Vec<PathBuf> = std::env::var_os("GOPATH")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    let skip = Skip {
        home,
        gopaths: &gopaths,
    };
    scan_dir(root, &mut found, 0, &skip);
    found
}

/// What the scan leaves out besides hidden directories.
struct Skip<'a> {
    home: &'a Path,
    gopaths: &'a [PathBuf],
}

impl Skip<'_> {
    fn skips(&self, dir: &Path, name: &str) -> bool {
        let parent = dir.parent().unwrap_or(dir);
        PRUNE_ANYWHERE.contains(&name)
            || (parent == self.home && PRUNE_IN_HOME.contains(&name))
            || self.gopaths.iter().any(|gopath| gopath == dir)
            || is_build_output(dir, name)
    }
}

/// `target` of a Cargo or Maven build, `vendor` of Composer, Go modules or
/// Bundler — told apart from a directory that only shares the name by what
/// sits next to it or inside it.
fn is_build_output(dir: &Path, name: &str) -> bool {
    let parent = dir.parent().unwrap_or(dir);
    let beside = |file: &str| parent.join(file).exists();
    match name {
        // Cargo marks its target directory with CACHEDIR.TAG.
        "target" => dir.join("CACHEDIR.TAG").exists() || beside("Cargo.toml") || beside("pom.xml"),
        "vendor" => beside("composer.json") || beside("go.mod") || beside("Gemfile"),
        _ => false,
    }
}

fn scan_dir(dir: &Path, found: &mut Vec<DipProject>, depth: usize, skip: &Skip) {
    if depth > MAX_DEPTH {
        return;
    }

    // If this directory contains .dip/ — it's a dip project
    let dip_dir = dir.join(".dip");
    if dip_dir.is_dir() && dip_dir.join("docker-compose.yml").exists() {
        if let Some(project) = load_project(dir, &dip_dir) {
            found.push(project);
        }
        // Don't recurse into a dip project's subdirs
        return;
    }

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let mut children: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            // Use file_type() instead of path.is_dir() — avoids following symlinks.
            // This prevents traversing OrbStack/Docker FUSE mounts that appear as
            // symlinked directory trees.
            let ft = e.file_type().ok()?;
            if !ft.is_dir() {
                return None;
            }

            let name = e.file_name();
            let name = name.to_string_lossy();
            let path = e.path();
            if name.starts_with('.') || skip.skips(&path, &name) {
                return None;
            }
            Some(path)
        })
        .collect();

    children.sort(); // deterministic order

    for child in children {
        scan_dir(&child, found, depth + 1, skip);
    }
}

fn load_project(root: &Path, dip_dir: &Path) -> Option<DipProject> {
    let name = read_project_name(dip_dir).unwrap_or_else(|| {
        root.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".to_string())
    });

    Some(DipProject {
        name,
        root: root.to_path_buf(),
    })
}

/// Read PROJECT_NAME from .env or default.env.
fn read_project_name(dip_dir: &Path) -> Option<String> {
    for filename in [".env", "default.env"] {
        let path = dip_dir.join(filename);
        if let Ok(content) = std::fs::read_to_string(&path) {
            for line in content.lines() {
                let line = line.trim();
                if let Some(rest) = line.strip_prefix("PROJECT_NAME=") {
                    let name = rest.trim().trim_matches('"').trim_matches('\'');
                    if !name.is_empty() {
                        return Some(name.to_string());
                    }
                }
            }
        }
    }
    None
}

// ─── runtime status ───────────────────────────────────────────────────────────

fn check_status(project: &DipProject, counts: Option<&HashMap<String, usize>>) -> ProjectStatus {
    let running = running_container_count(&project.name, counts);
    ProjectStatus {
        project: DipProject {
            name: project.name.clone(),
            root: project.root.clone(),
        },
        running,
    }
}

/// Containers running for one project.
///
/// `counts` is the single API sweep taken up front; without it (no reachable
/// endpoint, or a runtime that is not Docker) each project falls back to its
/// own `docker ps`, which is what this used to do for every project.
fn running_container_count(project_name: &str, counts: Option<&HashMap<String, usize>>) -> usize {
    match counts {
        // Labels carry compose's normalized name, not the raw PROJECT_NAME.
        Some(counts) => counts
            .get(&crate::runtime::docker_api::normalize_project_name(
                project_name,
            ))
            .copied()
            .unwrap_or(0),
        None => crate::runtime::active_backend().running_count_by_project(project_name),
    }
}

// ─── helpers ─────────────────────────────────────────────────────────────────

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(path: &Path) {
        std::fs::create_dir_all(path.join(".dip")).unwrap();
        std::fs::write(path.join(".dip/docker-compose.yml"), "services: {}\n").unwrap();
    }

    fn found(root: &Path, home: &Path) -> Vec<String> {
        let mut roots: Vec<String> = scan_from(root, home)
            .into_iter()
            .map(|p| {
                p.root
                    .strip_prefix(home)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        roots.sort();
        roots
    }

    #[test]
    fn a_folder_named_like_a_build_directory_is_still_searched() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        project(&home.join("Projects/go/shop"));
        project(&home.join("Projects/target/landing"));
        project(&home.join("Projects/vendor/portal"));
        project(&home.join("Projects/Desktop/kiosk"));

        assert_eq!(
            found(home, home),
            [
                "Projects/Desktop/kiosk",
                "Projects/go/shop",
                "Projects/target/landing",
                "Projects/vendor/portal"
            ]
        );
    }

    #[test]
    fn build_output_gopath_and_home_folders_are_skipped() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        // Each of these would be found if its directory were searched.
        project(&home.join("go/pkg/mod/example.com/x"));
        project(&home.join("Desktop/screenshot-project"));
        project(&home.join("Projects/crate/target/debug/fixture"));
        std::fs::write(home.join("Projects/crate/Cargo.toml"), "").unwrap();
        project(&home.join("Projects/shop/vendor/laravel/stub"));
        std::fs::write(home.join("Projects/shop/composer.json"), "{}").unwrap();
        project(&home.join("Projects/app/node_modules/pkg"));
        project(&home.join("Projects/real"));

        assert_eq!(found(home, home), ["Projects/real"]);
    }
}
