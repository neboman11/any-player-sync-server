FROM rust:1.92-bookworm AS builder
WORKDIR /app

# llama.cpp (llama-cpp-sys-2) builds with CMake; bindgen needs libclang.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake clang libclang-dev \
    && rm -rf /var/lib/apt/lists/*

# llama.cpp only enables SIMD (AVX/F16C here) when Rust targets it; without this, in-process
# DJ script generation runs scalar. The apartment cluster's Xeon E5-2650 v2 nodes are Ivy
# Bridge (no AVX2/FMA), so x86-64-v3 would SIGILL there. Raise this if the nodes are upgraded.
# ggml defaults AVX2/FMA/BMI2 to ON and llama-cpp-sys only switches flags on, so turn them off.
ENV RUSTFLAGS="-C target-cpu=ivybridge" \
    GGML_AVX2=OFF \
    GGML_FMA=OFF \
    GGML_BMI2=OFF

# espeak-ng phoneme data for in-process DJ speech (DJ_ESPEAK_DATA_DIR=/usr/share/espeak-ng-data).
RUN curl -sSLf -o /tmp/espeak-ng-data.tar.bz2 \
        https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/espeak-ng-data.tar.bz2 \
    && echo "4135ccf82e1f40613491c0874d4945ae9e9c7840933d8e25a6f9e003d9ebf533  /tmp/espeak-ng-data.tar.bz2" | sha256sum -c - \
    && tar xjf /tmp/espeak-ng-data.tar.bz2 -C /opt

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY static ./static

RUN cargo build --release --locked

FROM gcr.io/distroless/cc-debian12:latest AS runtime

WORKDIR /app
COPY --from=builder /app/target/release/any-player-sync-server /usr/local/bin/any-player-sync-server
# sherpa-onnx (server-side DJ speech) is linked as shared libraries. Its build script's
# $ORIGIN rpath doesn't reach the binary (cargo drops dependency link args), hence the path.
COPY --from=builder /app/target/release/libonnxruntime.so /app/target/release/libsherpa-onnx-c-api.so /app/target/release/libsherpa-onnx-cxx-api.so /usr/local/lib/
ENV LD_LIBRARY_PATH=/usr/local/lib
COPY --from=builder /opt/espeak-ng-data /usr/share/espeak-ng-data

ENV DB_HOST=127.0.0.1 \
    DB_PORT=5432 \
    DB_USER=postgres \
    DB_PASSWORD=postgres \
    DB_NAME=any_player_sync \
    DB_SSLMODE=prefer

# BIND_ADDRESS defaults to 127.0.0.1:8080. For Docker deployments where the
# container port must be reachable via published ports, set:
#   -e BIND_ADDRESS=0.0.0.0:8080
# Only do this when the service is behind an authenticated, access-controlled
# reverse proxy — the API has no built-in authentication.

EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/any-player-sync-server"]
