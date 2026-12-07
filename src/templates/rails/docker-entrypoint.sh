#!/bin/sh
set -e

# The worker starts at the same moment as the app, from the same image, on the
# same directory and the same gem volume. It waits until the app is done with
# both: Gemfile.lock is the last file a scaffold puts in place, and
# `bundle check` passes once every gem it names is installed.
if [ "$WAIT_FOR_APP" = "1" ]; then
  echo "[entrypoint] Waiting for the app to set the project up..."
  cd /app
  until [ -f "Gemfile.lock" ] && bundle check >/dev/null 2>&1; do
    sleep 3
  done
  exec "$@"
fi

if [ ! -f "/app/Gemfile" ]; then
  echo "[entrypoint] No Rails project found — scaffolding..."

  gem install rails --quiet --no-document
  cd /tmp
  rails new app \
    --database=postgresql \
    --skip-git \
    --asset-pipeline=propshaft \
    --javascript=importmap

  # tzinfo-data on every platform — Alpine has no zoneinfo of its own — and
  # Sidekiq, which the worker service runs.
  sed -i '/tzinfo-data/d' /tmp/app/Gemfile
  cat >>/tmp/app/Gemfile <<'GEMS'
gem "tzinfo-data"
gem "sidekiq"
GEMS

  # Jobs the app enqueues go to that worker.
  cat >/tmp/app/config/initializers/active_job.rb <<'RUBY'
Rails.application.config.active_job.queue_adapter = :sidekiq
RUBY

  # In development Rails answers only for localhost and IP addresses, and
  # every request through dip's proxy carries the project's domain.
  cat >/tmp/app/config/initializers/dip_hosts.rb <<'RUBY'
# The project's domain and its subdomains, as dip's proxy sends them.
Rails.application.config.hosts << ".#{ENV["DOMAIN"]}" if Rails.env.development? && ENV["DOMAIN"].present?
RUBY

  bundle install --gemfile=/tmp/app/Gemfile --quiet

  # Gemfile.lock goes last: its arrival is what the worker waits for.
  mv /tmp/app/Gemfile.lock /tmp/Gemfile.lock
  cp -R /tmp/app/. /app/
  mv /tmp/Gemfile.lock /app/Gemfile.lock
  echo "[entrypoint] Scaffold done."
fi

cd /app

# Gems live in a volume: a new container still has them, a new volume does not.
if ! bundle check >/dev/null 2>&1; then
  echo "[entrypoint] Installing gems..."
  bundle install
fi

rm -f tmp/pids/server.pid

exec "$@"
