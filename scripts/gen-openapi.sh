#!/usr/bin/env bash
# Regenerate openapi.json from the code. Run it after changing an endpoint or a DTO.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
cargo run --quiet --locked --bin poe-trade-tracker -- openapi > openapi.json.tmp
mv openapi.json.tmp openapi.json
