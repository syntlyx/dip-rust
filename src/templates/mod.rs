use include_dir::{Dir, include_dir};

// ─── embedded template directories ───────────────────────────────────────────
//
// Each directory mirrors the final project structure:
//   shared/hooks/pre-start          →   <project>/.dip/hooks/pre-start
//   nestjs/Dockerfile               →   <project>/Dockerfile
//   nestjs/docker-compose.yml       →   <project>/.dip/docker-compose.yml
//
// `shared` is always applied first; a named template is layered on top,
// overwriting any file that exists in both.

static SHARED: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/shared");
// ── Node.js ──────────────────────────────────────────────────────────────────
static NESTJS: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/nestjs");
static NEXTJS: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/nextjs");
static NUXT: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/nuxt");
static SVELTEKIT: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/sveltekit");
static REACT: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/react");
static ANGULAR: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/angular");
static EXPRESS: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/express");
static NODE: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/node");
static NODE_MULTI: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/node-multi");
// ── Python ───────────────────────────────────────────────────────────────────
static DJANGO: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/django");
static FASTAPI: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/fastapi");
// ── PHP ──────────────────────────────────────────────────────────────────────
static LARAVEL: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/laravel");
static WORDPRESS: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/wordpress");
static DRUPAL: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/drupal");
// ── Ruby ─────────────────────────────────────────────────────────────────────
static RAILS: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/rails");
// ── Go ───────────────────────────────────────────────────────────────────────
static GO: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/go");
// ── Rust ─────────────────────────────────────────────────────────────────────
static RUST_AXUM: Dir = include_dir!("$CARGO_MANIFEST_DIR/src/templates/rust");

// ─── template registry ────────────────────────────────────────────────────────

pub struct TemplateMeta {
    pub name: &'static str,
    pub description: &'static str,
    pub dir: &'static Dir<'static>,
}

pub const TEMPLATES: &[TemplateMeta] = &[
    // ── Node.js ───────────────────────────────────────────────────────────────
    TemplateMeta {
        name: "nestjs",
        description: "NestJS + PostgreSQL + Valkey",
        dir: &NESTJS,
    },
    TemplateMeta {
        name: "nextjs",
        description: "Next.js + PostgreSQL + Valkey + Prisma",
        dir: &NEXTJS,
    },
    TemplateMeta {
        name: "nuxt",
        description: "Nuxt 3 + PostgreSQL + Valkey + Prisma",
        dir: &NUXT,
    },
    TemplateMeta {
        name: "sveltekit",
        description: "SvelteKit + PostgreSQL + Prisma",
        dir: &SVELTEKIT,
    },
    TemplateMeta {
        name: "react",
        description: "React + Vite (TypeScript)",
        dir: &REACT,
    },
    TemplateMeta {
        name: "angular",
        description: "Angular CLI (TypeScript)",
        dir: &ANGULAR,
    },
    TemplateMeta {
        name: "express",
        description: "Express 5 + PostgreSQL",
        dir: &EXPRESS,
    },
    TemplateMeta {
        name: "node",
        description: "Node.js (bare, bring your own stack)",
        dir: &NODE,
    },
    TemplateMeta {
        name: "node-multi",
        description: "Node.js multi-app workspace + PostgreSQL",
        dir: &NODE_MULTI,
    },
    // ── Python ────────────────────────────────────────────────────────────────
    TemplateMeta {
        name: "django",
        description: "Django + PostgreSQL + Valkey + Celery",
        dir: &DJANGO,
    },
    TemplateMeta {
        name: "fastapi",
        description: "FastAPI + PostgreSQL + Valkey + Alembic",
        dir: &FASTAPI,
    },
    // ── PHP ───────────────────────────────────────────────────────────────────
    TemplateMeta {
        name: "laravel",
        description: "Laravel + MySQL + Valkey + nginx",
        dir: &LARAVEL,
    },
    TemplateMeta {
        name: "wordpress",
        description: "WordPress + MySQL + nginx + WP-CLI",
        dir: &WORDPRESS,
    },
    TemplateMeta {
        name: "drupal",
        description: "Drupal + MySQL + nginx + Drush",
        dir: &DRUPAL,
    },
    // ── Ruby ──────────────────────────────────────────────────────────────────
    TemplateMeta {
        name: "rails",
        description: "Ruby on Rails + PostgreSQL + Valkey + Sidekiq",
        dir: &RAILS,
    },
    // ── Go ────────────────────────────────────────────────────────────────────
    TemplateMeta {
        name: "go",
        description: "Go + PostgreSQL + Air (hot-reload)",
        dir: &GO,
    },
    // ── Rust ──────────────────────────────────────────────────────────────────
    TemplateMeta {
        name: "rust",
        description: "Axum + PostgreSQL + sqlx + cargo-watch",
        dir: &RUST_AXUM,
    },
];

pub fn shared() -> &'static Dir<'static> {
    &SHARED
}

/// The names of all templates, in menu order.
pub fn names() -> Vec<&'static str> {
    TEMPLATES.iter().map(|t| t.name).collect()
}

pub fn find(name: &str) -> anyhow::Result<&'static TemplateMeta> {
    TEMPLATES.iter().find(|t| t.name == name).ok_or_else(|| {
        let available: Vec<&str> = TEMPLATES.iter().map(|t| t.name).collect();
        anyhow::anyhow!(
            "Unknown template '{}'. Available: {}",
            name,
            available.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One file of every template that has it, with the template's name.
    fn each(file: &str) -> Vec<(&'static str, &'static str)> {
        TEMPLATES
            .iter()
            .filter_map(|t| Some((t.name, t.dir.get_file(file)?.contents_utf8()?)))
            .collect()
    }

    #[test]
    fn every_template_is_found_by_its_name() {
        for name in names() {
            assert_eq!(find(name).unwrap().name, name);
        }
        assert!(find("no-such-template").is_err());
    }

    /// A data volume written by one major version of a database cannot be
    /// read by the next. `postgres:alpine` followed the newest release, and a
    /// project's database refused to start after `docker pull`.
    #[test]
    fn images_that_keep_data_name_their_major_version() {
        let stateful = ["postgres", "mysql", "mariadb", "valkey/valkey", "redis"];
        let mut seen = 0;
        for (template, compose) in each("docker-compose.yml") {
            for line in compose.lines() {
                let Some(image) = line.trim().strip_prefix("image:") else {
                    continue;
                };
                let image = image.trim();
                let (repository, tag) = image.rsplit_once(':').unwrap_or((image, ""));
                if !stateful.contains(&repository) {
                    continue;
                }
                seen += 1;
                assert!(
                    tag.starts_with(|c: char| c.is_ascii_digit()),
                    "{template}: `{image}` follows whatever is newest — name the major version"
                );
            }
        }
        assert!(seen > 10, "found only {seen} database images to check");
    }

    /// pnpm 12 turned a setting the entrypoints wrote into an error, and every
    /// image built from `pnpm@latest` got pnpm 12 the day it was released.
    #[test]
    fn pnpm_is_installed_by_major_version() {
        let mut seen = 0;
        for (template, dockerfile) in each("Dockerfile") {
            for line in dockerfile.lines().filter(|l| l.contains("pnpm")) {
                seen += 1;
                assert!(
                    !line.contains("pnpm@latest ") && !line.trim_end().ends_with("install -g pnpm"),
                    "{template}: `{}` installs whatever pnpm is newest",
                    line.trim()
                );
            }
        }
        assert!(seen > 5, "found only {seen} pnpm lines to check");
    }
}
