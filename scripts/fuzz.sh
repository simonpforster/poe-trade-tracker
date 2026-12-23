#!/usr/bin/env bash
# Fuzz the untrusted-input parsers with cargo-fuzz (libFuzzer). Needs cargo-fuzz
# (`cargo install cargo-fuzz --locked`); the nightly toolchain comes from fuzz/rust-toolchain.toml.
#
#   scripts/fuzz.sh run [target|all] [seconds]   fuzz on a scratch copy of the corpus (default 60 s)
#   scripts/fuzz.sh promote [target|all]         merge what the scratch corpus found into fuzz/corpus
#   scripts/fuzz.sh list                         the targets
#   scripts/fuzz.sh replay                       replay the committed corpus on stable (cargo test)
#
# Crashes land in fuzz/artifacts/<target>/ (git-ignored). Turn one into a regression unit test in the
# owning crate, fix it, then add the input to fuzz/corpus/<target>/.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
work=${FUZZ_WORK:-$root/fuzz/target/work}
# A prebuilt (musl) cargo-fuzz would default to a musl target, which sanitizers cannot use.
host=$(rustc -vV | sed -n 's/^host: //p')
targets=(trade_link canonical trade_response items_response rate_limit_headers scout client_ip cursor service_input http_request track_form)

# The longest input worth trying for each target.
max_len() {
    case $1 in
        trade_link | canonical | trade_response | items_response | scout) echo 70000 ;;
        client_ip | cursor | service_input) echo 1024 ;;
        *) echo 4096 ;;
    esac
}

pick() {
    if [[ ${1:-all} == all ]]; then
        printf '%s\n' "${targets[@]}"
    elif printf '%s\n' "${targets[@]}" | grep -qx -- "$1"; then
        echo "$1"
    else
        echo "unknown target '$1'; one of: ${targets[*]}" >&2
        exit 2
    fi
}

cmd=${1:-run}
shift || true
cd "$root/fuzz"
case $cmd in
    list) printf '%s\n' "${targets[@]}" ;;
    replay)
        cd "$root"
        cargo test --workspace --lib the_corpus_passes
        ;;
    run)
        seconds=${2:-60}
        picked=$(pick "${1:-all}")
        for t in $picked; do
            mkdir -p "$work/$t"
            for seed in corpus/"$t"/*; do
                [[ -e $work/$t/${seed##*/} ]] || cp "$seed" "$work/$t"/
            done
            echo "== $t ($seconds s)"
            cargo fuzz run --target "$host" "$t" "$work/$t" -- -max_total_time="$seconds" -timeout=20 \
                -rss_limit_mb=2048 -max_len="$(max_len "$t")" -print_final_stats=1
        done
        ;;
    promote)
        picked=$(pick "${1:-all}")
        for t in $picked; do
            [[ -d $work/$t ]] || continue
            echo "== $t"
            cargo fuzz run --target "$host" "$t" corpus/"$t" "$work/$t" -- -merge=1 -max_len="$(max_len "$t")"
        done
        ;;
    *)
        sed -n '2,12p' "$0"
        exit 2
        ;;
esac
