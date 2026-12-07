#!/usr/bin/env bash
#
# Smoke test for the project templates against a real Docker daemon.
#
# Each template is scaffolded with `dip init`, started with `dip start`, and
# then asked for its front page through dip's own proxy — the whole path a new
# project takes. It passes when the page answers and every service of the
# template is still running. `cargo test` sees none of it: whether the image
# still builds, whether a floating tag has moved under the template, whether
# the scaffolded app answers on the port the template routes to, whether the
# worker beside it survived its first start.
#
# The proxy runs from a throwaway config directory on high ports, so a proxy
# you already have running, its routes and its certificates are left alone.
#
# Usage: scripts/template-smoke-test.sh [template...]   (default: all of them)
#   DIP=path     the binary to test            (default: target/release/dip)
#   BATCH=n      templates started at a time   (default: 3)
#   TIMEOUT=n    seconds a batch gets to answer (default: 900)
#   KEEP=1       leave failed projects running, to look at them
# Requires: docker, curl. Slow: every template builds an image and installs
# its framework from the network. Leaves nothing behind unless KEEP=1.

set -uo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
DIP=${DIP:-$ROOT/target/release/dip}
[ -x "$DIP" ] || { echo "no dip binary at $DIP — cargo build --release first"; exit 1; }
DIP=$(cd "$(dirname "$DIP")" && pwd)/$(basename "$DIP")
# The templates' hooks and command wrappers call `dip` by name. That has to be
# the binary under test, not whichever one is installed — or none, in CI.
PATH=$(dirname "$DIP"):$PATH
export PATH

BATCH=${BATCH:-3}
TIMEOUT=${TIMEOUT:-900}
KEEP=${KEEP:-0}
HTTP_PORT=${HTTP_PORT:-18080}
HTTPS_PORT=${HTTPS_PORT:-18443}
DNS_PORT=${DNS_PORT:-15354}

PREFIX=dipsmoke
WORKDIR=$(mktemp -d)
export XDG_CONFIG_HOME=$WORKDIR/config
CA=$XDG_CONFIG_HOME/dip/proxy/ca.pem
FAILED=()

ok()   { printf '  \033[32m✓\033[0m %s\n' "$1"; }
fail() { printf '  \033[31m✗\033[0m %s\n' "$1"; }

# Every project of this run, whether or not this process still remembers it.
projects() {
  docker ps -a --format '{{.Label "com.docker.compose.project"}}' | grep "^$PREFIX-" | sort -u
}

# teardown <project> — containers, volumes, networks and the images built for it.
teardown() {
  local filter="label=com.docker.compose.project=$1" id
  [ -d "$WORKDIR/$1" ] && (cd "$WORKDIR/$1" && "$DIP" stop >/dev/null 2>&1)
  docker ps -aq --filter "$filter" | while read -r id; do docker rm -fv "$id" >/dev/null 2>&1; done
  docker volume ls -q --filter "$filter" | while read -r id; do docker volume rm "$id" >/dev/null 2>&1; done
  docker network ls -q --filter "$filter" | while read -r id; do docker network rm "$id" >/dev/null 2>&1; done
  docker image ls -q --filter "$filter" | sort -u | while read -r id; do docker rmi -f "$id" >/dev/null 2>&1; done
}

# shellcheck disable=SC2329  # invoked via trap
cleanup() {
  local project
  if [ "$KEEP" = 1 ] && [ ${#FAILED[@]} -gt 0 ]; then
    printf '\nKEEP=1 — left running: %s\n  projects: %s\n  proxy:    XDG_CONFIG_HOME=%s %s proxy stop\n' \
      "${FAILED[*]}" "$WORKDIR" "$XDG_CONFIG_HOME" "$DIP"
    return
  fi
  for project in $(projects); do teardown "$project"; done
  "$DIP" proxy stop >/dev/null 2>&1
  # On Linux the scaffolds are written by root inside the containers.
  rm -rf "$WORKDIR" 2>/dev/null \
    || { docker run --rm -v "$WORKDIR:/w" alpine:3 find /w -mindepth 1 -delete >/dev/null 2>&1; rm -rf "$WORKDIR"; }
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# start <template> — scaffold a project from it and bring it up.
start() (
  project=$PREFIX-$1
  mkdir -p "$WORKDIR/$project" && cd "$WORKDIR/$project" || exit 1
  # `dip init` asks for a project name, then a domain.
  printf '%s\n%s\n' "$project" "$1.$PREFIX.test" | "$DIP" init --template "$1" >"$WORKDIR/$project.log" 2>&1 || exit 1
  "$DIP" start >>"$WORKDIR/$project.log" 2>&1
)

# The hostnames a project's running containers ask the proxy to route.
# Labels are `dip.host` or `dip.host.<anything>`, values `domain[:port]`.
hosts_of() {
  local id
  docker ps -q --filter "label=com.docker.compose.project=$1" | while read -r id; do
    docker inspect --format '{{range $k, $v := .Config.Labels}}{{println $k $v}}{{end}}' "$id"
  done | awk '$1 == "dip.host" || index($1, "dip.host.") == 1 { sub(/:[0-9]+$/, "", $2); print $2 }' | sort -u
}

status_of() {
  curl -s -o /dev/null -w '%{http_code}' --max-time 20 --cacert "$CA" \
    --resolve "$1:$HTTPS_PORT:127.0.0.1" "https://$1:$HTTPS_PORT/"
}

# The services of a project that have exited. No template restarts them, so
# one that is down stays down.
exited_of() {
  docker ps -a --filter "label=com.docker.compose.project=$1" --filter status=exited --filter status=dead \
    --format '{{.Label "com.docker.compose.service"}}' | sort | tr '\n' ' '
}

# check <template> — 0: every service is up and every routed hostname serves a
# page; 1: not yet; 2: it never will, because a service has exited. A page is
# not the whole template: the worker beside the app has to be alive too.
check() {
  local hosts host status exited
  [ -f "$CA" ] || { LAST="dip start left no proxy CA at $CA"; return 1; }
  exited=$(exited_of "$PREFIX-$1")
  [ -z "$exited" ] || { LAST="exited: $exited"; return 2; }
  hosts=$(hosts_of "$PREFIX-$1")
  [ -n "$hosts" ] || { LAST="no running container carries a dip.host label"; return 1; }
  for host in $hosts; do
    status=$(status_of "$host")
    case $status in
      2??|3??) ;;
      *) LAST="https://$host answered $status"; return 1 ;;
    esac
  done
  LAST=$(echo "$hosts" | tr '\n' ' ')
}

# What a failed project said, without the pages of a successful install.
show_logs() {
  local project=$PREFIX-$1 id
  echo "     ── dip init / dip start"
  tail -n 15 "$WORKDIR/$project.log" 2>/dev/null | sed 's/^/     /'
  docker ps -a --filter "label=com.docker.compose.project=$project" --format '{{.ID}} {{.Names}} ({{.Status}})' \
    | while read -r id rest; do
      echo "     ── $rest"
      docker logs --tail 25 "$id" 2>&1 | sed 's/^/     /'
    done
}

# run_batch <template...> — start them all, then wait for each to answer.
run_batch() {
  local tpl deadline
  local -a pending=() still=()

  for tpl in "$@"; do
    echo "==> $tpl: init + start"
    if start "$tpl"; then
      pending+=("$tpl")
    else
      fail "$tpl: could not be started"
      show_logs "$tpl"
      FAILED+=("$tpl")
    fi
  done

  deadline=$((SECONDS + TIMEOUT))
  while [ ${#pending[@]} -gt 0 ]; do
    still=()
    for tpl in "${pending[@]}"; do
      check "$tpl"
      case $? in
        0) ok "$tpl: every service is up, answers on $LAST" ;;
        1)
          if [ "$SECONDS" -lt "$deadline" ]; then
            still+=("$tpl")
            continue
          fi
          fail "$tpl: $LAST after ${TIMEOUT}s"
          show_logs "$tpl"
          FAILED+=("$tpl")
          ;;
        *)
          fail "$tpl: $LAST"
          show_logs "$tpl"
          FAILED+=("$tpl")
          ;;
      esac
    done
    pending=(${still[@]+"${still[@]}"})
    [ ${#pending[@]} -gt 0 ] && sleep 5
  done

  for tpl in "$@"; do
    case " ${FAILED[*]-} " in
      *" $tpl "*) [ "$KEEP" = 1 ] && continue ;;
    esac
    teardown "$PREFIX-$tpl"
  done
}

# ── the proxy, on ports of its own ───────────────────────────────────────────
mkdir -p "$XDG_CONFIG_HOME/dip/proxy"
printf '{"http_port": %s, "https_port": %s, "dns_port": %s}\n' "$HTTP_PORT" "$HTTPS_PORT" "$DNS_PORT" \
  >"$XDG_CONFIG_HOME/dip/proxy/config.json"

if [ $# -gt 0 ]; then
  TEMPLATES=("$@")
else
  TEMPLATES=()
  for dir in "$ROOT"/src/templates/*/; do
    name=$(basename "$dir")
    [ "$name" = shared ] || TEMPLATES+=("$name")
  done
fi

echo "==> ${#TEMPLATES[@]} template(s), $BATCH at a time, proxy on :$HTTPS_PORT"
i=0
while [ "$i" -lt ${#TEMPLATES[@]} ]; do
  run_batch "${TEMPLATES[@]:$i:$BATCH}"
  i=$((i + BATCH))
done

echo
if [ ${#FAILED[@]} -eq 0 ]; then
  echo "all ${#TEMPLATES[@]} template(s) passed"
else
  echo "${#FAILED[@]} of ${#TEMPLATES[@]} template(s) FAILED: ${FAILED[*]}"
  exit 1
fi
