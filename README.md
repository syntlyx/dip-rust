# dip

`dip` is a command-line tool for running containerized projects on a development machine. A project keeps its Compose file, environment, hooks and scripts in a `.dip/` directory, and `dip` drives the container runtime from there: it starts and stops the stack, gives each service a local HTTPS domain, opens shells and database consoles, and dumps, imports and migrates databases.

It works with any runtime that provides `docker compose` — Docker Engine, Docker Desktop, OrbStack, Colima — on macOS and Linux. On macOS there is also an experimental backend for Apple's `container` runtime.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/syntlyx/dip-rust/main/install.sh | bash
```

The script downloads the release binary for the machine into `~/.local/bin`. Binaries are published for macOS (arm64, x64) and Linux (arm64, x64, statically linked against musl).

Pass `--version` to install a particular release, or `--uninstall` to remove dip:

```bash
curl -fsSL https://raw.githubusercontent.com/syntlyx/dip-rust/main/install.sh | bash -s -- --version 0.2.2
curl -fsSL https://raw.githubusercontent.com/syntlyx/dip-rust/main/install.sh | bash -s -- --uninstall
```

Once installed, `dip update` replaces the binary with the latest release. dip looks for one once a day, in the background, and when it finds one says so after a command: one line on stderr, at most once a day for the same release, and only in a terminal — never in a pipe or under `CI`. `DIP_NO_UPDATE_CHECK=1` turns the check off.

## Quick Start

```bash
dip proxy init
mkdir my-api && cd my-api
dip init --template nestjs
dip start
dip open
```

1. `dip proxy init` is needed once per machine. It creates a local certificate authority, adds it to the system trust store, and offers to set up DNS for `*.test`.
2. `dip init` asks for a project name and a domain — `<name>.test` unless you choose another — and writes `.dip/` from the template.
3. `dip start` brings the stack up, then gives every `dip.host` label a route in the proxy, starting the proxy if it is not running.
4. `dip open` opens the project's domain in the browser.

## Project Layout

```text
my-project/
├── .dip/
│   ├── default.env
│   ├── .env
│   ├── docker-compose.yml
│   ├── min-version
│   ├── hooks/
│   │   ├── pre-start
│   │   └── post-start
│   └── commands/
│       └── migrate
└── Dockerfile
```

| Path | Purpose |
| --- | --- |
| `.dip/default.env` | The defaults everyone on the project shares. Committed. |
| `.dip/.env` | The copy dip reads, where local changes go. Gitignored; created from `default.env` the first time a command runs. Must set `PROJECT_NAME`. |
| `.dip/docker-compose.yml` | The Compose file every command hands to the runtime. |
| `.dip/min-version` | Optional: the oldest dip the project works with, such as `0.3.0`. Committed. An older dip stops with a request to run `dip update`. Versions before 0.3.0 do not read the file. |
| `.dip/hooks/` | Executable scripts run around start and stop — see [Hooks](#hooks). |
| `.dip/commands/` | Executable project scripts, run with `dip run` — see [Project Scripts](#project-scripts). |

dip finds the project by walking up from the current directory to the nearest `.dip/`, so every command works from any subdirectory.

Compose, hooks and project scripts all run with the same environment: the shell's, then `.dip/.env` on top of it, then these variables set by dip:

| Variable | Value |
| --- | --- |
| `PROJECT_NAME` | From `.dip/.env`. Also exported as `COMPOSE_PROJECT_NAME`. |
| `PROJECT_ROOT` | Absolute path of the project root. |
| `DIP_DIR` | Absolute path of `.dip/`. |
| `ENV_FILE` | Absolute path of `.dip/.env`. |
| `HOST_UID`, `HOST_GID` | The current user's IDs on Linux, so files written through a bind mount keep their owner. `1000` on macOS, where the VM maps ownership itself. |

`.dip/.env` is read the way Compose reads it, so both see the same values. `${VAR}` and `$VAR` are replaced by a variable from a line above or from the shell, and `${VAR:-default}`, `${VAR-default}`, `${VAR:+other}` and `${VAR:?message}` work as they do in a shell. Single quotes keep a value as written; double quotes understand `\n`, `\t`, `\"` and `\\`. A `#` after a space starts a comment, and `$$` is a literal `$`.

## Templates

`dip init --template <name>` scaffolds one of these; without `--template` it shows the list and asks.

| Template | Stack |
| --- | --- |
| `nestjs` | NestJS, PostgreSQL, Valkey, TypeORM |
| `nextjs` | Next.js, PostgreSQL, Valkey, Prisma |
| `nuxt` | Nuxt 3, PostgreSQL, Valkey, Prisma |
| `sveltekit` | SvelteKit, PostgreSQL, Prisma |
| `react` | React, Vite, TypeScript |
| `angular` | Angular CLI, TypeScript |
| `express` | Express 5, PostgreSQL |
| `node` | Node.js, bring your own stack |
| `node-multi` | Node.js workspace with several apps, PostgreSQL |
| `django` | Django, PostgreSQL, Valkey, Celery |
| `fastapi` | FastAPI, PostgreSQL, Valkey, Alembic, uv |
| `laravel` | Laravel, MySQL, Valkey, nginx, queue worker |
| `wordpress` | WordPress, MySQL, nginx, WP-CLI |
| `drupal` | Drupal 11, MySQL, nginx, Drush |
| `rails` | Ruby on Rails, PostgreSQL, Valkey, Sidekiq |
| `go` | Go, PostgreSQL, Air |
| `rust` | Axum, PostgreSQL, sqlx, cargo-watch |

Every template is a shared base — an nginx container serving the project root, a `pre-start` hook and an example command — overlaid with the stack's own Compose file, Dockerfile, hooks and commands. Choosing no template gives the base alone.

Database images are pinned to a major version (`postgres:19-alpine`, `mysql:8.4`, `valkey/valkey:9-alpine`), because a data volume written by one major is not readable by the next. Raising that number in a project is a migration, not an edit: dump with `dip db dump` first, or run the database's own upgrade tool.

## Commands

Every command takes `-v`/`--verbose` and `--no-color`. dip writes what a command was asked to produce to stdout and its own progress messages, warnings and errors to stderr, so output can be piped or redirected without picking up noise. Colors appear only when stdout is a terminal; `NO_COLOR` turns them off, and `CLICOLOR_FORCE` or `FORCE_COLOR` keeps them through a pipe.

### Lifecycle

| Command | What it does |
| --- | --- |
| `dip start [service]` | Start the stack, or one service. Alias: `dip up`. |
| `dip stop [service]` | Stop it, and drop its proxy routes. Alias: `dip down`. |
| `dip restart [service]` | Stop, then start again, so changed environment variables take effect. Alias: `dip reup`. |
| `dip build [service]` | Build or rebuild images. |
| `dip pull` | Pull the latest images. |
| `dip reset` | Stop, remove the containers and start again. Volumes are kept. |
| `dip remove [service]` | Remove the containers, after confirmation. Volumes are kept. |
| `dip cleanup` | Remove the project's stopped containers and dangling images. |
| `dip prune [--volumes] [--all]` | Remove stopped containers, unused networks, dangling images and the build cache across the whole machine, after confirmation. `--all` takes every unused image, `--volumes` unused volumes too. |

### Status and Logs

| Command | What it does |
| --- | --- |
| `dip status` | State of each service. `--watch` refreshes every `--interval` seconds; `--format json` is for scripts. Alias: `dip ps`. |
| `dip logs [service]` | Follow logs. Narrow them with `--since 1h`, `--grep <text>`, `--errors`, `--warn`, `--sql`, `--http` or `--slow`. The category flags add up, and `--grep` narrows what they let through. |
| `dip stats [service]` | CPU, memory and I/O per container. |
| `dip top [service]` | Processes running inside the containers. |
| `dip health` | Run the health checks of every service. |

### Shell and Exec

```bash
dip shell app
dip shell app --type sh
dip bash app
dip exec app pnpm test
dip exec app -w /var/www/theme sass scss:css
```

`dip shell` opens bash and falls back to `sh` when the image has none. `dip exec` runs one command; `-w` sets the directory it runs in.

Arguments reach the container exactly as typed, with no shell in between, so quotes and characters such as `(`, `*` and `;` arrive intact. When a pipe, a redirect or a variable has to be evaluated inside the container, start a shell there yourself:

```bash
dip exec db psql -U postgres -c "SELECT count(*) FROM users WHERE id IN (1,2,3)"
dip exec app sh -c "ls | wc -l"
```

Both commands exit with the exit code of what they ran, and `dip exec` works in a pipeline in either direction — `dip exec db pg_dump app | gzip > app.sql.gz`, `cat query.sql | dip exec db psql`.

### Project Scripts

An executable file in `.dip/commands/` is a project command. `dip run` lists them and `dip run <name> [args]` runs one on the host, with the project environment. Everything after the name goes to the script as it was typed, options included — `dip run composer --help` shows Composer's help, not dip's. The templates ship wrappers such as `migrate`, `pnpm` and `artisan` that call `dip exec` with the right service, so the usual tool names work without installing anything on the host:

```bash
dip run
dip run migrate
dip run pnpm install
```

`dip run --parallel` runs several scripts at the same time. Every word after it is the name of a script, so the scripts get no arguments, and they have no terminal to ask questions on. Each one's output is printed in one piece when it finishes, followed by a summary. The exit code is 0 when all of them succeeded and otherwise that of the first one named that failed:

```bash
dip run --parallel phpcs phpstan phpunit
```

A script of your own passes its arguments on with `"$@"`, outside any other quotes: `dip exec app pnpm "$@"`. Written as `dip exec app "pnpm $*"` they are joined into one string, and spaces, quotes and `*` in them are lost; `dip validate` warns about it.

A comment of the form `# Description: Run pending database migrations` near the top of a script becomes its description in the list.

After upgrading dip, `dip update-commands` brings the scaffolded scripts up to date with the embedded templates. Missing scripts are added, outdated ones are replaced with the previous version saved under `.dip/commands.bak/` — numbered when an earlier backup is already there — and scripts you wrote yourself are left alone. `--dry-run` shows what would change. `dip init` records the template in `.dip/.template`; `dip update-commands none` updates the shared scripts only.

### Environment and Diagnostics

| Command | What it does |
| --- | --- |
| `dip env` | Show the project's environment variables. |
| `dip env diff` | Compare `.dip/default.env` with `.dip/.env`. Values stay hidden unless `--show-values` is given, to keep secrets off the screen. |
| `dip validate` | Check the `.dip` configuration and how the project scripts pass their arguments on. `--fix` applies the fixes that are safe and unambiguous. |
| `dip explain build [service]` | Show the build settings Compose resolves for a service. |
| `dip doctor` | Check the runtime, proxy, certificates, DNS and ports. |
| `dip cert` | Show the certificate's validity, the domains it covers and whether the CA is trusted. |
| `dip sysinfo` | Show system and runtime information. |

### Everything Else

| Command | What it does |
| --- | --- |
| `dip ls [--root <dir>]` | List the dip projects under the home directory, or under `--root`. |
| `dip open [service]` | Open the project's domain in the browser. |
| `dip share` | Give the project a temporary public URL — see [Sharing](#sharing). |
| `dip completions <shell>` | Generate shell completions — see [Shell Integration](#shell-integration). |
| `dip update [--force]` | Update dip to the latest release. The download is checked against the release's `SHA256SUMS` before it replaces the binary; a release without one is not installed. |

## Hooks

Hooks are executable files in `.dip/hooks/`. They run when the whole stack is started or stopped, which includes `dip reset` and a `dip remove` of the whole project. Starting or restarting a single service runs `pre-start` alone, because the variables it exports are part of the environment Compose needs either way.

| Hook | Runs | If it fails |
| --- | --- | --- |
| `pre-start` | Before the containers start | The command is aborted |
| `post-start` | After the containers start | A warning is printed |
| `pre-stop` | Before the containers stop | A warning is printed |
| `post-stop` | After the containers stop | A warning is printed |

`pre-start` can add to the project environment: every `KEY=VALUE` or `export KEY=VALUE` line it prints becomes a variable for Compose. A hook is finished when it exits — a tunnel or watcher it leaves running in the background does not hold dip up. This is how short-lived credentials reach the containers without being written to a file:

```bash
#!/usr/bin/env bash
aws configure export-credentials --format env
```

Because that output is likely to be secret, dip does not echo it unless run with `-v`.

## Local HTTPS Proxy

dip includes a reverse proxy that terminates TLS for local domains, and a small DNS server that resolves them to `127.0.0.1`. Both run in one background daemon, which `dip start` launches when a project has routes.

### Setup

`dip proxy init` prepares a machine. It:

- Creates a certificate authority under `~/.config/dip/proxy/` and adds it to the system trust store — the keychain on macOS, the distribution's CA directory on Linux. This can ask for a password.
- Asks which top-level domain to use (`test` by default) and whether to set up DNS for it. On macOS that writes `/etc/resolver/<tld>`, pointing at the built-in DNS server on port 5354. On Linux it configures systemd-resolved and listens on port 53.

Decline the DNS step if something else already resolves the domain — dnsmasq, Pi-hole — and make `*.<tld>` point at `127.0.0.1` there.

The proxy listens on ports 80 and 443. On Linux, binding ports below 1024 needs the `cap_net_bind_service` capability on the dip binary; `dip proxy init` grants it when it sets up DNS on port 53, and `dip doctor` reports whether it is in place.

### Routes

A `dip.host` label on a service makes a route:

```yaml
services:
  app:
    labels:
      dip.host: "${DOMAIN}:3000"
      dip.host.api: "api.${DOMAIN}:3000"
```

The value is `domain:port`, where the port is the one the service listens on *inside* the container — 80 if left out. The proxy connects to the container's own address, so the port does not need to be published. Any number of `dip.host.<name>` labels can add further domains.

Routes are registered by `dip start` and `dip restart` and removed by `dip stop`. While it runs, the daemon also follows Docker's container events, so routes keep up when containers restart on their own or come back with new addresses after the runtime restarts. The certificate is reissued whenever a domain it does not cover appears, and again when it is within 30 days of expiring.

| Command | What it does |
| --- | --- |
| `dip proxy start`, `stop`, `restart` | Control the daemon. |
| `dip proxy status` | Show whether it is running. |
| `dip proxy logs [-n <lines>]` | Follow the proxy log, starting with the last 50 lines or `-n`. |
| `dip proxy routes` | List the routes. |
| `dip proxy sync` | Read the labels of the project's running containers again. |
| `dip proxy add <domain> <upstream>` | Add or change a route by hand. `*.my-app.test` matches any subdomain; an exact domain wins over a wildcard. A route added this way stays until `dip proxy remove`: a container that claims the same domain neither replaces it nor takes it along when it stops. |
| `dip proxy remove <domain>` | Remove a route. |
| `dip proxy config` | Show the DNS settings. `--tld test,local` and `--dns-port 5381` change them. |

The proxy speaks HTTP/1.1, redirects plain HTTP to HTTPS and passes WebSocket upgrades through. An upstream that does not accept a connection within 5 seconds gets a `502` with an explanation instead of a hanging browser tab. There is deliberately no limit on how long a response may take — a debugger can hold a request for minutes.

### Reaching Containers on macOS

Routes point at container addresses, so the machine running the proxy has to be able to reach them. On Linux it always can. On macOS the containers live in a virtual machine, and it depends on the runtime: some route container addresses to the host, and others do not.

When whalet is running, dip finds its SOCKS5 agent through `whalet status` and sends container connections through it. The check repeats every 10 seconds, so the proxy follows whalet being started or quit. `DIP_SOCKS` overrides the detection and is read when the daemon starts:

| Value | Effect |
| --- | --- |
| `DIP_SOCKS=off` | Always connect directly. |
| `DIP_SOCKS=host:port` | Use the SOCKS5 proxy at this address instead of asking whalet. |

With a runtime that offers neither, publish the service's port and point a route at it: `dip proxy add my-app.test 127.0.0.1:3000`.

## Databases

A `dip.db` label tells dip which service is a database and which kind — `postgres`, `mysql` or `mariadb`:

```yaml
services:
  db:
    image: postgres:17
    labels:
      dip.db: postgres
```

The credentials are read from the running container's environment, so there is nothing to configure twice. When a project has more than one database, `--service <name>` picks one. MariaDB is handled as a MySQL: its `MARIADB_*` variables are read as well, and from MariaDB 11 on, whose images no longer ship `mysql` and `mysqldump`, dip runs `mariadb` and `mariadb-dump` instead.

| Command | What it does |
| --- | --- |
| `dip db list` | List the database services found. `--format json` is for scripts. |
| `dip db console` | Open `psql`, `mysql` or `mariadb` in the container. |
| `dip db dump <file>` | Write a SQL dump to a file on the host. A name ending in `.gz` compresses it. |
| `dip db import <file>` | Load a SQL dump, plain or gzipped. Fails if the database reports an error. |
| `dip db migrate --from <service> --to <service>` | Copy a database from MySQL to PostgreSQL, or the other way. |

`dip db dump` writes beside its target and moves the file into place only when the dump program succeeds, so a failed dump leaves the previous file as it was. A PostgreSQL dump is made with `--clean --if-exists`: importing it replaces the tables it contains instead of colliding with them.

`dip db import` reads the format from the file's contents, not its name, so a gzipped dump called `backup.sql` still loads. Whatever it cannot stream into the database client is refused before anything reaches the database, with the command that unpacks it: `tar`, `tar.gz` and `zip` archives, `zstd`, `bzip2`, `xz` and `lz4` compression, and `pg_dump`'s custom format.

`dip db migrate` takes the names of two services, one of each kind. From MySQL to PostgreSQL it copies tables, primary keys, column defaults, data, indexes and foreign keys — composite keys and their `ON UPDATE` and `ON DELETE` rules included — and moves each sequence past the rows it copied. From PostgreSQL to MySQL it copies tables, primary keys, column defaults, identity columns, data, indexes and foreign keys, composite keys and their rules included. `--tables users,orders` limits either direction to some tables. Rows are streamed in batches, so memory use does not grow with the size of the database.

The tables being migrated are emptied in the target first — those and no others, so a migration can be run again. If a table outside the selection references one of them, PostgreSQL refuses to empty it and dip stops with that explanation rather than cascading into the other table.

A value the target cannot hold stops the migration, naming the table and the column; it is never replaced by `NULL`. That covers a `BIGINT UNSIGNED` beyond PostgreSQL's `BIGINT`, a MySQL `TIME` used as a duration, and `NaN` or `infinity` on the way to MySQL. The one exception is MySQL's zero date, `0000-00-00`, which PostgreSQL does not have: it becomes `NULL`, the column gives up `NOT NULL` if it had it, and the run says how many there were.

Whatever else does not arrive as it was is a warning, shown when it happens, and a run with warnings ends with `Finished with N warning(s)` where a clean one says `Done`. Warnings cover FULLTEXT and SPATIAL indexes, indexes on expressions, defaults that are expressions other than the current time, `ON UPDATE CURRENT_TIMESTAMP`, and any index or foreign key the target refuses — and from PostgreSQL partial indexes, GIN, GiST and other non-btree indexes, `INCLUDE` columns and `ON … SET DEFAULT`, which MySQL has no form for. A run with warnings exits with status 2, a failed one with 1. A few things change shape on the way: an index is named `<table>_<index>` in PostgreSQL, where index names are unique per schema and not per table; PostgreSQL arrays arrive in MySQL as JSON text; and in MySQL a long text column that is part of a key becomes `VARCHAR(255)`, while a plain index on one covers its first 191 characters.

The migration connects to both containers from the host, which therefore has to reach their addresses — see [Reaching Containers on macOS](#reaching-containers-on-macos).

## Runtimes

### Docker-Compatible

This is the default everywhere, and the only backend on Linux. dip needs `docker` and the Compose plugin on `PATH`.

For speed, read-only queries and `dip exec` talk to the Docker Engine API directly instead of starting the `docker` CLI, and fall back to the CLI whenever the API cannot be used. The socket is found the way the CLI finds it: `DOCKER_HOST`, then `DOCKER_CONTEXT`, then the current context in `~/.docker/config.json`.

### Apple Container

> Experimental, macOS only.

The backend reads `.dip/docker-compose.yml` itself and translates a practical subset of Compose into `container` commands: images and builds, environment and env files, labels, bind mounts and named volumes, ports, basic dependencies, healthchecks, logs, exec, status, database dump and import, and proxy routes. Apple's runtime has no event stream, so its routes are refreshed only by `dip start`, `dip restart` and `dip proxy sync`.

The first of these that is set decides the runtime:

1. The `DIP_RUNTIME` environment variable — `apple` or `docker`.
2. `.dip/runtime` in the project, written by `dip use <runtime> --project`.
3. `DIP_RUNTIME` in `.dip/.env`.
4. `~/.config/dip/runtime`, written by `dip use <runtime>`.

`dip use auto` clears the stored choice, and with none of them set dip uses Docker.

## Benchmarks

`dip bench` measures the runtime rather than the project. On macOS it puts the Docker-compatible runtime and Apple Container side by side; on Linux it measures the one runtime.

| Command | What it measures |
| --- | --- |
| `dip bench runtime` | Starting a container, running a command in it, and disk I/O inside it. |
| `dip bench project-io` | Disk I/O through a bind mount of the project root. |
| `dip bench steady` | Exec latency and disk I/O inside one container that stays running. `--project-io` measures the bind mount instead. |

All three take `--iterations`, `--warmup`, `--size-mb` (the size of the I/O sample, 64 MiB by default), `--image` (`busybox:latest` by default), `--path` and `--json`.

## Shell Integration

```bash
dip completions zsh
```

This writes completions for `bash`, `zsh`, `fish`, `elvish` or `powershell` to `~/.config/dip/completions/` and prints the line that loads them; for bash and zsh it offers to add that line to the shell's startup file.

For bash, zsh and fish the same file also makes project scripts available by name. Inside a project, every file in `.dip/commands/` becomes an alias for `dip run <name>`, so `migrate` runs `dip run migrate`; the aliases change as you move between projects and disappear outside one. A script only gets an alias if its name is made of letters, digits, `.`, `_` and `-` and is not a shell builtin or reserved word — a script called `test` or `cd` is still reachable as `dip run test`. An alias of your own with the same name comes back when you leave the project.

The hook is part of the generated file, so after upgrading dip run `dip completions <shell>` again to refresh it.

## Sharing

```bash
dip share
dip share --service backend
dip share --port 3000
```

`dip share` opens a reverse SSH tunnel to [localhost.run](https://localhost.run) with the system's `ssh` client and prints a public HTTPS URL for the project. Nothing else has to be installed. Without options it shares the route of the project's main domain; `--service <name>` picks the route of that Compose service — or, if no service has that name, the route whose domain contains it — and `--port` shares a port on `127.0.0.1` instead. Only this project's running containers are considered. A container is reached the way the proxy reaches it — through whalet's SOCKS agent when it runs, directly otherwise — via a relay on `127.0.0.1` that lasts as long as the tunnel. Anyone with the URL can reach the service until you press `Ctrl+C`.

## Development

```bash
cargo build --release
cargo test
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo audit
npx markdownlint-cli2 "**/*.md"
scripts/integration-test.sh target/release/dip
scripts/template-smoke-test.sh
```

The compiler version is pinned in `rust-toolchain.toml`, and CI runs the same checks. The template smoke test runs in CI when a template changes; run it by hand (the `Templates` workflow) before a release too, since templates also break when their ecosystems release something. The integration script exercises exec, TTY handling, exit codes and a database migration in both directions against a real Docker daemon, in throwaway projects that it removes afterwards. The smoke test scaffolds every template with `dip init`, starts it and asks for its front page through the proxy; it runs its own proxy on high ports from a temporary config directory, takes a while, and accepts template names to limit the run. Markdown follows `.claude/rules/style-guide-markdown.md`.

## License

[MIT](LICENSE)
