#!/usr/bin/env bash
# Build a Leep release directory (ADR 0120): for each target it can build,
# a checksummed archive holding `leep` and `leep-mcp`, then a manifest that
# `install.sh`, `install.ps1` and `leep upgrade` read.
#
#   scripts/release.sh [--out DIR] [--target TRIPLE]... [--source LABEL] [--glibc VERSION]
#                      [--manifest-only]
#
# Layout written under DIR (default: dist):
#   DIR/manifest.json                      latest; archive URLs relative to it
#   DIR/install.sh, DIR/install.ps1        the installers
#   DIR/VERSION/manifest.json              this release, pinned
#   DIR/VERSION/leep-VERSION-TARGET.tar.gz one per target
#   DIR/VERSION/SHA256SUMS                 for people checking by hand
#
# Targets default to this machine's (`rustc -vV` host). A target whose
# toolchain is missing is skipped with a warning, so one script serves every
# build machine: CI jobs each build their own target into a copy of DIR,
# copy the archives into one DIR/VERSION, then run with --manifest-only to
# write the manifests over every archive present.
#
# Linux `*-gnu` builds run only on a C library at least as new as the one
# they were linked against. With `cargo zigbuild` (cargo-zigbuild and zig on
# PATH) they are linked against glibc --glibc (default 2.28: Debian 10,
# Ubuntu 20.04, RHEL 8 and newer); without it, against the build machine's
# own glibc, with a warning naming that floor.
#
# Binaries are labelled for `--version` and `leep upgrade` with
# LEEP_BUILD_SOURCE (--source, else $LEEP_BUILD_SOURCE, else the git commit
# when run in a git checkout), LEEP_BUILD_DATE (UTC today) and
# LEEP_BUILD_TARGET. Never touches the network beyond what cargo needs.
set -euo pipefail

cd "$(dirname "$0")/.."

out=dist
targets=()
source_label="${LEEP_BUILD_SOURCE:-}"
manifest_only=0
glibc=2.28
while [ $# -gt 0 ]; do
  case "$1" in
    --out) out="$2"; shift 2 ;;
    --target) targets+=("$2"); shift 2 ;;
    --source) source_label="$2"; shift 2 ;;
    --glibc) glibc="$2"; shift 2 ;;
    --manifest-only) manifest_only=1; shift ;;
    -h|--help) sed -n '2,32p' "$0"; exit 0 ;;
    *) echo "release.sh: unknown argument $1 (see --help)" >&2; exit 2 ;;
  esac
done

version=$(sed -n '/^\[workspace.package\]/,/^\[/{s/^version *= *"\(.*\)"/\1/p;}' Cargo.toml | head -1)
case "$version" in
  [0-9]*.[0-9]*.[0-9]*) ;;
  *) echo "release.sh: cannot read the workspace version from Cargo.toml" >&2; exit 1 ;;
esac
if [ -z "$source_label" ] && git rev-parse --git-dir >/dev/null 2>&1; then
  source_label=$(git rev-parse --short=12 HEAD)
fi
date_label=$(date -u +%Y-%m-%d)

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1
  fi
}

file_size() { wc -c <"$1" | tr -d ' '; }

rel="$out/$version"
mkdir -p "$rel"

if [ "$manifest_only" = 0 ]; then
  if [ ${#targets[@]} -eq 0 ]; then
    targets=("$(rustc -vV | sed -n 's/^host: //p')")
  fi
  built=0
  for t in "${targets[@]}"; do
    case "$t" in *windows*) exe=.exe ;; *) exe= ;; esac
    if ! rustup target list --installed 2>/dev/null | grep -qx "$t" \
        && [ "$t" != "$(rustc -vV | sed -n 's/^host: //p')" ]; then
      echo "release.sh: skipping $t: its Rust target is not installed (rustup target add $t)" >&2
      continue
    fi
    build=(cargo build --release --locked --target "$t")
    case "$t" in
      *-linux-gnu*)
        if cargo zigbuild --help >/dev/null 2>&1 && command -v zig >/dev/null 2>&1; then
          build=(cargo zigbuild --release --locked --target "$t.$glibc")
          echo "release.sh: $t links against glibc $glibc (cargo zigbuild)" >&2
        else
          echo "release.sh: warning: no cargo zigbuild; $t will need glibc $(ldd --version 2>/dev/null | sed -n '1s/.* //p') or newer" >&2
        fi ;;
    esac
    echo "release.sh: building $version for $t" >&2
    if ! LEEP_BUILD_SOURCE="$source_label" LEEP_BUILD_DATE="$date_label" LEEP_BUILD_TARGET="$t" \
        "${build[@]}" -p leep-cli -p leep-mcp --bins; then
      echo "release.sh: skipping $t: the build failed (cross linker or C toolchain missing?)" >&2
      continue
    fi
    name="leep-$version-$t"
    stage=$(mktemp -d)
    mkdir "$stage/$name"
    for b in leep leep-mcp; do
      cp "target/$t/release/$b$exe" "$stage/$name/$b$exe"
    done
    cp LICENSE README.md "$stage/$name/"
    # COPYFILE_DISABLE keeps macOS tar from adding ._ files.
    (cd "$stage" && COPYFILE_DISABLE=1 tar -czf "$name.tar.gz" "$name")
    mv "$stage/$name.tar.gz" "$rel/"
    rm -rf "$stage"
    built=$((built + 1))
  done
  if [ "$built" = 0 ]; then
    echo "release.sh: no target could be built" >&2
    exit 1
  fi
fi

# Manifests over every archive of this version present. One target per line:
# install.sh reads it without a JSON parser.
archives=$(cd "$rel" && ls leep-"$version"-*.tar.gz 2>/dev/null | sort || true)
if [ -z "$archives" ]; then
  echo "release.sh: no archives in $rel" >&2
  exit 1
fi
write_manifest() { # $1: file, $2: URL prefix of the archives
  {
    printf '{\n  "schema": 1,\n  "version": "%s",\n' "$version"
    [ -n "$source_label" ] && printf '  "source": "%s",\n' "$source_label"
    printf '  "date": "%s",\n  "targets": {\n' "$date_label"
    local n=0 total
    total=$(echo "$archives" | wc -l | tr -d ' ')
    for a in $archives; do
      n=$((n + 1))
      t=${a#leep-"$version"-}; t=${t%.tar.gz}
      sep=,; [ "$n" = "$total" ] && sep=
      printf '    "%s": {"url": "%s%s", "sha256": "%s", "size": %s}%s\n' \
        "$t" "$2" "$a" "$(sha256 "$rel/$a")" "$(file_size "$rel/$a")" "$sep"
    done
    printf '  }\n}\n'
  } >"$1"
}
write_manifest "$rel/manifest.json" ""
write_manifest "$out/manifest.json" "$version/"
(cd "$rel" && for a in $archives; do printf '%s  %s\n' "$(sha256 "$a")" "$a"; done) >"$rel/SHA256SUMS"
cp scripts/install.sh scripts/install.ps1 "$out/"
echo "release.sh: wrote $out/manifest.json for $version:" >&2
sed 's/^/  /' "$rel/SHA256SUMS" >&2
