# Tunediver

Tunediver is a local music server and music-player webapp to listen
to your local music collection.

![Screenshot of the Tunediver webapp](screenshots/2026-04-19t1140_webapp.png)


## API

The API is implemented with Rust's Rocket framework
and serves as a backend for the Tunediver webapp.
It provides endpoints to access and manage your local music collection.


### Endpoints

All under `/api`:

- Artists: `GET /artists`, `GET /artists/<artist>`
- Songs: `GET /songs`, `GET /artists/<artist>/songs`,
  `GET /artists/<artist>/songs/<song>`
- A song's cover, waveform peaks and every tag in its file:
  `GET /artists/<artist>/songs/<song>/{cover,waveform,metadata}`
- Genres: `GET /genres`, `GET /genres/<genre>/songs`
- Stream a song: `GET /<artist>/<song>`
  (single-range `Range` requests get 206 Partial Content)
- Rescan the music directory: `POST /reload`,
  then poll `GET /scan-status` until `scanning` is false
- Accounts (see below): `GET /session`, `POST /login`, `POST /logout`,
  `POST /password`
- One's library: `PUT|DELETE /library/artists/<artist>`,
  `/library/artists/<artist>/songs/<song>`, `/library/genres/<genre>`.
  Lists of artists, songs and genres cover the library,
  or with `?scope=all` the whole catalog.
- Playlists: `GET /playlists` (`?artist=&title=` marks the ones containing
  that song), `POST /playlists`, `GET|PATCH|DELETE /playlists/<id>`,
  `PATCH /playlists/<id>/sort`, `POST|PUT /playlists/<id>/tracks`,
  `DELETE /playlists/<id>/tracks/<index>`,
  `GET /playlists/export` (all playlists as one JSON document)


### Building and Running

1. Make sure you have Rust and Cargo installed (https://rustup.rs/)
2. Build the API:
   ```sh
   make build
   ```
3. Run the API:
   ```sh
   make start
   ```


### Configuring Music Path

The top-level `make start` runs the server against `./example_music`.
To use your own path:

```sh
cd server && make start-with-path MUSIC_PATH=/path/to/your/music
```

You can also set `ROCKET_MUSIC_PATH` directly,
or edit `music_path` in `server/Rocket.toml`.

The top-level `make start` serves on http://localhost:7314,
the others on http://localhost:7313 (`ROCKET_PORT` overrides both).
Dev runs keep their database in `server/tunediver.db`,
separate from an installed instance's.


### Accounts

By default there are no accounts,
and whoever can reach the server can use everything.
With `ROCKET_REQUIRE_LOGIN=true`, users have to log in.
They share one catalog, and each has their own playlists and library.
Lists show only the library ("Mine").
Under "All", users can search and play everything
and add songs, artists or genres to their library.

Accounts are managed on the server, also while it is running,
with the same `ROCKET_DB_PATH` it uses.
`add` and `passwd` read the password from standard input:

```sh
tunediver-api user add adrian
tunediver-api user add dad
tunediver-api user list
```

The first account takes over the existing playlists and gets all songs,
including those added to the music directory later.
Everybody else starts with an empty library.
Files that are moved or retagged stay in the libraries they are in.


### Songs Stored in the Browser

Songs can be downloaded to the browser, one at a time
or all songs of an artist, genre or playlist at once.
The last 15 songs played (for at least 10 seconds) are stored automatically.
Stored songs play without loading them from the server again.
The settings show how much space they take and can remove them all.

Over HTTPS or on `localhost`, the app also starts without a connection
and shows the lists and songs it has shown before.
Browsers don't allow this on other plain HTTP addresses.
There, stored songs still play, but the server must be reachable.


### Auto-start at Login on macOS

A `launchd` LaunchAgent can start the server automatically whenever you
log in. The repo ships a portable wrapper script and a plist template.

**1. Install the release binary**

```sh
make install
```

This runs `cargo install`, which puts `tunediver-api` into
`~/.cargo/bin`. The wrapper execs it from there,
so cleaning `server/target` doesn't break the service.
Set `TUNEDIVER_BIN` in the plist to use a binary elsewhere.

**2. Prepare the LaunchAgent plist**

Copy the template, replace the three placeholders, and move it into
place:

```sh
REPO=/absolute/path/to/Tunediver
MUSIC=/absolute/path/to/your/music

sed \
  -e "s#REPLACE_REPO_PATH#$REPO#g" \
  -e "s#REPLACE_MUSIC_DIR#$MUSIC#g" \
  -e "s#REPLACE_HOME#$HOME#g" \
  "$REPO/server/scripts/com.tunediver.server.plist.example" \
  > ~/Library/LaunchAgents/com.tunediver.server.plist
```

**3. Load it**

```sh
launchctl bootstrap gui/$(id -u) \
  ~/Library/LaunchAgents/com.tunediver.server.plist
```

On next login (and immediately, thanks to `RunAtLoad`) the server will
start. The wrapper waits up to 5 minutes for `MUSIC_DIR` to be populated
before launching, so a slow Dropbox/iCloud sync at login doesn't result
in an empty catalog.

**Operations**

| Action    | Command |
|-----------|---------|
| Status    | `launchctl print gui/$(id -u)/com.tunediver.server` |
| Restart   | `launchctl kickstart -k gui/$(id -u)/com.tunediver.server` |
| Stop      | `launchctl bootout gui/$(id -u) ~/Library/LaunchAgents/com.tunediver.server.plist` |
| Logs      | `tail -f ~/Library/Logs/tunediver.{out,err}.log` |

After updating the server code, `make restart` reinstalls the binary
and restarts the service.

The plist uses `RunAtLoad` only — no `KeepAlive`. If the server
crashes it stays down until the next login or manual kickstart.


### Cloud Deployment from a Borg Backup

`deploy/cloud/` sets up a Debian 12 server (Ubuntu 24.04 should work,
but is untested) that streams
your music straight out of a [borg] backup (e.g. on a Hetzner Storage Box),
so no copy of the library has to live on the server:

- `borg mount` mounts the music directory of the newest archive, read-only.
- Tunediver runs on it, behind [Caddy] with HTTPS and HTTP basic auth.
- Every 15 minutes a timer remounts when a newer archive exists
  or when reads from the mount fail, and rescans once per archive.
  The rescan only re-reads files whose mtime or size changed.

[borg]: https://www.borgbackup.org/
[Caddy]: https://caddyserver.com/

**1. Prepare**

- Point a DNS record at the server and open ports 80 and 443.
- Create a dedicated SSH key for the server and authorize it on the
  repository host:
  ```sh
  ssh-keygen -t ed25519 -f ~/.ssh/tunediver-borg -N ''
  ssh-copy-id -p 23 -s -i ~/.ssh/tunediver-borg.pub uXXXXXX@uXXXXXX.your-storagebox.de
  ```
- `cp deploy/cloud/config.env.example deploy/cloud/config.env`
  and fill it in (the file is gitignored).

**2. Deploy** (also for every later update):

```sh
make deploy-cloud
```

This syncs `server/`, `frontend/` and `deploy/` to the server, installs
the packages, builds the release binary there, and (re)starts everything.

**3. Optional: seed the database**

Without a cache, the first scan reads every file's tags over the network.
To skip that, upload your local database (playlists, cached tags, covers,
waveforms) right after the first deploy:

```sh
cd deploy/cloud && make seed-db
```

The server serves the music at the same absolute path as in the archive
(`/Volumes/Card/Songs` for an archived `Volumes/Card/Songs`),
so the local DB's paths stay valid,
and borg keeps mtimes and sizes, so unchanged files aren't read again.
`seed-db` refuses to replace a server DB that has playlists unless `FORCE=1`.
From then on, the playlists on the server and on your machine are separate.

**Operations**: `cd deploy/cloud && make status` / `make logs`.

**Notes**

- `borg mount` normally holds a repository lock for as long as it is mounted,
  which makes every `borg create` from your machine fail.
  The server therefore reads with `--bypass-lock`.
  Reading can't damage the repository,
  but a `borg compact` may move chunks the mount still points at.
  The timer then sees the failing reads and remounts.
- The server's key gets the full access of the account it is authorized on,
  so a compromised server could delete your backups.
  Use a key only for this purpose so you can revoke it.
  A read-only Storage Box sub-account might work, as every borg call uses
  `--bypass-lock`, but that is untested.


### Docker Deployment behind Traefik

For a server that already runs [Traefik] in Docker (so ports 80 and 443
are taken) or where you have no sudo, `deploy/docker/` does the same as
above as a single container:
it mounts the newest archive, runs Tunediver on it,
and Traefik routes a hostname to it with HTTPS.
Users log in with [accounts](#accounts).
Every 15 minutes the container checks the mount and the repository.
It exits when the mount stops answering or a newer archive exists,
and Docker's restart policy brings it back on a fresh mount.

[Traefik]: https://traefik.io/

1. Prepare the SSH key as above, and DNS for the hostname.
2. `cp deploy/docker/config.env.example deploy/docker/config.env`
   and fill it in, including Traefik's network, entrypoint and
   certificate resolver.
3. `cd deploy/docker && make deploy`.
   The first deploy creates the account `AUTH_USER`.
   The compose project lives in `~/Docker/tunediver` on the server.
   The image is built there, so the server needs a few GB of free disk
   and about 2 GB of free memory during the build.
4. Optional: `make seed-db`, as above.

`make user ARGS="add dad"` creates further accounts,
`make user` lists all account commands.
`make status` and `make logs` show what it does.
The container needs `/dev/fuse`, `SYS_ADMIN` and no AppArmor profile
for `borg mount`.


## Project Structure

- `frontend/` — TypeScript webapp (`public/js/`), plain CSS (`public/css/`), assets (`public/img/`)
- `server/` — Rust/Rocket backend (`src/main.rs`, config in `Rocket.toml`)
- `desktop/` — Tauri 2 scaffold (not yet integrated)
- `design/` — design assets
- `deploy/` — cloud deployments that stream from a borg backup
  (`cloud/`: systemd + Caddy, `docker/`: a container behind Traefik)
- `scripts/lyrics/` — CLI that fills in missing lyrics of a playlist
  or an artist
- `website/` — the project website


## Front-end Development

The front-end uses vanilla JavaScript
with the [shaven](https://shaven.ad-si.com/) utility for DOM manipulation.
Sources in `frontend/public/js/` are written in TypeScript
and compiled to JavaScript with `make build`.


## Related

### Players

- [Feishin] - Modern self-hosted music player.
- [Harmonoid] - Plays & manages your music library.
- [Musicat] - Desktop music player and tagger for offline music.
- [Musicpod] - Music, radio, TV, and podcast desktop player.
- [Quod Libet] - Music player and music library manager.
- [Tauon] - Music player for the desktop.

[Feishin]: https://github.com/jeffvli/feishin
[Harmonoid]: https://github.com/harmonoid/harmonoid
[Musicat]: https://github.com/basharovV/musicat
[Musicpod]: https://github.com/ubuntu-flutter-community/musicpod
[Quod Libet]: https://github.com/quodlibet/quodlibet
[Tauon]: https://github.com/Taiko2k/Tauon


### Streaming Servers

- [Navidrome] - Music server

[Navidrome]: https://github.com/navidrome/navidrome/


### Library Tools

- [Antra] - Turns streaming service links into a tagged local library.

[Antra]: https://github.com/anandprtp/Antra
