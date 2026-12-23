#!/usr/bin/env bash
# Build greppy for Linux as one static file with the browser inside: it needs no
# library, no Git, no font and no particular C library on the machine it runs on.
#
#   platform/linux/build-static.sh [cargo options for greppy, default --features cpu]
#
# Result: target/<triple>/release/greppy, and the browser alone at
# crates/web-runtime/target/<triple>/release/web-runtime.
set -euo pipefail
cd "$(dirname "$0")/../.."

target=${GREPPY_STATIC_TARGET:-$(rustc -vV | sed -n 's/^host: //p')}
flags_name="CARGO_TARGET_$(echo "$target" | tr 'a-z-' 'A-Z_')_RUSTFLAGS"
# getrandom looks for its system call with dlsym, which finds nothing in a static
# program; it would then open /dev/urandom, which the browser's sandbox refuses.
if [ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]; then
  # A build host's own flags win over the variable below, so ours join them.
  export CARGO_ENCODED_RUSTFLAGS+=$'\x1f-Ctarget-feature=+crt-static\x1f--cfg=getrandom_backend="linux_getrandom"'
else
  export "$flags_name=-C target-feature=+crt-static --cfg getrandom_backend=\"linux_getrandom\""
fi

web_target=${GREPPY_STATIC_WEB_TARGET_DIR:-$PWD/crates/web-runtime/target}
CARGO_TARGET_DIR="$web_target" cargo build --locked --release --target "$target" \
  --manifest-path crates/web-runtime/Cargo.toml --package web-runtime --bin web-runtime
web="$web_target/$target/release/web-runtime"
strip -o "$web.stripped" "$web"

if [ $# -eq 0 ]; then
  set -- --features cpu
fi
GREPPY_EMBED_WEB_RUNTIME="$web.stripped" \
  cargo build --locked --release --target "$target" -p greppy --bin greppy \
  -p greppy-workspace-provider --bin greppy-workspace-provider "$@"

for program in greppy greppy-workspace-provider; do
  file="${CARGO_TARGET_DIR:-target}/$target/release/$program"
  if readelf -d "$file" 2>/dev/null | grep -q NEEDED; then
    echo "$file still needs shared libraries" >&2
    exit 1
  fi
done
