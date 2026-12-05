#!/usr/bin/env bash
# Peak memory of each pass that reads a large namespace (reconcile, the purge of deleted objects,
# GC, the used-chunk look, efficiency, df), each in its own process, on a made-up namespace.
# Environment: OBJECTS=1080000, DEAD=90 (percent deleted), PASSES="reconcile purge gc used
# efficiency df", DATA=dir to build in and keep (default: a temporary one).
# Usage: profile-metadata-memory.sh   (compare builds with scripts/ab.sh -g MiB)
set -euo pipefail
cd "$(dirname "$0")/.."
OBJECTS=${OBJECTS:-1080000}; DEAD=${DEAD:-90}
PASSES=${PASSES:-reconcile purge gc used efficiency df}
cargo build -q --release -p startfs-core --example metadata_memory
bin=${CARGO_TARGET_DIR:-target}/release/examples/metadata_memory
data=${DATA:-}
if [ -z "$data" ]; then
  data=$(mktemp -d -p "$HOME/.cache" sfmm.XXXXXX)
  trap 'rm -rf "$data"' EXIT
fi
[ -d "$data/made" ] || "$bin" make "$data/made" "$OBJECTS" "$DEAD"
for pass in $PASSES; do
  rm -rf "$data/copy"
  cp -r "$data/made" "$data/copy"
  "$bin" run "$data/copy" "$pass"
done
rm -rf "$data/copy"
