#!/bin/bash
# Container entrypoint: mount the music of the newest borg archive, run
# Tunediver on it, and watch both. Rather than remounting in place, the
# container exits when
#   - the mount stops answering (a dropped SSH connection, or chunks moved by a
#     `borg compact` elsewhere),
#   - a newer archive appears, or
#   - borg or Tunediver dies,
# and Docker's restart policy starts it again on a fresh mount.
#
# Every borg call passes --bypass-lock: `borg mount` otherwise holds a shared
# repository lock for as long as it is mounted, which makes every `borg create`
# from the machine being backed up fail. This container only reads, so it
# can't damage the repository.
#
# `tunediver-entrypoint user …` instead manages the accounts (see
# `tunediver-api user`), also while the container is running.
#
# Environment: BORG_REPO, BORG_MUSIC_PATH (path inside the archives, e.g.
# Volumes/Card/Songs), optional BORG_PASSPHRASE, BORG_ARCHIVE_GLOB,
# BORG_REMOTE_PATH, CHECK_INTERVAL (seconds, default 900).
# Files: /run/secrets/borg_key, /run/secrets/known_hosts; state in /data.

set -euo pipefail

: "${BORG_REPO:?}" "${BORG_MUSIC_PATH:?}"
BORG_MUSIC_PATH=${BORG_MUSIC_PATH#/}
BORG_MUSIC_PATH=${BORG_MUSIC_PATH%/}
CHECK_INTERVAL=${CHECK_INTERVAL:-900}
DATA=/data
MOUNTPOINT=/mnt/backup
PORT=7313
API="http://127.0.0.1:$PORT/api"
API_TOKEN_FILE=/run/tunediver-api-token

log() {
  echo "[tunediver] $*"
}

# Serve the music at its original absolute path (e.g. /Volumes/Card/Songs),
# so the paths in a database seeded from the machine that was backed up stay
# valid.
MUSIC_PATH="/$BORG_MUSIC_PATH"
export ROCKET_MUSIC_PATH=$MUSIC_PATH
export ROCKET_DB_PATH=$DATA/tunediver.db

if [ "${1:-}" = user ]; then
  exec tunediver-api "$@"
fi

# ssh only accepts a key that nobody else can read; the bind-mounted one
# carries the host's ownership, so use a private copy.
install -d -m 0700 /root/.ssh
install -m 0600 /run/secrets/borg_key /root/.ssh/borg_key
install -m 0644 /run/secrets/known_hosts /root/.ssh/known_hosts

export BORG_RSH="ssh -i /root/.ssh/borg_key -o IdentitiesOnly=yes \
-o BatchMode=yes -o ServerAliveInterval=30 -o ServerAliveCountMax=4"
export BORG_BASE_DIR=$DATA/borg
export BORG_FUSE_IMPL=pyfuse3
export BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK=yes
export BORG_RELOCATED_REPO_ACCESS_IS_OK=yes
if [ -z "${BORG_REMOTE_PATH:-}" ]; then
  unset BORG_REMOTE_PATH
fi
if [ -z "${BORG_PASSPHRASE:-}" ]; then
  unset BORG_PASSPHRASE
fi

mkdir -p "$MOUNTPOINT" "$(dirname "$MUSIC_PATH")"
ln -sfn "$MOUNTPOINT/$BORG_MUSIC_PATH" "$MUSIC_PATH"

# A database uploaded by `deploy.sh seed-db` replaces the current one.
if [ -f "$DATA/seed.db" ]; then
  log "Installing the uploaded seed database"
  mv "$DATA/seed.db" "$DATA/tunediver.db"
  rm -f "$DATA/tunediver.db-wal" "$DATA/tunediver.db-shm" \
    "$DATA/scanned-archive"
fi

latest_archive() {
  local args=(--bypass-lock --last 1 --format '{archive}{NL}')
  if [ -n "${BORG_ARCHIVE_GLOB:-}" ]; then
    args+=(--glob-archives "$BORG_ARCHIVE_GLOB")
  fi
  borg list "${args[@]}" "$BORG_REPO"
}

borg_pid=
server_pid=
shutdown() {
  if [ -n "$server_pid" ]; then
    kill "$server_pid" 2> /dev/null || true
    wait "$server_pid" 2> /dev/null || true
  fi
  fusermount3 -u "$MOUNTPOINT" 2> /dev/null \
    || fusermount3 -uz "$MOUNTPOINT" 2> /dev/null || true
  if [ -n "$borg_pid" ]; then
    kill "$borg_pid" 2> /dev/null || true
    wait "$borg_pid" 2> /dev/null || true
  fi
}
trap shutdown EXIT
trap 'exit 0' TERM INT

archive=$(latest_archive)
if [ -z "$archive" ]; then
  log "No archive found in $BORG_REPO"
  exit 1
fi
printf '%s\n' "$archive" > /run/tunediver-archive

log "Mounting $BORG_MUSIC_PATH of archive $archive"
fusermount3 -uz "$MOUNTPOINT" 2> /dev/null || true
# ignore_permissions: the archived owners and modes come from another machine.
borg mount --bypass-lock --foreground -o ignore_permissions \
  "$BORG_REPO::$archive" "$MOUNTPOINT" "$BORG_MUSIC_PATH" &
borg_pid=$!
# Loading the archive's metadata over the network can take minutes.
until [ -d "$MOUNTPOINT/$BORG_MUSIC_PATH" ]; do
  if ! kill -0 "$borg_pid" 2> /dev/null; then
    log "borg mount failed"
    exit 1
  fi
  sleep 2
done
log "Music directory is mounted"

# Lets this script and `deploy.sh status` use the scan endpoints without an
# account. The prefix keeps Rocket from parsing an all-digit token as a number.
api_token="token-$(od -An -N32 -tx1 /dev/urandom | tr -d ' \n')"
(umask 077 && printf 'Authorization: Bearer %s\n' "$api_token" \
  > "$API_TOKEN_FILE")

api() {
  curl -sf -H "@$API_TOKEN_FILE" "$@"
}

ROCKET_ADDRESS=0.0.0.0 \
  ROCKET_PORT=$PORT \
  ROCKET_REQUIRE_LOGIN=true \
  ROCKET_API_TOKEN=$api_token \
  ROCKET_PLAYLISTS_PATH=$DATA/playlists.json \
  tunediver-api &
server_pid=$!

# Rescan once per archive, so new, changed and deleted songs show up. The scan
# only re-reads files whose mtime or size changed.
rescan_if_needed() {
  local scanned status
  scanned=$(cat "$DATA/scanned-archive" 2> /dev/null || true)
  if [ "$archive" = "$scanned" ]; then
    return
  fi
  until api "$API/scan-status" > /dev/null; do
    sleep 2
  done
  log "Rescanning the library from archive $archive"
  api -X POST "$API/reload" > /dev/null
  while :; do
    # Unreachable means Tunediver died; the main loop notices.
    status=$(api "$API/scan-status") || return
    grep -q '"scanning":false' <<< "$status" && break
    sleep 10
  done
  printf '%s\n' "$archive" > "$DATA/scanned-archive"
  log "Library is up to date with archive $archive"
}

# Read the start of a random song. A different file each time keeps borg's
# chunk cache from answering instead of the repository.
mount_is_healthy() {
  local file
  file=$(timeout 300 find "$MOUNTPOINT/$BORG_MUSIC_PATH" -type f \
    \( -iname '*.mp3' -o -iname '*.m4a' -o -iname '*.flac' \
    -o -iname '*.ogg' -o -iname '*.opus' \) | shuf -n 1) || return 1
  [ -n "$file" ] && timeout 300 head -c 262144 "$file" > /dev/null
}

rescan_if_needed

while :; do
  # Sleep in the background so a TERM from `docker stop` is handled at once.
  sleep "$CHECK_INTERVAL" &
  wait $! || true

  if ! kill -0 "$server_pid" 2> /dev/null; then
    log "Tunediver exited; restarting the container"
    exit 1
  fi
  if ! kill -0 "$borg_pid" 2> /dev/null || ! mount_is_healthy; then
    log "Reading from the mount failed; restarting the container"
    exit 1
  fi
  if latest=$(latest_archive) && [ -n "$latest" ] \
    && [ "$latest" != "$archive" ]; then
    log "Newer archive $latest; restarting the container to mount it"
    exit 0
  fi
  rescan_if_needed
done
