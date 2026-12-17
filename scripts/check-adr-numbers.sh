#!/usr/bin/env bash
# Fails if two ADRs share a number. ADR files differ by title
# (docs/adr/NNNN-title.md), so two changes that each add "the next ADR"
# never touch the same path and nothing at land time notices; this does.
#
#   scripts/check-adr-numbers.sh              check docs/adr in this tree
#   scripts/check-adr-numbers.sh --refs BASE  also check against the ADRs that
#                                             other review refs add over BASE
#   scripts/check-adr-numbers.sh --next [BASE]  print only the next free number
#                                             (BASE defaults to main)
#
# The tree check: every ADR is named NNNN-<title>.md (four digits, then a
# lowercase kebab title), no two share NNNN, and each starts with the line
# "# NNNN. Title" with its own number. It needs only bash, and CI and
# `cargo test` run it.
#
# `--refs BASE` (for example `--refs main`) asks the Leep server, with the
# `leep` CLI and jq, which ADRs each `review/*` ref adds over BASE, and fails
# if one of them has the number of an ADR in this tree under another name.
# Run it before landing a change that adds an ADR: it catches the clash while
# both changes are still in review, before the second reaches BASE. The
# working copy's own target ref is skipped, and so is a ref BASE already
# contains: its ADRs landed, and one that was renumbered since is no clash.
# After a squash BASE does not contain the ref, so an ADR also counts as
# landed when this tree has it under another number with the same text below
# the heading. Clashes between two other refs
# are printed as warnings; they are for those refs to settle. It ends with the
# next number no tree has taken: use it for a new ADR.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dir="$root/docs/adr"
base=""
case "${1:-}" in
  "") ;;
  --next)
    [ $# -le 2 ] || { echo "usage: $0 --next [BASE]" >&2; exit 2; }
    # Clashes do not matter for the number, so only a run without one fails.
    out="$("${BASH_SOURCE[0]}" --refs "${2:-main}" 2>&1)" || true
    next="$(sed -n 's/^next free ADR number: //p' <<<"$out")"
    [ -n "$next" ] || { printf '%s\n' "$out" >&2; exit 1; }
    echo "$next"
    exit 0
    ;;
  --refs)
    base="${2:-}"
    if [ -z "$base" ] || [ $# -ne 2 ]; then
      echo "usage: $0 [--refs BASE]" >&2
      exit 2
    fi
    ;;
  *)
    echo "usage: $0 [--refs BASE]" >&2
    exit 2
    ;;
esac

[ -d "$dir" ] || { echo "error: docs/adr not found" >&2; exit 2; }

status=0
fail() {
  echo "error: $*" >&2
  status=1
}

# number<TAB>file name, for every ADR in the tree.
local_adrs="$(mktemp)"
trap 'rm -f "$local_adrs"' EXIT
while IFS= read -r -d '' f; do
  name="$(basename "$f")"
  [ "$name" = README.md ] && continue
  if ! [[ "$name" =~ ^([0-9]{4})-[a-z0-9][a-z0-9-]*\.md$ ]]; then
    fail "docs/adr/$name: name must be NNNN-<lowercase-kebab-title>.md"
    continue
  fi
  n="${BASH_REMATCH[1]}"
  first="$(head -n 1 "$f")"
  if [[ "$first" != "# $n. "?* ]]; then
    fail "docs/adr/$name: first line must be '# $n. Title', not '$first'"
  fi
  printf '%s\t%s\n' "$n" "$name" >>"$local_adrs"
done < <(find "$dir" -maxdepth 1 -type f -print0 | LC_ALL=C sort -z)

for n in $(cut -f1 "$local_adrs" | sort | uniq -d); do
  fail "ADR $n is used more than once: $(awk -F'\t' -v n="$n" '$1 == n { printf "%s ", $2 }' "$local_adrs")(renumber the newer one to the next free number and fix the links to it)"
done

count="$(grep -c . "$local_adrs" || true)"
if [ "$status" -ne 0 ] || [ -z "$base" ]; then
  [ "$status" -eq 0 ] && echo "ok: $count ADRs, numbers unique"
  exit "$status"
fi

# --refs BASE: the ADRs other review refs add over BASE.
for tool in leep jq; do
  command -v "$tool" >/dev/null 2>&1 || { echo "error: --refs needs $tool on the PATH" >&2; exit 2; }
done
mine="$(cd "$root" && leep --json status 2>/dev/null | jq -r '.target_ref // empty')" || mine=""
# ref<TAB>head, for every review ref.
refs="$(cd "$root" && leep --json refs | jq -r '.refs | to_entries[] | [.key, .value] | @tsv' | { grep '^review/' || true; } | LC_ALL=C sort -u)" || {
  echo "error: could not list refs (leep --json refs)" >&2
  exit 3
}
# One diff per ref, eight at a time: each is a server round trip.
work="$(mktemp -d)"
trap 'rm -rf "$local_adrs" "$work"' EXIT
# Every changeset in BASE's history: a ref whose head is one has landed.
if ! (cd "$root" && leep --json log --oneline -n 1000000 "$base" 2>/dev/null | jq -r '.entries[].id') >"$work/landed"; then
  echo "warning: could not read the history of $base; refs already in it are checked too" >&2
  : >"$work/landed"
fi
i=0
# BASE first, against this tree's base: an ADR landed since the last sync
# takes its number too.
while IFS=$'\t' read -r ref head; do
  [ -n "$ref" ] || continue
  from="$base"
  if [ "$ref" = "$base" ]; then
    from=@
  elif [ "$ref" = "$mine" ] || grep -qxF -- "$head" "$work/landed"; then
    continue
  fi
  i=$((i + 1))
  (
    # jq writes the tabs and takes the ref as data: no sed, whose `\t` in a
    # replacement is GNU-only, and no ref name spliced into a program.
    if out="$(cd "$root" && leep --json diff "$from" "$ref" 2>/dev/null |
      jq -r --arg ref "$ref" '.entries[]
        | select(.old == null and .new != null) | .new.path
        | select(test("^docs/adr/[0-9]{4}-[^/]*\\.md$")) | ltrimstr("docs/adr/")
        | [.[0:4], ., $ref] | @tsv')"; then
      printf '%s\n' "$out" | { grep . || true; } >"$work/$i.ok"
    else
      echo "warning: could not diff $from $ref; skipped" >&2
    fi
  ) &
  if [ $((i % 8)) -eq 0 ]; then wait; fi
done <<<"$base"$'\t'$'\n'"$refs"
wait
checked="$(find "$work" -name '*.ok' ! -name 1.ok | wc -l | tr -d ' ')"
# number<TAB>file name<TAB>ref, for every ADR another ref adds.
# Sorted, so the output does not depend on which diff finished first.
theirs="$(find "$work" -name '*.ok' -exec cat {} + 2>/dev/null | LC_ALL=C sort -t "$(printf '\t')" -k3,3 -k1,2 || true)"

# Whether this tree has REF's ADR under another number: same title, and the
# same text below the heading, which holds the number.
renumbered() { # file name, ref
  local f text
  for f in "$dir"/[0-9][0-9][0-9][0-9]-"${1#*-}"; do
    [ -f "$f" ] || continue
    text="$(cd "$root" && leep cat "$2" "docs/adr/$1" 2>/dev/null)" || return 1
    if [ "$(tail -n +2 <<<"$text")" = "$(tail -n +2 "$f")" ]; then return 0; fi
  done
  return 1
}

while IFS=$'\t' read -r n name ref; do
  [ -n "$n" ] || continue
  if grep -qxF "$n"$'\t'"$name" "$local_adrs"; then
    continue # the same ADR: this tree has that ref's change, or the other way round
  fi
  if clash="$(awk -F'\t' -v n="$n" '$1 == n { print $2; exit }' "$local_adrs")" && [ -n "$clash" ]; then
    if renumbered "$name" "$ref"; then continue; fi
    fail "ADR $n: this tree has docs/adr/$clash, and $ref adds docs/adr/$name; whichever lands on $base second must renumber"
  fi
done <<<"$theirs"

dups="$(printf '%s' "$theirs" | awk -F'\t' 'NF == 3 { k = $1 "\t" $2; if (!(k in seen)) { seen[k] = 1; c[$1]++; r[$1] = r[$1] " " $3 ":" $2 } } END { for (n in c) if (c[n] > 1) print n "\t" r[n] }' | LC_ALL=C sort)"
while IFS=$'\t' read -r n which; do
  [ -n "$n" ] || continue
  echo "warning: ADR $n is added by more than one other ref:$which" >&2
done <<<"$dups"

# The next number no tree has taken, for whoever is about to write an ADR.
top="$( { cut -f1 "$local_adrs"; printf '%s\n' "$theirs" | cut -f1; } | grep -E '^[0-9]{4}$' | sort -n | tail -n 1)"
next="$(printf '%04d' $((10#${top:-0} + 1)))"
if [ "$status" -eq 0 ]; then
  echo "ok: $count ADRs, numbers unique, none clashing with the ADRs $checked review ref(s) add over $base"
fi
echo "next free ADR number: $next"
exit "$status"
