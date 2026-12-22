#!/usr/bin/env bash
# Validate a commit message (or PR title) against Conventional Commits.
#   scripts/check-commit-msg.sh <file>      # check the first line of a file
#   scripts/check-commit-msg.sh -m "<msg>"  # check a string
set -euo pipefail

if [[ "${1:-}" == "-m" ]]; then
  subject="${2:-}"
else
  subject="$(head -n1 "${1:?usage: check-commit-msg.sh <file> | -m <msg>}")"
fi

types='feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert'
pattern="^(${types})(\([a-z0-9._/-]+\))?!?: [^ ].*$"

# Commits git itself generates are allowed through.
if [[ "$subject" =~ ^(Merge |Revert \"|fixup! |squash! |amend! ) ]]; then
  exit 0
fi

if [[ ! "$subject" =~ $pattern ]]; then
  cat >&2 <<MSG
✗ Not a Conventional Commit: "$subject"

  Expected: <type>(<optional scope>)<optional !>: <description>
  Types:    ${types//|/, }
  Example:  feat(scheduler): run searches on an interval
MSG
  exit 1
fi

if (( ${#subject} > 100 )); then
  echo "✗ Subject is ${#subject} characters; keep it to 100 or fewer." >&2
  exit 1
fi
