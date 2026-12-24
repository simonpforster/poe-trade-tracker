# poe-trade-tracker

A public site that tracks how the listing prices of Path of Exile (PoE1 and PoE2) trade searches change over time. Paste a trade link and the service re-runs that search on a schedule, stores the price history, and shows it as charts, with a REST API for the same data. It is for players who want to watch a price, and has no accounts.

poe-queue is one client of the API (through a service token); the site is not shaped around it.

Built as a single Rust binary backed by SQLite.

## What to expect

- **Freshness is not promised.** The trade site allows roughly 90 searches an hour from one IP, shared by every search anyone registers. Searches people look at refresh every 3 hours; the longer since anyone looked, the slower (6, 12, then 24 hours), and a search nobody views for 14 days goes dormant. The trade queue's rate limiter sets the pace, and when more searches are due than the budget allows, every search's data gets staler evenly. See [ADR 0003](docs/adr/0003-budget-policy-and-rest-api.md).
- **Seller names are never exposed.** The site and the API show prices and items, not who listed them. Sellers are stored, indefinitely and privately, and never leave the service ([ADR 0001](docs/adr/0001-foundations.md), [ADR 0002](docs/adr/0002-storage-and-data-model.md)).
- **Only instant-buyout listings** are tracked; the headline price is the median of the 5 cheapest.

## API

The REST API lives under `/api/v1`. The spec is [`openapi.json`](openapi.json) (also served at `/api/v1/openapi.json` and attached to each release); a human-readable version is at `/api/v1/docs` on a running server.

## Quick start

You need [`rustup`](https://rustup.rs). [`rust-toolchain.toml`](rust-toolchain.toml) pins an exact stable Rust version, which `rustup` installs on first build.

```bash
git config core.hooksPath .githooks   # enable the quality-gate hooks
cargo run
```

Open http://127.0.0.1:8080. The SQLite database is created at `data/poe-trade-tracker.db` and migrations run on startup. `GET /healthz` answers 200 while the database is reachable.

### Configuration

Environment variables or a `.env` file; see [`.env.example`](.env.example).

| Variable | Default | Purpose |
|----------|---------|---------|
| `HOST` | `127.0.0.1` | Address to bind |
| `PORT` | `8080` | Port to bind |
| `DATABASE_PATH` | `data/poe-trade-tracker.db` | SQLite file, created when missing |
| `RUST_LOG` | `info` | Log filter |

A blank value counts as unset; an invalid one stops startup.

### Docker

```bash
docker compose up --build
```

## Deploying

See [`docs/deploy.md`](docs/deploy.md): the production compose file, Litestream backups to R2, CDN caching and upgrades.

## Contributing

Commits follow [Conventional Commits](https://www.conventionalcommits.org). See [`CLAUDE.md`](CLAUDE.md) for the architecture and quality gates.
