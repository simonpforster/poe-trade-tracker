# Shared helpers for git hooks. Sourced, not executed.

step() {
  local name="$1"; shift
  local start=$SECONDS
  printf '→ %s… ' "$name" >&2
  if output="$("$@" 2>&1)"; then
    printf 'ok (%ss)\n' "$((SECONDS - start))" >&2
  else
    printf 'FAILED\n\n%s\n\n' "$output" >&2
    exit 1
  fi
}
