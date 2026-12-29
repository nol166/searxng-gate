FROM rust:1-slim-bookworm AS builder

WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 searxng-gate \
    && useradd --uid 1000 --gid 1000 --no-create-home --shell /usr/sbin/nologin searxng-gate \
    && mkdir -p /data \
    && chown 1000:1000 /data

COPY --from=builder /app/target/release/searxng-gate /usr/local/bin/searxng-gate

USER 1000:1000
VOLUME /data
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/searxng-gate"]
