# syntax=docker/dockerfile:1.7

FROM node:24.18.0-alpine3.23@sha256:595398b0081eacda8e1c4c5b97b76cd1020e4d58a8ebcb4843b9bca1e79e7436 AS web-builder

WORKDIR /workspace
COPY apps/forge/package.json apps/forge/package-lock.json ./apps/forge/
RUN cd apps/forge && npm ci
COPY apps/forge ./apps/forge
RUN cd apps/forge && npm run build

# Keep the compiler version aligned with rust-toolchain.toml.
FROM rust:1.97.1-alpine3.24@sha256:3c38f3f82c2f3d73da3b38e18d279393a04cb43ddded0e35088a8c3324d40900 AS builder

RUN apk add --no-cache git mold musl-dev sccache cmake perl

WORKDIR /app
ENV RUSTC_WRAPPER=sccache \
    SCCACHE_DIR=/sccache \
    SCCACHE_CACHE_SIZE=20G \
    RUSTFLAGS="-C link-arg=-fuse-ld=mold"

COPY Cargo.toml Cargo.lock clippy.toml ./
COPY crates ./crates
RUN find crates -type f -exec touch {} +

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/app/target \
    --mount=type=cache,id=forge-rust-sccache-v1,target=/sccache \
    cargo build --locked --release --bin forge-server \
    && cp target/release/forge-server /usr/local/bin/forge-server

# gcr.io/distroless/static-debian12:nonroot
FROM gcr.io/distroless/static-debian12:nonroot@sha256:f5b485ea962d9bd1186b2f6b3a061191539b905b82ec395de78cbfae51f20e35

COPY --from=builder /usr/local/bin/forge-server /usr/local/bin/forge-server
COPY --from=web-builder /workspace/apps/forge/dist /opt/forge/web
COPY LICENSE /usr/share/licenses/forge/LICENSE
USER 65532:65532
EXPOSE 3000
ENTRYPOINT ["/usr/local/bin/forge-server"]
