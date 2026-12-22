#!/usr/bin/env bash
# The one live check ADR 0001 asks for, before the PoE1 adapter is trusted.
# Makes 5 requests (4 if POE1_LEAGUE is set, which skips the league list; 2
# without a PoE2 link), spaced PACE seconds apart (default 12, far inside
# 5 searches per 10s), and stops at the first non-200 answer or
# any rate-limit restriction. No login, no cookie. Run it only with the
# owner's approval:  scripts/live-probe.sh OUT_DIR [POE2_LINK]
#
# OUT_DIR holds raw responses with seller account names: keep it outside the
# repository, and never commit or publish it.
#
# The 8 requests of ADR 0001's live check: this script's run (6, one search
# being run again after a 400) and 2 by hand for the mixed-currency check.
#
# Needs curl, jq, gzip and base64. Raw headers and bodies go to OUT_DIR; the
# facts the ADRs list as unverified are printed.
set -euo pipefail

OUT=${1:?usage: live-probe.sh OUT_DIR [POE2_LINK]}
POE2_LINK=${2:-}
PACE=${PACE:-12}
BASE=https://www.pathofexile.com
# Leave TRADE_CONTACT unset to send no contact at all.
UA="poe-trade-tracker-probe/0.1${TRADE_CONTACT:+ (contact: $TRADE_CONTACT)}"
mkdir -p "$OUT"
sent=0

# call NAME METHOD URL [JSON_BODY]: writes NAME.headers and NAME.body.
call() {
  local name=$1 method=$2 url=$3 body=${4:-}
  [ "$sent" -gt 0 ] && sleep "$PACE"
  sent=$((sent + 1))
  local args=(-sS -A "$UA" -X "$method" -D "$OUT/$name.headers" -o "$OUT/$name.body" -w '%{http_code}')
  [ -n "$body" ] && args+=(-H 'Content-Type: application/json' --data "$body")
  local status
  status=$(curl "${args[@]}" "$url")
  echo "[$sent] $method $url -> $status"
  if [ "$status" != 200 ]; then
    echo "stopping: not 200 (see $OUT/$name.headers)" >&2
    exit 1
  fi
  # A restriction is seconds restricted, the third number of a state value.
  if tr -d '\r' <"$OUT/$name.headers" | grep -iE '^x-rate-limit-[a-z]+-state:' | cut -d: -f2- |
    tr ',' '\n' | awk -F: '$3 + 0 > 0 { found = 1 } END { exit !found }'; then
    echo "stopping: a rate-limit restriction is in force" >&2
    exit 1
  fi
}

policy() { # NAME: policy, rules and values of a response
  tr -d '\r' <"$OUT/$1.headers" | grep -iE '^x-rate-limit-' | sed 's/^/    /'
}

b64url_decode() { # gzip+base64url (no padding) to JSON on stdout
  local s=${1//-/+}
  s=${s//_//}
  while [ $((${#s} % 4)) -ne 0 ]; do s="$s="; done
  printf '%s' "$s" | base64 -d | gzip -dc
}

if [ -z "${POE1_LEAGUE:-}" ]; then
  echo "== leagues (PoE1)"
  call leagues1 GET "$BASE/api/trade/data/leagues"
  jq -r '.result[] | "    \(.id)\t\(.text // "")"' "$OUT/leagues1.body" | head -20
  POE1_LEAGUE=$(jq -r '[.result[] | select(.id | test("Standard|Hardcore|SSF|Ruthless|HC|Solo") | not)][0].id' "$OUT/leagues1.body")
fi
echo "PoE1 league used: $POE1_LEAGUE"

# PoE2: the owner's link, canonicalised the way the service does it.
if [ -n "$POE2_LINK" ]; then
  P2_LEAGUE=$(printf '%s' "$POE2_LINK" | sed -E 's#.*/trade2/search/poe2/([^/]+)/.*#\1#')
  P2_ID=$(printf '%s' "$POE2_LINK" | sed -E 's#.*/trade2/search/poe2/[^/]+/([^/?#]+).*#\1#')
  P2_QUERY=$(b64url_decode "$P2_ID")
  P2_BODY=$(jq -c '(if has("query") then .query else . end) | del(.sort) | .status = {"option":"securable"} | {query: ., sort: {price: "asc"}}' <<<"$P2_QUERY")
  P2_LEAGUE_DECODED=$(printf '%b' "${P2_LEAGUE//%/\\x}")
  echo "== PoE2 search in $P2_LEAGUE_DECODED"
  call search2 POST "$BASE/api/trade2/search/poe2/$P2_LEAGUE" "$P2_BODY"
  jq -c '{id, total, first_ids: .result[:3]}' "$OUT/search2.body"
  policy search2
  IDS=$(jq -r '.result[:10] | join(",")' "$OUT/search2.body")
  QID=$(jq -r .id "$OUT/search2.body")
  call fetch2 GET "$BASE/api/trade2/fetch/$IDS?query=$QID"
  policy fetch2
  echo "-- PoE2 fetch shape (first listing, seller name hidden)"
  jq '.result[0] | {id, item_id: .item.id, indexed: .listing.indexed, account_keys: (.listing.account | keys), price: .listing.price}' "$OUT/fetch2.body"
  echo "-- PoE2 listings in returned order (price asc)"
  jq -r '.result[] | "    \(.listing.price.amount) \(.listing.price.currency)"' "$OUT/fetch2.body"
fi

echo "== PoE1 search in $POE1_LEAGUE (securable)"
P1_BODY='{"query":{"status":{"option":"securable"},"type":"Simple Robe","name":"Tabula Rasa"},"sort":{"price":"asc"}}'
call search1 POST "$BASE/api/trade/search/$(jq -rn --arg l "$POE1_LEAGUE" '$l|@uri')" "$P1_BODY"
jq -c '{id, total, first_ids: .result[:3]}' "$OUT/search1.body"
policy search1
P1_ID=$(jq -r .id "$OUT/search1.body")
echo "-- is the PoE1 search id a gzip+base64url query?"
if b64url_decode "$P1_ID" >"$OUT/search1.id-decoded" 2>/dev/null && jq -e . "$OUT/search1.id-decoded" >/dev/null 2>&1; then
  echo "    yes; decoded query:"
  jq -c . "$OUT/search1.id-decoded" | sed 's/^/    /'
  echo "    equals what we sent (ignoring sort)?"
  if [ "$(jq -cS 'if has("query") then .query else . end | del(.sort)' "$OUT/search1.id-decoded")" = "$(jq -cS '.query' <<<"$P1_BODY")" ]; then echo "    yes"; else echo "    NO, differs"; fi
else
  echo "    no: the id is $P1_ID"
fi
IDS1=$(jq -r '.result[:10] | join(",")' "$OUT/search1.body")
call fetch1 GET "$BASE/api/trade/fetch/$IDS1?query=$P1_ID"
policy fetch1
echo "-- PoE1 fetch shape (first listing)"
jq '.result[0] | {id, item_id: .item.id, indexed: .listing.indexed, account_keys: (.listing.account | keys), price: .listing.price}' "$OUT/fetch1.body"
echo "-- PoE1 listings in returned order"
jq -r '.result[] | "    \(.listing.price.amount) \(.listing.price.currency)"' "$OUT/fetch1.body"

echo "== policies seen (are search and fetch, and the two realms, the same?)"
for n in search2 fetch2 search1 fetch1; do
  [ -f "$OUT/$n.headers" ] && printf '    %-8s %s\n' "$n" "$(tr -d '\r' <"$OUT/$n.headers" | grep -i '^x-rate-limit-policy' | cut -d' ' -f2)"
done
echo "requests made: $sent"
