# searxng-gate

`searxng-gate` is a lightweight Rust reverse proxy and persistent SQLite cache in front of [SearXNG](https://docs.searxng.org/). It replaces an ephemeral nginx cache/rate-limiter sidecar while keeping the SearXNG web UI, redirects, cookies, and non-GET routes working transparently.

## Features

- **Persistent SQLite + FTS5 cache (WAL mode):** stores response bodies, expiry metadata, hit counts, and searchable JSON result titles/snippets/URLs on `/data/cache.db`.
- **Query normalization:** lowercases and collapses whitespace in `q` and sorts query parameters so equivalent requests share cache entries.
- **Per-`time_range` TTLs:** shorter TTL for `time_range=day`, longer for `week`, `month`, `year`, and default queries.
- **Stale-on-error fallback:** serves expired cached entries within `CACHE_STALE_MAX_SECS` when upstream returns `500`/`502`/`503`/`504`, times out, or fails to connect.
- **Per-IP rate limiting:** delay-smoothed token bucket on `GET /search` and nodelay bucket on `GET /autocompleter`. Fresh cache `HIT`s bypass the rate limiter.
- **Reverse-proxy fidelity:** passes upstream redirects (`3xx`), `Set-Cookie`, and `Cache-Control` headers through verbatim, bounds request bodies to 4 MiB, and handles `SIGTERM`/`SIGINT` gracefully so SQLite WAL flushes cleanly.
- **Introspection endpoints:** `/cache/stats`, `/cache/search` (FTS5), and `/healthz`.

## Configuration

All settings are read from environment variables at startup. Missing or invalid numeric values fall back to the defaults below.

| Variable | Default | Purpose |
| --- | --- | --- |
| `LISTEN_ADDR` | `0.0.0.0:8080` | Listen address |
| `UPSTREAM_URL` | `http://searxng:8080` | SearXNG upstream base URL |
| `CACHE_DB_PATH` | `/data/cache.db` | Persistent SQLite database path |
| `CACHE_TTL_DEFAULT_SECS` | `3600` | TTL for absent/unknown `time_range` |
| `CACHE_TTL_DAY_SECS` | `600` | TTL for `time_range=day` |
| `CACHE_TTL_WEEK_SECS` | `1800` | TTL for `time_range=week` |
| `CACHE_TTL_MONTH_SECS` | `3600` | TTL for `time_range=month` |
| `CACHE_TTL_YEAR_SECS` | `7200` | TTL for `time_range=year` |
| `CACHE_MAX_ENTRIES` | `10000` | Maximum cached entries; oldest are pruned |
| `CACHE_STALE_MAX_SECS` | `86400` | Maximum age past expiry for stale serves |
| `UPSTREAM_TIMEOUT_SECS` | `28` | Upstream request timeout |
| `SEARCH_RATE_PER_MIN` | `20` | Search requests per minute per IP |
| `SEARCH_BURST` | `8` | Search burst / delay queue size |
| `SUGGEST_RATE_PER_MIN` | `60` | Autocompleter requests per minute per IP |
| `SUGGEST_BURST` | `20` | Autocompleter burst size |

Client IPs are extracted from a valid `X-Real-IP`, then the first valid entry in `X-Forwarded-For`, then the socket peer address (with a loopback fallback for in-process tests).

## Endpoints

- `GET /search` — normalized persistent cache with rate limiting on misses.
- `GET /autocompleter` — per-IP nodelay rate limiting and transparent proxy.
- `GET /cache/stats` — entry count, hit/miss/stale counters, DB size, and oldest entry age.
- `GET /cache/search?q=<query>&limit=<n>` — FTS5 search over cached JSON results (`limit` defaults to `10`, clamped to `1..=50`). Malformed FTS5 syntax returns `400`.
- `GET /healthz` — returns `{"status":"ok"}`.
- Any other method/path — transparent proxy to `UPSTREAM_URL` (HTML UI, static assets, `POST /search`, etc.).

Responses from `GET /search` include `X-Cache-Status` (`HIT`, `MISS`, `STALE`, or `BYPASS`); `HIT` and `STALE` responses also include `X-Cache-Age`.

## Watching live cache activity

```bash
# Follow local container logs.
bin/searxng-gate-watch

# Follow logs over SSH and print the gate URL's current cache stats first.
bin/searxng-gate-watch "$SSH_HOST" "$GATE_URL"
```

The optional second argument is the gate base URL; omit it to skip the initial `/cache/stats` request. The script also accepts `SEARXNG_GATE_HOST`, `SEARXNG_GATE_URL`, `SEARXNG_GATE_CONTAINER`, and `TAIL` environment variables. Cache activity is emitted as structured `HIT`, `MISS`, `STALE`, `EVICT`, and `BYPASS` log events, with ANSI highlighting on a color-capable terminal.

## Docker Compose

### Prebuilt image (`ghcr.io`, Watchtower-compatible)

GitHub Actions builds and publishes `linux/arm64` images to `ghcr.io/nol166/searxng-gate:latest` on every push to `main` and on a weekly schedule for base-image security updates.

Create the persistent cache directory owned by UID/GID `1000` (the non-root user inside the container):

```bash
sudo mkdir -p /path/to/searxng/cache
sudo chown 1000:1000 /path/to/searxng/cache
```

Then configure `searxng-gate` in your Compose stack (e.g. OpenMediaVault Compose → Services → Compose → Files):

```yaml
searxng-gate:
  image: ghcr.io/nol166/searxng-gate:latest
  restart: unless-stopped
  volumes:
    - /path/to/searxng/cache:/data
  ports:
    - "8082:8080"
  environment:
    UPSTREAM_URL: http://searxng:8080
    CACHE_DB_PATH: /data/cache.db
    CACHE_TTL_DEFAULT_SECS: "3600"
    CACHE_TTL_DAY_SECS: "600"
    CACHE_TTL_WEEK_SECS: "1800"
    CACHE_TTL_MONTH_SECS: "3600"
    CACHE_TTL_YEAR_SECS: "7200"
    CACHE_MAX_ENTRIES: "10000"
    CACHE_STALE_MAX_SECS: "86400"
    UPSTREAM_TIMEOUT_SECS: "28"
    SEARCH_RATE_PER_MIN: "20"
    SEARCH_BURST: "8"
    SUGGEST_RATE_PER_MIN: "60"
    SUGGEST_BURST: "20"
  depends_on:
    - searxng
```

### Local build alternative

If you prefer building the image locally instead of pulling from `ghcr.io`:

```bash
docker build -t searxng-gate:local .
```

In your Compose service, use `image: searxng-gate:local`, add `pull_policy: never`, and add the label `com.centurylinklabs.watchtower.enable=false` so Watchtower skips the local-only image.

## Local development

```bash
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
cargo fmt --all -- --check
```

Integration tests run completely offline against a local Axum mock upstream and temporary SQLite databases.
