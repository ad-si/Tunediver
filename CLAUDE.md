# Tunediver Development Guidelines

## Build Commands

- `make build` - Builds all packages (desktop is currently a stub)
- `make start` - Runs the server against `./example_music` on port 7314 (7313 is taken by the installed LaunchAgent instance)
- `cd server && make start-with-path MUSIC_PATH=/path/to/music` - Runs the server with a custom music path


## Test Commands

- `make test` - Builds and tests each component; the server test target runs the unit tests, then starts a temporary server on port 7413 (with its own `server/tunediver-test.db`) for an HTTP smoke test and kills it afterwards


## Code Style Guidelines

### TypeScript

- Types: Use explicit interfaces/types for all objects
- Naming: camelCase for variables/functions, PascalCase for types/interfaces
- Formatting: 2-space indentation, trailing commas in objects/arrays
- Error handling: Proper handling of API responses with error fields


### Rust

- Naming: snake_case for functions/variables, PascalCase for structs/enums
- Errors: Use Result/Option for error handling, avoid panic
- Structs: Add proper serde annotations for serialization
- API endpoints: Document with comments for clarity


## Project Structure

- `frontend/` — TypeScript sources in `public/js/`, plain CSS in `public/css/`, assets in `public/img/`
- Songs in the browser: `offline.ts` stores downloads and the last 15 played songs in IndexedDB (one database per account) and renders the download buttons. `playSong` loads audio through its `loadAudio`. `public/sw.ts` is a network-first service worker that keeps the app and its JSON responses for offline use (secure contexts only). New frontend scripts must be added to its `APP_FILES`
- `server/` — Rust/Rocket backend in `src/main.rs`; config in `Rocket.toml`
- Accounts: `server/src/users.rs` (guards, login, library endpoints, `tunediver-api user …` CLI), only active with `ROCKET_REQUIRE_LOGIN=true` (Docker deployment; local instances have none). `tracks` is the shared catalog, `user_tracks` each user's library, `playlists.user_id` the owner (NULL without accounts). Every API route needs a `Viewer`, `View` or `Maintainer` guard; `account_tests.rs` checks that. Frontend part in `account.ts`; wrap catalog list URLs in `scoped()`
- `desktop/` — Tauri 2 scaffold, not yet integrated
- `design/` — design assets
- `deploy/cloud/` — deployment to a Debian/Ubuntu server that serves the music from a `borg mount` of the newest archive (systemd units, Caddy with basic auth, a refresh timer that remounts on new archives or failed reads). `make deploy-cloud` runs `deploy.sh` locally, which rsyncs the sources and runs `setup.sh` as root on the server (builds there). Settings in the gitignored `deploy/cloud/config.env`. `cd deploy/cloud && make test` runs shellcheck
- `deploy/docker/` — the same as one container behind an existing Traefik (no sudo needed): `entrypoint.sh` mounts the newest archive, runs the server, and exits on a newer archive or failed reads so Docker restarts it on a fresh mount. `cd deploy/docker && make deploy` (settings in the gitignored `config.env`), accounts with `make user ARGS="list"`. The live deployment is at https://music.cloud.feram.io (compose project `~/Docker/tunediver` on cloud.feram.io)
- `scripts/lyrics/` — Node/TypeScript CLI that fills in missing lyrics for a playlist (LRCLIB synced/plain, then Genius plain via a visible Chrome window driven by Playwright), writes them into the file tags with `node-taglib-sharp`, rescans, and verifies via the API. Run `cd scripts/lyrics && make fetch (PLAYLIST=<id> | ARTIST="<name>") [ARGS="--dry-run --sources lrclib --server http://127.0.0.1:7314"]`; `make test` type-checks. Lookups are cached in `scripts/lyrics/lyrics-cache/` (gitignored, so reruns resume). Never print fetched lyrics.
- Music path: default in `server/Rocket.toml`, overridable via `ROCKET_MUSIC_PATH` env var or `MUSIC_PATH` makefile arg; top-level `make start` uses `./example_music/`
- Database: `server/src/db.rs` is a SQLite layer (rusqlite + r2d2). It caches all per-track tag data (artist, title, lyrics, `DATE_ADDED`) and embedded cover art (BLOB) — everything except the raw audio, which is still streamed from disk — and is also the primary store for playlists (which live nowhere else). A background scan reconciles the cached tag data on startup and on `POST /api/reload` (poll `GET /api/scan-status` for completion), re-reading only files whose mtime/size changed. DB path defaults to fast local storage (`~/Library/Application Support/Tunediver/tunediver.db`), never next to the music (which may be on slow/removable media); override with `ROCKET_DB_PATH`. `playlists.json` is imported once into the DB if present.


## Development Workflow

1. Write code following the style guidelines above
2. Build with `make build` to check for errors
3. Run tests with `make test`
