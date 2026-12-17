#!/usr/bin/env bash
# From the Seedbox dev shell on Apple Silicon, with Docker or Podman running.
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ $(uname -sm) != "Darwin arm64" ]]; then
  echo "the boundary runner requires an Apple Silicon HVF host" >&2
  exit 1
fi
client=${SEEDBOX_ASSET_BUILDER:-}
if [[ -z "$client" ]]; then
  for candidate in podman docker; do
    if "$candidate" info >/dev/null 2>&1; then client=$candidate; break; fi
  done
fi
if [[ -z "$client" ]]; then
  echo "start Podman or Docker to build the ARM64 boundary guest" >&2
  exit 1
fi

run=$(mktemp -d)
trap 'rm -rf "$run"' EXIT
# Share the asset builder's Linux Nix cache. The guest decoder and kernel
# probe build without the application runtime or its vendor tree.
image=docker.io/nixos/nix:latest
"$client" image inspect "$image" >/dev/null 2>&1 || "$client" pull --platform linux/arm64 "$image"
id=$("$client" image inspect "$image" --format '{{.Id}}')
id=${id#sha256:}
COPYFILE_DISABLE=1 tar -cf - flake.nix flake.lock crates/seedbox-pv-translator \
  harness/acceptance/images/exclusives \
  crates/seedbox-machine/tests/fixtures/pv-dynamic*.{S,c} \
  crates/seedbox-machine/{pv-kernel.nix,guest/kernel,tests/fixtures/pv-boundary.S} |
  "$client" run --rm -i --platform linux/arm64 \
    --mount "type=volume,source=seedbox-nix-${id:0:24},destination=/nix" "$image" sh -ec '
      mkdir /source
      cd /source
      tar -xf -
      export NIX_CONFIG="experimental-features = nix-command flakes
sandbox = false"
      out=$(nix build --max-jobs 1 --no-link --print-out-paths -L path:/source#machinePvBoundary)
      tar -C "$out" -cf - kernel init template supervisor app epoch overlap consume discard fault fault-pair mappings jit-pages
    ' | tar -C "$run" -xf -

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$PWD/target"}
cargo test --locked -p seedbox-pv-translator
cargo build --locked -p seedbox-machine-pv --bin seedbox-pv-worker
export SEEDBOX_PV_WORKER="$run/worker"
cp "$CARGO_TARGET_DIR/debug/seedbox-pv-worker" "$SEEDBOX_PV_WORKER"
/usr/bin/codesign --force --sign - --entitlements crates/seedbox-machine/hvf.entitlements.plist "$SEEDBOX_PV_WORKER"
export SEEDBOX_BOUNDARY_KERNEL="$run/kernel" SEEDBOX_BOUNDARY_INIT="$run/init"
export SEEDBOX_BOUNDARY_TEMPLATE="$run/template"
export SEEDBOX_DYNAMIC_ASSETS="$run"
cargo test --locked -p seedbox-machine-pv --lib -- \
  --ignored machine::pv::boundary_tests:: --test-threads 1 --nocapture 2>&1 | tee "$run/results"
# A filter matching zero tests also exits successfully.
grep -q '^BOUNDARY PASS' "$run/results"
grep -q '^DYNAMIC PASS' "$run/results"
