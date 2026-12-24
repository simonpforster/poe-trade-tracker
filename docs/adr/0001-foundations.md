# ADR 0001: Foundations of poe-trade-tracker

## Status

The decisions 1 to 11 below were made by the project owner on 2026-12-22 and are **Decided**, as are the seller-name rule (6) and the budget policy (ADR 0003). Rejecting undecodable PoE1 ids and accepting pasted query JSON are **Decided** by the coordinator on the owner's behalf (2026-12-22); the owner may overrule them. The following are **Proposed** (the author's design, for the owner to confirm): the canonicalisation details in 5, the chart specifics in 9, the whole league lifecycle section and parsing of PoE1 gzip-id links (unverified, see "PoE1 search ids"). Anything marked **Open** or **unverified** is not settled. Storage is ADR 0002; the budget policy and the REST API are ADR 0003.

## Context

poe-trade-tracker is a public data site: it records the listing prices of Path of Exile trade searches over time for the players who watch them, and serves them through a REST API and a chart-heavy web UI. It grows out of the sibling project poe-queue (`../poe-queue`), which prices queue entries from their trade link and keeps a small history (poe-queue ADRs 0011, 0012, 0015, 0016). That code works, but it is one app's side feature, limited to PoE2 and to the links of open queue entries.

Facts from poe-queue that shape this ADR (read from its ADRs, checked 2026-12-22):

- The trade site's search endpoint allowed 5 searches per 10s, 15 per minute and 30 per 5 minutes per IP when poe-queue ADR 0011 was tested. The limits arrive in `X-Rate-Limit-*` headers and "can change at any time" (GGG developer docs). 30 per 300s would be about 360 searches an hour, but the live check found a fourth rule, 600 per 6 hours, which makes it **about 100 searches an hour** in all (see "PoE1 search ids"). The numbers below are derived from the headers, not from GGG guidance.
- A search id on trade2 is the `query` object, gzipped and base64url-encoded without padding. There is no saved-search lookup (404), and the website page is behind a Cloudflare challenge (poe-queue ADR 0012).
- The trade endpoints are not in GGG's developer docs. Using them depends on tolerance, not permission (poe-queue ADR 0015).

## Decision

### 0. Purpose: a public data site first (owner, 2026-12-24)

The tracker serves the public. poe-queue is one API client among others, using a service token (ADR 0003); it is not a co-purpose. Features are not added or changed solely for poe-queue: a request from it is weighed by what it does for the public site. This answers the 2026-12-24 review's question whether the purpose had split. Sellers stay stored indefinitely and are never exposed (decision 6, reaffirmed the same day).

### 1. One gateway to the trade site

poe-trade-tracker becomes the **only client of the trade site**. poe-queue will later be proxied through it: it registers its entries' links and reads prices and history over the REST API (ADR 0003) instead of searching itself.

Why: two apps sharing one IP would split the same rate-limit budget without knowing about each other. One queue in front of the site, owned by one process, keeps us under the limits by construction (poe-queue ADR 0015).

The poe-queue integration itself is **deferred** by the owner (2026-12-22): the service comes first. Until poe-queue switches, both run side by side. They must not share an IP during that time, or the first to run out of budget starves the other. That is a rollout constraint, not a design one.

### 2. Code is copied, not shared

The trade client, the rate limiter, the FIFO request queue (poe-queue ADR 0015) and the trade link parsing are **copied** from poe-queue into this repo now. No shared crate. poe-queue may delete its copy once it is proxied. Copying keeps the two release cycles apart and avoids designing a shared API before this one is stable. The cost is two copies until poe-queue lets go; fixes must be ported by hand meanwhile.

### 3. Both realms

PoE1 and PoE2. **Realm is part of every key**: search identity, league, API paths. Endpoints differ by realm (`/api/trade/*` for PoE1, `/api/trade2/*` for PoE2, see "PoE1 search ids" below). One rate-limit queue serves both: the budget is per IP and not per realm. **Verified** by the live check below: both realms answer with the same `X-Rate-Limit-Policy` and one set of counters. The limiter maps requests to policies by the header, so it would have coped with two.

### 4. Instant buyout only

Every query is forced to `status: {"option": "securable"}` **before it is hashed or sent**. In-person trade data is never collected, so it never appears in a snapshot, a chart or a dump.

Fake cheap listings can't survive on instant buyout: they get bought. So no outlier filtering is needed for that reason, and the headline price stays what poe-queue uses: the **median of the 5 cheapest** listings after conversion. The raw listings are kept (below), so a different statistic can be computed later without searching again.

### 5. Canonical search identity

A search is identified by its query, not by its URL. Registration does this:

1. Take the id from the link (or accept a query object directly, see "PoE1 search ids").
2. Decode it (base64url, gunzip, capped at 64 KiB, must be a JSON object; poe-queue ADR 0012).
3. Normalise, **Proposed**:
   - set `status` to `{"option": "securable"}`. On PoE1 that status value is **unverified**; check it in the live request below;
   - drop `sort` from the canonical form. It is **restored before sending**: the request is sent with `"sort": {"price": "asc"}`, as poe-queue ADR 0012 does, so the 10 listings fetched are the cheapest;
   - **reject** a query that filters on an account (the trade site's `trade_filters` account filter; the exact path is unverified). The canonical query is public, and an account name in it would publish a seller. Rejecting, not stripping, because stripping would change what the search means and record the wrong data (error type `account-filter`);
   - serialise as **JCS plus NFC**: first convert every string and key to Unicode NFC, then serialise as RFC 8785 (keys sorted recursively, numbers in their shortest form). RFC 8785 doesn't normalise Unicode itself, so an off-the-shelf JCS crate alone would hash differently from us. **Reject** numbers outside ±2^53, which JCS can't represent exactly. Array order is kept, because it can matter (stat groups). Without a fixed number and Unicode form two clients that mean the same search would hash differently.
4. Hash `realm \0 league \0 canon_version \0 canonical JSON` with SHA-256 (NUL-separated, so the fields can't run together). The search's **public id is the first 16 bytes, in hex, stored in its own unique column** (ADR 0002), not recomputed as a prefix. The full hash is stored but not exposed. A collision on those 16 bytes is rejected at insert as an error.
5. Store the canonical query once.

Public labels are **derived from the query** (item name or type and a short filter summary), never typed by a caller. It still contains text from the query (an item name, or free text in a filter), so it is length-limited and escaped, and not guaranteed to be harmless. The query itself is public (`include=query` in the API), because users need it to reproduce the search on the trade site; the account filter is the one thing rejected.

Different URLs for the same search (`/live`, a query string, a differently ordered key, a `sort` change) collapse to one tracked search. Registering it again is a no-op that returns the existing search.

Normalisation is versioned (`canon_version` column): if the rules ever change, old hashes stay valid and new registrations get the new rules. Two searches that differ only by a rule we forgot to normalise are tracked twice. That wastes budget but gives wrong data to nobody.

Leagues are matched case-sensitively as the site spells them, after percent-decoding.

### 6. Raw listings are kept

Each snapshot keeps **at least the 10 cheapest** listings (one fetch page): amount and currency as listed, listing id (the item id is the same hash, so not kept apart), indexed (listed) time and the **seller account name**. Prices are stored as listed, and each snapshot is converted once with the rate current when it was taken, which is stored on it and frozen (ADR 0002).

A search returns listings in whatever currency each seller listed (exalted, divine, chaos and so on). We keep **amount and currency as listed on every listing**, and convert **per row** with the frozen rate. A client can therefore see each listing in its listed currency as well as in base or divine, and compare which is cheapest.

A query's own price filter (for example `price.option: divine`) is **kept as is**: it is part of the user's search and of its hash. A search limited to one currency only returns that currency.

**Unverified, a live-request check:** how the site's `sort: {price: asc}` orders listings in mixed currencies. It probably uses GGG's own conversion, which can differ from PoE2 Scout's market rate, so the site's "10 cheapest" may not be the 10 cheapest at our rate. If they differ, consider fetching more than 10 and re-sorting at our rate; each extra page of 10 ids costs one more fetch against the budget (ADR 0003).

Seller names are stored and **kept indefinitely** (owner, 2026-12-22), and are **never exposed publicly**: not in the API, not in the Parquet dumps, not in any public bucket, not in a query label. Republishing sellers in bulk is a GDPR and ToS concern, and a seller name is personal data. Because they live in the database, its Litestream replica goes in a **private** bucket, separate from the public export bucket (ADR 0002). A deletion on request (a seller asking to be removed) is possible, since sellers have their own table, but there is no process for it yet.

### 7. All data is public, no user accounts

Nothing the service gathers is private, and there are no accounts, sessions or passwords. The web UI keeps a person's watched searches and labels in browser storage (`localStorage`). Consequences: nothing to log in to, nothing to leak, no cross-device sync, and a person who clears their browser loses their list. Sharing is by URL.

Abuse control therefore can't use accounts. It uses per-IP limits (ADR 0003).

### 8. Persistence

Decided in ADR 0002: SQLite on the app's disk, replicated to object storage with Litestream, with Parquet exports of finished leagues.

### 9. The UI follows poe-queue's frontend rules and leans on charts

Server-rendered HTML, inline critical CSS, small pages, lazy-loaded enhancement (poe-queue ADR 0004). Charts are a central feature, so:

- Charts are **inline SVG rendered on the server** (poe-queue ADR 0016's approach), with a text alternative sentence. No chart library in the critical path.
- A page with many charts (a league browser, a watch list) loads each chart as a fragment after first paint, so the first response stays under the 14 KB budget. Sparklines in lists are the exception: a few hundred bytes each, rendered into the list.
- Interactivity beyond hover and range choice (zoom, brush, compare) may load a small script lazily. If it needs more than a few KB, that gets its own ADR.

### 10. Stack and quality gates mirror poe-queue

Hexagonal architecture in a three-crate Cargo workspace (`domain`, `application`, `adapter`; poe-queue ADR 0001), Axum, sqlx with SQLite, Askama templates, the same Conventional Commits and git hooks (cheapest check first), the same CI chain and release-please releases. The scaffolding is a separate piece of work; this ADR doesn't specify it.

### 11. Don't duplicate what others already publish

PoE2 Scout and poe.ninja already publish currency rates and catalogue prices, and they keep their history. We publish **only what only we have: trade search snapshots and listings**. So there is no public currency-history endpoint, no mirroring of catalogue prices, and no rates in the dumps. Rates are used only to convert listed prices into the base currency, and the only rates we keep are those actually used, stored on the snapshots that used them (ADR 0002). **PoE2 Scout is the one rates source for both realms** (owner, 2026-12-22): API realm `poe2` for PoE2 and `pc` for PoE1 on PC (consoles are out of scope). poe.ninja is **not used**; it is a source whose data we don't copy. Consequence: Scout lags on the newest PoE1 league (see ADR 0002, Rates sources), so that league's snapshots may stay `no_rates` until Scout catches up.

## League lifecycle (Proposed)

Leagues are discovered, not configured.

- **Sources, Proposed and unverified.** PoE2: PoE2 Scout's league list (poe-queue ADR 0003 reads league names from it; its OpenAPI spec is scoped by realm and league, and I did not check the list endpoint). PoE1: the trade site's leagues data (I believe `/api/trade/data/leagues`, from memory, not checked), since PoE2 Scout doesn't cover PoE1. A source that doesn't use trade budget is preferred; if the only source is the trade site, the poll is one request an hour from the headroom share (ADR 0003). The adapter records each league with realm, `first_seen` and `ended_at`.
- **Detect end:** a league ends when it disappears from the list or is flagged ended. The exact signal needs checking against a real league end (**Open**). Temporary leagues turn into Standard at their end; the service doesn't follow a search across that move. Standard and Hardcore (permanent leagues) never end and get the retention rules in ADR 0002 instead of an archive.
- **On end:** mark the league `ended` (a search state, not dormancy), stop refreshing all its searches for good, keep reading allowed.
- **Archive:** export the league's history to Parquet on R2 for download (ADR 0002), and **precompute** each search's downsampled series into a table in the live database (`archive_series`, ADR 0002). Charts of archived leagues are served from that table, so the Parquet files are only downloads. After a grace period (default 30 days) the raw snapshots and listings leave the live database, after a private export that keeps the seller names (ADR 0002).
- **Leagues that start mid-flight:** registering a search for a league we don't know yet triggers the league-list poll once; if it is still unknown the registration is refused ("unknown league").

## PoE1 search ids

poe-queue ADR 0012 noted that PoE1's trade site used short opaque server-side ids (e.g. `Ab3LSL5Fq`) that can't be decoded. Research on 2026-12-22 (community docs and sources only, no requests to the trade site):

- poedb's wiki page "Official Trade Search" ([poedb.tw/API:Trade](https://poedb.tw/API%3ATrade)) documents only `POST` (or `GET ?q=`) `https://www.pathofexile.com/api/trade/search/{league}` and `GET .../api/trade/fetch/{id,id,...}?query={id}`. It has no call that turns a short id back into a query. A search engine summary suggested one existed; the page itself doesn't say so. I treat resolution of short ids as **not possible**.
- A community issue ([rodgons/poe-tracker #66](https://github.com/rodgons/poe-tracker/issues/66), opened 2026-11-25) says that **since PoE1 patch 3.29.3b (2026-09-04)** the PoE1 URL is `https://www.pathofexile.com/trade/search/{league}/{base64url-nopad(gzip(query JSON))}`, the same encoding as trade2, and that the search API returns that string as the id. It says the old `?q={json}` form is being phased out, but Awakened PoE Trade still uses it. It is one third-party source. I have **not** verified it against the live site, and it doesn't say whether pre-patch short ids still work in the browser.
- PoE1 equivalents of the trade2 endpoints, by path: `/api/trade/search/{league}`, `/api/trade/fetch/{ids}?query={id}`, `/api/trade/exchange/{league}` (the same shape as trade2's, on the PoE1 prefix). `/api/trade/data/items|stats|static` I know from memory of the site, not from a source I read.

Decision. Items 2 and 3 were decided by the coordinator on the owner's behalf on 2026-12-22 (the owner may overrule); item 1, parsing PoE1 gzip-id links, is **Proposed** and unverified until the live request below:

1. PoE1 links are parsed with the same rules as trade2, with the path prefix `trade/search/{league}/{id}` instead of `trade2/search/poe2/{league}/{id}`. The old `…/search/{league}?q={json}` form is **also accepted**, on both realms: the JSON in `q` is the query, so it needs no decoding.
2. An id that doesn't decode (a legacy short id) is refused at registration with a clear message. It is **never** sent to the site to be resolved.
3. Registration also accepts a **query object** directly (JSON in the request body), for either realm. It goes through the same canonicalisation, so it dedupes with link-based registrations. This is the way for anything we can't decode, and what an API client like poe-queue would use if it already holds the query.

**Live check, 2026-12-22** (owner-approved; `scripts/live-probe.sh` at 12s spacing (5 requests; the first PoE1 search was refused with a 400 for a bad base type and run again, 6 in all), then 2 more run by hand for the mixed-currency check, 8 trade requests in all; no login or cookie, no contact in the User-Agent, no 429 or restriction). Results, each marked:

- **Verified:** `securable` is accepted on PoE1 (`/api/trade/search/{league}` answered 200, and the returned id's query keeps it).
- **Verified:** a PoE1 search returns an id that is the base64url, gzipped query, and it decodes to exactly the submitted query. The same holds on PoE2. (The first PoE1 attempt got a 400, `Unknown item base type`: my query gave a unique's name as `type`; `type` is the base type and `name` the unique.)
- **Verified:** `/api/trade/*` has the same shapes as `/api/trade2/*`: search gives `{id, total, result: [ids]}`, fetch gives `{result: [{id, listing, item}]}`. The PoE1 leagues list is `GET /api/trade/data/leagues`, `{result: [{id, realm, text}]}` (each league repeated three times in the answer, so a client dedupes it).
- **Verified, and it changes the capacity numbers:** the rate limits are the same in both realms, and **PoE1 and PoE2 share one budget** (same `X-Rate-Limit-Policy`, one set of counters). Search is policy `trade-search-request-limit`, rule `Ip`: `5:10:60, 15:60:300, 30:300:1800, 600:21600:3600`. Fetch is its own policy, `trade-fetch-request-limit`: `12:4:10, 16:12:300, 50:300:300, 1000:21600:1800`. The fourth search rule, **600 per 6 hours, is about 100 searches an hour**, not the 360 an hour the 30 per 5 minutes suggested. Fetch does not count against the search limit, and one fetch per search stays under its own (1000 per 6 hours).
- **Refuted:** that a listing's item id is separate information. In both realms `item.id` equals the listing id (`id`), so storage keeps one hash (ADR 0002).
- **Verified:** fetch carries the listing id, `listing.indexed` (RFC 3339, `Z`), the price (`{type, amount, currency}`) and `listing.account` (`name`, `online`, `lastCharacterName`, `language`, `realm`).
- **Still unverified:** how `sort: {price: asc}` orders mixed currencies. A third and fourth request tried a PoE2 search filtered to 0.9 to 3 divine; the filter's `option: divine` matches only listings priced in divine, so all 10 came back in divine (Scout, same day: 1 divine is about 322.5 exalted and 1 chaos about 11.3). A query whose cheapest page mixes currencies needs another approach. Also unverified: the exact path of the account filter. 8 requests in all.

## Terms of Use risk

poe-queue ADR 0015's section applies in full and is not repeated: the trade endpoints are not in GGG's docs, the docs call reverse-engineering endpoints a Terms of Use breach (section 7i), applications that send too many invalid requests get restricted, and frequent violations get access revoked. The owner accepted this risk for poe-queue.

What a public service changes:

- **Visibility.** A public site that lists trade prices is easier for GGG to notice than a private queue. The risk is higher than it was for poe-queue.
- **Blast radius.** A ban or restriction of our IP stops every search. Once poe-queue is proxied, it stops poe-queue's prices too. The gateway is a single point of failure for both.
- **Demand-driven load.** Anonymous users can ask us to track searches. Every limit that keeps one person from spending the whole budget (ADR 0003) is also a ToS safeguard.
- **Republished data.** We republish prices and, in the public dumps, listings without sellers. GGG's terms about reusing site data haven't been checked by me and **should be read by the owner**. The seller-names rule (decision 6) is part of this.
- **Mitigations:** one queue, the live headers as the only source of limits, a safety margin (poe-queue's `TRADE_RATE_MARGIN`), never retrying on 4xx, a User-Agent with a contact (`TRADE_CONTACT`), and a switch that pauses all trade requests while the service keeps serving stored data. History survives a ban of the IP; that is one reason the data is replicated off the machine.
- **Multi-IP scraping to get more budget is ruled out** (ADR 0002, Context). It would be evading the limits, and it would make a ban far more likely.
- **Open:** the OAuth client id and User-Agent form (poe-queue ADR 0015, undecided there); new applications couldn't be registered when that ADR was written.

## Consequences

- Prices for any search, in both realms, are available to anyone, and poe-queue can drop its own trade code.
- Capacity is the scarce resource, about 100 searches an hour for everything, both realms together (ADR 0003 deals with how to share it). The service can't promise fresh data for every search anyone registers.
- Everything is public, so there is nothing private to protect, and nothing to personalise server-side.
- Two copies of the trade client exist until poe-queue lets go of its own.
- A search the site later rejects (an unknown stat after a patch) goes `expired` and stops being refreshed, as in poe-queue ADR 0016.

## Not done

- User accounts and sessions. The gateway is open and limited per IP (ADR 0003). The one exception is a static service token for poe-queue (hashed in config, bearer header; ADR 0003, "poe-queue integration"), which exempts it from the limits and lets it report its users' views.
- PoE1 currency exchange (`/api/trade/exchange`) tracking. Only item searches for now.
- Alerts when a price moves.
- Following a search from a temporary league into Standard.
