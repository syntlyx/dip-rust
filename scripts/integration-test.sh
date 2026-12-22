#!/usr/bin/env bash
#
# End-to-end tests for the exec path and the database migration against a real
# Docker daemon.
#
# Everything here is invisible to `cargo test`: whether a command runs once or
# twice, whether a TTY reaches the container, whether an exit code survives the
# trip, whether a row survives two database servers. Each of these was a real
# bug that unit tests could not have caught.
#
# Usage: scripts/integration-test.sh [path/to/dip]
# Requires: docker, python3. Leaves nothing behind.

set -uo pipefail

DIP=${1:-target/release/dip}
[ -x "$DIP" ] || { echo "no dip binary at $DIP — cargo build --release first"; exit 1; }
DIP=$(cd "$(dirname "$DIP")" && pwd)/$(basename "$DIP")

PROJECT=dipit$$
DB_PROJECT=dipitdb$$
WORKDIR=$(mktemp -d)
FAILURES=0

# shellcheck disable=SC2329  # invoked via trap
cleanup() {
  local project ids
  for project in "$PROJECT" "$DB_PROJECT"; do
    ids=$(docker ps -aq --filter "label=com.docker.compose.project=$project")
    # -v: the database images keep their data in anonymous volumes.
    # shellcheck disable=SC2086  # one container ID per word
    [ -n "$ids" ] && docker rm -fv $ids >/dev/null 2>&1
    docker network rm "${project}_default" >/dev/null 2>&1
  done
  rm -rf "$WORKDIR"
}
trap cleanup EXIT

ok()   { printf '  \033[32m✓\033[0m %s\n' "$1"; }
fail() { printf '  \033[31m✗\033[0m %s\n     expected: %s\n     actual:   %s\n' "$1" "$2" "$3"; FAILURES=$((FAILURES+1)); }
# is <name> <actual> <expected>
is() { if [ "$2" = "$3" ]; then ok "$1"; else fail "$1" "$3" "$2"; fi; }

# ── a throwaway project ──────────────────────────────────────────────────────
mkdir -p "$WORKDIR/.dip"
printf 'PROJECT_NAME=%s\n' "$PROJECT" > "$WORKDIR/.dip/.env"
printf 'services:\n  app:\n    image: alpine:3.20\n    command: sleep 600\n' > "$WORKDIR/.dip/docker-compose.yml"
cd "$WORKDIR" || exit 1

echo "==> starting $PROJECT"
"$DIP" start >/dev/null 2>&1 || { echo "could not start the test project"; exit 1; }

echo "==> exit codes"
"$DIP" exec app sh -c 'exit 7' >/dev/null 2>&1
is "a failing command's exit code is ours" "$?" "7"
"$DIP" exec app true >/dev/null 2>&1
is "a succeeding command exits 0" "$?" "0"
"$DIP" exec app nosuchbinary >/dev/null 2>&1
is "a missing binary exits 127" "$?" "127"

echo "==> parallel runs keep their own exit codes"
# `dip run phpcs & dip run phpstan &` is how checks get sped up; each has to
# report its own command's status, through the script as well as through exec.
mkdir -p .dip/commands
cat > .dip/commands/check <<'SCRIPT'
#!/bin/sh
"$1" exec app sh -c "$2"
SCRIPT
chmod +x .dip/commands/check
for i in 0 1 2 3 4 5 6 7; do
  (
    "$DIP" run check "$DIP" "sleep 0.$((7 - i)); exit $i" >/dev/null 2>&1
    echo "$i:$?" > "$WORKDIR/parallel.$i"
  ) &
done
wait
is "eight at once report eight codes" "$(cat "$WORKDIR"/parallel.* | tr '\n' ' ')" "0:0 1:1 2:2 3:3 4:4 5:5 6:6 7:7 "

# The same through one `dip run`, with a failure between two successes.
printf '#!/bin/sh\necho from-one\n' > .dip/commands/one
printf '#!/bin/sh\n%s exec app sh -c "echo from-two; exit 9"\n' "$DIP" > .dip/commands/two
printf '#!/bin/sh\necho from-three\n' > .dip/commands/three
OUT=$("$DIP" run --parallel one two three 2>/dev/null)
is "dip run --parallel exits with the failed script's code" "$?" "9"
is "and prints what all of them wrote" "$(grep '^from-' <<<"$OUT" | sort | tr '\n' ' ')" "from-one from-three from-two "

echo "==> the command runs exactly once"
# Regression: a broken pipe was read as "the API attempt failed", and the
# fallback ran the command a second time.
"$DIP" exec app sh -c 'rm -f /tmp/n; :' >/dev/null 2>&1
"$DIP" exec app sh -c 'echo m >> /tmp/n; seq 1 500000' 2>/dev/null | head -2 >/dev/null
RUNS=$("$DIP" exec app sh -c 'wc -l < /tmp/n' 2>/dev/null | tr -d ' ')
is "a closed pipe does not re-run the command" "$RUNS" "1"
"$DIP" exec app sh -c 'seq 1 500000' 2>/dev/null | head -2 >/dev/null
is "a closed pipe exits 141, like docker exec" "${PIPESTATUS[0]}" "141"

echo "==> streams"
OUT=$("$DIP" exec app sh -c 'echo O; echo E >&2' 2>/dev/null)
is "stdout carries only the command's stdout" "$OUT" "O"
ERR=$("$DIP" exec app sh -c 'echo O; echo E >&2' 2>&1 >/dev/null)
case "$ERR" in *E*) ok "stderr carries the command's stderr";; *) fail "stderr carries the command's stderr" "E" "$ERR";; esac
# dip's own progress must not land in piped data.
PIPED=$("$DIP" exec app echo hi 2>/dev/null)
is "dip's banner stays off stdout" "$PIPED" "hi"
# The daemon reads the two streams separately and delivers them in whichever
# order it gets to them — `docker exec` gives `o… e…` on one run and `e… o…` on
# the next. What does hold is the order within each stream, and that no line
# is lost when both land in one pipe.
# shellcheck disable=SC2016  # $i is for the container's shell, not ours
MERGED=$("$DIP" exec app sh -c 'for i in 1 2 3; do echo o$i; echo e$i >&2; done' 2>&1 | grep -v Running)
is "merged, stdout keeps its order" "$(grep '^o' <<<"$MERGED" | tr '\n' ' ')" "o1 o2 o3 "
is "merged, stderr keeps its order" "$(grep '^e' <<<"$MERGED" | tr '\n' ' ')" "e1 e2 e3 "

echo "==> payload integrity"
head -c 1000000 /dev/urandom > "$WORKDIR/in.bin"
IN=$(python3 -c "import hashlib,sys;print(hashlib.md5(open(sys.argv[1],'rb').read()).hexdigest())" "$WORKDIR/in.bin")
"$DIP" exec app cat < "$WORKDIR/in.bin" 2>/dev/null > "$WORKDIR/out.bin"
OUT_MD5=$(python3 -c "import hashlib,sys;print(hashlib.md5(open(sys.argv[1],'rb').read()).hexdigest())" "$WORKDIR/out.bin")
is "1 MB survives stdin -> stdout unchanged" "$OUT_MD5" "$IN"

echo "==> routing"
ROUTE=$("$DIP" -v exec app true 2>&1)
if grep -q "ran over the docker API" <<<"$ROUTE"; then
  ok "a piped exec takes the API path"
else
  fail "a piped exec takes the API path" "API route" "fell back"
fi
if python3 - "$DIP" <<'PY'
import pty, os, select, sys, time
DIP = sys.argv[1]
def under_pty(argv, feed=None, secs=30):
    pid, fd = pty.fork()
    if pid == 0:
        try: os.execvp(argv[0], argv)
        finally: os._exit(127)
    out, done, fed = b"", time.time() + secs, False
    try:
        while time.time() < done:
            r, _, _ = select.select([fd], [], [], 0.4)
            if r:
                try: d = os.read(fd, 65536)
                except OSError: break
                if not d: break
                out += d
                if feed and not fed and len(out) > 10:
                    time.sleep(0.6); os.write(fd, feed); fed = True
    except Exception: pass
    try: os.kill(pid, 9); os.waitpid(pid, 0)
    except Exception: pass
    return out.decode(errors="replace")

checks = []
t = under_pty([DIP, "exec", "app", "sh", "-c", "test -t 1 && echo TTY_YES || echo TTY_NO"])
checks.append(("a terminal gets a TTY inside the container", "TTY_YES" in t))
r = under_pty([DIP, "-v", "exec", "app", "true"])
checks.append(("a terminal exec takes the docker CLI path", "addressed container directly" in r))
s = under_pty([DIP, "shell", "app"], feed=b"exit\n")
checks.append(("dip shell falls back to sh when bash is absent", "falling back to sh" in s))
bad = 0
for name, good in checks:
    print(f"  \033[32m✓\033[0m {name}" if good else f"  \033[31m✗\033[0m {name}")
    bad += 0 if good else 1
sys.exit(1 if bad else 0)
PY
then :; else FAILURES=$((FAILURES+1)); fi

echo "==> colour discipline"
if python3 - "$DIP" <<'PY'
import os, subprocess, sys
DIP = sys.argv[1]
env = dict(os.environ); env.pop("NO_COLOR", None); env.pop("CLICOLOR_FORCE", None)
def ansi(extra=None, args=("status",)):
    e = dict(env, **(extra or {}))
    return b"\x1b[" in subprocess.run([DIP, *args], capture_output=True, env=e).stdout
checks = [
    ("redirected output carries no escape codes", not ansi()),
    ("NO_COLOR is honoured", not ansi({"NO_COLOR": "1"})),
    ("CLICOLOR_FORCE keeps colour through a pipe", ansi({"CLICOLOR_FORCE": "1"})),
    ("--no-color wins", not ansi(args=("--no-color", "status"))),
]
bad = 0
for name, good in checks:
    print(f"  \033[32m✓\033[0m {name}" if good else f"  \033[31m✗\033[0m {name}")
    bad += 0 if good else 1
sys.exit(1 if bad else 0)
PY
then :; else FAILURES=$((FAILURES+1)); fi

echo "==> database migration"
# `dip db migrate` reads one server and writes the other, from the host. What
# only the pair of them can show: that a TIMESTAMP, a DECIMAL and a default
# arrive, that keys and indexes are rebuilt, that a second run keeps the rows
# of the first, that rows load back into a schema that has foreign keys, and
# that a schema built from PostgreSQL gets its keys back too.
DB_PASS=dipit-secret
mkdir -p "$WORKDIR/db/.dip"
printf 'PROJECT_NAME=%s\n' "$DB_PROJECT" > "$WORKDIR/db/.dip/.env"
cat > "$WORKDIR/db/.dip/docker-compose.yml" <<YAML
services:
  mysql:
    image: mysql:8.4
    environment:
      MYSQL_ROOT_PASSWORD: $DB_PASS
      MYSQL_DATABASE: app
    labels:
      dip.db: mysql
  pg:
    image: postgres:18-alpine
    environment:
      POSTGRES_USER: app
      POSTGRES_PASSWORD: $DB_PASS
      POSTGRES_DB: app
    labels:
      dip.db: postgres
YAML
cd "$WORKDIR/db" || exit 1

# Both clients go through the socket inside their container. Nothing here logs
# in to MySQL over TCP as root: that would warm the server's password cache,
# and the cold first login from the host is part of what is being tested.
mysql_q() { "$DIP" exec mysql mysql -uroot -p"$DB_PASS" -N -B app -e "$1" 2>/dev/null; }
pg_q() { "$DIP" exec pg psql -U app -d app -Atc "$1" 2>/dev/null; }

# Over TCP on purpose: while an image initialises its data directory, a
# temporary server answers on the socket and is then shut down again.
db_ready() {
  "$DIP" exec mysql mysqladmin ping -h127.0.0.1 --silent >/dev/null 2>&1 &&
    "$DIP" exec pg pg_isready -h 127.0.0.1 -U app -d app >/dev/null 2>&1
}

# To the second, as PostgreSQL's is printed: a table built from PostgreSQL's
# `timestamptz` is a DATETIME(6), and MySQL prints its six places.
USERS_IN_MYSQL="SELECT CONCAT_WS('|', u.id, u.email, u.status, u.balance, \
  IFNULL(DATE_FORMAT(u.seen_at, '%Y-%m-%d %H:%i:%s'), '-'), \
  (SELECT COUNT(*) FROM orders o WHERE o.user_id = u.id)) FROM users u ORDER BY u.id"
USERS_IN_PG="SELECT concat_ws('|', u.id, u.email, u.status, u.balance, \
  COALESCE(to_char(u.seen_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS'), '-'), \
  (SELECT count(*) FROM orders o WHERE o.user_id = u.id)) FROM users u ORDER BY u.id"

migration_checks() {
  local out source_rows pg_rows

  # Keys as Laravel writes them, an index name used on two tables, a default,
  # and `orders` sorting before the `users` it references.
  "$DIP" exec mysql mysql -uroot -p"$DB_PASS" app >/dev/null 2>&1 <<'SQL'
CREATE TABLE users (
  id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
  email VARCHAR(50) NOT NULL,
  status VARCHAR(20) NOT NULL DEFAULT 'new',
  balance DECIMAL(12,2) NOT NULL,
  seen_at TIMESTAMP NULL,
  UNIQUE KEY email (email)
);
CREATE TABLE admins (
  id INT AUTO_INCREMENT PRIMARY KEY,
  email VARCHAR(50),
  UNIQUE KEY email (email)
);
CREATE TABLE orders (
  id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY,
  user_id BIGINT UNSIGNED NOT NULL,
  placed_at DATETIME NOT NULL,
  CONSTRAINT orders_user FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE
);
INSERT INTO users (email, balance, seen_at) VALUES
  ('a@x', 19.99, '2024-06-15 13:05:07'), ('b@x', 0.50, NULL);
INSERT INTO admins (email) VALUES ('root@x');
INSERT INTO orders (user_id, placed_at) VALUES
  (1, '2024-06-15 13:05:07'), (2, '2024-06-16 00:00:00'), (2, '2024-06-17 00:00:00');
SQL
  is "the source schema loads" "$?" "0"
  source_rows=$(mysql_q "$USERS_IN_MYSQL")

  out=$("$DIP" db migrate --from mysql --to pg 2>&1)
  is "MySQL -> PostgreSQL exits 0" "$?" "0"
  case "$out" in
    *"Done:"*) ok "it finishes without a warning" ;;
    *) fail "it finishes without a warning" "Done: ..." "$out" ;;
  esac
  is "every row and value arrives" "$(pg_q "$USERS_IN_PG")" "$source_rows"
  is "the foreign key is rebuilt, with its rule" \
    "$(pg_q "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE contype = 'f'")" \
    "FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE"
  is "an index name used on two tables is kept on both" \
    "$(pg_q "SELECT string_agg(indexname, ',' ORDER BY indexname) FROM pg_indexes
             WHERE schemaname = 'public' AND indexname LIKE '%email'")" \
    "admins_email,users_email"

  # Regression: emptying `users` cascaded into the `orders` loaded just before.
  "$DIP" db migrate --from mysql --to pg >/dev/null 2>&1
  is "a second run keeps the rows of the first" "$(pg_q 'SELECT count(*) FROM orders')" "3"

  # A row only PostgreSQL has: its id from the sequence, its status from the
  # default, both of which the migration had to carry over.
  pg_q "INSERT INTO users (email, balance) VALUES ('c@x', 7.25)" >/dev/null
  pg_rows=$(pg_q "$USERS_IN_PG")
  case "$pg_rows" in
    *"3|c@x|new|7.25|-|0") ok "the sequence and the column default came along" ;;
    *) fail "the sequence and the column default came along" "3|c@x|new|7.25|-|0" "$pg_rows" ;;
  esac

  # Back into the MySQL schema, which has the foreign key and the old rows.
  out=$("$DIP" db migrate --from pg --to mysql 2>&1)
  is "PostgreSQL -> MySQL exits 0" "$?" "0"
  case "$out" in
    *"Done:"*) ok "the keys MySQL already has are not added twice" ;;
    *) fail "the keys MySQL already has are not added twice" "Done: ..." "$out" ;;
  esac
  is "the rows come back, with the one PostgreSQL added" "$(mysql_q "$USERS_IN_MYSQL")" "$pg_rows"
  is "and so do the rows that reference them" "$(mysql_q 'SELECT COUNT(*) FROM orders')" "3"

  # And into an empty MySQL database: the tables, their indexes and their
  # foreign key are all built from PostgreSQL's. A partial index has no MySQL
  # counterpart, so the run says so and ends with exit status 2.
  mysql_q "SET FOREIGN_KEY_CHECKS = 0; DROP TABLE orders, admins, users" >/dev/null
  pg_q "CREATE INDEX users_recent ON users (seen_at) WHERE seen_at IS NOT NULL" >/dev/null
  out=$("$DIP" db migrate --from pg --to mysql 2>&1)
  is "PostgreSQL -> empty MySQL exits 2, for a warning" "$?" "2"
  case "$out" in
    *'"users_recent"'*partial*"Finished with 1 warning(s)"*) ok "the warning names the partial index" ;;
    *) fail "the warning names the partial index" '"users_recent" ... partial ... Finished with 1 warning(s)' "$out" ;;
  esac
  is "every row arrives in the tables it built" "$(mysql_q "$USERS_IN_MYSQL")" "$pg_rows"
  is "the unique indexes are rebuilt, under PostgreSQL's names" \
    "$(mysql_q "SELECT GROUP_CONCAT(CONCAT(TABLE_NAME, '.', INDEX_NAME, ':', NON_UNIQUE)
                ORDER BY TABLE_NAME) FROM INFORMATION_SCHEMA.STATISTICS
                WHERE TABLE_SCHEMA = 'app' AND COLUMN_NAME = 'email'")" \
    "admins.admins_email:0,users.users_email:0"
  is "the foreign key is rebuilt, with its rule" \
    "$(mysql_q "SELECT CONCAT_WS('|', CONSTRAINT_NAME, TABLE_NAME, REFERENCED_TABLE_NAME, DELETE_RULE)
                FROM INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA = 'app'")" \
    "orders_user|orders|users|CASCADE"
  mysql_q "DELETE FROM users WHERE id = 2" >/dev/null
  is "and it holds: a user's orders go with the user" "$(mysql_q 'SELECT COUNT(*) FROM orders')" "1"
}

if "$DIP" start >/dev/null 2>&1; then
  TRIES=90
  until db_ready || [ "$TRIES" -eq 0 ]; do
    TRIES=$((TRIES - 1))
    sleep 2
  done
  PG_IP=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' \
    "$(docker ps -q --filter "label=com.docker.compose.project=$DB_PROJECT" \
      --filter "label=com.docker.compose.service=pg")" 2>/dev/null)
  if ! db_ready; then
    fail "both database servers come up" "ready within 3 minutes" "not ready"
  elif python3 -c 'import socket, sys; socket.create_connection((sys.argv[1], 5432), 3)' "$PG_IP" 2>/dev/null; then
    migration_checks
  else
    # Docker on macOS does not route container addresses to the host, and the
    # migration connects to exactly those. CI runs on Linux, where it does.
    echo "  - skipped: container address $PG_IP is not reachable from this host"
  fi
else
  fail "the database project starts" "dip start exits 0" "it failed"
fi

echo
if [ "$FAILURES" -eq 0 ]; then
  echo "all integration checks passed"
else
  echo "$FAILURES integration check(s) failed"
fi
exit "$FAILURES"
