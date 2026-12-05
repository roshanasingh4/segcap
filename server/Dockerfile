# syntax=docker/dockerfile:1
# Build from the repository root:
#   docker build -f server/Dockerfile -t segcap-server .

FROM rust:1.97-bookworm AS build
WORKDIR /src
# aws-lc-sys (TLS for S3) builds with cmake and a C compiler.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake clang \
    && rm -rf /var/lib/apt/lists/*
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p segcap-server \
    && cp target/release/segcap-server /segcap-server

# distroless/cc: glibc and libgcc only, no shell, non-root user.
# Migrations are embedded in the binary and run at startup.
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /segcap-server /usr/local/bin/segcap-server
ENV SEGCAP_BIND=0.0.0.0:8080 RUST_LOG=info
EXPOSE 8080
USER nonroot
ENTRYPOINT ["/usr/local/bin/segcap-server"]
