# ADR 0003: Budget Policy and REST API v1

## Status

**Part 1 (budget policy): Decided by the owner on 2026-12-22**: option C (rank by demand), with tiers from 15 minutes to 24 hours and the per-IP limits. The numbers (thresholds, per-IP limits, shares) are **Proposed**, to be tuned against real traffic.

**Part 2 (REST API v1):** the endpoints are **Proposed**, a sketch to build from. That the API publishes an OpenAPI 3.1 spec generated from the code is **Decided** (owner requirement, 2026-12-22); the tools and rules used to do it are **Proposed**. poe-queue integration is **Decided** (owner, 2026-12-23): a static service token, delegated views and keepalives, no pins. See "poe-queue integration" under Part 1.

## Context

Everything the service learns costs trade site requests. A live check on 2026-12-22 (ADR 0001) measured the limits, and they are tighter than poe-queue ADR 0011 suggested. Search is one policy with four rules per IP: 5 per 10s, 15 per minute, 30 per 5 minutes and **600 per 6 hours**. The last binds: it is **100 searches an hour**, not the 360 that 30 per 5 minutes would give. **PoE1 and PoE2 share that one budget** (same policy, one set of counters). The fetch of listings is a separate policy (12 per 4s, 16 per 12s, 50 per 5 minutes, 1,000 per 6 hours, which is 166 an hour), so it does not take from the search budget; with one fetch per snapshot it isn't the binding limit, and it becomes one only beyond about 1.7 pages (fetches) per snapshot at about 1.7 pages per snapshot after the margin (150 ÷ 90), 1.85 at the unmargined 166 an hour. The limiter follows the live headers, so these numbers can change; the design below doesn't depend on them. Anyone may register searches, with no accounts, so demand can exceed capacity.

**The budget is derived at runtime**, not from a constant: the scheduler asks the limiter for its sustained rate (`QueuedTradeSearch::sustained_searches_per_hour`), the lowest `cap ÷ period × 3600` over the search policy's windows, where the cap keeps the margin free (here 600 per 6 hours less 10 percent is 540, so 100 × 0.9 = **90 an hour**). This is not the fullest window, which the limiter reports only for logs. If GGG changes the limits, the schedule follows. The 6 hour window also means a burst can spend hours of budget in a few minutes, and the short windows would not warn us. So the scheduler **paces evenly** (about one search every 40 seconds) rather than filling the short windows, and the interactive lane's cap is what keeps new registrations from spending the day's budget at once.

The budget, split into shares (percent of 90 an hour; 10 + 15 + 75 = 100):

| Share | Percent | Refreshes an hour | Used for |
|---|---|---|---|
| Interactive | at most 10 (fixed cap); more while the schedule has slack, up to what the scheduler leaves | 9; up to 76 less the scheduler's own sends | the first snapshot of a new public search |
| Headroom | 15 | 14 | retries, the safety margin, the league list, a second page of listings |
| Public scheduled | 75 | 67 | refreshes of public searches by tier |

These add up to 90 (rounded). The interactive row is a cap only while the schedule is behind: the scheduler paces at 75 percent, so an interactive send takes no scheduled slot until demand fills that share (decision 5). The search and the fetch have separate limits, so the fetch needs no share of its own while a snapshot is one page.

How many searches the public share holds at one interval (67 an hour divided by refreshes an hour per search):

| Interval | 15 min | 1 h | 3 h | 6 h | 24 h |
|---|---|---|---|---|---|
| Searches the public share can hold, all at that interval | 16 | 67 | 201 | 402 | 1,608 |

A realistic mix, for scale: 4 searches at 15 min use 16 an hour, 8 at 1 h use 8, 54 at 3 h use 18, 90 at 6 h use 15 and 240 at 24 h use 10: 67 an hour, **about 400 searches** in all, kept at least daily. That mix is a typical load, not the limit. A handful of searches get a fresh chart; most get one point a day. **The hard ceiling** is every search at the 24 h tier: 67 an hour × 24 hours = **1,608 searches**. It is a limit of the trade site, not something to tune. Snapshots with more than one page of listings cost fetches: past about 1.7 pages each, the fetch limit binds first and the ceiling falls with it.

## Part 1: Budget policy

### Options when capacity is full

| | (A) Refuse new searches | (B) Slow everyone | (C) Rank by demand |
|---|---|---|---|
| What happens | At N active searches, registration fails ("at capacity"). | Intervals stretch as the count grows, so all searches share the budget equally. | Anonymous demand (views and API reads) sets each search's interval; unwatched searches slow down and eventually go dormant. |
| Good | Simple, predictable, easy to explain. Nothing already tracked ever degrades. | Fair, nobody is turned away. | Spends the budget where people look. Charts of popular searches stay fresh. Self-cleaning: abandoned searches stop costing anything. |
| Bad | First come, first served for the whole league. Squatters hold slots for ever. Late arrivals get nothing. | At 1,000 searches the interval is 3 hours: a chart of nothing. Useful data for everyone dilutes to uselessness. | More moving parts. Demand can be gamed (a script that hammers a search to keep it hot). New searches have no demand yet, so they start slow. |

### Decision: (C), with tiers, a floor and caps

1. **Demand sets the tier.** The tiers are **15 min, 1 h, 3 h, 6 h and 24 h**, then **dormant** after 14 days without a view. The scheduler picks the tier each time it writes a snapshot.
2. **What demand is.** A *view* is a request for the search's page, `GET /searches/{id}`, or its listings, from one client. Clients are keyed by IP (IPv6 by its /64), taken from the trusted CDN's client-IP header and accepted only from the CDN's addresses. A `GET /latest?ids=` batch is **not** a view of each id (a script could inflate a hundred searches at once); only a single search's page, `GET /searches/{id}` or its listings count. Long-cached immutable history URLs are not views: behind a CDN they don't reach the origin (ADR 0002), while pages and search responses have a TTL of a minute or two, so every day in which anyone looks reaches the origin. The score **undercounts by the CDN's cache-fill ratio**: a view served from the edge cache never reaches the origin, so a client-day is only counted when its request misses or revalidates. Demand is therefore a **proxy** for real interest and depends on the CDN's behaviour; the thresholds below are **untested** guesses. The **demand score** of a search is the sum, over the last **7 calendar days (UTC)**, of the number of *distinct clients* that viewed it that day, so the score counts **client-days**. One client counts once a day, however often it asks, so a cron job from one IP adds at most 7 to a score.
   - Stored in `search_demand (search_id, day, clients)`, at most 7 live rows per search plus today's (older rows deleted). Today's distinct set lives in memory as truncated hashes (capped, say 1,000 per search) and its count is flushed every minute; a restart loses the day's set and undercounts, which is acceptable.
   - Suggested thresholds on the score (**tune**): 50 or more for 15 min, 20 for 1 h, 10 for 3 h, 8 for 6 h, 1 for 24 h. A single script therefore can't buy a tier above 24 h (its best score is 7); it takes eight or more client-days a week to reach 6 h. A search with score 0 (no view in 7 days) that was viewed 8 to 13 days ago has no tier of its own: it **stays at 24 h** until the 14 days pass and it goes dormant.
3. **The budget guard.** The tiers are tuned so that the sum of `1 / interval` of public searches stays under the public share (67 an hour). When it would not, the scheduler stretches **every tier's interval by the same factor** (the sum divided by 67); no search is made dormant early by this, only by the 14 day rule. `/status` reports the factor. That is (B) as a fallback inside (C).
4. **Dormancy.** A search without a view for **14 days** goes dormant: history kept and readable, no refresh. A view of a dormant search in a running league **wakes** it: the wake is recorded in the same batched demand flush (the read path doesn't write), and the next scheduler pass takes it as a background request, starting at the 24 h tier until demand builds. A `POST /searches` for a dormant search wakes it too. Wakes are limited per IP (suggest 10 an hour) and globally (suggest 30 an hour, inside the public share). A search in an ended league is `ended`, not dormant, and never wakes.
5. **First snapshot.** A *new public* search gets one snapshot at once through the **interactive lane** (poe-queue ADR 0015), which has its own cap of 10 percent (9 an hour), **adaptive** since 2026-12-23 (the owner's decision, once poe-queue registers without limits): the lane may use whatever the scheduler leaves unused. `INTERACTIVE_PER_HOUR` is the floor, and the whole limit when the schedule is behind. While it has *slack*, the lane may send, in the last hour, up to `sustained × (1 − 0.15)` (76 at 90; the allowance is checked when a search is admitted, so the headroom is kept in the count, not guaranteed against later scheduled sends) less the searches the scheduler's slots sent in that hour. The scheduler keeps a rolling hour of its slot times in its report, so nothing is queried. That count is in memory, so for the first hour after a start there is no room figure and the fixed cap applies (seeding it from stored snapshots was not clean: they don't say which lane took them, and failed sends leave none). Slack means the scheduler's latest observation is fresh (under two minutes or two slots old), the stretch factor is 1 and no search is overdue by more than two slots; with no scheduler, nothing published, a stale observation or an unknown sustained rate, the fixed cap applies. This is safe because the scheduler paces below its share while it has slack, the limiter still keeps every window, and a burst that eats into the 6 hour window shows up as a stretch or a backlog, which turns the lane back to the cap. There is no separate ceiling setting: the derived allowance is the ceiling. Past the limit that applies, the registration still succeeds, and the first snapshot joins the schedule (state `pending`). A batch registration (`POST /searches/batch`, below) never takes an immediate snapshot either: it joins the schedule, due now and ordered after anything already due.
6. **Per-IP limits against abuse**, since there are no accounts (suggest, **tune**): 20 registrations per IP per hour; 25 distinct new searches per IP per day; a global circuit breaker of 200 registrations an hour. They apply to registering, not reading: reads of existing data are limited only by a plain request rate limit at the edge. Registering a search that is *already tracked* is a plain read: it returns 200, is not counted against the limits and is allowed even at capacity.
7. **A hard ceiling.** If the public share can't hold the active searches even at the 24 h tier and with dormancy (more than about **1,608** active: 67 an hour × 24 hours, see the table), registering a *new* search returns "at capacity" (A, as the last resort).

Why (C) over the others: (A) wastes the budget on squatters and punishes late arrivals; (B) makes every chart worthless at scale. (C) matches the point of the product, which is that the searches people look at have recent data.

### poe-queue integration (Decided 2026-12-23, built)

poe-queue stops calling the trade site and reads prices from this service. Its users' looks count as demand, like direct visitors'. **No pins**: demand (option C) stays the only model, so poe-queue's searches compete for the budget on the same terms as everyone's, and the tier thresholds stay the tracker's to tune. The owner's decisions:

- **Auth is a static service token**, no accounts. `SERVICE_TOKENS` is a list of `name:sha256hex`; only the hash is stored, compared in constant time. A request sends `Authorization: Bearer <secret>`. A header that is not a known token (malformed, repeated, unknown) is a 401, never a silent fallback to anonymous. A token never appears in logs or `Debug`.
- **poe-queue is not limited on searches.** A valid token is exempt from every registration and wake limit: the per-IP limits, the global registration breaker, the global wake cap and the per-client wake limit. There are no per-token caps. The budget stays safe without them: the scheduler paces one search per slot and never exceeds the trade budget, so extra searches only stretch intervals (decision 3). The one thing still shared is the interactive lane's limit for an immediate first snapshot (decision 5: the cap when the schedule is behind, the derived allowance when it has slack); past it, the search is `pending` as for anyone.
- **Delegated views.** poe-queue calls from one IP, so it reports views on behalf of its users: `POST /api/v1/views` (token required) takes up to 500 `{id, client, kind}` items. A delegated client key is `(token name, 16-byte key)`: it never equals an IP key, and counts as one distinct visitor per search per UTC day, under the same in-memory cap per search (decision 2). `POST /api/v1/searches` with a token may carry `client`, which counts the registration as that user's view.
- **Keepalives.** `kind: "keepalive"` is for a board that wants its searches kept fresh without a visitor: it resets the dormancy clock (`last_view`) and wakes a dormant search, and adds nothing to the demand score. Like views, it is recorded in memory and written by the batched demand flush; the read path doesn't write. Both a keepalive and a delegated view wake a dormant search outside the global wake cap.
- The token is for services, not browsers: nothing in the web UI uses it.

### As built

- **Adaptive interactive lane** (API 1.3.0). `Observed` (`usecase/status.rs`) gains `overdue_s`, how long the longest overdue search had waited at the slot (from the `next_due` of the search the scheduler took, so no new query); an idle slot publishes too, with 0. `SchedulerReport` also keeps the times of the slots that searched, for the last hour, and when it first recorded. A first snapshot refused before it reached the site (`QueueFull` only: a rate limit may be a 429 the site saw) gives its place back; a timeout keeps it, since the queue may still send it. An idle slot republishes the last figures rather than reading the scores again, except every tenth, so a stale stretch doesn't hold the lane at the cap for hours. `Status::interactive_room(now)` is the rule: `None` without slack or a known sustained rate, else `floor(sustained × 0.85)` less the scheduler's sends in the last hour. `Limits::take_interactive(now, room)` (`api/limits.rs`) allows a first snapshot while the last hour's interactive count is under `max(INTERACTIVE_PER_HOUR, room)`; the room is read from the published figures once per new search, never from the database. `GET /api/v1/status` `budget.interactive` gains `allowance_per_hour` (that limit now) and `adaptive` (whether it is derived); `limit_per_hour` stays the fixed cap.

- A `POST /searches` for a tracked **dormant** search wakes it, as decision 4 says (it is recorded like a view, so an anonymous caller stays under the per-client wake limit and the global cap; a service token is exempt from both). Before the service token work it didn't.
- **Tier pull-forward.** The interval is stored when a snapshot is written, so new demand would wait out the old one (up to 24 h). The demand flush now also moves, for the searches whose count grew in that flush (a quiet flush does nothing), `next_due` to `min(next_due, last snapshot + the new tier's interval)` for active searches whose score earns a tier faster than 24 h, with the current stretch factor applied; it never moves a search later, and leaves a `next_due` that a retry backoff set (`retry_due`, migration 005) alone. One set-based `UPDATE` per chunk of 200 ids (`SqliteSearchRepository::pull_forward`), checked by a plan test; touches are chunked the same way, so a big batch never holds the write lock long.
- **Not built:** `GET /api/v1/exports` and the "at capacity" 503 of decision 7 (the `503` and `/exports` in the sketch below are not in the API or the spec). Past the ceiling the scheduler only stretches every interval (decision 3); registration is never refused for capacity.
- `GET /api/v1/status` (API 1.1.0) serves the stretch factor as well as logging it, with: the sustained searches an hour, the interactive cap and its use in the last hour, the public share and the demand `sum(1/interval)` asked of it, the trade queue depth per lane, and whether the trade client is held off searches (a 429, a restriction or a block on the search policy; holds on listings or the league list don't count) and until when. The scheduler publishes its figures on each slot that prices a search and on each idle one, so they are as old as that slot (`observed_at`), and with the scheduler off `running` is false and the factor 1. The public share is absent until the limits are known (the scheduler paces at an assumed rate until then). Cached for 15 seconds without stale-while-revalidate, never a view. Searches by state are not served: no index covers `state`, so a count would scan the table.
- **Batch registration** (API 1.4.0, owner-approved 2026-12-23). `POST /api/v1/searches/batch`, service token only (401 otherwise). Body `{"searches": [...]}`, at most 200 items, each a link or a query as for `POST /searches` but with no `client` (a batch is no user's view; one is an item problem). A malformed body (not JSON, no `searches` array) or more than 200 items is a 400 `invalid-body`; a body over 2 MiB a 413 problem+json `body-too-large`. The answer is 200 with `{"results": [{index, result: created|existing|invalid, id, state, problem}]}` in request order; fields are always present and null when empty (an invalid item has a null id and state, a valid one a null problem), and `problem` is the API's `Problem` as the single registration would answer it (same `type`, `status` 400, never echoing the request). A non-object item, one with both link and query, or one with `client` is invalid on its own. A new search is `pending`, `next_due = now`, so it sits behind anything already overdue; it never takes a snapshot and never touches the interactive lane. A dormant search is reported `existing` and **not woken**: waking stays with views, keepalives and single registrations. Idempotent by content: a duplicate inside the batch is `existing` with the same id. Exempt from the per-IP limits like any token registration. Storage: `SearchRepository::find_many` reads the known ones (no write for a repeat batch), `register_many` inserts the rest in transactions of 20, so the write lock is never held for a whole batch.
- **Item details** (API 1.7.0, owner-approved 2026-12-23, so that poe-queue can tell a spirit gem from a skill gem). An item is `{name, type_line, base_type, rarity, icon, properties: [{name, values}]}`, every field always present (null when empty, `properties` `[]`). It is an allowlist: nothing else from the trade site's item (mods, note, ids, seller) is read, stored or served. `rarity` is the site's frame type as a lowercase word (`normal`, `magic`, `rare`, `unique`, `gem`, `currency`, `divination`, `quest`, `prophecy`, `relic` today); it is a plain string in the spec, an open set, and clients must tolerate values they don't know. `icon` is kept only for an https URL on `web.poecdn.com`, else null. Property `values` are display strings with the site's `{0}` placeholders filled in. Caps: strings 128 bytes (cut at a character boundary; text with a control character is dropped), 16 properties, 8 values each; **icons are capped at 512 bytes instead**, because the site's icon URLs run to 200 bytes or more and 128 would have nulled most of them. A bad item loses only its item fields, never the listing or its price. Where: `latest.cheapest_item` on `GET /searches/{id}` (and the register answer), from rank 1 of the latest snapshot, null without listings or for a snapshot from before items were kept; `item` on each entry of `GET /searches/{id}/listings`, null for such listings. **The batch `GET /latest` and browse omit `properties`**, and the spec says so with their own schemas rather than a prose caveat: `ItemSummary` (five keys) inside `LatestSummary`, which `LatestItem` and browse's `SearchSummary` use, while `Item` (six keys) is in `Latest` and `ListingEntry`. A test pins each DTO's keys, and a property test and the `trade_response` fuzz target check that nothing outside the allowlist passes through a hostile item. Browse and the batch `latest` now name their schemas `SearchSummary` and `LatestSummary` in the spec (the wire format of the existing fields is unchanged). The search page shows the cheapest item's icon and name when the snapshot has a cheapest price.
- **Item types** (API 1.5.0, owner-approved 2026-12-23, so that poe-queue need not call the trade site). `GET /api/v1/item-types?realm=&category=` serves the site's `/api/trade/data/items` and `/api/trade2/data/items` from memory (`ItemCatalog`). `realm` is required; an unknown `category` is a 400 `invalid-parameter`; without `category` everything comes back, which is large. An entry is `{base_type, name}` with `name` null when the entry has none (a unique's name); the site's `text` is left out, since it is `name` and `base_type` joined, and so is its `unique` flag, which `name` carries. The fetch time is the `Last-Modified` header, not a body field, so the body and its ETag change only when the catalogue does; `If-Modified-Since` is honoured when no `If-None-Match` is sent. Cached an hour (`Cache::Hourly`). One request a day per realm, plus one at start, through the trade queue's **background lane**, so the limiter covers it (`Endpoint::Items`, its own key until the response's `X-Rate-Limit-Policy` says which policy it shares). **That policy has not been seen against the live site yet**; check it with the live probe before relying on the margin. A rate limit never holds the queue: the request waits for no window (it is refused at once), and a rate-limited answer goes straight back to the job, which has its own backoff and honours `Retry-After`; the limiter still records a 429 against the endpoint's own key. The download itself occupies the worker briefly, and the client doesn't retry a server error on it either (the job does, with backoff: a warning for the first 3 failures in a row, then an error). The body limit is 16 MiB, generous because the real size isn't known offline (an estimate is 1 to 1.5 MiB); the parser's caps bound what is kept, and each download's size is logged, an oversized one at error level. `Last-Modified` moves only when the names change: a refetch that returns the same list keeps the old date. A failed fetch keeps the last copy and is tried again after 1, 2, 4 … minutes up to an hour; an answer with no usable names counts as failed. Settings `ITEM_TYPES_SYNC_ENABLED` and `ITEM_TYPES_SYNC_SECS` (default a day). Before the first fetch of a realm the answer is 503 `item-types-not-ready` with `Retry-After`; with the job off it is the same 503 and type, with a detail saying the sync is switched off and no `Retry-After`. The serialised body and ETag are built once per fetch for each realm and category asked, so a request (a 304 above all) does no serialising. Rows with the same `base_type` and `name` in a category are kept once, and the second realm's first fetch starts 3 minutes after the first. The body is untrusted: up to 16 MiB read, 64 categories, 20,000 entries per category and 60,000 in all, strings that are empty, over 128 bytes or hold control characters are dropped, and a mistyped field loses its entry, not the list (fuzz target `items_response`).
- **HTTP standards pass** (API 1.6.0, owner-approved 2026-12-23). No new features; the existing endpoints now follow the HTTP rules strictly.
  - A POST body that is not `application/json` (parameters such as a charset are fine) is a 415 `unsupported-media-type` with `Accept-Post: application/json` (RFC 9110 section 15.5.16), on `/searches`, `/searches/batch` and `/views`. A cross-site HTML form post can't send that type, so it no longer spends a client's budget. The `/track` form is a page, not the API, and is unchanged. 415 is checked before authentication and the body limit, so a wrong Content-Type is a 415 even without a token.
  - ETags are weak (`W/"…"`) because compression serves gzip and identity under one tag. Every response, 304s included, carries `Vary: Accept-Encoding` (RFC 9110 section 15.4.5), except images. `/api/v1/openapi.json` and `/api/v1/docs` have an ETag and answer 304 like the data reads.
  - A 405 carries `Allow` (`GET, HEAD`, or `POST`) as problem JSON. A 401 for a token that is well-formed but unknown challenges with `Bearer error="invalid_token"`; no header, or a scheme other than Bearer, is a 401 with plain `Bearer`. A Bearer credential that is not well formed (characters a token can't have, an empty token) or more than one `Authorization` header is a 400 `malformed-authorization` with `Bearer error="invalid_request"` (RFC 6750 section 3.1). `/healthz` answers 503 after 2 s, whatever the pool is doing.
  - `POST /searches` for a search that already exists answers 200 with `Content-Location`, not `Location`; a 201 keeps `Location`.
  - The spec gains shared responses (304, 404, 405, 429) and headers (ETag, Cache-Control, Vary, Retry-After, Allow), the id pattern, and the maxima of `ids` (100), `limit` (100) and `spark` (48). A 429 promises no body: the service's own limit is problem JSON, but a CDN's may be anything.
  - The SQLite pool waits up to 30 s for a connection (it was 5 s, and host IO stalls failed whole scheduler slots with `PoolTimedOut`); sqlx still logs acquires over 2 s.

### Still open

- The exact thresholds, shares and per-IP numbers above; they are starting points.

## Part 2: REST API v1 (sketch)

JSON over HTTPS, `/api/v1`. A search's id is the hex of the first 16 bytes of its hash (32 characters); that is the only form. Realm and league are in the data, not the path, except where noted. Prices are returned in the requested `unit` (`base`, which is exalted on PoE2 and chaos on PoE1, or `divine`, from the rate frozen on each snapshot) and also as listed where it makes sense. **Seller names never appear.** Everything is public and read-only except registration. The OpenAPI document is generated from the code (next section).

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
      responses:
        '201': { description: new search; body is Search }
        '200': { description: already tracked (also at capacity, and not counted against limits); body is Search }
        '400': { description: not a trade search, id not decodable, account filter in the query, or unknown league }
        '429': { description: per-IP registration limit }
        '503': { description: at capacity, new searches only }
  /api/v1/searches/{id}:
    get: { summary: A search, its state and its latest price }
  /api/v1/searches/{id}/history:
    get:                        # chart data
      parameters:
        - { name: from,       in: query, schema: { type: integer }, description: unix seconds, bucket aligned }
        - { name: to,         in: query, schema: { type: integer } }
        - { name: resolution, in: query, schema: { enum: [15m, 1h, 6h, 1d] }, description: archived leagues serve 1h, 6h and 1d; 15m is answered at 1h and the response says so }
        - { name: unit,       in: query, schema: { enum: [base, divine] } }
      responses:
        '200':
          description: points with median, low, high, listing total; gaps marked by outcome
  /api/v1/searches/{id}/listings:
    get: { summary: The listings of the latest snapshot, or ?at=, without sellers }
  /api/v1/latest:
    get:                        # batch latest + sparkline for a board or watch list
      parameters:
        - { name: ids,   in: query, schema: { type: string }, description: up to 100, comma separated }
        - { name: spark, in: query, schema: { type: integer, maximum: 48 }, description: last N hourly buckets }
        - { name: unit,  in: query, schema: { enum: [base, divine] } }
  /api/v1/leagues:
    get: { summary: Leagues of both realms with state (running, ended, archived) }
  /api/v1/leagues/{realm}/{league}/searches:
    get: { summary: Browse, sort=popular|recent, keyset paged on (sort key, id), public fields only }
  /api/v1/exports:
    get: { summary: Finished leagues and their Parquet download URLs on R2 }
  /api/v1/status:
    get: { summary: Budget use per share, queue depth, tier stretch factor, paused state (a ban or restriction) }
```

Added for poe-queue (API 1.2.0): `POST /views` and a bearer `serviceToken` security scheme (see "poe-queue integration"); `POST /searches` takes an optional `client` with a token. `POST /searches/batch` (API 1.4.0, see "As built"). Not built: pins.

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

- **Search:** `id`, `realm`, `league`, `label` (generated from the query, never typed by a caller; ADR 0001), `state` (`pending` before its first snapshot, `active`, `dormant`, `expired`, `ended`), `tier` (`15m` to `24h`), `refresh_interval_s`, `next_refresh_at`, `latest` (`taken_at`, `outcome`, `median`, `cheapest`, `total`, in the requested unit). `query` is included on request (`?include=query`); it is public anyway, and has no account filter (ADR 0001).
- **Listing** (in `/searches/{id}/listings`): `rank`, `listed_amount`, `listed_currency` (as the seller listed it), `amount` in the requested unit (converted with the rate frozen at capture), `listed_at`, `listing_id`; never the seller.
- **History point:** `t`, `median`, `low`, `high`, `total`, `outcome`. The history and `latest` responses carry a `currency` field (`exalted` on PoE2, `chaos` on PoE1, or `divine` when `unit=divine`) naming the unit of every price in them. A `no_listings` bucket carries `total: 0` and no prices; an `expired` search ends with one marker point (poe-queue ADR 0016's rules).
- **Errors:** RFC 9457 problem JSON, with a stable `type` for each case so poe-queue can switch on it.

poe-queue, when it integrates, needs only what v1 has: `POST /searches` (the response says whether the link can be priced), `GET /latest` and `GET /searches/{id}/history`, with `unit=` for its display unit. The statistic stays the median of the 5 cheapest instant buyout listings.

Caching headers follow ADR 0002; versioning is in "The published spec" above.

### Versioning and deprecation

- **Clients must tolerate change within v1.** Ignore fields you don't know, and treat an enum value you don't know (an outcome, a state, a tier, a problem `type`) as "other" rather than failing. An additive change (a field, an enum value, an endpoint, an optional parameter) bumps the minor of `info.version` and stays in `/api/v1`.
- **A breaking change means `/api/v2`.** Removing or renaming a field, endpoint or parameter, changing a type or a meaning, or making an optional input required. v1 then keeps working alongside v2.
- **v1 announces its end.** Once v2 exists, every v1 response carries `Deprecation` (RFC 9745) and, when the removal date is set, `Sunset` (RFC 8594). Neither header is sent while v1 is current.

## Consequences

- The tiers are all numbers to tune. The first build can ship with fewer tiers (a fixed 15 minute interval, a cap on active searches and the per-IP limits) and add the rest when demand data exists.
- A public registration endpoint with no accounts will attract abuse. The per-IP limits are the only defence; behind a CDN they must use the real client IP header, which needs to be configured and trusted carefully.
- Demand counters mean reads do cause (batched) writes, kept off the request path.
- Cloudflare caching claims in ADR 0002 are unverified: JSON without a file extension needs a Cache Rule to be cached at all, and each edge location fetches from the origin separately, so the origin sees more than one request per URL per TTL.

## Not done

- Webhooks or server-sent events for price changes.
- A write API other than registration (no delete: searches age out).
- Per-listing history endpoints (the data is stored; the API shows the latest snapshot's listings).
- GraphQL, or any query language over the stored searches.
