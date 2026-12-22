use std::path::PathBuf;

#[cfg(target_os = "macos")]
use clap::ValueEnum;
use clap::{Parser, Subcommand};
use clap_complete::Shell;

#[derive(Parser)]
#[command(
    name = "dip",
    about = "Docker Integration Platform - Simplify Docker workflows"
)]
#[command(author, version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,

    /// Enable verbose output for debugging
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Disable colored output
    #[arg(long, global = true)]
    pub no_color: bool,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Initialize a new dip project in the current directory
    Init {
        /// Project template, applied on top of the shared base (prompted for if omitted)
        #[arg(
            long,
            short = 't',
            value_parser = clap::builder::PossibleValuesParser::new(crate::templates::names())
        )]
        template: Option<String>,
    },

    /// List all dip projects found on this machine
    Ls {
        /// Root directory to scan (defaults to home directory)
        #[arg(long)]
        root: Option<std::path::PathBuf>,
    },

    /// Show or inspect project environment variables
    Env {
        #[command(subcommand)]
        command: Option<EnvCommands>,
    },

    /// Validate the current .dip project configuration
    Validate {
        /// Apply safe fixes for obvious config drift
        #[arg(long)]
        fix: bool,
    },

    /// Explain resolved dip/Docker Compose configuration
    #[command(subcommand)]
    Explain(ExplainCommands),

    /// Benchmark available container runtimes
    #[command(subcommand)]
    Bench(BenchCommands),

    /// Set the default container runtime
    #[cfg(target_os = "macos")]
    Use {
        /// Runtime to use by default
        runtime: RuntimeChoice,
        /// Store the choice in the current project's .dip/runtime file
        #[arg(long, conflicts_with = "global")]
        project: bool,
        /// Store the choice in ~/.config/dip/runtime
        #[arg(long, conflicts_with = "project")]
        global: bool,
    },

    /// Open the project URL in the default browser
    Open {
        /// Service name or domain fragment (opens main domain if omitted)
        service: Option<String>,
    },

    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        shell: Shell,
    },

    /// Print the project root directory (exit 1 if not in a dip project)
    #[command(hide = true)]
    Root,

    /// Show system and Docker environment information
    Sysinfo,

    /// Show TLS certificate info (validity, SANs, keychain trust)
    Cert,

    /// Check system health: Docker, proxy, certs, DNS, ports
    Doctor,

    // ── Container lifecycle ────────────────────────────────────────────────
    /// Start project containers (runs pre-start hook if present)
    #[command(alias = "up")]
    Start {
        /// Specific service to start (starts all if omitted)
        service: Option<String>,
    },
    /// Stop project containers
    #[command(alias = "down")]
    Stop {
        /// Specific service to stop (stops all if omitted)
        service: Option<String>,
    },
    /// Restart containers — stop then up -d (picks up new env vars)
    #[command(alias = "reup")]
    Restart {
        /// Specific service to restart (restarts all if omitted)
        service: Option<String>,
    },
    /// Build or rebuild service images
    Build {
        /// Specific service to build (builds all if omitted)
        service: Option<String>,
    },
    /// Pull latest Docker images for project services
    Pull,
    /// Hard reset: stop, remove, and start again
    Reset,
    /// Remove containers (and optionally a specific service)
    Remove {
        /// Specific service to remove (removes all if omitted)
        service: Option<String>,
    },
    /// Remove stopped containers and dangling images for this project
    Cleanup,

    // ── Container info ─────────────────────────────────────────────────────
    /// Show status of project containers
    Status {
        /// Output format: "json" for machine-readable output
        #[arg(long, value_name = "FORMAT")]
        format: Option<String>,
        /// Refresh status every N seconds (default: 2)
        #[arg(long)]
        watch: bool,
        /// Refresh interval in seconds (used with --watch)
        #[arg(long, default_value = "2", value_name = "SECS")]
        interval: u64,
    },
    /// Alias for `status`
    #[command(hide = true)]
    Ps {
        /// Output format: "json" for machine-readable output
        #[arg(long, value_name = "FORMAT")]
        format: Option<String>,
        /// Refresh status every N seconds (default: 2)
        #[arg(long)]
        watch: bool,
        /// Refresh interval in seconds (used with --watch)
        #[arg(long, default_value = "2", value_name = "SECS")]
        interval: u64,
    },
    /// Stream container logs
    Logs {
        /// Specific service to tail (tails all if omitted)
        service: Option<String>,
        /// Show logs since a timestamp or relative duration (e.g. 1h, 30m, 2024-01-01)
        #[arg(long, value_name = "DURATION")]
        since: Option<String>,
        /// Filter lines containing this pattern (case-insensitive)
        #[arg(long, short = 'g', value_name = "PATTERN")]
        grep: Option<String>,
        /// Show only error / exception / fatal / panic lines
        #[arg(long)]
        errors: bool,
        /// Show only warning lines
        #[arg(long)]
        warn: bool,
        /// Show only SQL query lines
        #[arg(long)]
        sql: bool,
        /// Show only HTTP request lines (GET/POST/… + status codes)
        #[arg(long)]
        http: bool,
        /// Show only slow / timeout / deadline lines
        #[arg(long)]
        slow: bool,
    },
    /// Show resource usage (CPU / memory / I/O)
    Stats {
        /// Specific service (shows all if omitted)
        service: Option<String>,
    },
    /// Show running processes inside containers
    Top {
        /// Specific service (shows all if omitted)
        service: Option<String>,
    },
    /// Run health checks on all services
    Health,

    // ── Shell / exec ───────────────────────────────────────────────────────
    /// Open an interactive shell in a running container
    Shell {
        /// Service name
        service: String,
        /// Shell type (bash, sh, zsh, fish)
        #[arg(short = 't', long = "type", default_value = "bash")]
        shell_type: String,
    },
    /// Open a bash shell (alias for: shell --type bash)
    Bash {
        /// Service name
        service: String,
    },
    /// Execute a command inside a service container
    ///
    /// Arguments are passed straight to the container without an extra shell,
    /// so quotes and metacharacters like () * ; survive intact (e.g. SQL via
    /// `psql -c`). For pipes/redirects/variable expansion, run a shell
    /// explicitly: `dip exec <service> sh -c "foo | bar"`.
    Exec {
        /// Service name
        service: String,
        /// Working directory inside the container
        #[arg(short = 'w', long = "workdir")]
        workdir: Option<String>,
        /// Command and arguments to run
        #[arg(required = true, trailing_var_arg = true)]
        command: Vec<String>,
    },

    // ── Custom scripts ─────────────────────────────────────────────────────
    /// Run a script from .dip/commands/ (no args = list all scripts)
    Run {
        /// Run several scripts at once: every word after it is a script name
        ///
        /// Each script's output is printed when it finishes. The exit code is
        /// that of the first script named that failed.
        #[arg(long)]
        parallel: bool,
        /// Script name (file in .dip/commands/), then the arguments passed to it
        //
        // One positional on purpose. With the script in a field of its own,
        // clap still parsed the first argument after it as an option of dip,
        // so `dip run composer --help` printed dip's help and `-v` never
        // reached the script. Everything from the script name on is the
        // script's.
        #[arg(
            value_name = "SCRIPT [ARGS]",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        script_and_args: Vec<String>,
    },
    /// Refresh scaffolded scripts in .dip/commands/ from the embedded templates
    ///
    /// Missing scripts are added and outdated ones updated (previous versions
    /// are saved under .dip/commands.bak/). Custom scripts are never touched.
    #[allow(clippy::enum_variant_names)]
    UpdateCommands {
        /// Template to update from, or "none" for the shared scripts only
        /// (read from .dip/.template, or detected, if omitted)
        template: Option<String>,
        /// Show what would change without writing anything
        #[arg(long)]
        dry_run: bool,
    },

    // ── Built-in reverse proxy ─────────────────────────────────────────────
    /// Manage the built-in TLS reverse proxy
    #[command(subcommand)]
    Proxy(ProxyCommands),

    // ── Database ───────────────────────────────────────────────────────────
    /// Database operations
    #[command(subcommand)]
    Db(DbCommands),

    // ── Tunnel ─────────────────────────────────────────────────────────────
    /// Share a local port publicly via a reverse SSH tunnel (no extra tools needed)
    Share {
        /// Local port to expose (auto-detected from dip.host labels if omitted)
        #[arg(long, short)]
        port: Option<u16>,

        /// Compose service whose dip.host port to use (ignored when --port is set)
        #[arg(long, short)]
        service: Option<String>,
    },

    // ── System ─────────────────────────────────────────────────────────────
    /// Remove unused Docker resources system-wide (with confirmation)
    Prune {
        /// Also remove unused volumes
        #[arg(long)]
        volumes: bool,
        /// Remove all unused images, not just dangling ones
        #[arg(long, short = 'a')]
        all: bool,
    },
    /// Update dip to the latest version
    Update {
        /// Re-download and reinstall even if already on the latest version
        #[arg(long, short)]
        force: bool,
    },
    /// Look up the latest release and remember it (run in the background,
    /// once a day, by other commands — see `update_check`)
    #[command(hide = true, name = "__update-check")]
    UpdateCheck,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, ValueEnum)]
pub enum RuntimeChoice {
    /// Use Docker-compatible `docker compose`
    Docker,
    /// Use Apple's `container` runtime
    Apple,
    /// Clear the selected runtime preference
    Auto,
}

#[derive(Subcommand)]
pub enum EnvCommands {
    /// Compare .dip/default.env with .dip/.env
    Diff {
        /// Show changed values. Disabled by default to avoid leaking secrets.
        #[arg(long)]
        show_values: bool,
    },
}

#[derive(Subcommand)]
pub enum ExplainCommands {
    /// Explain Docker build settings for one service or all buildable services
    Build {
        /// Specific service to inspect
        service: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum BenchCommands {
    /// Benchmark command latency and container disk I/O
    Runtime {
        /// Number of samples per benchmark
        #[arg(long, short = 'n', default_value_t = 10)]
        iterations: usize,
        /// Unmeasured warmup runs before collecting samples
        #[arg(long, default_value_t = 2)]
        warmup: usize,
        /// Test image to run for each runtime
        #[arg(long, default_value = "busybox:latest")]
        image: String,
        /// File path inside the container for the disk I/O check
        #[arg(long, default_value = "/tmp/dip-bench.bin")]
        path: String,
        /// Size of the disk I/O sample in MiB
        #[arg(long, default_value_t = 64)]
        size_mb: u64,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Benchmark bind-mount I/O for the current project root
    ProjectIo {
        /// Number of samples per benchmark
        #[arg(long, short = 'n', default_value_t = 10)]
        iterations: usize,
        /// Unmeasured warmup runs before collecting samples
        #[arg(long, default_value_t = 2)]
        warmup: usize,
        /// Test image to run for each runtime
        #[arg(long, default_value = "busybox:latest")]
        image: String,
        /// File path inside the mounted project root
        #[arg(long, default_value = "/workspace/.dip-bench.bin")]
        path: String,
        /// Size of the disk I/O sample in MiB
        #[arg(long, default_value_t = 64)]
        size_mb: u64,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Benchmark steady-state exec and disk I/O inside one running test container
    Steady {
        /// Number of measured loops inside the running container
        #[arg(long, short = 'n', default_value_t = 100)]
        iterations: usize,
        /// Unmeasured loops before collecting samples
        #[arg(long, default_value_t = 5)]
        warmup: usize,
        /// Test image to run for each runtime
        #[arg(long, default_value = "busybox:latest")]
        image: String,
        /// File path inside the container for the disk I/O check
        #[arg(long)]
        path: Option<String>,
        /// Mount the current project root at /workspace and benchmark that bind mount
        #[arg(long)]
        project_io: bool,
        /// Size of the disk I/O sample in MiB
        #[arg(long, default_value_t = 64)]
        size_mb: u64,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum DbCommands {
    /// List detected database services
    List {
        /// Output format: "json" for machine-readable output
        #[arg(long, value_name = "FORMAT")]
        format: Option<String>,
    },
    /// Export the project database to a dump file (plain SQL, or gzipped with a .gz name)
    Dump {
        /// Output file path — a .gz suffix compresses the dump (e.g. backup.sql.gz)
        output_path: PathBuf,
        /// Service name when multiple DB services are defined (e.g. --service mysql)
        #[arg(short, long)]
        service: Option<String>,
    },
    /// Import a plain SQL or gzipped SQL dump into the project database
    Import {
        /// Input file: plain SQL or gzipped SQL. The format is read from the
        /// file's contents, not its name. Archives (tar, tar.gz, zip), other
        /// compressors (zstd, bzip2, xz, lz4) and pg_dump's custom format are
        /// rejected with instructions — unpack them to plain SQL first.
        input_path: PathBuf,
        /// Service name when multiple DB services are defined (e.g. --service mysql)
        #[arg(short, long)]
        service: Option<String>,
    },
    /// Migrate database between MySQL ↔ PostgreSQL (streams rows, no OOM on large DBs)
    ///
    /// Exits 0 when everything arrived as it was, 2 when the data was copied
    /// with warnings (listed in the output), 1 when the migration failed.
    Migrate {
        /// Source service name (run `dip db list` to see available services)
        #[arg(long)]
        from: String,
        /// Target service name
        #[arg(long)]
        to: String,
        /// Comma-separated list of tables to migrate (all tables if omitted)
        #[arg(long)]
        tables: Option<String>,
    },
    /// Open an interactive database console (psql / mysql)
    Console {
        /// Service name when multiple DB services are defined (e.g. --service mysql)
        #[arg(short, long)]
        service: Option<String>,
    },
}

// ─── Built-in proxy subcommands ───────────────────────────────────────────────

#[derive(Subcommand)]
pub enum ProxyCommands {
    /// Generate CA + wildcard cert, install CA in system keychain (run once)
    Init,
    /// Start the proxy daemon (may require sudo for ports 80/443)
    Start,
    /// Stop the proxy daemon
    Stop,
    /// Restart the proxy daemon
    Restart,
    /// Show daemon status
    Status,
    /// Tail the proxy access log
    Logs {
        /// Number of recent lines to show before following (default: 50)
        #[arg(short = 'n', long, default_value = "50")]
        lines: usize,
    },
    /// List all routing rules
    Routes,
    /// Sync routes from running docker-compose containers (reads `host` labels)
    Sync,
    /// Add or update a routing rule manually (exact domain takes priority over wildcard)
    Add {
        /// Domain pattern, e.g. "api.myapp.test" or "*.myapp.test"
        domain: String,
        /// Upstream address, e.g. "127.0.0.1:3000" or "container-name:8080"
        upstream: String,
    },
    /// Remove a routing rule by domain
    Remove {
        /// Domain pattern to remove
        domain: String,
    },
    /// Show or update DNS / port configuration
    Config {
        /// TLD(s) to resolve → 127.0.0.1, comma-separated (e.g. "test,local")
        #[arg(long)]
        tld: Option<String>,
        /// Port the built-in DNS server listens on (must match /etc/resolver files)
        #[arg(long)]
        dns_port: Option<u16>,
    },
    /// Run the proxy server in the foreground (used internally by daemon)
    #[command(hide = true)]
    Serve,
}
