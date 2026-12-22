#!/usr/bin/env bash
# Pack the static greppy as the archive that runs on every x86-64 Linux:
#   platform/linux/package-static.sh GREPPY PROVIDER greppy-linux-static-x86_64.tar.gz
#
# `greppy` alone is enough. The provider beside it only speeds up workspaces, for
# machines on which `greppy workspace setup` can use FUSE.
set -euo pipefail
[ $# -eq 3 ] || { echo "usage: $0 GREPPY PROVIDER OUTPUT.tar.gz" >&2; exit 64; }
root=$(cd "$(dirname "$0")/../.." && pwd)
[ ! -e "$3" ] || { echo "refusing to replace existing output: $3" >&2; exit 73; }

for program in "$1" "$2"; do
  [ -x "$program" ] || { echo "not executable: $program" >&2; exit 66; }
  if readelf -d "$program" 2>/dev/null | grep -q NEEDED; then
    echo "$program needs shared libraries; build it with platform/linux/build-static.sh" >&2
    exit 65
  fi
done

work=$(mktemp -d "$(dirname "$3")/.greppy-static.XXXXXX")
trap 'rm -rf "$work"' EXIT
folder=$work/greppy-linux-static-x86_64
mkdir -p "$folder/licenses"
install -m 0755 "$1" "$folder/greppy"
install -m 0755 "$2" "$folder/greppy-workspace-provider"
install -m 0644 "$root"/{LICENSE,THIRD_PARTY.md,README.md,CHANGELOG.md} "$folder/"
for license in "$root"/licenses/*; do
  case "$(basename "$license")" in
    WINFSP-*|RIFT-*) ;;
    *) install -m 0644 "$license" "$folder/licenses/" ;;
  esac
done
# ustar, because `greppy update` reads the archive itself.
tar --format=ustar --owner=0 --group=0 --numeric-owner --sort=name \
  -C "$work" -cf - greppy-linux-static-x86_64 | gzip -1 > "$3"
