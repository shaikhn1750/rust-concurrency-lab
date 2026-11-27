# Builds the server for Linux (the Docker VM's CPU architecture) and packs it into a small runtime image.
#   docker build -f loadtest/docker/Dockerfile -t mu-app .      (context: the submission folder)
FROM debian:bookworm-slim AS build
RUN apt-get update && apt-get install -y --no-install-recommends build-essential curl ca-certificates \
 && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal --default-toolchain 1.94.0
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN --mount=type=cache,target=/opt/cargo/registry --mount=type=cache,target=/src/target \
    RUSTFLAGS="-C target-cpu=native" cargo build --release --locked && cp target/release/feed-api /feed-api

FROM debian:bookworm-slim
COPY --from=build /feed-api /usr/local/bin/feed-api
CMD ["/usr/local/bin/feed-api"]
