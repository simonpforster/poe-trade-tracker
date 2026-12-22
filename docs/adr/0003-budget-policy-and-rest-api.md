# ADR 0003: Budget Policy and REST API v1

## Status

**Part 1 (budget policy): Decided by the owner on 2026-12-22**: option C (rank by demand), with tiers from 15 minutes to 24 hours, the poe-queue service token with pinned registrations and a 25 percent share. The numbers (thresholds, per-IP limits, shares) are **Proposed**, to be tuned against real traffic.

**Part 2 (REST API v1):** the endpoints are **Proposed**, a sketch to build from. That the API publishes an OpenAPI 3.1 spec generated from the code is **Decided** (owner requirement, 2026-12-22); the tools and rules used to do it are **Proposed**. The endpoints poe-queue needs are marked.

## Context

Everything the service learns costs trade site requests, and the limit was about 30 searches per 300s per IP when poe-queue ADR 0011 was tested: **360 searches an hour** (derived from the headers seen then; the limiter follows the live headers, ADR 0001). Whether PoE1 and PoE2 share that budget or have separate policies is **unverified** (ADR 0001); the numbers below assume one shared budget, the worse case. Anyone may register searches, with no accounts, so demand can exceed capacity.

The raw budget, split into shares (percent of 360 an hour):

| Share | Percent | Refreshes an hour | Used for |
|---|---|---|---|
| Pinned | 25 | 90 | poe-queue's pinned searches |
| Interactive | at most 10 | 36 | the first snapshot of a new public search |
| Headroom | 15 | 54 | retries, the safety margin, the league list, the fetch if it counts against the same limit |
| Public scheduled | 50 | 180 | refreshes of public searches by tier |

These add up to 100. The fetch of listings may count against the same limit as the search; if it does, every row above halves (unconfirmed, ADR 0002).

How many searches the public share holds at one interval (180 an hour divided by refreshes an hour per search):

| Interval | 15 min | 1 h | 3 h | 6 h | 24 h |
|---|---|---|---|---|---|
| Searches the public share can hold, all at that interval | 45 | 180 | 540 | 1,080 | 4,320 |

A realistic mix, for scale: 10 searches at 15 min use 40 an hour, 40 at 1 h use 40, 150 at 3 h use 50, 200 at 6 h use 33 and 400 at 24 h use 17: 163 an hour, **about 800 searches** kept at least daily. A few dozen searches get a fresh chart; most get one point a day. That is a hard ceiling, not something to tune.

## Part 1: Budget policy

### Options when capacity is full

| | (A) Refuse new searches | (B) Slow everyone | (C) Rank by demand |
|---|---|---|---|
| What happens | At N active searches, registration fails ("at capacity"). | Intervals stretch as the count grows, so all searches share the budget equally. | Anonymous demand (views and API reads) sets each search's interval; unwatched searches slow down and eventually go dormant. |
| Good | Simple, predictable, easy to explain. Nothing already tracked ever degrades. | Fair, nobody is turned away. | Spends the budget where people look. Charts of popular searches stay fresh. Self-cleaning: abandoned searches stop costing anything. |
| Bad | First come, first served for the whole league. Squatters hold slots for ever. Late arrivals get nothing. | At 1,000 searches the interval is 3 hours: a chart of nothing. Useful data for everyone dilutes to uselessness. | More moving parts. Demand can be gamed (a script that hammers a search to keep it hot). New searches have no demand yet, so they start slow. |

### Decision: (C), with tiers, a floor and caps

1. **Demand sets the tier.** The tiers are **15 min, 1 h, 3 h, 6 h and 24 h**, then **dormant** after 14 days without a view. The scheduler picks the tier each time it writes a snapshot.
2. **What demand is.** A *view* is a request for the search's page, `GET /searches/{id}`, its listings or `latest`, from one client. Clients are keyed by IP (IPv6 by its /64). Long-cached immutable history URLs are not views: behind a CDN they don't reach the origin (ADR 0002), while pages and `latest` responses have a TTL of a minute or two so every active hour reaches it. The **demand score** of a search is the sum, over the last **7 calendar days (UTC)**, of the number of *distinct clients* that viewed it that day. One client counts once a day, however often it asks, so a cron job from one IP adds at most 7 to a score.
   - Stored in `search_demand (search_id, day, clients)`, at most 7 live rows per search plus today's (older rows deleted). Today's distinct set lives in memory as truncated hashes (capped, say 1,000 per search) and its count is flushed every minute; a restart loses the day's set and undercounts, which is acceptable.
   - Suggested thresholds on the score (**tune**): 50 or more for 15 min, 20 for 1 h, 10 for 3 h, 8 for 6 h, 1 for 24 h. A single script therefore can't buy a tier above 24 h (its best score is 7); it takes eight or more distinct clients a week to reach 6 h.
   - The poe-queue proxy's reads don't count as views (its pin already keeps its searches alive).
3. **The budget guard.** The tiers are tuned so that the sum of `1 / interval` of public searches stays under the public share (180 an hour). When it doesn't, the scheduler stretches all tiers by the same factor, slowest tier first reaching dormancy earlier, and `/status` says so. That is (B) as a fallback inside (C).
4. **Dormancy.** A search without a view for **14 days** goes dormant: history kept and readable, no refresh. A view of a dormant search in a running league **wakes** it: the wake is recorded in the same batched demand flush (the read path doesn't write), and the next scheduler pass takes it as a background request, starting at the 24 h tier until demand builds. Wakes are limited per IP (suggest 10 an hour) and globally (suggest 30 an hour, inside the headroom and public shares). A search in an ended league is `ended`, not dormant, and never wakes.
5. **First snapshot.** A *new public* search gets one snapshot at once through the **interactive lane** (poe-queue ADR 0015), which has its own cap of 10 percent (36 an hour). When the cap is reached the registration still succeeds, and the first snapshot joins the schedule (state `pending`). **Pinned and batch registrations never take an immediate snapshot**; they join the schedule (due now, ordered after anything already due), so a 50-link batch from poe-queue can't starve the pinned searches already tracked.
6. **Per-IP limits against abuse**, since there are no accounts (suggest, **tune**): 20 registrations per IP per hour; 25 distinct new searches per IP per day; a global circuit breaker of 200 registrations an hour. They apply to registering, not reading: reads of existing data are limited only by a plain request rate limit at the edge. Registering a search that is *already tracked* is a plain read: it returns 200, is not counted against the limits and is allowed even at capacity.
7. **A hard ceiling.** If the public share can't hold the active searches even at the 24 h tier and with dormancy (more than about **4,320** active, see the table), registering a *new* search returns "at capacity" (A, as the last resort).

Why (C) over the others: (A) wastes the budget on squatters and punishes late arrivals; (B) makes every chart worthless at scale. (C) matches the point of the product, which is that the searches people look at have recent data.

### poe-queue's registrations

poe-queue's entries are real demand from real users, a small and predictable set (poe-queue ADR 0015 puts it at about 300 open links at most). Decided by the owner:

- poe-queue registers through the same endpoints with a **service token** (a static secret configured on both sides; no accounts, ADR 0001). The token marks a registration as **pinned**: not subject to the per-IP limits, never dormant while poe-queue keeps renewing it.
- Pinned searches share a **reserved 25 percent of the raw budget**: 90 refreshes an hour. They can't starve the public and the public can't starve them.
- **The pinned interval is the share divided by the number of pins**: `interval = pins / 90 hours`, with 15 minutes as the minimum. 22 pins are refreshed every 15 minutes; 90 pins every hour; **300 pins every 3.3 hours** (300 / 90). Past 22 pins the pinned searches are slower than the public floor. That is the cost of a fixed share, and it is why `degraded` exists: a pinned search whose interval is above 15 minutes, or that is overdue, carries `degraded: true`, so poe-queue can show "price may be stale". At poe-queue's expected scale `degraded` is the normal state, not an alarm. If it matters, the share is the knob: the owner can raise it, at the cost of the public share.
- poe-queue **renews** its pins with `PUT /api/v1/pins` (its full current set), so entries that leave its queues stop costing budget. A pin not renewed for 48 hours expires.
- Without the token poe-queue would be an anonymous client behind the per-IP limits, which it would exceed on day one.

### Still open

- The exact thresholds, shares and per-IP numbers above; they are starting points.
- Whether to raise the pinned share if poe-queue's real pin count stays high (the owner is considering it separately).

## Part 2: REST API v1 (sketch)

JSON over HTTPS, `/api/v1`. A search's id is the hex of the first 16 bytes of its hash (32 characters); that is the only form. Realm and league are in the data, not the path, except where noted. Prices are returned in the requested `unit` (`divine`, `chaos` or `exalted`) and also as listed where it makes sense. **Seller names never appear.** Everything is public and read-only except registration and the pin renewal, which needs the service token. The OpenAPI document is generated from the code (next section).

```yaml
openapi: 3.1.0
info: { title: poe-trade-tracker, version: 1.0.0 }
paths:
  /api/v1/searches:
    post:                       # register, idempotent. poe-queue
      summary: Register a search from a link or a query object
      requestBody:
        content:
          application/json:
            schema:
              oneOf:                          # exactly one; each branch has additionalProperties: false,
                - required: [link]            # so a body with both link and query is rejected (400)
                  additionalProperties: false
                  properties: { link: { type: string } }
                - required: [realm, league, query]
                  additionalProperties: false
                  properties:
                    realm:  { enum: [poe1, poe2] }
                    league: { type: string }
                    query:  { type: object }
      security: [ {}, { serviceToken: [] } ]  # anonymous, or the token for pinned registrations
      responses:
        '201': { description: new search; body is Search }
        '200': { description: already tracked (also at capacity, and not counted against limits); body is Search }
        '400': { description: not a trade search, id not decodable, account filter in the query, or unknown league }
        '429': { description: per-IP registration limit }
        '503': { description: at capacity, new searches only }
  /api/v1/searches/batch:
    post:                       # register many (up to 50), poe-queue
      summary: Register many links or queries; one result per input, in order; never an immediate snapshot
  /api/v1/pins:
    put:                        # poe-queue renews its pinned set
      security: [ { serviceToken: [] } ]
      summary: Replace the caller's pinned set with these search ids; others stop being pinned
  /api/v1/searches/{id}:
    get: { summary: A search, its state and its latest price }
  /api/v1/searches/{id}/history:
    get:                        # chart data
      parameters:
        - { name: from,       in: query, schema: { type: integer }, description: unix seconds, bucket aligned }
        - { name: to,         in: query, schema: { type: integer } }
        - { name: resolution, in: query, schema: { enum: [15m, 1h, 6h, 1d] } }
        - { name: unit,       in: query, schema: { enum: [divine, chaos, exalted] } }
      responses:
        '200':
          description: points with median, low, high, listing total; gaps marked by outcome
  /api/v1/searches/{id}/listings:
    get: { summary: The listings of the latest snapshot, or ?at=, without sellers }
  /api/v1/latest:
    get:                        # batch latest + sparkline, poe-queue
      parameters:
        - { name: ids,   in: query, schema: { type: string }, description: up to 100, comma separated }
        - { name: spark, in: query, schema: { type: integer, maximum: 48 }, description: last N hourly buckets }
        - { name: unit,  in: query, schema: { enum: [divine, chaos, exalted] } }
  /api/v1/leagues:
    get: { summary: Leagues of both realms with state (running, ended, archived) }
  /api/v1/leagues/{realm}/{league}/searches:
    get: { summary: Browse, sort=popular|recent, keyset paged on (sort key, id), public fields only }
  /api/v1/leagues/{realm}/{league}/rates:
    get: { summary: Currency rates over time, with from, to, resolution }
  /api/v1/exports:
    get: { summary: Finished leagues and their Parquet download URLs on R2 }
  /api/v1/status:
    get: { summary: Budget use per share, queue depth, tier stretch factor, paused state (a ban or restriction) }
components:
  securitySchemes:
    serviceToken: { type: http, scheme: bearer }   # the poe-queue token
```

### The published spec

The REST API ships with a spec, and the spec is the contract between this service and poe-queue, its first consumer.

**Decided (owner requirement, 2026-12-22):**

- The spec is **OpenAPI 3.1, generated from the Rust handler and type definitions**, so it can't drift from the code.
- It is **served at `/api/v1/openapi.json`**, with a **human-readable docs page** that is self-hosted and keeps poe-queue's small-page rules.
- It is **versioned with the API**, and a breaking change needs a new major API version.
- **CI checks that the generated spec matches a committed `openapi.json`**, so every change shows in the PR diff.
- **Each GitHub release attaches the spec.**

**Proposed (how to do it):**

- **Generator: utoipa** with its Axum integration. It is widely used for Axum, derives schemas from the same structs serde uses, and emits 3.1. The alternative, `aide`, infers more from handler signatures but has a smaller user base. The DTOs stay in the adapter crate, so the domain doesn't depend on it and the choice is cheap to reverse. Versions and 3.1 support weren't checked here; confirm when adding it.
- **Docs page** at `/api/v1/docs`, rendered on the server from the spec with Askama: plain HTML, operations grouped by tag, parameters, response shapes and error types, no JavaScript and no third-party assets. The usual renderers (Swagger UI, Redoc, Scalar) ship hundreds of kilobytes of script, which poe-queue ADR 0004 rules out for first paint. There is no "try it" console; examples are copyable `curl` lines.
- **Versioning.** The path prefix carries the major (`/api/v1`). `info.version` is the **API contract version**, a constant in the code that people bump by hand when the contract changes (minor for additive changes, major for breaking ones). It is **not** the crate version: release-please bumps the crate version in release PRs, and a spec that embedded it would fail the drift check on every release PR. Breaking changes (removing or renaming a field, narrowing a type, making a parameter required, changing semantics) get a new major served beside the old one for a deprecation period.
- **Regeneration.** A command prints the spec (e.g. `poe-trade-tracker openapi`), wrapped by a script (`scripts/gen-openapi.sh`) that writes `openapi.json`. Output must be **deterministic**: sorted keys, no timestamps or hostnames, so a diff means a real change. The pre-push hook and CI run it and fail on a difference, and say to run the script.
- **Breaking-change check.** A CI step compares the spec with the one on `main` using a breaking-change checker (for example `oasdiff`; not evaluated here) and fails on a breaking change inside the same major.
- **Releases.** The release workflow uploads `openapi.json` to each GitHub release, so a consumer can pin a released contract. Since the file doesn't contain the crate version, release-please doesn't need to touch it.
- **Contract tests.** Integration tests call the real server and validate a sample of responses (success and each documented error) against the generated schemas, since an annotation can claim a status code the handler never returns.

Shapes:

- **Search:** `id`, `realm`, `league`, `label` (generated from the query, never typed by a caller; ADR 0001), `state` (`pending` before its first snapshot, `active`, `dormant`, `expired`, `ended`), `pinned` (bool), `tier` (`15m` to `24h`), `refresh_interval_s`, `next_refresh_at`, `latest` (`taken_at`, `outcome`, `median`, `cheapest`, `total`, in the requested unit) and `degraded` (true for a pinned search whose interval is above 15 minutes or that is overdue). `query` is included on request (`?include=query`); it is public anyway, and has no account filter (ADR 0001).
- **History point:** `t`, `median`, `low`, `high`, `total`, `outcome`. A `no_listings` bucket carries `total: 0` and no prices; an `expired` search ends with one marker point (poe-queue ADR 0016's rules).
- **Errors:** RFC 9457 problem JSON, with a stable `type` for each case so poe-queue can switch on it.

**What poe-queue needs** (the marked endpoints): `POST /searches` and `/searches/batch` to register an entry's link (the response says whether it can be priced, so it can show "not a trade search" or "expired"), `GET /latest` for the value of every entry on a board in one call, and `GET /searches/{id}/history` for the entry's chart. It replaces `trade_link_prices` and `price_points` (poe-queue ADRs 0012 and 0016) with these reads. The statistic stays the median of the 5 cheapest instant buyout listings; poe-queue converts to its group's display unit with `unit=`.

Caching headers follow ADR 0002; versioning is in "The published spec" above.

## Consequences

- The tiers are all numbers to tune. The first build can ship with fewer tiers (a fixed 15 minute interval, a cap on active searches and the per-IP limits) and add the rest when demand data exists.
- A public registration endpoint with no accounts will attract abuse. The per-IP limits are the only defence; behind a CDN they must use the real client IP header, which needs to be configured and trusted carefully.
- poe-queue's migration is a swap of its read path to these endpoints, plus a token.
- Demand counters mean reads do cause (batched) writes, kept off the request path.
- At poe-queue's expected scale (hundreds of pins) pinned prices refresh every few hours, not every 15 minutes, and `degraded` is the normal state.
- Cloudflare caching claims in ADR 0002 are unverified: JSON without a file extension needs a Cache Rule to be cached at all, and each edge location fetches from the origin separately, so the origin sees more than one request per URL per TTL.

## Not done

- Webhooks or server-sent events for price changes.
- A write API other than registration (no delete: searches age out).
- Per-listing history endpoints (the data is stored; the API shows the latest snapshot's listings).
- GraphQL, or any query language over the stored searches.
