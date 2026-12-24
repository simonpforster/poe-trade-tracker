# poe-trade-tracker

Public service that tracks listing prices of Path of Exile (PoE1 and PoE2) trade searches over time: a scheduler runs searches against the trade site, results go to SQLite, and a REST API and a chart-heavy server-rendered web UI show the history. Sibling of `poe-queue` (same structure and gates); this project has no accounts.

## Architecture

DDD + Hexagonal Architecture (Ports & Adapters). Three crates in a Cargo workspace:

- `crates/domain/` — Pure business logic, zero infra deps.
- `crates/application/` — Use case traits (inbound ports) and repository/service traits (outbound ports). Depends only on domain.
- `crates/adapter/` — All infrastructure: Axum HTTP handlers, SQLite repos, trade site client. Config in `config.rs`, composition root in `lib.rs` (`build_app`), runner in `main.rs`.

Dependencies always point inward: adapter → application → domain. Add the path dependency between crates when the first code needs it.

## Tech Stack

- Rust (stable toolchain), Axum 0.8, SQLite via sqlx 0.9, Askama 0.16 templates
- Frontend: server-rendered HTML, inline critical CSS (dark gold palette, light/dark via CSS variables), small pages; the only inline script is the theme toggle (poe-queue's ADR 0004)

## Key Files

- `crates/domain/src/` — `Realm` (base currency per realm, names), `CurrencyId`, `RateTable` (rates in the base currency plus `base_per_divine`); `search.rs` is a search's identity: canonical query (securable, no sort, JCS + NFC), versioned SHA-256 hash, 16-byte public id; `trade.rs` parses trade links (both realms, `?q=` form); `league.rs`; `item.rs` (`Item`: the allowlisted item of a listing, built only by `Item::new`, which applies the caps and the `web.poecdn.com` icon rule; stored as JSON on `listings.item`, parsed leniently in `outbound/trade/listings.rs`, never a mod or a seller); `refresh.rs` (the 3 h refresh floor); `snapshot.rs` (`Outcome`, `Resolution`, `median`, `thin`: buckets a series for a chart) and `state.rs` (`SearchState`)
- `crates/application/src/port/rate_source.rs` — `RateSource` outbound port: `current` and `at` (history, for filling `no_rates`)
- `crates/application/src/port/{search_repo,snapshot_repo,league_repo}.rs` — repository ports (ADR 0002): register, next due, browse with keyset `Cursor`, demand; `find_many`/`register_many` (batch registration), append snapshot with listings, history, `history_many` (several searches' buckets in one query, for sparklines), `latest_many`; leagues. `SearchId`/`SnapshotId` are database keys, never public. A seller exists only on the write type `ListingToStore` (`SellerAccount`, redacted `Debug`); no read type has one
- `crates/application/src/usecase/pricing.rs` — `PriceSearch` / `PricingService`: trade search, convert with the current rates (frozen per row), re-sort by converted price, median of the 5 cheapest, outcome, store. The scheduler's entry point
- `crates/application/src/usecase/scheduler.rs` — `Scheduler::step` is one slot: the longest overdue search, priced in the Background lane; tier from demand score (`Tier`: 3 h, 6 h or 24 h; **no search is refreshed within 3 h of its last snapshot**, `domain/src/refresh.rs`, enforced in `PricingService::price` (`PricingError::TooSoon`, the scheduler's `Step::Held`) and clamped wherever a `next_due` is set: wake, `defer`, the interval after a snapshot), the uniform `stretch_factor` when demand exceeds the share, dormancy after 14 days unviewed, `defer` with backoff on `PricingError::Trade`, `Duplicate` ignored. Pace is `3600 / (0.75 × sustained)` (`TradeBudget` port), one search per slot, never catching up. `usecase/demand.rs`: `DemandCounter` (the `DemandRecorder`: hashed distinct clients per day and search, capped; also the searches a service token touched by a delegated view or keepalive) and `DemandFlush` (`record_touches` first, then `record_demand`, which also ages scores, then `pull_forward` for the searches that grew, retried next flush if it fails: a search whose score earns a faster tier gets `next_due = min(next_due, last snapshot + the tier's stretched interval)`, unless a retry backoff (`retry_due`) set it; `record_touches`, `pull_forward` and `ids_of` are set-based and chunked by 200 so no batch holds the write lock long). `usecase/fill.rs`: `NoRatesFill` prices `no_rates` snapshots from `RateSource::at`, all or nothing. `usecase/items.rs`: `ItemCatalog` (the latest item names per realm, in memory) and `ItemSync` (one fetch through `TradeItems`, a failure keeps the old copy). `usecase/league_sync.rs`: `LeagueSync` (trade list through the queue, Scout `IsCurrent` cross-check, a league missing for N days ends; permanent leagues, empty lists and failed fetches never end anything)
- `crates/application/src/testing.rs` — stub `TradeSearch`, `RateSource`, `Clock` and an in-memory snapshot repo (public, so adapter tests use them)
- `crates/application/src/port/trade_search.rs` — the `TradeSearch` port (listings, total, `TradeError`; `TradePriority` picks the queue lane); `port/items.rs` — `TradeItems` (the site's item names, background lane); `port/league_source.rs` — `TradeLeagues` (queue, Background lane) and `CurrentLeagues` (Scout); `port/demand.rs` — `DemandRecorder` (`record_view`, `record_keepalive`), `ClientKey` (an IP or `Delegated(token name, 16-byte key)`, redacted `Debug`, never equal across kinds)
- `crates/adapter/src/outbound/rates/` — `Poe2ScoutClient` (PoE2 Scout for both realms: API realm `poe2` and `pc`; refuses stale leagues) and `CachedRateSource` (in-memory current rates, refreshed by a task `build_app` starts; `App::shutdown` stops it)
- `crates/adapter/src/outbound/trade.rs` and `trade/` — trade site client (`/api/trade/*` and `/api/trade2/*`), `limits.rs` (rate limiter by `X-Rate-Limit-Policy`), `listings.rs`, `codec.rs`, `queue.rs` (one worker, interactive and background lanes, dedup, bounds, shutdown)
- `crates/adapter/tests/trade_site.rs` and `tests/support/` — queue against a stub site that enforces its rate limits and counts its 429s
- `scripts/live-probe.sh` — the one live check of ADR 0001 (needs the owner's approval; not run by tests)
- `crates/adapter/src/background.rs` — the loops around the use cases (`run_scheduler`, `every`, flush, fill, league sync, `run_item_types_sync` per realm with backoff), started by `build_app` from `config.jobs` and stopped by `App::shutdown`. `AppConfig::default()` switches every job off (tests, e2e); the `SETTINGS` defaults have them on
- `crates/adapter/src/config.rs` — settings from the environment (`HOST`, `PORT`, `DATABASE_PATH`, `POE2SCOUT_URL`, `RATES_REFRESH_SECS`, `TRADE_URL`, `TRADE_CONTACT`, `TRADE_MIN_INTERVAL`, `TRADE_RATE_MARGIN`, `TRADE_QUEUE_SIZE`, `SCHEDULER_ENABLED`, `DEMAND_FLUSH_*`, `NO_RATES_FILL_*`, `LEAGUE_SYNC_*`, `LEAGUE_END_AFTER_DAYS`, `ITEM_TYPES_SYNC_*`, `CLIENT_IP_HEADER`, `TRUSTED_PROXIES`, `REGISTER_PER_IP_HOUR`, `REGISTER_PER_IP_DAY`, `REGISTER_GLOBAL_HOUR`, `INTERACTIVE_PER_HOUR`, `SERVICE_TOKENS` (`name:sha256hex`, only the hash is stored); `RUST_LOG` is read by the log filter). Keep `.env.example` in step with `SETTINGS`
- `crates/adapter/src/lib.rs` — `build_app` returns `App { router, rates, trade, searches, snapshots, leagues, pricing, demand, items }` and mounts the API with `demand` as its `DemandRecorder`; `App::shutdown()` stops the rate refresh and the trade queue task
- `crates/adapter/src/outbound/persistence/` — `SQLite` repositories; `plan_tests.rs` asserts with `EXPLAIN QUERY PLAN` that the due, history, latest and browse queries use their indexes. `tests/storage.rs`: the repositories and pricing over a real file; `tests/scheduler.rs`: the scheduler loop under paused time (pacing never above the budget) and the job queries over a real file
- `crates/adapter/src/inbound/http/` — router (`mod.rs`: `GET /healthz`, merges the pages, adds `Vary: Accept-Encoding` to every response so 304s and small bodies carry it too)
- `crates/adapter/src/inbound/http/api/` — REST API v1 (ADR 0003 part 2) under `/api/v1`: `mod.rs` (`ApiState`/`ApiPorts`, routes; `json_only` answers 415 `unsupported-media-type` unless a POST body is `application/json`), `searches.rs` (register, detail, listings; registering a tracked dormant search wakes it), `batch.rs` (`POST /searches/batch`, token only: up to 200 items, one result each, 2 MiB body; never wakes, never an interactive snapshot; `find_many` then `register_many` in chunks of 20), `service.rs` (service tokens: `Authorization: Bearer`, SHA-256 compared in constant time over all configured hashes; no header is anonymous, anything else unknown is a 401; `MaybeService`/`Service` extractors), `views.rs` (`POST /views`, token required: up to 500 views and keepalives, 202 with counts and the untracked ids as `not_found`; a token is exempt from the registration and wake limits, never from the interactive cap), `history.rs` (history, batch `latest`), `leagues.rs` (leagues, browse), `item_types.rs` (`GET /item-types?realm=&category=`: the in-memory item types, `Last-Modified`, 503 `item-types-not-ready` before the first fetch, `Cache::Hourly`), `dto.rs` (JSON shapes, never a seller), `error.rs` (problem+json; `type` is `/api/v1/docs#problem-<name>`), `cache.rs` (weak ETag, cache policies, 304; `document` for the spec and docs page), `client.rs` (client key: CDN header from `TRUSTED_PROXIES` else peer; needs connect info), `limits.rs` (per-IP registration limits; the interactive lane, which is adaptive: `take_interactive(now, room)` allows `max(INTERACTIVE_PER_HOUR, room)` an hour, where `Status::interactive_room` is 85% of the sustained rate less the scheduler's sends in the last hour while the schedule has slack (fresh observation, stretch 1, nothing overdue by over 2 slots), else none; shown on `/status` as `allowance_per_hour`), `status.rs` (`GET /api/v1/status`, `Cache::Brief`, not a view: figures from `ReadStatus` in `usecase/status.rs`, where the scheduler's `SchedulerReport` and the `TradeStatus` port (`port/status.rs`, implemented by the trade queue) meet), `openapi.rs` (utoipa spec, `API_VERSION` bumped by hand), `docs.rs` + `templates/pages/api_docs.html` (no-JS docs rendered from the spec). Views feed `DemandRecorder` (`port/demand.rs`) from the detail and listings reads only
- `openapi.json` — the committed spec; `tests/api.rs` fails when it drifts. Regenerate with `scripts/gen-openapi.sh` (`poe-trade-tracker openapi`); release.yml attaches it to each release. `crates/adapter/tests/api.rs`: the API over HTTP with a real SQLite file and stub trade site and rates
- `crates/adapter/src/inbound/http/pages/` — the server-rendered pages, calling the application ports directly (not the REST API); `PagesState` wraps the API's `ApiState` (derefs to it), so pages and API share one registration limit, one interactive budget and one `ClientResolver`. The pages reuse the API's `Unit`, `hex`, `parse_id`, `Client` and `ApiState::count_view` (the `pub(crate)` re-exports in `api/mod.rs`); `links.rs` also holds `league_href`. Range and unit switchers share the `choices` macro in `templates/macros.html`. `home` (shell: no data but the league links, `Cache::Shell`), `tiles` (`GET /fragments/tiles?ids=`: tiles in the order asked, a sparkline from one `history_many`, never a view), `search` (`/s/{id}`: wide and `Spec::compact` charts, both in the page and swapped by CSS, ranges `24h|7d|30d|league` and units as links (no `unit=` is auto: divine from 1 divine up, else the base currency, per amount; per series for a chart; `base`/`divine` override), listings without sellers, counts a view), `compare` (`/compare?ids=`, 2–5 searches, divine when the realms differ), `browse` (`/leagues/{realm}/{league}`, keyset paging), `track` (`GET/POST /track`: `api::register_search`, the same function as `POST /api/v1/searches`; redirects to `/s/{id}`; the script stores a timestamp in sessionStorage (`ptt.new`) on submit, and a search page watches itself only if it is under 30 s old (every other page clears it); a cross-site POST (`Sec-Fetch-Site`, `Origin` vs `Host`) is a 403; errors re-render the form with the reason, 429 with `Retry-After`), `assets` (`/static/app.js`), a CSP on every page (`mod.rs`: the theme script allowed by the hash of `templates/theme.js`, which must stay free of a trailing newline; a test checks the hash against the page), `links` (trade-site link), `currency` (`Money`: an amount with its icon from `web.poecdn.com`, which the CSP allows; `UnitChoice`: the auto choice), `common` (errors, `Cache`, ETag/304, ids, `Window`: ranges rounded to whole buckets so URLs repeat). Pages are `Short` (60 s + stale-while-revalidate) except the shell (5 min)
- `crates/adapter/static/app.js` — the only script besides the theme one: the watch list (`ptt.watch` in localStorage: ids and local labels, at most 24), the watch/unwatch button, rename, reorder, remove, compare selection; it probes storage with a write-read round trip and shows `#no-storage` when blocked. Served with `no-cache` and an ETag; no inline handlers, so a CSP can forbid inline script apart from the constant theme one
- `crates/adapter/examples/seed.rs` — fills a database with a week of prices for five searches; the browser tests and screenshots use it
- `fuzz/` — cargo-fuzz (libFuzzer) targets, a crate outside the workspace on its own pinned nightly (`fuzz/rust-toolchain.toml`); `fuzz/corpus/<target>/` is the small committed seed corpus. See Fuzzing
- `e2e/` — Playwright (Chromium) tests of the watch-list flow against a real server on a seeded database, jobs off. The pre-push hook runs them only when `e2e/node_modules` exists (`npm ci` and `npx playwright install chromium` in `e2e/`)
- `crates/adapter/src/inbound/http/chart/` — pure SVG chart rendering from plain `Point`/`Series` input: `line` (median, band, gaps, none-listed shading, expiry marker, axes, supply strip), `sparkline`, `compare` (2–5 series + legend), `describe` (text alternative), `thin` (bucket medians), `time_ticks`/`nice_ticks`. Colours are CSS classes `c-*` styled in `templates/base.html` (tokens `--c1`..`--c5` for series). `fixtures.rs` (tests only) feeds the golden tests. Golden SVGs live in `chart/golden/`; regenerate with `UPDATE_GOLDEN=1 cargo test -p poe-trade-tracker-adapter --lib` and review the diff
- `crates/adapter/tests/` — Integration tests: real server + SQLite per test, over HTTP. `tests/support/stack.rs` is the wiring `api.rs` and `pages.rs` share (repositories over a fresh file, stub trade site, `serve`); `support/mod.rs` is the stub trade site for `trade_site.rs`
- `templates/base.html` — Base template with inline CSS and theme script; pages in `templates/pages/`
- `deploy/` — production: `docker-compose.prod.yml` (app from ghcr, a Litestream sidecar with a one-shot `restore`, pinned by digest), `litestream.yml` (all from env), `.env.prod.example` and `.env.r2.example`. `poe-trade-tracker healthcheck` is the container healthcheck (the image has no curl). `scripts/check-deploy.sh` validates all of it with dummy values
- `migrations/` — SQLite migrations (run automatically on startup); `002_storage.sql` is ADR 0002's schema. The database is created with `auto_vacuum = INCREMENTAL` (`connect_database`)

## Building & Running

```bash
cargo build
cargo run
# Server starts on http://127.0.0.1:8080
docker compose up --build   # same, in a container
```

The toolchain (an exact stable version, with rustfmt and clippy) is pinned in `rust-toolchain.toml`, so plain `cargo` picks it up. CI and the Dockerfile read the same file; Dependabot bumps it.

## Commits & Quality Gates

Commit messages and PR titles follow Conventional Commits:
`<type>(<optional scope>): <description>`, where type is one of
`feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `build`, `ci`, `chore`, `revert`.
Checked by `scripts/check-commit-msg.sh`.

Gates run cheapest first. Enable the git hooks once per clone with
`git config core.hooksPath .githooks`.

| Tier | Where | Check |
|------|-------|-------|
| 0 | `commit-msg` hook, CI | Conventional Commit message (CI also checks the PR title) |
| 1 | `pre-commit` hook, CI | `cargo fmt --check`, then `cargo clippy -D warnings` with `clippy::pedantic` workspace-wide and no `allow` exceptions (hook skips when no Rust files are staged) |
| 1 | CI | `cargo deny check` against `deny.toml` (advisories, licences, bans, sources) |
| 1 | CI (PRs) | `api-compat`: `oasdiff breaking` of `openapi.json` against the base branch, pinned version and checksum |
| 2 | `pre-push` hook, CI | `cargo test --workspace` (includes the `openapi.json` drift check; the regen is not in pre-commit because it needs a full binary build) |
| 1 | CI | `scripts/check-deploy.sh` (needs docker): prod compose renders, Litestream parses its config, `.env.prod.example` covers `.env.example` |
| 3 | CI | Docker image builds (not pushed) |
| – | CI (`fuzz.yml`, not gating) | cargo-fuzz smoke per target on PRs, a longer run weekly |

CI (`.github/workflows/ci.yml`) chains the jobs so that a failure stops the more expensive jobs behind it. Browser tests (`e2e/`) run in the pre-push hook only when `e2e/node_modules` exists, not in CI yet.

## Fuzzing

Every parser of untrusted input has a libFuzzer target in `fuzz/fuzz_targets/`, and a harness function in a `fuzzing` module of the crate that owns the parser (behind `--features fuzzing`, and always built for unit tests): `domain/src/fuzzing.rs` (`trade_link`: link and id decode incl. decompression bombs; `canonical`: idempotence, order, spelling and NFC independence, account and 2^53 rules), `adapter/src/outbound/trade/fuzzing.rs` (`trade_response`, `items_response`, `rate_limit_headers`), `outbound/rates/poe2scout.rs` (`scout`), `inbound/http/api/fuzzing.rs` (`client_ip`, `cursor`, `service_input`: the bearer header and the views body), `adapter/src/fuzzing.rs` (`http_request`: whole requests against the real router over a seeded database with the service token `fuzz-secret`, covering every query parameter, the pages and the token endpoints; `track_form`). A harness asserts its invariants, so a target fails on a panic, a timeout (unbounded work) or a broken invariant.

The harness functions also run on stable: each module's tests replay `fuzz/corpus/<target>/` (`the_corpus_passes`) and run proptest properties over the same functions, so `cargo test --workspace` keeps checking them. `scripts/fuzz.sh run [target|all] [seconds]` fuzzes on a scratch copy of the corpus (needs `cargo install cargo-fuzz --locked`; the nightly comes from `fuzz/rust-toolchain.toml`); `promote` merges new coverage back into the committed corpus, which should stay small. Crashes land in `fuzz/artifacts/` (ignored): add a regression unit test in the owning crate, fix it, then commit the input to the corpus. `.github/workflows/fuzz.yml` is off the Rust jobs: a 30 s per target smoke on PRs that touch `crates/` or `fuzz/`, and a weekly longer run. Dependabot watches `fuzz/`'s crates; the nightly date in `fuzz/rust-toolchain.toml` is bumped by hand if Dependabot can't read a dated channel (and `cargo-fuzz@` in `fuzz.yml` likewise).

## Releases

[release-please](https://github.com/googleapis/release-please) (`.github/workflows/release.yml`, run after CI succeeds on `main`) keeps a release PR open, with the next version and `CHANGELOG.md` worked out from the Conventional Commits. Merging it tags `vX.Y.Z`, creates the GitHub release and pushes `ghcr.io/simonpforster/poe-trade-tracker:X.Y.Z` and `:latest`. One version covers the workspace: `[workspace.package] version` in `Cargo.toml`, which release-please bumps along with `Cargo.lock` (`release-please-config.json`). Never edit the version by hand. The release PR gets no CI run, because `GITHUB_TOKEN` PRs don't trigger workflows.

## Deploying

See `docs/deploy.md`: R2 and Litestream, the prod compose, Cloudflare cache rules, backup and restore, upgrades. Nothing there has run against a real R2 bucket yet.

## Docs

- `docs/deploy.md` — deployment and operations guide
- `docs/adr/` — Architecture Decision Records (0001 foundations, 0002 storage, 0003 budget policy and REST API)
