#!/bin/bash
# Provision (or update) a Debian/Ubuntu server to run Tunediver on the music
# inside a borg backup. Run as root on the server by deploy.sh, from the
# source tree it synced to /opt/tunediver/src. Idempotent.
#
# Reads its settings from stdin as shell assignments (written by deploy.sh):
#   DOMAIN AUTH_USER AUTH_PASSWORD BORG_REPO BORG_MUSIC_PATH
#   BORG_SSH_KEY_B64 BORG_KNOWN_HOSTS_B64 BORG_PASSPHRASE BORG_ARCHIVE_GLOB
#   BORG_REMOTE_PATH
#
# Layout on the server:
#   /usr/local/bin/tunediver-api        the server binary
#   /usr/local/lib/tunediver/           mount and refresh scripts
#   /etc/tunediver/tunediver.env        settings of all tunediver units
#   /var/lib/tunediver/                 home of the tunediver user: database,
#                                       borg's state, SSH key
#   /srv/tunediver/backup               the borg mount
#   /$BORG_MUSIC_PATH                   symlink into the mount, used as music
#                                       path so local DB paths stay valid

set -euo pipefail

if [ "$(id -u)" != 0 ]; then
  echo "setup.sh must run as root" >&2
  exit 1
fi

SRC=$(cd "$(dirname "$0")/../.." && pwd)
HERE="$SRC/deploy/cloud"
HOME_DIR=/var/lib/tunediver
MOUNTPOINT=/srv/tunediver/backup
PORT=7313

settings=$(mktemp)
trap 'rm -f "$settings"' EXIT
cat > "$settings"
# shellcheck source=/dev/null
. "$settings"
rm -f "$settings"

: "${DOMAIN:?}" "${AUTH_USER:?}" "${AUTH_PASSWORD:?}" "${BORG_REPO:?}"
: "${BORG_MUSIC_PATH:?}" "${BORG_SSH_KEY_B64:?}"
BORG_MUSIC_PATH=${BORG_MUSIC_PATH#/}
BORG_MUSIC_PATH=${BORG_MUSIC_PATH%/}
MUSIC_PATH="/$BORG_MUSIC_PATH"

step() {
  printf '\n==> %s\n' "$*"
}


step "Installing packages"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
# borgbackup + pyfuse3 + fuse3: `borg mount`. nodejs/npm: the release build
# compiles the frontend's TypeScript. ffmpeg: waveforms of Opus/WMA files.
apt-get install -qq -y --no-install-recommends \
  borgbackup fuse3 python3-pyfuse3 \
  build-essential pkg-config ca-certificates curl \
  nodejs npm \
  ffmpeg \
  caddy \
  openssh-client sqlite3 \
  > /dev/null


step "Creating the tunediver user"
if ! id tunediver > /dev/null 2>&1; then
  useradd --system --user-group --home-dir "$HOME_DIR" --create-home \
    --shell /usr/sbin/nologin tunediver
fi
install -d -m 0750 -o tunediver -g tunediver "$HOME_DIR"
install -d -m 0700 -o tunediver -g tunediver "$HOME_DIR/.ssh"
printf '%s' "$BORG_SSH_KEY_B64" | base64 -d > "$HOME_DIR/.ssh/borg_key"
chown tunediver:tunediver "$HOME_DIR/.ssh/borg_key"
chmod 0600 "$HOME_DIR/.ssh/borg_key"

# Pin the repository host's key: take the entries deploy.sh copied from your
# known_hosts, else trust what the host presents now.
repo_hostport=$(sed -E 's#^ssh://([^@/]*@)?([^/]+).*#\2#' <<< "$BORG_REPO")
repo_host=${repo_hostport%:*}
repo_port=22
if [ "$repo_host" != "$repo_hostport" ]; then
  repo_port=${repo_hostport##*:}
fi
if [ -n "${BORG_KNOWN_HOSTS_B64:-}" ]; then
  printf '%s' "$BORG_KNOWN_HOSTS_B64" | base64 -d > "$HOME_DIR/.ssh/known_hosts"
elif [[ "$BORG_REPO" == ssh://* ]]; then
  ssh-keyscan -p "$repo_port" "$repo_host" 2> /dev/null > "$HOME_DIR/.ssh/known_hosts"
fi
if [ -f "$HOME_DIR/.ssh/known_hosts" ]; then
  chown tunediver:tunediver "$HOME_DIR/.ssh/known_hosts"
fi


step "Writing /etc/tunediver/tunediver.env"
install -d -m 0750 -o root -g tunediver /etc/tunediver

passcommand=
if [ -n "${BORG_PASSPHRASE:-}" ]; then
  printf '%s' "$BORG_PASSPHRASE" > /etc/tunediver/borg-passphrase
  chown root:tunediver /etc/tunediver/borg-passphrase
  chmod 0640 /etc/tunediver/borg-passphrase
  passcommand="cat /etc/tunediver/borg-passphrase"
else
  rm -f /etc/tunediver/borg-passphrase
fi

# systemd EnvironmentFile syntax: double quotes, with \ and " escaped.
env_line() {
  local value=${2//\\/\\\\}
  value=${value//\"/\\\"}
  printf '%s="%s"\n' "$1" "$value"
}

env_file=/etc/tunediver/tunediver.env
old_env_sum=$(sha256sum "$env_file" 2> /dev/null || true)
{
  echo "# Written by deploy/cloud/setup.sh; changes are overwritten."
  env_line BORG_REPO "$BORG_REPO"
  env_line BORG_MUSIC_PATH "$BORG_MUSIC_PATH"
  env_line BORG_ARCHIVE_GLOB "${BORG_ARCHIVE_GLOB:-}"
  if [ -n "${BORG_REMOTE_PATH:-}" ]; then
    env_line BORG_REMOTE_PATH "$BORG_REMOTE_PATH"
  fi
  if [ -n "$passcommand" ]; then
    env_line BORG_PASSCOMMAND "$passcommand"
  fi
  env_line BORG_RSH "ssh -i $HOME_DIR/.ssh/borg_key -o IdentitiesOnly=yes -o BatchMode=yes -o ServerAliveInterval=30 -o ServerAliveCountMax=4"
  env_line BORG_BASE_DIR "$HOME_DIR"
  env_line BORG_FUSE_IMPL pyfuse3
  env_line BORG_UNKNOWN_UNENCRYPTED_REPO_ACCESS_IS_OK yes
  env_line BORG_RELOCATED_REPO_ACCESS_IS_OK yes
  env_line MOUNTPOINT "$MOUNTPOINT"
  env_line ROCKET_ADDRESS 127.0.0.1
  env_line ROCKET_PORT "$PORT"
  env_line ROCKET_MUSIC_PATH "$MUSIC_PATH"
  env_line ROCKET_DB_PATH "$HOME_DIR/tunediver.db"
  env_line ROCKET_PLAYLISTS_PATH "$HOME_DIR/playlists.json"
} > "$env_file"
chown root:tunediver "$env_file"
chmod 0640 "$env_file"
env_changed=no
if [ "$old_env_sum" != "$(sha256sum "$env_file")" ]; then
  env_changed=yes
fi


step "Preparing the mountpoint and $MUSIC_PATH"
# Not while mounted: the FUSE mount is off-limits even to root.
if ! grep -qs " $MOUNTPOINT fuse" /proc/mounts; then
  install -d -m 0755 -o tunediver -g tunediver "$MOUNTPOINT"
fi
link_target="$MOUNTPOINT/$BORG_MUSIC_PATH"
if [ -L "$MUSIC_PATH" ]; then
  ln -sfn "$link_target" "$MUSIC_PATH"
elif [ -e "$MUSIC_PATH" ]; then
  echo "$MUSIC_PATH already exists and is not a symlink; refusing to" \
    "replace it" >&2
  exit 1
else
  mkdir -p "$(dirname "$MUSIC_PATH")"
  ln -s "$link_target" "$MUSIC_PATH"
fi


step "Building tunediver-api"
if [ ! -x /root/.cargo/bin/cargo ]; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain stable
fi
/root/.cargo/bin/rustup update stable --no-self-update > /dev/null
(cd "$SRC/server" && /root/.cargo/bin/cargo build --release --locked)
install -m 0755 "$SRC/server/target/release/tunediver-api" \
  /usr/local/bin/tunediver-api


step "Installing scripts and systemd units"
install -d -m 0755 /usr/local/lib/tunediver
install -m 0755 "$HERE"/bin/* /usr/local/lib/tunediver/
install -m 0644 "$HERE"/systemd/* /etc/systemd/system/
systemctl daemon-reload
systemctl enable --quiet \
  tunediver-borg.service tunediver.service tunediver-refresh.timer


step "Configuring Caddy for https://$DOMAIN"
caddyfile=/etc/caddy/Caddyfile
marker="# Managed by Tunediver"
if [ -f "$caddyfile" ] && ! grep -q "^$marker" "$caddyfile" \
  && ! grep -q "^# The Caddyfile is an easy way" "$caddyfile"; then
  echo "$caddyfile was customized; not overwriting it. Serve Tunediver by" \
    "proxying $DOMAIN to 127.0.0.1:$PORT behind basic auth." >&2
else
  password_hash=$(printf '%s\n' "$AUTH_PASSWORD" | caddy hash-password)
  cat > "$caddyfile" << EOF
$marker (deploy/cloud/setup.sh); changes are overwritten.
$DOMAIN {
	basicauth {
		$AUTH_USER $password_hash
	}
	encode zstd gzip
	reverse_proxy 127.0.0.1:$PORT
}
EOF
  systemctl reload-or-restart caddy.service
fi


step "Starting Tunediver"
if [ "$env_changed" = yes ]; then
  systemctl stop tunediver.service tunediver-borg.service
fi
echo "Mounting the newest archive (loading its metadata can take minutes)"
systemctl start tunediver-borg.service
systemctl restart tunediver.service
systemctl start tunediver-refresh.timer
# Run the first refresh now instead of in 15 minutes; it records which archive
# the library was scanned from, rescanning when that changed.
systemctl start --no-block tunediver-refresh.service

echo
echo "Tunediver is running at https://$DOMAIN"
