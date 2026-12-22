# ADR 0003: Budget Policy and REST API v1

## Status

**Part 1 (budget policy): Proposed, not decided.** The owner is reviewing it; the recommendation below is mine. **Part 2 (REST API v1): the endpoints are Proposed, a sketch to build from; the published spec and how it is produced are Decided** (owner requirement, 2026-12-22). The endpoints poe-queue needs are marked.

## Context

Everything the service learns costs trade site requests, and the limit is about 30 searches per 300s per IP: **360 searches an hour** for both realms and every user (derived from the limits poe-queue ADR 0011 saw; the limiter follows the live headers, ADR 0001). Anyone may register searches, with no accounts, so demand can exceed capacity.

Capacity at a given refresh interval:

| Interval per search | Searches the service can keep fresh |
|---|---|
| 15 min | 90 |
| 30 min | 180 |
| 1 h | 360 |
| 6 h | 2,160 |

(360 an hour divided by refreshes an hour, ignoring retries, interactive lookups and the safety margin, which take perhaps 10 to 20 percent. The fetch of listings may count against the same limit, which would halve the table; unconfirmed, ADR 0002.) A few hundred searches at a useful cadence is all we have. That is a hard ceiling, not something to tune.

## Part 1: Budget policy (open)

### Options when capacity is full

| | (A) Refuse new searches | (B) Slow everyone | (C) Rank by demand |
|---|---|---|---|
| What happens | At N active searches, registration fails ("at capacity"). | Intervals stretch as the count grows, so all searches share the budget equally. | Anonymous demand (views and API reads) sets each search's interval; unwatched searches slow down and eventually go dormant. |
| Good | Simple, predictable, easy to explain. Nothing already tracked ever degrades. | Fair, nobody is turned away. | Spends the budget where people look. Charts of popular searches stay fresh. Self-cleaning: abandoned searches stop costing anything. |
| Bad | First come, first served for the whole league. Squatters hold slots for ever. Late arrivals get nothing. | At 1,000 searches the interval is 3 hours: a chart of nothing. Useful data for everyone dilutes to uselessness. | More moving parts. Demand can be gamed (a script that hammers a search to keep it hot). New searches have no demand yet, so they start slow. |

### Recommendation: (C), with a floor and caps

1. **Demand sets the interval.** Each search has `demand_7d` (views plus API reads, counted per distinct IP per hour so one client can't inflate it). Demand is counted at the origin, so it must survive a CDN (ADR 0002): HTML pages and `latest` responses have a TTL of a minute or two, and demand is the **number of distinct hours in the last 7 days in which the search was requested at the origin**, not a request count. A busy search shows up in every hour whatever the cache hit rate; long-cached immutable history URLs are not a demand signal. The refresh interval is a step function of recent demand, from **15 minutes** (the minimum; most-viewed) up to **6 hours** (rarely viewed). The scheduler picks the interval each time it writes a snapshot. The thresholds are tuned against the budget so the sum of `1 / interval` stays under about 80 percent of capacity; if it doesn't, all non-pinned intervals scale up together (B, as a fallback inside C).
2. **Dormancy.** A search nobody has viewed or read for **N days** (suggest 14, **Open**) goes dormant: history kept and still readable, no refresh. A view or read of a search in a running league wakes it: the wake joins the batched demand flush (no write on the read path) and the next scheduler pass takes it as a background request, starting at a slow interval until demand builds. Wakes are limited per IP (suggest 10 an hour) and globally (suggest 30 an hour, a share of the budget that dormant searches can never exceed). A search in an ended league is dormant for ever and never wakes.
3. **A new search gets one snapshot at once** (interactive lane, poe-queue ADR 0015), so the person sees a first point, then joins the normal scheduling at the slow end.
4. **Per-IP limits on abuse**, since there are no accounts: registrations per IP per hour (suggest 20); active searches registered per IP (suggest 25, counted by the registering IP's recent registrations); a global cap on registrations per hour as a circuit breaker (suggest 200). Limits apply to registering, not to reading. Reads of existing data are never limited by budget, only by a plain request rate limit at the edge.
5. **Reads never trigger searches**, except waking a dormant search, and that is through the queue like everything else.
6. **Rejecting at a hard ceiling:** if even dormancy and slowing can't make room (the count of active searches is above what the 6 hour interval can hold, about 2,000), registration returns "at capacity" (A, as the last resort).

Why (C) over the others: (A) wastes the budget on squatters and punishes late arrivals; (B) makes every chart worthless at scale. (C) matches the point of the product, which is that the searches people look at have recent data.

### poe-queue's registrations

poe-queue's entries are real demand from real users, a small and predictable set (poe-queue ADR 0015 puts it at about 300 open links at most). Proposal:

- poe-queue registers through the same endpoints, with a **service token** (a static secret configured on both sides; no accounts, ADR 0001). The token marks a registration as **pinned**: not subject to the per-IP limits, never dormant while poe-queue keeps renewing it, and refreshed at the 15 minute minimum.
- Pinned searches are limited to a **reserved share of the budget** (suggest 25 percent, about 90 searches an hour, or 22 searches at 15 minutes), so poe-queue can't be starved by the public and can't starve the public.
- poe-queue **renews** its pins (a `PUT` of its current set, or simply re-registering) so entries that leave its queues stop costing budget.
- If pinned demand exceeds the share, the oldest-refreshed pinned search goes first and the rest slow down evenly, then poe-queue gets a visible `degraded` flag per search so it can show "price may be stale" instead of silently stale data.
- The token is also the first step towards any abuse handling for a trusted client. It is a new decision, because ADR 0001 lists API keys as not done: **Open**, owner to confirm. Without it poe-queue would be an anonymous client like any other, behind the per-IP limits, which it would exceed on day one.

### Open questions for the owner

- Choose (A), (B) or (C); I recommend (C).
- The numbers: 15 minute floor, 6 hour ceiling, 14 day dormancy, per-IP limits, 25 percent for pinned.
- Whether poe-queue gets a service token and a reserved share.
- Whether demand should count for dormancy at all if it comes from the poe-queue proxy (I say no: its pin already keeps it alive).

## Part 2: REST API v1 (sketch)

JSON over HTTPS, `/api/v1`. A search's id is the hex of the first 16 bytes of its hash (32 characters); that is the only form. Realm and league are in the data, not the path, except where noted. Prices are returned in the requested `unit` (`divine`, `chaos` or `exalted`) and also as listed where it makes sense. **Seller names never appear.** Everything is public and read-only except registration. The OpenAPI document is generated from the code (next section).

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
              oneOf:
                - { required: [link], properties: { link: { type: string } } }
                - required: [realm, league, query]
                  properties:
                    realm:  { enum: [poe1, poe2] }
                    league: { type: string }
                    query:  { type: object }
              properties: { label: { type: string, maxLength: 80 } }
      responses:
        '201': { description: new search; body is Search }
        '200': { description: already tracked; body is Search }
        '400': { description: link not a trade search, id not decodable, or unknown league }
        '429': { description: per-IP registration limit }
        '503': { description: at capacity }
  /api/v1/searches/batch:
    post:                       # register many (up to 50), poe-queue
      summary: Register many links; one result per input, in order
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
    get: { summary: Browse, sort=popular|recent, keyset paged, public fields only }
  /api/v1/leagues/{realm}/{league}/rates:
    get: { summary: Currency rates over time, with from, to, resolution }
  /api/v1/exports:
    get: { summary: Finished leagues and their Parquet download URLs on R2 }
  /api/v1/status:
    get: { summary: Budget use, queue depth, paused state (a ban or restriction) }
```

### The published spec (decided)

The REST API ships with a spec, and the spec is the contract between this service and poe-queue, its first consumer.

- **OpenAPI 3.1, generated from the Rust code**, so it can't drift: request and response types in the adapter crate derive their schemas, and each handler carries its path, parameters and response codes. I recommend **utoipa** (with its Axum integration): it is the most widely used generator for Axum, derives schemas from the same structs serde uses, and emits 3.1. The alternative, `aide`, infers more from handler signatures but has a smaller user base. The choice is cheap to reverse as long as the DTOs stay in the adapter crate; the domain doesn't depend on it. Neither crate's current version or 3.1 support was checked here; confirm when adding it.
- **Served** at `/api/v1/openapi.json` (long ETag, short cache). It is the same document the tests and CI use.
- **Docs page** at `/api/v1/docs`: rendered **on the server** from the spec with Askama, as plain HTML (operations grouped by tag, parameters, response shapes, the error types), no JavaScript and no third-party assets. That keeps poe-queue's small-page rules (poe-queue ADR 0004), where the usual renderers (Swagger UI, Redoc, Scalar) ship hundreds of kilobytes of script. There is no "try it" console; the examples are copyable `curl` lines. If the owner wants one later it can lazy-load a self-hosted renderer from the docs page without touching the API.
- **Versioned with the API.** `info.version` is the API's semantic version, and the path prefix carries the major (`/api/v1`). Additive changes (new optional fields, endpoints, enum values documented as open) raise the minor. A breaking change (removing or renaming a field, narrowing a type, making a parameter required, changing semantics) requires a new major, served beside the old one for a deprecation period.
- **CI guards the spec.** A command in the app's binary (e.g. `poe-trade-tracker openapi`) prints the generated spec; the repo commits it as `openapi.json`. A test and the CI job fail when the generated spec differs from the committed file, so every API change shows in the PR diff and its review. A second CI step compares the spec with the one on `main` using a breaking-change checker (for example `oasdiff`; tool not evaluated here) and fails on a breaking change inside the same major.
- **Releases attach it.** The release workflow (release-please, same as poe-queue) uploads `openapi.json` to each GitHub release, so a consumer can pin to a released contract and poe-queue can generate or check its client against a tagged version.
- **Contract tests.** Integration tests call the real server and validate a sample of responses (success and each documented error) against the generated schemas, since annotations on handlers can claim a status code the handler never returns.

Shapes:

- **Search:** `id`, `realm`, `league`, `label`, `state` (`pending` before its first snapshot, `active`, `dormant`, `expired`, `ended`), `refresh_interval_s`, `next_refresh_at`, `latest` (`taken_at`, `outcome`, `median`, `cheapest`, `total`, in the requested unit) and `degraded` (true when overdue for pinned searches). `query` is included on request (`?include=query`), since it is public anyway.
- **History point:** `t`, `median`, `low`, `high`, `total`, `outcome`. A `no_listings` bucket carries `total: 0` and no prices; an `expired` search ends with one marker point (poe-queue ADR 0016's rules).
- **Errors:** RFC 9457 problem JSON, with a stable `type` for each case so poe-queue can switch on it.

**What poe-queue needs** (the marked endpoints): `POST /searches` and `/searches/batch` to register an entry's link (the response says whether it can be priced, so it can show "not a trade search" or "expired"), `GET /latest` for the value of every entry on a board in one call, and `GET /searches/{id}/history` for the entry's chart. It replaces `trade_link_prices` and `price_points` (poe-queue ADRs 0012 and 0016) with these reads. The statistic stays the median of the 5 cheapest instant buyout listings; poe-queue converts to its group's display unit with `unit=`.

Caching headers follow ADR 0002; versioning is in "The published spec" above.

## Consequences

- The budget policy is the main open product question. Until it is decided, the first build can ship with a fixed interval (15 minutes), a cap on active searches (A) and the per-IP limits, all of which are in every option.
- A public registration endpoint with no accounts will attract abuse. The per-IP limits are the only defence; behind a CDN they must use the real client IP header, which needs to be configured and trusted carefully.
- poe-queue's migration is a swap of its read path to these endpoints, plus a token.
- Demand counters mean reads do cause (batched) writes, kept off the request path.

## Not done

- Webhooks or server-sent events for price changes.
- A write API other than registration (no delete: searches age out).
- Per-listing history endpoints (the data is stored; the API shows the latest snapshot's listings).
- GraphQL, or any query language over the stored searches.
