# Changelog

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
