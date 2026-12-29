# AGENTS.md

`searxng-gate` is a lightweight Rust reverse proxy and persistent SQLite + FTS5 cache for SearXNG, published as a `linux/arm64` container image on `ghcr.io`.

## Layout

- `src/main.rs`: startup, tracing, graceful `SIGINT`/`SIGTERM` shutdown.
- `src/lib.rs`: `AppState`, `reqwest::Client` setup, injectable `Clock`, `build_router`.
- `src/config.rs`: environment-variable configuration and per-`time_range` TTL mapping.
- `src/cache.rs`: bundled `rusqlite` SQLite storage (WAL mode, `busy_timeout`, `synchronous = NORMAL`), FTS5 indexing, pruning, counters.
- `src/ratelimit.rs`: per-IP token-bucket limiter (`search` delay mode, `suggest` nodelay mode) with injectable clock.
- `src/proxy.rs`: `/search` caching/normalization/stale-on-error, `/autocompleter`, `/cache/stats`, `/cache/search`, `/healthz`, transparent fallback proxy.
- `tests/integration.rs`: offline integration tests against a local Axum mock upstream and temp SQLite DBs.
- `Dockerfile`: multi-stage build (`rust:1-slim-bookworm` → `debian:bookworm-slim`), non-root `1000:1000`, `/data` volume.
- `.github/workflows/docker.yml`: CI tests (`ubuntu-latest`) and native `linux/arm64` GHCR publish (`ubuntu-24.04-arm`).

## Rules

1. **Public repo — no personal info or secrets.** Never commit hostnames, LAN IPs, usernames, SSH keys, or API keys.
2. **Offline, deterministic tests.** Keep all tests running against a local mock upstream with an injectable clock and temporary SQLite directory.
3. **Never hold a `MutexGuard` across an `.await`.** All SQLite and rate-limiter lock scopes must be synchronous and short.
4. **Preserve proxy & shutdown invariants:** keep `reqwest::redirect::Policy::none()`, keep request body limits bounded (`MAX_REQUEST_BODY_BYTES = 4 MiB`), keep bundled `rusqlite` (no system `libsqlite3`), and keep `SIGTERM` graceful shutdown for clean WAL flushing.
5. **Checks before committing:**
   ```bash
   cargo test --locked
   cargo clippy --all-targets --locked -- -D warnings
   cargo fmt --all -- --check
   ```
