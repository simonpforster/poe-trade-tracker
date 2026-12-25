# Changelog

## [0.3.0](https://github.com/simonpforster/poe-trade-tracker/compare/v0.2.0...v0.3.0) (2026-12-25)


### ⚠ BREAKING CHANGES

* **api:** GET /api/v1/item-types is gone (404 route-not-found), as is the item-types-not-ready problem type. ITEM_TYPES_SYNC_ENABLED and ITEM_TYPES_SYNC_SECS are no longer read. API version 1.12.0.
* **scheduler:** API 1.11.0 removes browse sort=popular and the status stretch_factor, share_per_hour and demand_per_hour fields.
* **scheduler:** the `tier` values `15m` and `1h` are no longer returned.

### Features

* **api:** add GET /api/v1/item-types ([#26](https://github.com/simonpforster/poe-trade-tracker/issues/26)) ([b0f4cf5](https://github.com/simonpforster/poe-trade-tracker/commit/b0f4cf5f0bbaf4838ed2f11fa156e86c77930033))
* **api:** add item details to prices ([#28](https://github.com/simonpforster/poe-trade-tracker/issues/28)) ([6db9e71](https://github.com/simonpforster/poe-trade-tracker/commit/6db9e71d24d8ab94cc2979b6fc95b7601360cd02))
* **api:** add POST /searches/batch for service tokens ([#24](https://github.com/simonpforster/poe-trade-tracker/issues/24)) ([d27600a](https://github.com/simonpforster/poe-trade-tracker/commit/d27600a92dd0542be7024437730e9ca686bf83bf))
* **api:** remove GET /api/v1/item-types and the item-types sync ([#37](https://github.com/simonpforster/poe-trade-tracker/issues/37)) ([dcc7920](https://github.com/simonpforster/poe-trade-tracker/commit/dcc792044de45da07026da9daa42000e762b2d93))
* **api:** report unknown ids from POST /views; state the public-site purpose ([#29](https://github.com/simonpforster/poe-trade-tracker/issues/29)) ([865cbaf](https://github.com/simonpforster/poe-trade-tracker/commit/865cbafb3d26cbb398fa243295729c17ebd4d745))
* **pages:** collapse the track form's game and league fields ([#39](https://github.com/simonpforster/poe-trade-tracker/issues/39)) ([80e5ecc](https://github.com/simonpforster/poe-trade-tracker/commit/80e5ecca9965a91d1c6edeb26badacf153ed3740))
* **pages:** show the cheapest item's icon on tiles, browse rows and the compare legend ([#38](https://github.com/simonpforster/poe-trade-tracker/issues/38)) ([ba44523](https://github.com/simonpforster/poe-trade-tracker/commit/ba44523d0afe10243cc5ad870e92e15ff2d7c0ef))
* **scheduler:** never refresh a search more often than every 3 hours ([#30](https://github.com/simonpforster/poe-trade-tracker/issues/30)) ([47fd43b](https://github.com/simonpforster/poe-trade-tracker/commit/47fd43bea02a6f50bf5b73d901bac35f582ec8e1))
* **scheduler:** refresh by recency of viewing, throttled by the trade queue ([#36](https://github.com/simonpforster/poe-trade-tracker/issues/36)) ([082a22f](https://github.com/simonpforster/poe-trade-tracker/commit/082a22fe23def8d90ee2c906dcff03d10aa81d68))
* **trade:** add a circuit breaker for the trade site ([#31](https://github.com/simonpforster/poe-trade-tracker/issues/31)) ([b5b7f0f](https://github.com/simonpforster/poe-trade-tracker/commit/b5b7f0f56328ce408b10130b51b04c36ca8d4609))


### Bug Fixes

* **api:** follow HTTP standards across the API ([#27](https://github.com/simonpforster/poe-trade-tracker/issues/27)) ([95231a9](https://github.com/simonpforster/poe-trade-tracker/commit/95231a974c9cd465b03b97ab31920da5582c1467))
* **pages:** check the track form's origin by Sec-Fetch-Site, send Referrer-Policy same-origin ([#40](https://github.com/simonpforster/poe-trade-tracker/issues/40)) ([356397e](https://github.com/simonpforster/poe-trade-tracker/commit/356397ed752a08bcab2e674097b6c325d1e077f1))

## [0.2.0](https://github.com/simonpforster/poe-trade-tracker/compare/v0.1.0...v0.2.0) (2026-12-23)


### ⚠ BREAKING CHANGES

* **api:** an Authorization header on POST /api/v1/searches that is not a known bearer token is now a 401 instead of anonymous.

### Features

* add storage, repositories and the pricing use case ([#7](https://github.com/simonpforster/poe-trade-tracker/issues/7)) ([813ccf7](https://github.com/simonpforster/poe-trade-tracker/commit/813ccf7d7f8ca7aa26584cff8db20bdbfb3e3a93))
* add the trade gateway: search identity, trade client, rate limiter and queue ([#5](https://github.com/simonpforster/poe-trade-tracker/issues/5)) ([2384b9b](https://github.com/simonpforster/poe-trade-tracker/commit/2384b9bd82fbe16d2249b691d76010eeffadb7d4))
* **api:** add REST API v1 with a generated OpenAPI spec ([#9](https://github.com/simonpforster/poe-trade-tracker/issues/9)) ([7564528](https://github.com/simonpforster/poe-trade-tracker/commit/756452868f3c40c58d0123c9293bcea1b6d31ced))
* **api:** add service tokens, delegated views and keepalives ([7192619](https://github.com/simonpforster/poe-trade-tracker/commit/71926197d06da3c45b00257160c4d2a8a69e1d9f))
* **api:** add service tokens, delegated views and keepalives for poe-queue ([#20](https://github.com/simonpforster/poe-trade-tracker/issues/20)) ([7192619](https://github.com/simonpforster/poe-trade-tracker/commit/71926197d06da3c45b00257160c4d2a8a69e1d9f))
* **api:** let the interactive lane use what the scheduler leaves unused ([#23](https://github.com/simonpforster/poe-trade-tracker/issues/23)) ([1378b2a](https://github.com/simonpforster/poe-trade-tracker/commit/1378b2a574afa93cf54d2c63be4f1c0ae40677f3))
* **api:** serve operational status at GET /api/v1/status ([#19](https://github.com/simonpforster/poe-trade-tracker/issues/19)) ([bccc5bb](https://github.com/simonpforster/poe-trade-tracker/commit/bccc5bbc661a7779bbd8fd6ad40e025581bc990e))
* **chart:** server-rendered svg charts with demo page ([#6](https://github.com/simonpforster/poe-trade-tracker/issues/6)) ([412dea9](https://github.com/simonpforster/poe-trade-tracker/commit/412dea901ad6e12eced2052cbc92968f30782cc0))
* **deploy:** add production compose with litestream replication to R2 ([#10](https://github.com/simonpforster/poe-trade-tracker/issues/10)) ([5ca7f5b](https://github.com/simonpforster/poe-trade-tracker/commit/5ca7f5be937a9a82be37c4ecc69978f6d83a79e0))
* **rates:** add currency rate source with PoE2 Scout client and in-memory cache ([#3](https://github.com/simonpforster/poe-trade-tracker/issues/3)) ([b853fa3](https://github.com/simonpforster/poe-trade-tracker/commit/b853fa3e78e0dc83403ae89cd72e43d4b6c65eb8))
* **scheduler:** add the scheduler, demand flush, no_rates fill and league sync jobs ([#8](https://github.com/simonpforster/poe-trade-tracker/issues/8)) ([913a2cc](https://github.com/simonpforster/poe-trade-tracker/commit/913a2cc128093a48baf91004b56befe14a0cb6a6))
* **web:** add the chart-led web UI: watch list, search, compare, browse and track ([#12](https://github.com/simonpforster/poe-trade-tracker/issues/12)) ([bbc4d4b](https://github.com/simonpforster/poe-trade-tracker/commit/bbc4d4b3e90c3b1a708217ea840ca7864b3142e6))
* **web:** show currency as icons, divine first with base below one divine ([#22](https://github.com/simonpforster/poe-trade-tracker/issues/22)) ([df34768](https://github.com/simonpforster/poe-trade-tracker/commit/df3476821513ac239dfed153c15b0b82963bf02a))


### Bug Fixes

* **api:** don't repeat the request in problem details ([#21](https://github.com/simonpforster/poe-trade-tracker/issues/21)) ([a027a13](https://github.com/simonpforster/poe-trade-tracker/commit/a027a132021f202fa2db252a1315f307f293c8b5))
* **deploy:** use the docker-compose dependabot ecosystem ([#11](https://github.com/simonpforster/poe-trade-tracker/issues/11)) ([ea62ec8](https://github.com/simonpforster/poe-trade-tracker/commit/ea62ec80dfeacebaaab59c0db7b2c9b7fb211662))
