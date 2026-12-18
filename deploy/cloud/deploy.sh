#!/bin/bash
# Deploy Tunediver to a cloud server that serves the music straight out of a
# borg backup. Runs on your machine; see README.md ("Cloud Deployment from a
# Borg Backup").
#
# Usage: deploy.sh deploy | seed-db | status | logs
#   deploy    Sync the sources to the server, (re)build and (re)start it.
#   seed-db   Upload a snapshot of your local database (playlists, cached tags,
#             covers, waveforms) so the server needn't read every file over
#             the network. Refuses to replace a server DB that has playlists
#             unless FORCE=1.
#   status    Show the state of the services and the library scan.
#   logs      Follow the services' logs.

set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
CONFIG=${CONFIG:-$HERE/config.env}
SRC_ON_SERVER=/opt/tunediver/src

if [ ! -f "$CONFIG" ]; then
  echo "Missing $CONFIG; copy config.env.example and fill it in." >&2
  exit 1
fi
set -a
# shellcheck source=/dev/null
. "$CONFIG"
set +a
: "${HOST:?HOST is not set in $CONFIG}"

# Run a command on the server as root.
SUDO=
on_server() {
  # shellcheck disable=SC2029 # the command is meant for the server
  ssh "$HOST" "$SUDO$1"
}
if [ "$(ssh "$HOST" id -u)" != 0 ]; then
  SUDO="sudo -n "
fi

deploy() {
  : "${DOMAIN:?}" "${AUTH_USER:?}" "${AUTH_PASSWORD:?AUTH_PASSWORD is empty}"
  : "${BORG_REPO:?}" "${BORG_MUSIC_PATH:?}" "${BORG_SSH_KEY:?}"
  if [[ "$BORG_REPO" != ssh://* ]]; then
    echo "BORG_REPO must be an ssh:// URL the server can reach" >&2
    exit 1
  fi
  if [ ! -f "$BORG_SSH_KEY" ]; then
    echo "BORG_SSH_KEY $BORG_SSH_KEY does not exist" >&2
    exit 1
  fi

  # Reuse the repository host's key from your known_hosts, so the server
  # trusts the same key you do.
  local hostport host port=22 known_hosts=
  hostport=$(sed -E 's#^ssh://([^@/]*@)?([^/]+).*#\2#' <<< "$BORG_REPO")
  host=${hostport%:*}
  if [ "$host" != "$hostport" ]; then
    port=${hostport##*:}
  fi
  if [ "$port" = 22 ]; then
    known_hosts=$(ssh-keygen -F "$host" 2> /dev/null | grep -v '^#' || true)
  else
    known_hosts=$(ssh-keygen -F "[$host]:$port" 2> /dev/null \
      | grep -v '^#' || true)
  fi

  echo "==> Syncing sources to $HOST:$SRC_ON_SERVER"
  on_server "sh -c 'command -v rsync > /dev/null \
    || (apt-get update -qq && apt-get install -qq -y rsync)'"
  on_server "mkdir -p $SRC_ON_SERVER"
  local rsync_path=rsync
  if [ -n "$SUDO" ]; then
    rsync_path="sudo -n rsync"
  fi
  (cd "$REPO" && rsync -a --delete --rsync-path="$rsync_path" \
    --exclude target --exclude node_modules --exclude '*.db' \
    --exclude '*.db-*' --exclude .DS_Store --exclude config.env \
    tsconfig.json server frontend deploy "$HOST:$SRC_ON_SERVER/")

  # Settings go over stdin, so neither the password nor the key lands in a
  # file on the server other than where setup.sh puts them.
  {
    printf 'DOMAIN=%q\n' "$DOMAIN"
    printf 'AUTH_USER=%q\n' "$AUTH_USER"
    printf 'AUTH_PASSWORD=%q\n' "$AUTH_PASSWORD"
    printf 'BORG_REPO=%q\n' "$BORG_REPO"
    printf 'BORG_MUSIC_PATH=%q\n' "$BORG_MUSIC_PATH"
    printf 'BORG_SSH_KEY_B64=%q\n' "$(base64 < "$BORG_SSH_KEY" | tr -d '\n')"
    printf 'BORG_KNOWN_HOSTS_B64=%q\n' \
      "$(printf '%s' "$known_hosts" | base64 | tr -d '\n')"
    printf 'BORG_PASSPHRASE=%q\n' "${BORG_PASSPHRASE:-}"
    printf 'BORG_ARCHIVE_GLOB=%q\n' "${BORG_ARCHIVE_GLOB:-}"
    printf 'BORG_REMOTE_PATH=%q\n' "${BORG_REMOTE_PATH:-}"
  } | on_server "bash $SRC_ON_SERVER/deploy/cloud/setup.sh"
}

seed_db() {
  local local_db=${LOCAL_DB:-$HOME/Library/Application Support/Tunediver/tunediver.db}
  if [ ! -f "$local_db" ]; then
    echo "Local database $local_db does not exist (set LOCAL_DB)" >&2
    exit 1
  fi
  local snapshot
  snapshot=$(mktemp -d)/tunediver.db
  # VACUUM INTO gives a consistent copy even while the local server writes.
  sqlite3 "$local_db" "VACUUM INTO '$snapshot'"
  echo "==> Uploading $(du -h "$snapshot" | cut -f1) snapshot of $local_db"
  on_server "tee /var/lib/tunediver/seed.db > /dev/null" < "$snapshot"
  rm -rf "$(dirname "$snapshot")"

  on_server "env FORCE=${FORCE:-0} bash -s" << 'EOF'
set -euo pipefail
dir=/var/lib/tunediver
db=$dir/tunediver.db
if [ -f "$db" ] && [ "$FORCE" != 1 ]; then
  count=$(sqlite3 "$db" 'SELECT count(*) FROM playlists' 2> /dev/null || echo 0)
  if [ "$count" != 0 ]; then
    rm -f "$dir/seed.db"
    echo "The server's database has $count playlist(s); run with FORCE=1" \
      "to replace it anyway." >&2
    exit 1
  fi
fi
systemctl stop tunediver.service
mv "$dir/seed.db" "$db"
rm -f "$db-wal" "$db-shm" "$dir/scanned-archive"
chown tunediver:tunediver "$db"
chmod 0640 "$db"
systemctl start tunediver.service
# Reconciles the seeded cache with the mounted archive. Files whose mtime and
# size match aren't read again.
systemctl start --no-block tunediver-refresh.service
echo "Database replaced; a rescan against the archive is running."
EOF
}

status() {
  on_server "systemctl --no-pager status tunediver-borg.service \
    tunediver.service tunediver-refresh.timer tunediver-refresh.service" \
    || true
  echo
  echo "Mounted archive: $(on_server 'cat /run/tunediver/archive' || true)"
  echo "Scanned archive: \
$(on_server 'cat /var/lib/tunediver/scanned-archive' || true)"
  echo "Scan status: $(on_server 'curl -s http://127.0.0.1:7313/api/scan-status')"
}

case "${1:-}" in
  deploy) deploy ;;
  seed-db) seed_db ;;
  status) status ;;
  logs) on_server "journalctl -f -u 'tunediver*'" ;;
  *)
    sed -n '2,/^$/p' "$0" | sed 's/^# \{0,1\}//'
    exit 1
    ;;
esac
