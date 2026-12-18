# Print each site (a line "scope=N frame < frame < ...") that no line of
# allow.txt allows; see allow.txt for the rule.
# Usage: awk -f unlisted.awk allow.txt sites
function trim(s) { sub(/^[ \t]+/, "", s); sub(/[ \t]+$/, "", s); return s }
NR == FNR {
  sub(/#.*/, "")
  if ($0 ~ /^[ \t]*$/) next
  class = $1
  frame = trim(substr($0, index($0, class) + length(class)))
  if (class == "P") pass[frame] = 1
  else if (class == "T" || class == "D") anywhere[frame] = 1
  else at[frame] = 1
  next
}
{
  stack = $0
  sub(/^scope=[0-9]+ /, "", stack)
  gsub(/::\{closure#[0-9]+\}/, "", stack)
  n = split(stack, f, " < ")
  ok = 0
  for (i = 1; i <= n; i++) if (f[i] in anywhere) { ok = 1; break }
  if (!ok) {
    for (i = 1; i <= n && (f[i] in pass); i++) {}
    ok = i <= n && (f[i] in at)
  }
  if (!ok) print
}
