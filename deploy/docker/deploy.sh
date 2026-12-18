#!/bin/bash
# Deploy Tunediver with Docker behind an existing Traefik, serving the music
# straight out of a borg backup. Runs on your machine; see README.md
# ("Docker Deployment behind Traefik").
#
# Usage: deploy.sh deploy | seed-db | status | logs
#   deploy    Sync the sources to the server, build the image there and
#             (re)start the container.
#   seed-db   Upload a snapshot of your local database (playlists, cached tags,
#             covers, waveforms) so the server needn't read every file over
#             the network. Refuses to replace a server DB that has playlists
#             unless FORCE=1.
#   status    Show the container, the mounted archive and the library scan.
#   logs      Follow the container's logs.

set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
CONFIG=${CONFIG:-$HERE/config.env}

if [ ! -f "$CONFIG" ]; then
  echo "Missing $CONFIG; copy config.env.example and fill it in." >&2
  exit 1
fi
set -a
# shellcheck source=/dev/null
. "$CONFIG"
set +a
: "${HOST:?HOST is not set in $CONFIG}"
REMOTE_DIR=${REMOTE_DIR:-Docker/tunediver}

on_server() {
  # shellcheck disable=SC2029 # the command is meant for the server
  ssh "$HOST" "cd $REMOTE_DIR && $1"
}

# A line of the compose project's .env. Single quotes keep values literal
# (bcrypt hashes are full of `$`), so values must not contain one.
env_line() {
  if [[ "$2" == *"'"* ]]; then
    echo "$1 must not contain a single quote" >&2
    exit 1
  fi
  printf "%s='%s'\n" "$1" "$2"
}

deploy() {
  : "${DOMAIN:?}" "${AUTH_USER:?}" "${AUTH_PASSWORD:?AUTH_PASSWORD is empty}"
  : "${BORG_REPO:?}" "${BORG_MUSIC_PATH:?}" "${BORG_SSH_KEY:?}"
  : "${TRAEFIK_NETWORK:?}" "${TRAEFIK_ENTRYPOINT:?}" "${TRAEFIK_CERTRESOLVER:?}"
  if [[ "$BORG_REPO" != ssh://* ]]; then
    echo "BORG_REPO must be an ssh:// URL the server can reach" >&2
    exit 1
  fi
  if [ ! -f "$BORG_SSH_KEY" ]; then
    echo "BORG_SSH_KEY $BORG_SSH_KEY does not exist" >&2
    exit 1
  fi

  # Pin the repository host's key from your known_hosts, so the server trusts
  # the same key you do.
  local hostport host port=22 lookup known_hosts
  hostport=$(sed -E 's#^ssh://([^@/]*@)?([^/]+).*#\2#' <<< "$BORG_REPO")
  host=${hostport%:*}
  if [ "$host" != "$hostport" ]; then
    port=${hostport##*:}
  fi
  lookup=$host
  if [ "$port" != 22 ]; then
    lookup="[$host]:$port"
  fi
  known_hosts=$(ssh-keygen -F "$lookup" 2> /dev/null | grep -v '^#' || true)
  if [ -z "$known_hosts" ]; then
    echo "No key for $lookup in your known_hosts; connect once with" \
      "ssh -p $port $host to verify and record it." >&2
    exit 1
  fi

  # Traefik's basic auth takes bcrypt in the htpasswd flavor ($2y$).
  local hash
  # shellcheck disable=SC2016 # Python code, not shell
  hash=$(AUTH_PASSWORD=$AUTH_PASSWORD uv run --quiet --with bcrypt python -c \
    'import bcrypt, os
print(bcrypt.hashpw(os.environ["AUTH_PASSWORD"].encode(),
  bcrypt.gensalt()).decode().replace("$2b$", "$2y$", 1))')

  echo "==> Syncing sources to $HOST:$REMOTE_DIR"
  # shellcheck disable=SC2029 # expanded locally on purpose
  ssh "$HOST" "mkdir -p $REMOTE_DIR/src $REMOTE_DIR/data && \
    mkdir -m 700 -p $REMOTE_DIR/secrets"
  (cd "$REPO" && rsync -a --delete \
    --exclude target --exclude node_modules --exclude '*.db' \
    --exclude '*.db-*' --exclude .DS_Store --exclude config.env \
    tsconfig.json server frontend deploy "$HOST:$REMOTE_DIR/src/")
  on_server "cp src/deploy/docker/compose.yaml compose.yaml"

  echo "==> Writing settings and secrets"
  {
    env_line TUNEDIVER_DOMAIN "$DOMAIN"
    env_line TUNEDIVER_TRAEFIK_NETWORK "$TRAEFIK_NETWORK"
    env_line TUNEDIVER_TRAEFIK_ENTRYPOINT "$TRAEFIK_ENTRYPOINT"
    env_line TUNEDIVER_TRAEFIK_CERTRESOLVER "$TRAEFIK_CERTRESOLVER"
    env_line TUNEDIVER_AUTH_USERS "$AUTH_USER:$hash"
    env_line TUNEDIVER_BORG_REPO "$BORG_REPO"
    env_line TUNEDIVER_BORG_MUSIC_PATH "$BORG_MUSIC_PATH"
    env_line TUNEDIVER_BORG_PASSPHRASE "${BORG_PASSPHRASE:-}"
    env_line TUNEDIVER_BORG_ARCHIVE_GLOB "${BORG_ARCHIVE_GLOB:-}"
    env_line TUNEDIVER_BORG_REMOTE_PATH "${BORG_REMOTE_PATH:-}"
  } | on_server "umask 077 && cat > .env"
  on_server "umask 077 && cat > secrets/borg_key" < "$BORG_SSH_KEY"
  printf '%s\n' "$known_hosts" | on_server "cat > secrets/known_hosts"

  echo "==> Building the image and starting the container"
  on_server "docker compose up -d --build"
  echo
  echo "Deployed to https://$DOMAIN (mounting the archive can take minutes;"
  echo "follow it with: make logs)"
}

seed_db() {
  local local_db=${LOCAL_DB:-$HOME/Library/Application Support/Tunediver/tunediver.db}
  if [ ! -f "$local_db" ]; then
    echo "Local database $local_db does not exist (set LOCAL_DB)" >&2
    exit 1
  fi
  if [ "${FORCE:-0}" != 1 ]; then
    local count
    count=$(on_server "docker compose exec -T tunediver sqlite3 \
      /data/tunediver.db 'SELECT count(*) FROM playlists' 2> /dev/null" \
      || echo 0)
    if [ "${count:-0}" != 0 ]; then
      echo "The server's database has $count playlist(s); run with FORCE=1" \
        "to replace it anyway." >&2
      exit 1
    fi
  fi
  local snapshot
  snapshot=$(mktemp -d)/tunediver.db
  # VACUUM INTO gives a consistent copy even while the local server writes.
  sqlite3 "$local_db" "VACUUM INTO '$snapshot'"
  echo "==> Uploading $(du -h "$snapshot" | cut -f1) snapshot of $local_db"
  on_server "cat > data/seed.db.part && mv data/seed.db.part data/seed.db" \
    < "$snapshot"
  rm -rf "$(dirname "$snapshot")"
  # The entrypoint swaps it in on start, then reconciles it with the archive.
  on_server "docker compose restart tunediver"
  echo "Database replaced; a rescan against the archive follows."
}

status() {
  on_server "docker compose ps"
  echo
  echo "Mounted archive: $(on_server \
    'docker compose exec -T tunediver cat /run/tunediver-archive' || true)"
  echo "Scanned archive: $(on_server 'cat data/scanned-archive' || true)"
  echo "Scan status: $(on_server 'docker compose exec -T tunediver \
    curl -s http://127.0.0.1:7313/api/scan-status' || true)"
}

case "${1:-}" in
  deploy) deploy ;;
  seed-db) seed_db ;;
  status) status ;;
  logs) on_server "docker compose logs -f --tail 100" ;;
  *)
    sed -n '2,/^$/p' "$0" | sed 's/^# \{0,1\}//'
    exit 1
    ;;
esac
