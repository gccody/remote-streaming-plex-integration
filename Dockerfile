# syntax=docker/dockerfile:1

FROM rust:1-slim-trixie AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY web ./web
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked \
 && cp target/release/plexstream /usr/local/bin/plexstream

FROM debian:trixie-slim
# fuse3: fusermount3, used to clear a mount left behind by a crash.
# ca-certificates: root certificates for HTTPS sources.
# ffmpeg: converts what the media manager saves; the drivers are for Intel and
# AMD graphics (NVIDIA's come from the NVIDIA container toolkit).
RUN apt-get update \
 && apt-get install -y --no-install-recommends fuse3 ca-certificates ffmpeg \
      mesa-va-drivers intel-media-va-driver \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /usr/local/bin/plexstream /usr/local/bin/plexstream
COPY docker/plexstream.toml /config/plexstream.toml

ENV PLEXSTREAM_CONFIG=/config/plexstream.toml \
    RUST_LOG=plexstream=info
VOLUME ["/data"]
# Web UI, when [server] is configured (docker/plexstream.toml has it).
EXPOSE 8688
# Sonarr/Radarr API, when [arr] is configured.
EXPOSE 8687
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s \
  CMD grep -q ' fuse.plexstream ' /proc/mounts
ENTRYPOINT ["plexstream"]
CMD ["run"]
