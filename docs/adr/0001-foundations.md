# ADR 0001: Foundations of poe-trade-tracker

## Status

Accepted, except where a section is marked **Open**. The decisions were made by the project owner on 2026-12-22. Storage is ADR 0002; the budget policy and the REST API are ADR 0003.

## Context

poe-trade-tracker is a public service that records the listing prices of Path of Exile trade searches over time and serves them through a REST API and a chart-heavy web UI. It grows out of the sibling project poe-queue (`../poe-queue`), which prices queue entries from their trade link and keeps a small history (poe-queue ADRs 0011, 0012, 0015, 0016). That code works, but it is one app's side feature, limited to PoE2 and to the links of open queue entries.

Facts from poe-queue that shape this ADR (read from its ADRs, checked 2026-12-22):

- The trade site's search endpoint allowed 5 searches per 10s, 15 per minute and 30 per 5 minutes per IP when poe-queue ADR 0011 was tested. The limits arrive in `X-Rate-Limit-*` headers and "can change at any time" (GGG developer docs). 30 per 300s is about **360 searches an hour**, and the numbers below are derived from that, not from GGG guidance.
- A search id on trade2 is the `query` object, gzipped and base64url-encoded without padding. There is no saved-search lookup (404), and the website page is behind a Cloudflare challenge (poe-queue ADR 0012).
- The trade endpoints are not in GGG's developer docs. Using them depends on tolerance, not permission (poe-queue ADR 0015).

## Decision

### 1. One gateway to the trade site

poe-trade-tracker becomes the **only client of the trade site**. poe-queue will later be proxied through it: it registers its entries' links and reads prices and history over the REST API (ADR 0003) instead of searching itself.

Why: two apps sharing one IP would split the same rate-limit budget without knowing about each other. One queue in front of the site, owned by one process, keeps us under the limits by construction (poe-queue ADR 0015).

Until poe-queue switches, both run side by side. They must not share an IP during that time, or the first to run out of budget starves the other. That is a rollout constraint, not a design one.

### 2. Code is copied, not shared

The trade client, the rate limiter, the FIFO request queue (poe-queue ADR 0015) and the trade link parsing are **copied** from poe-queue into this repo now. No shared crate. poe-queue may delete its copy once it is proxied. Copying keeps the two release cycles apart and avoids designing a shared API before this one is stable. The cost is two copies until poe-queue lets go; fixes must be ported by hand meanwhile.

### 3. Both realms

PoE1 and PoE2. **Realm is part of every key**: search identity, league, currency rates, API paths. Endpoints differ by realm (`/api/trade/*` for PoE1, `/api/trade2/*` for PoE2, see "PoE1 search ids" below). One rate-limit queue serves both, because the budget is per IP, not per realm.

### 4. Instant buyout only

Every query is forced to `status: {"option": "securable"}` **before it is hashed or sent**. In-person trade data is never collected, so it never appears in a snapshot, a chart or a dump.

Fake cheap listings can't survive on instant buyout: they get bought. So no outlier filtering is needed for that reason, and the headline price stays what poe-queue uses: the **median of the 5 cheapest** listings after conversion. The raw listings are kept (below), so a different statistic can be computed later without searching again.

### 5. Canonical search identity

A search is identified by its query, not by its URL. Registration does this:

1. Take the id from the link (or accept a query object directly, see "PoE1 search ids").
2. Decode it (base64url, gunzip, capped at 64 KiB, must be a JSON object; poe-queue ADR 0012).
3. Normalise: set `status` to `securable`, drop `sort`, sort all object keys recursively. Array order is kept, because it can matter (stat groups).
4. Hash `realm \0 league \0 canon_version \0 canonical JSON` with SHA-256 (NUL-separated, so the fields can't run together). The first 16 bytes, in hex, are the search's public id; the full hash is stored but not exposed.
5. Store the canonical query once.

Different URLs for the same search (`/live`, a query string, a differently ordered key, a `sort` change) collapse to one tracked search. Registering it again is a no-op that returns the existing search.

Normalisation is versioned (`canon_version` column): if the rules ever change, old hashes stay valid and new registrations get the new rules. Two searches that differ only by a rule we forgot to normalise are tracked twice. That wastes budget but gives wrong data to nobody.

Leagues are matched case-sensitively as the site spells them, after percent-decoding.

### 6. Raw listings are kept

Each snapshot keeps **at least the 10 cheapest** listings (one fetch page): amount and currency as listed, listing id, indexed (listed) time, item id and the **seller account name**. Prices are stored as listed and converted when read (ADR 0002), so a better rate source can be applied to old points under a new rates version.

Seller names are stored, "just in case", but they are **kept out of the public API and out of the dumps** unless the owner decides otherwise. Republishing sellers in bulk is a GDPR and ToS concern, and a seller name is personal data. Storing them still needs a retention rule; that is **Open**: propose deleting the seller column from listings older than a league's end plus 90 days, or never, owner to decide.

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

## League lifecycle

Leagues are discovered, not configured.

- **Detect start:** read the league list from the site. The authoritative source is the trade site's leagues data; poe-queue already reads league names from PoE2 Scout (poe-queue ADR 0003). The adapter polls once an hour (a non-trade, non-rate-limited source where possible, so it costs no budget) and records each league with its realm, `first_seen` and `ended_at`. **To check before building:** which endpoint lists PoE1 and PoE2 leagues without spending trade budget; I did not verify one.
- **Detect end:** a league ends when it disappears from the list or is flagged ended (the exact signal needs checking against a real league end, **Open**). Temporary leagues turn into Standard at their end; the service doesn't follow a search across that move. Standard and Hardcore (permanent leagues) never end; they get no archive, only the normal budget.
- **On end:** mark the league `ended`, stop refreshing all of its searches (a search in an ended league is dormant for ever), keep reading allowed.
- **Archive:** export the league's history to Parquet on R2 (ADR 0002), then, after a grace period (default 30 days, so people can still chart it from the live DB), move it out of the live database. Charts of archived leagues are served from the Parquet export (read through DuckDB or a pre-rendered summary; the mechanism is decided when it is built, ADR 0002 lists the options).
- **Leagues that start mid-flight** (a new league with no history): registering a search for a league we don't know yet triggers the league-list poll once; if it is still unknown the registration is refused ("unknown league").

## PoE1 search ids

poe-queue ADR 0012 noted that PoE1's trade site used short opaque server-side ids (e.g. `Ab3LSL5Fq`) that can't be decoded. Research on 2026-12-22 (community docs and sources only, no requests to the trade site):

- poedb's wiki page "Official Trade Search" ([poedb.tw/API:Trade](https://poedb.tw/API%3ATrade)) documents only `POST` (or `GET ?q=`) `https://www.pathofexile.com/api/trade/search/{league}` and `GET .../api/trade/fetch/{id,id,...}?query={id}`. It has no call that turns a short id back into a query. A search engine summary suggested one existed; the page itself doesn't say so. I treat resolution of short ids as **not possible**.
- A community issue ([rodgons/poe-tracker #66](https://github.com/rodgons/poe-tracker/issues/66), opened 2026-11-25) says that **since PoE1 patch 3.29.3b (2026-09-04)** the PoE1 URL is `https://www.pathofexile.com/trade/search/{league}/{base64url-nopad(gzip(query JSON))}`, the same encoding as trade2, and that the search API returns that string as the id. It says the old `?q=` form is being phased out. It is one third-party source. I have **not** verified it against the live site, and it doesn't say whether pre-patch short ids still work in the browser.
- PoE1 equivalents of the trade2 endpoints, by path: `/api/trade/search/{league}`, `/api/trade/fetch/{ids}?query={id}`, `/api/trade/exchange/{league}` (the same shape as trade2's, on the PoE1 prefix). `/api/trade/data/items|stats|static` I know from memory of the site, not from a source I read.

Decision (made by the coordinator on 2026-12-22; the owner may overrule it):

1. PoE1 links are parsed with the same rules as trade2, with the path prefix `trade/search/{league}/{id}` instead of `trade2/search/poe2/{league}/{id}`.
2. An id that doesn't decode (a legacy short id) is refused at registration with a clear message. It is **never** sent to the site to be resolved.
3. Registration also accepts a **query object** directly (JSON in the request body), for either realm. It goes through the same canonicalisation, so it dedupes with link-based registrations. This is the way for anything we can't decode, and what an API client like poe-queue would use if it already holds the query.

**Open, one check before the PoE1 adapter is built:** one live request, at the normal rate, to confirm that a PoE1 search returns a gzip id that decodes to the submitted query, and that `/api/trade/*` has the headers and shapes assumed above. A live lookup per registration (to resolve short ids) is not part of the decision: no endpoint is known for it.

## Terms of Use risk

poe-queue ADR 0015's section applies in full and is not repeated: the trade endpoints are not in GGG's docs, the docs call reverse-engineering endpoints a Terms of Use breach (section 7i), applications that send too many invalid requests get restricted, and frequent violations get access revoked. The owner accepted this risk for poe-queue.

What a public service changes:

- **Visibility.** A public site that lists trade prices is easier for GGG to notice than a private queue. The risk is higher than it was for poe-queue.
- **Blast radius.** A ban or restriction of our IP stops every search. Once poe-queue is proxied, it stops poe-queue's prices too. The gateway is a single point of failure for both.
- **Demand-driven load.** Anonymous users can ask us to track searches. Every limit that keeps one person from spending the whole budget (ADR 0003) is also a ToS safeguard.
- **Republished data.** We republish prices and, in the dumps, listings. GGG's terms about reusing site data haven't been checked by me and **should be read by the owner**. The seller-names rule (decision 6) is part of this.
- **Mitigations:** one queue, the live headers as the only source of limits, a safety margin (poe-queue's `TRADE_RATE_MARGIN`), never retrying on 4xx, a User-Agent with a contact (`TRADE_CONTACT`), and a switch that pauses all trade requests while the service keeps serving stored data. History survives a ban of the IP; that is one reason the data is replicated off the machine.
- **Multi-IP scraping to get more budget is ruled out** (ADR 0002, Context). It would be evading the limits, and it would make a ban far more likely.
- **Open:** the OAuth client id and User-Agent form (poe-queue ADR 0015, undecided there); new applications couldn't be registered when that ADR was written.

## Consequences

- Prices for any search, in both realms, are available to anyone, and poe-queue can drop its own trade code.
- Capacity is the scarce resource, about 360 searches an hour for everything (ADR 0003 deals with how to share it). The service can't promise fresh data for every search anyone registers.
- Everything is public, so there is nothing private to protect, and nothing to personalise server-side.
- Two copies of the trade client exist until poe-queue lets go of its own.
- A search the site later rejects (an unknown stat after a patch) goes `expired` and stops being refreshed, as in poe-queue ADR 0016.

## Not done

- Authentication of any kind. The gateway is open and limited per IP (ADR 0003). A service token for poe-queue is proposed there and **Open**.
- PoE1 currency exchange (`/api/trade/exchange`) tracking. Only item searches for now.
- Alerts when a price moves.
- Following a search from a temporary league into Standard.
