#!/usr/bin/env bash
# Fails if the alert rules in deploy/prometheus/leep-alerts.yml and the
# runbooks in docs/RUNBOOKS.md ("## <AlertName>") do not match one to one, if a
# rule's runbook_url does not point at its own section, if a link into
# RUNBOOKS.md (or out of it, into the other docs) names a heading that does not
# exist, if a doc carries its own copy of the rules (they live only in the
# file), or if a doc sends lands to one instance without the submits, which land
# too (ADR 0150). It also fails if it finds no alerts or no sections at all (a
# changed layout would otherwise pass with nothing checked), and if the
# "## Alert index" table in RUNBOOKS.md does not have exactly one row per
# alert, linking to its section, with the rule's severity. That severity is
# read from the `severity:` line in each rule's block, without PyYAML, so the
# index is checked the same way everywhere. When python3 with PyYAML is
# available it also checks that the rules parse and every rule has a severity,
# a summary and a runbook_url; when promtool is on the PATH, it runs
# `promtool check rules` on the file and `promtool test rules` on the tests
# beside it.
set -euo pipefail

cd "$(dirname "$0")/.."

RULES=deploy/prometheus/leep-alerts.yml
RB=docs/RUNBOOKS.md
status=0

fail() {
  echo "error: $*" >&2
  status=1
}

[ -f "$RULES" ] || { echo "error: $RULES not found" >&2; exit 2; }
[ -f "$RB" ] || { echo "error: $RB not found" >&2; exit 2; }

rules=$(cat "$RULES")
if [ -z "$rules" ]; then
  echo "error: $RULES is empty" >&2
  exit 2
fi

# A rule pasted back into a doc would drift from the file unchecked.
while IFS= read -r f; do
  fail "$f has a copy of an alert rule; the rules live only in $RULES"
done < <(grep -lE '^[[:space:]]*-[[:space:]]+alert:[[:space:]]*Leep' README.md CONTRIBUTING.md docs/*.md 2>/dev/null || true)

# A balancer rule for /v1/land alone lets every submit go around it.
for f in docs/*.md; do
  awk -v RS= -v f="$f" '/\/v1\/land/ && /to[ \n]+(one|a[ \n]+single)[ \n]+instance/ && !/\/v1\/submit/ {
    print f ": " substr($0, 1, 80); bad = 1 } END { exit bad }' "$f" >&2 ||
    fail "$f sends POST /v1/land to one instance but not POST /v1/submit"
done

alerts=$(printf '%s\n' "$rules" | sed -nE 's/^[[:space:]]*-[[:space:]]+alert:[[:space:]]*([A-Za-z0-9_]+)[[:space:]]*(#.*)?$/\1/p')
sections=$(sed -nE 's/^## (Leep[A-Za-z0-9]*)[[:space:]]*$/\1/p' "$RB")
# Every uncommented `alert:` key must be in the one shape read above, so a
# rule written another way (quoted, in braces) fails rather than going unchecked.
while IFS= read -r line; do
  text=${line#*:}
  fail "$RULES line ${line%%:*} has an alert the check cannot read (write it '- alert: Name'): ${text#"${text%%[![:space:]]*}"}"
done < <(printf '%s\n' "$rules" | grep -nE '(^[[:space:]]*(-[[:space:]]+)?|[{,][[:space:]]*)alert:' |
  grep -vE '^[0-9]+:[[:space:]]*#' |
  grep -vE '^[0-9]+:[[:space:]]*-[[:space:]]+alert:[[:space:]]*[A-Za-z0-9_]+[[:space:]]*(#.*)?$' || true)
[ -n "$alerts" ] || fail "found no '- alert: <Name>' lines in $RULES"
[ -n "$sections" ] || fail "found no '## Leep<Name>' sections in $RB"
urls=$(printf '%s\n' "$rules" | grep -E '^[[:space:]]*runbook_url:' | grep -oE 'RUNBOOKS\.md#[A-Za-z0-9_-]+' | sed 's/^RUNBOOKS\.md#//' || true)

# grep -q exits at its first match; fed by a pipe, that can kill the writer
# with SIGPIPE, and pipefail then reports the match as a miss. Here-strings
# have no writer to kill.
dups() { sort | uniq -d; }

for d in $(printf '%s\n' "$alerts" | dups); do fail "alert $d is defined twice in $RULES"; done
for d in $(printf '%s\n' "$sections" | dups); do fail "$RB has two '## $d' sections"; done

while read -r name; do
  [ -n "$name" ] || continue
  grep -qx "$name" <<<"$sections" ||
    fail "alert $name in $RULES has no '## $name' section in $RB"
  lower=$(printf '%s' "$name" | tr 'A-Z' 'a-z')
  grep -qx "$lower" <<<"$urls" ||
    fail "alert $name has no runbook_url ending in RUNBOOKS.md#$lower"
done <<<"$alerts"

while read -r name; do
  [ -n "$name" ] || continue
  grep -qx "$name" <<<"$alerts" ||
    fail "$RB has a '## $name' section but $RULES has no such alert"
done <<<"$sections"

# The alert index: one row per alert, `| [Name](#name) | page or ticket | ... |`.
# "name severity" per rule, from the first uncommented `severity:` key in its
# block (at the start of a line or after `{` or `,`, so not inside a summary),
# its value optionally quoted.
severities=$(printf '%s\n' "$rules" | awk -v q="\"'" '
  BEGIN { key = "(^|[{,])[ \t]*severity:[ \t]*[" q "]?[A-Za-z]+" }
  /^[[:space:]]*-[[:space:]]+alert:/ { name = $0; sub(/.*alert:[[:space:]]*/, "", name); sub(/[^A-Za-z0-9_].*/, "", name); next }
  name != "" && !/^[[:space:]]*#/ && match($0, key) {
    sev = substr($0, RSTART, RLENGTH); sub(/.*severity:[ \t]*/, "", sev); gsub("[" q "]", "", sev)
    print name, sev; name = "" }')
index_rows=$(awk '
  /^## / { inside = ($0 ~ /^## Alert index[[:space:]]*$/); if (inside) found = 1; next }
  inside && /^\|/ && !/^\|[[:space:]]*Alert[[:space:]]*\|/ && !/^\|[-:| ]+$/ {
    n = split($0, c, "|"); a = c[2]; s = c[3]
    gsub(/^[[:space:]]+|[[:space:]]+$/, "", a); gsub(/^[[:space:]]+|[[:space:]]+$/, "", s)
    print a "\t" s }
  END { if (!found) print "NO-INDEX" }' "$RB")
if [ "$index_rows" = NO-INDEX ]; then
  fail "$RB has no '## Alert index' section"
  index_rows=
elif [ -z "$index_rows" ]; then
  fail "the alert index in $RB has no rows"
fi
row_names=
while IFS=$'\t' read -r cell sev; do
  [ -n "$cell" ] || continue
  if ! [[ "$cell" =~ ^\[([A-Za-z0-9_]+)\]\(#([A-Za-z0-9_-]+)\)$ ]]; then
    fail "alert index row '$cell' in $RB is not '[AlertName](#alertname)'"
    continue
  fi
  name=${BASH_REMATCH[1]} anchor=${BASH_REMATCH[2]}
  row_names+="$name"$'\n'
  if ! grep -qx "$name" <<<"$alerts"; then
    fail "alert index row $name in $RB names no alert in $RULES"
    continue
  fi
  lower=$(printf '%s' "$name" | tr 'A-Z' 'a-z')
  [ "$anchor" = "$lower" ] ||
    fail "alert index row $name in $RB links to #$anchor, not #$lower"
  want=$(awk -v n="$name" '$1 == n { print $2; exit }' <<<"$severities")
  if [ -z "$want" ]; then
    fail "alert $name in $RULES has no severity label"
  elif [ "$sev" != "$want" ]; then
    fail "alert index row $name in $RB says '$sev', but its rule's severity is '$want'"
  fi
done <<<"$index_rows"
while read -r name; do
  [ -n "$name" ] || continue
  n=$(grep -cx "$name" <<<"$row_names" || true)
  if [ "$n" -eq 0 ]; then
    [ -z "$index_rows" ] || fail "alert $name in $RULES has no row in the alert index in $RB"
  elif [ "$n" -gt 1 ]; then
    fail "alert $name has $n rows in the alert index in $RB"
  fi
done <<<"$alerts"

alert_slugs=$(printf '%s\n' "$alerts" | tr 'A-Z' 'a-z')
while read -r u; do
  [ -n "$u" ] || continue
  grep -qx "$u" <<<"$alert_slugs" ||
    fail "runbook_url anchor #$u in $RULES matches no alert"
done <<<"$urls"

# GitHub's heading anchors: lower case, punctuation dropped, spaces to hyphens.
slugs() {
  sed -nE 's/^#{1,6}[[:space:]]+(.*[^[:space:]])[[:space:]]*$/\1/p' "$1" |
    tr 'A-Z' 'a-z' | sed -E 's/[^a-z0-9 _-]//g; s/ /-/g'
}

# Links into RUNBOOKS.md from anywhere, and from RUNBOOKS.md into other docs.
check_link() { # file target-file anchor
  grep -qx "$3" <<<"$(slugs "$2")" || fail "$1 links to $2#$3, which is not a heading there"
}
rb_slugs=$(slugs "$RB")
while IFS= read -r f; do
  while read -r a; do
    [ -n "$a" ] || continue
    grep -qx "$a" <<<"$rb_slugs" || fail "$f links to RUNBOOKS.md#$a, which is not a heading there"
  done < <(grep -oE 'RUNBOOKS\.md#[A-Za-z0-9_-]+' "$f" | sed 's/^RUNBOOKS\.md#//' | sort -u)
done < <(ls README.md CONTRIBUTING.md docs/*.md 2>/dev/null | grep -v "^$RB$")
while read -r a; do
  [ -n "$a" ] || continue
  grep -qx "$a" <<<"$rb_slugs" || fail "$RB links to #$a, which is not a heading in $RB"
done < <(grep -oE '\]\(#[A-Za-z0-9_-]+\)' "$RB" | sed -E 's/^\]\(#//; s/\)$//' | sort -u)
while read -r doc a; do
  [ -n "$a" ] || continue
  [ -f "docs/$doc" ] || { fail "$RB links to docs/$doc, which does not exist"; continue; }
  check_link "$RB" "docs/$doc" "$a"
done < <(grep -oE '\]\([A-Z]+\.md#[A-Za-z0-9_-]+\)' "$RB" | sed -E 's/^\]\(//; s/\)$//; s/#/ /' | sort -u)

if python3 -I -c 'import yaml' 2>/dev/null; then
  printf '%s\n' "$rules" | python3 -I -c '
import sys, yaml
try:
    doc = yaml.safe_load(sys.stdin)
except yaml.YAMLError as e:
    print(f"error: deploy/prometheus/leep-alerts.yml is not valid YAML: {e}", file=sys.stderr)
    sys.exit(1)
bad = []
seen = set()
rules = [r for g in (doc or {}).get("groups", []) for r in g.get("rules", [])]
if not rules:
    bad.append("no groups/rules found")
for r in rules:
    name = r.get("alert", "?")
    if name in seen:
        bad.append(f"{name}: defined twice")
    seen.add(name)
    if not str(r.get("expr", "")).strip():
        bad.append(f"{name}: no expr")
    sev = (r.get("labels") or {}).get("severity")
    if sev not in ("page", "ticket"):
        bad.append(f"{name}: labels.severity must be page or ticket, not {sev!r}")
    ann = r.get("annotations") or {}
    if not ann.get("summary"):
        bad.append(f"{name}: no annotations.summary")
    url = str(ann.get("runbook_url", ""))
    if not url.endswith("RUNBOOKS.md#" + name.lower()):
        bad.append(f"{name}: runbook_url must end in RUNBOOKS.md#{name.lower()}")
for b in bad:
    print(f"error: {b}", file=sys.stderr)
sys.exit(1 if bad else 0)
' || status=1
  yaml_note="rules parsed"
else
  yaml_note="rules not parsed (python3 with PyYAML not available)"
fi

if command -v promtool >/dev/null 2>&1; then
  out=$(promtool check rules "$RULES" 2>&1) || { printf '%s\n' "$out" >&2; fail "promtool check rules $RULES failed"; }
  tests=${RULES%.yml}.test.yml
  out=$(promtool test rules "$tests" 2>&1) || { printf '%s\n' "$out" >&2; fail "promtool test rules $tests failed"; }
  yaml_note="$yaml_note; promtool check rules and test rules passed"
fi

if [ "$status" -eq 0 ]; then
  echo "ok: $(printf '%s\n' "$alerts" | grep -c .) alerts, each with a runbook, runbook_url, index row and valid links; $yaml_note"
fi
exit "$status"
