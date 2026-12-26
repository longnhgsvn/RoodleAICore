#!/usr/bin/env bash
# Local Docker Compose helper for Roodle Core LMS.
set -euo pipefail

cd "$(dirname "$0")/.."

compose() {
  if docker compose version >/dev/null 2>&1; then
    docker compose "$@"
  else
    docker-compose "$@"
  fi
}

load_env() {
  if [ ! -f .env ]; then
    echo "missing .env; run ./scripts/quickstart.sh init-env first" >&2
    exit 1
  fi
  set -a
  # shellcheck disable=SC1091
  . ./.env
  set +a
  : "${ROODLE_CORE_HTTP_PORT:=8080}"
}

init_env() {
  if [ -f .env ]; then
    echo ".env already exists; leaving it unchanged"
    return 0
  fi
  umask 077
  cat > .env <<EOF
ROODLE_CORE_DB_PASSWORD=$(openssl rand -hex 24)
ROODLE_CORE_JWT_SECRET=$(openssl rand -hex 32)
ROODLE_CORE_BIND_IP=0.0.0.0
ROODLE_CORE_HTTP_PORT=8080
ROODLE_CORE_COOKIE_SECURE=0
SEED_ADMIN_PASSWORD=$(openssl rand -hex 12)
SEED_TEACHER_PASSWORD=$(openssl rand -hex 12)
SEED_STUDENT_PASSWORD=$(openssl rand -hex 12)
EOF
  chmod 600 .env
  echo "Created .env with generated secrets (mode 600). Values are not printed."
  echo "Demo account passwords are stored in SEED_* variables in .env."
}

wait_for_app() {
  local port="${ROODLE_CORE_HTTP_PORT:-8080}"
  local url="http://127.0.0.1:${port}/healthz"
  for _ in $(seq 1 60); do
    if curl -fsS --max-time 2 "$url" >/dev/null 2>&1; then
      echo "app is healthy: $url"
      return 0
    fi
    sleep 2
  done
  echo "app did not become healthy at $url" >&2
  return 1
}

case "${1:-}" in
  init-env)
    init_env
    ;;
  config)
    load_env
    compose config >/dev/null
    echo "compose config OK"
    ;;
  up)
    load_env
    compose up -d --build
    wait_for_app
    ;;
  seed)
    load_env
    compose exec -T app /app/roodle-core-server --seed-demo
    ;;
  smoke)
    load_env
    port="${ROODLE_CORE_HTTP_PORT:-8080}"
    base="http://127.0.0.1:${port}"
    curl -fsS "${base}/healthz" >/dev/null
    curl -fsS "${base}/readyz" >/dev/null
    curl -fsS "${base}/api/v1/openapi.json" >/dev/null
    curl -fsS "${base}/login" >/dev/null
    echo "smoke OK: ${base}/healthz, /readyz, /api/v1/openapi.json, /login"
    ;;
  down)
    load_env
    compose down
    ;;
  reset)
    load_env
    compose down -v
    ;;
  logs)
    load_env
    compose logs -f "${2:-app}"
    ;;
  psql)
    load_env
    compose exec postgres psql -U roodle -d roodle_core
    ;;
  *)
    echo "usage: $0 {init-env|config|up|seed|smoke|down|reset|logs|psql}" >&2
    exit 2
    ;;
esac
