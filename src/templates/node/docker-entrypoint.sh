#!/bin/sh
set -e

cd /app

# Nothing mounted yet: the smallest project that answers on the routed port.
if [ ! -f "package.json" ]; then
  echo "[entrypoint] No package.json found — creating a minimal Node.js project..."

  cat >package.json <<'JSON'
{
  "name": "app",
  "private": true,
  "scripts": {
    "start": "node index.js"
  }
}
JSON

  if [ ! -f "index.js" ]; then
    cat >index.js <<'JS'
const http = require("node:http");

const port = process.env.PORT || 3000;

http
  .createServer((req, res) => {
    res.writeHead(200, { "Content-Type": "application/json" });
    res.end(JSON.stringify({ message: "Hello from Node.js!" }));
  })
  .listen(port, "0.0.0.0", () => console.log(`Listening on :${port}`));
JS
  fi

  echo "[entrypoint] Scaffold done."
fi

# node_modules is a volume of its own, and empty until the first install.
if [ -z "$(ls -A node_modules 2>/dev/null)" ]; then
  echo "[entrypoint] Installing dependencies..."
  if [ -f "package-lock.json" ]; then
    npm ci
  else
    npm install
  fi
fi

exec "$@"
