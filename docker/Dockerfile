# syntax=docker/dockerfile:1.7
FROM rust:1-bookworm AS build
WORKDIR /src
# protobuf-compiler/cmake cover optional gRPC A2A and local-inference features.
RUN apt-get update && apt-get install -y --no-install-recommends \
        protobuf-compiler cmake pkg-config \
    && rm -rf /var/lib/apt/lists/*
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p agentrealm \
    && cp target/release/agentrealm /usr/local/bin/agentrealm

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 agentrealm \
    && mkdir -p /var/lib/agentrealm && chown agentrealm /var/lib/agentrealm
COPY --from=build /usr/local/bin/agentrealm /usr/local/bin/agentrealm
# Lets `verify` check mounted container paths instead of host sources.
ENV AGENTREALM_IN_CONTAINER=1
USER agentrealm
EXPOSE 7700
HEALTHCHECK --interval=15s --timeout=3s --start-period=10s --retries=3 \
    CMD curl -fsS http://localhost:7700/healthz || exit 1
ENTRYPOINT ["agentrealm"]
CMD ["serve"]
