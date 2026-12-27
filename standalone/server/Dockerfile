# Build from the repository root (the server depends on ../../embedded/core
# and ../../proto):
#
#   docker build -f standalone/server/Dockerfile -t vector-xlite-server .
#   docker run -d --name vxlite -p 50051:50051 -v vxlite-data:/data vector-xlite-server
#
# The SQLite database and the HNSW index files live in /data. Mount a volume
# there to keep them when the container is recreated.

# ============================
# Stage 1: Build
# ============================
# Same Debian release as the runtime image, so glibc and libsqlite3 match
FROM rust:1.91-bookworm AS builder

# protoc is needed by build.rs to compile the gRPC definitions
RUN apt-get update && \
    apt-get install -y --no-install-recommends protobuf-compiler && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /app

# Cargo workspace: every member listed in the root Cargo.toml must be present
COPY Cargo.toml Cargo.lock ./
COPY proto ./proto
COPY embedded ./embedded
COPY tests/embedded ./tests/embedded
COPY standalone/server ./standalone/server

RUN cargo build --release -p vector_xlite_grpc

# ============================
# Stage 2: Runtime
# ============================
FROM debian:bookworm-slim

# rusqlite links the system SQLite (no "bundled" feature)
RUN apt-get update && \
    apt-get install -y --no-install-recommends libsqlite3-0 && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder /app/target/release/vector_xlite_grpc /usr/local/bin/vector_xlite_grpc

ENV GRPC_ADDR=0.0.0.0:50051 \
    SQLITE_PATH=/data/vectorxlite.db \
    INDEX_PATH=/data/indexes

# Database, WAL files and index files. Keep the whole directory on one volume.
VOLUME ["/data"]

EXPOSE 50051

# Exec form: the server is PID 1 and receives the SIGTERM sent by
# `docker stop`, which it needs to save the HNSW indexes before exiting.
# Allow it enough time with `docker stop -t <seconds>` for large indexes.
CMD ["vector_xlite_grpc"]
