# Print each site (a line "scope=N frame < frame < ...") that no line of
# allow.txt allows; see allow.txt for the rule. With -v unused=FILE, write
# to FILE the allow.txt lines other than `P` that no site used: a stale
# line allows a site that may come back unseen.
# Usage: awk [-v unused=FILE] -f unlisted.awk allow.txt sites
function trim(s) { sub(/^[ \t]+/, "", s); sub(/[ \t]+$/, "", s); return s }
NR == FNR {
  sub(/#.*/, "")
  if ($0 ~ /^[ \t]*$/) next
  class = $1
  frame = trim(substr($0, index($0, class) + length(class)))
  if (class == "P") pass[frame] = 1
  else if (class == "T") anywhere[frame] = 1
  else at[frame] = 1
  # A P line allows nothing by itself, so only the others can be stale.
  if (class != "P") line[frame] = class " " frame
  next
}
{
  stack = $0
  sub(/^scope=[0-9]+ /, "", stack)
  gsub(/::\{closure#[0-9]+\}/, "", stack)
  n = split(stack, f, " < ")
  # Generic arguments say who called, not what reads: `under::<...>` is
  # `under`.
  for (i = 1; i <= n; i++) sub(/::<.*>$/, "", f[i])
  ok = 0
  for (i = 1; i <= n; i++) if (f[i] in anywhere) { ok = 1; used[f[i]] = 1; break }
  if (!ok) {
    for (i = 1; i <= n && (f[i] in pass); i++) used[f[i]] = 1
    if (i <= n && (f[i] in at)) { ok = 1; used[f[i]] = 1 }
  }
  if (!ok) print
}
END {
  if (unused != "") {
    printf "" > unused
    for (fr in line) if (!(fr in used)) print line[fr] > unused
  }
}
