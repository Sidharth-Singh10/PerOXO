# syntax=docker/dockerfile:1

# Build context is the repository root, not ./peroxo: the gateway now has a
# path dependency on ../sqlite-journal. peroxo/Dockerfile.dockerignore is the
# allowlist that keeps secrets and evaluation artifacts out of that context.
FROM rust:1.99.1-bookworm@sha256:48b7f435b8fc6378ce43b44f15e3a47fd8919b2825f835c39bd4bd3da50af5b8 AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    protobuf-compiler \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY peroxo/Cargo.toml peroxo/Cargo.lock ./peroxo/

COPY peroxo/build.rs ./peroxo/

COPY peroxo/src ./peroxo/src

COPY peroxo/proto ./peroxo/proto

COPY sqlite-journal/Cargo.toml sqlite-journal/Cargo.lock ./sqlite-journal/

COPY sqlite-journal/src ./sqlite-journal/src

# The Cargo manifest maps this named feature onto persistence and the SQLite
# journal runtime. Keep it explicit so VPS images never inherit a different
# Cargo default.
ARG FEATURES=sqlite-journal

# Keep both package builds in one target directory so shared dependencies are
# compiled once where the profiles allow it.
ENV CARGO_TARGET_DIR=/app/target

RUN cargo build --release --locked --manifest-path peroxo/Cargo.toml \
    --features "${FEATURES}" --bin per_oxo

# Explicit target for the one-shot, administrative journal initializer. The
# gateway runtime only calls open_existing, so it never creates this database.
RUN cargo build --release --locked --manifest-path sqlite-journal/Cargo.toml \
    --bin journal_admin

FROM debian:bookworm-slim@sha256:99c0b25c46d0214d5a2091092e7908907dcaecd6a962cde0ac700acee222b6f3

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 app \
    && useradd --system --uid 10001 --gid app --no-create-home app

WORKDIR /app

COPY --from=builder /app/target/release/per_oxo /app/per_oxo
COPY --from=builder /app/target/release/journal_admin /app/journal_admin

# The journal directory must exist in the image so an empty named volume
# inherits the non-root owner on first mount. Runtime does not create the
# database file itself.
RUN mkdir -p /var/lib/per-oxo \
    && chown 10001:10001 /var/lib/per-oxo

USER 10001:10001

EXPOSE 3000 9100

CMD ["/app/per_oxo"]
