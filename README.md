# poe-trade-tracker

Tracks listing prices of Path of Exile (PoE1 and PoE2) trade searches over time, with a REST API and a server-rendered web UI of charts.

Built as a single Rust binary backed by SQLite. Early scaffold: the server, health check and base page exist; searches, scheduling and charts come next.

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

## Contributing

Commits follow [Conventional Commits](https://www.conventionalcommits.org). See [`CLAUDE.md`](CLAUDE.md) for the architecture and quality gates.
