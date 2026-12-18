# syntax=docker/dockerfile:1
# Tunediver serving the music of the newest archive in a borg repository.
# Build context: the repository root (deploy.sh syncs the needed parts of it).

FROM rust:1-trixie AS build
RUN apt-get update \
  && apt-get install -y --no-install-recommends nodejs npm \
  && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY tsconfig.json ./
COPY frontend frontend
COPY server server
# The release build also compiles the frontend (server/build.rs), which it
# embeds into the binary. Two jobs keep the build within a small VPS's memory.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
  --mount=type=cache,target=/src/server/target \
  cd server \
  && CARGO_BUILD_JOBS=2 cargo build --release --locked \
  && cp target/release/tunediver-api /usr/local/bin/


FROM debian:trixie-slim
# borgbackup + pyfuse3 + fuse3: `borg mount`. ffmpeg: waveforms of Opus/WMA.
# sqlite3: lets deploy.sh inspect the database.
RUN apt-get update \
  && apt-get install -y --no-install-recommends \
    borgbackup fuse3 python3-pyfuse3 openssh-client ca-certificates \
    curl ffmpeg sqlite3 tini \
  && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/tunediver-api /usr/local/bin/
COPY deploy/docker/entrypoint.sh /usr/local/bin/tunediver-entrypoint
EXPOSE 7313
ENTRYPOINT ["tini", "--", "tunediver-entrypoint"]
