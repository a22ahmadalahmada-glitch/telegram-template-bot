FROM rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends gcc libc6-dev && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates poppler-utils ffmpeg fonts-noto-core \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/template-bot /usr/local/bin/template-bot
WORKDIR /app
ENV DATA_DIR=/data
VOLUME /data
CMD ["template-bot"]
