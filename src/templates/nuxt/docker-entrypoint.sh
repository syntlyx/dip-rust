#!/bin/sh
set -e

configure_pnpm_install() {
  if [ ! -f "pnpm-workspace.yaml" ]; then
    cat >pnpm-workspace.yaml <<'YAML'
packages:
  - "."
YAML
  fi

  if ! grep -q '^allowBuilds:' pnpm-workspace.yaml; then
    cat >>pnpm-workspace.yaml <<'YAML'

allowBuilds:
  "@parcel/watcher": true
  esbuild: true
YAML
  fi
}

# Scaffold a fresh Nuxt project if nothing is mounted yet
if [ ! -f "/app/package.json" ]; then
  echo "[entrypoint] No Nuxt project found — scaffolding..."

  cd /tmp
  pnpm dlx \
    --allow-build=esbuild \
    --allow-build=@parcel/watcher \
    nuxi@latest init project \
    --template minimal \
    --packageManager pnpm \
    --no-install \
    --gitInit=false \
    --modules="" \
    --force

  # Let the dev server answer for the project's domain. With node, not sed:
  # the template's last property comes with or without a trailing comma, and
  # lines inserted after one without it are a syntax error.
  # shellcheck disable=SC2016  # JavaScript, not shell: nothing here is meant to expand
  node -e '
    const fs = require("fs");
    const file = "/tmp/project/nuxt.config.ts";
    const config = fs.readFileSync(file, "utf8");
    const patched = config.replace(/(\S)\s*\n\}\)\s*$/, (_, last) =>
      `${last}${last === "," || last === "{" ? "" : ","}\n  vite: {\n    server: {\n      allowedHosts: true,\n    },\n  },\n})\n`);
    if (patched === config) {
      console.error("[entrypoint] nuxt.config.ts has an unexpected shape; set vite.server.allowedHosts yourself");
    } else {
      fs.writeFileSync(file, patched);
    }
  '

  cp -R /tmp/project/. /app/
  echo "[entrypoint] Scaffold done."
fi

cd /app

# Install deps if node_modules is missing
if [ -d "/app/node_modules" ] && [ ! -f "/app/node_modules/.modules.yaml" ]; then
  echo "[entrypoint] Incomplete node_modules found; reinstalling dependencies..."
  find /app/node_modules -mindepth 1 -maxdepth 1 -exec rm -rf {} +
fi
if [ ! -d "/app/node_modules" ] || [ -z "$(ls -A /app/node_modules 2>/dev/null)" ]; then
  echo "[entrypoint] Installing dependencies..."
  configure_pnpm_install
  CI=true pnpm install --store-dir "${PNPM_STORE_DIR:-/pnpm/store}"
fi

exec "$@"
