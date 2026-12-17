#!/usr/bin/env bash
# From the Seedbox dev shell on Apple Silicon, with Docker or Podman running.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$PWD/target"}
bench_dir="$CARGO_TARGET_DIR/arm64-bench"
measure() {
  "$bench_dir/seedbox-bench" micro --a "$bench_dir/variant.json" \
    --fixtures "$bench_dir/fixtures" "$@"
}
suite=${1:-}
case "$suite" in
  '') ;;
  bench) shift ;;
  rerun) shift; measure "$@"; exit ;;
  applications) feature=application-tests; shift ;;
  long_applications|determinism) feature=long-application-tests; shift ;;
  *) echo "usage: $0 [applications|long_applications|determinism [test names...] | bench|rerun case...]" >&2; exit 1 ;;
esac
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
COPYFILE_DISABLE=1 tar -cf - flake.nix flake.lock nix/filesystem-tools.nix bench/fixtures{,.nix} crates/seedbox-pv-translator \
  harness/acceptance/images/exclusives \
  crates/seedbox-machine/{pv-kernel.nix,guest/kernel,tests/fixtures,src/pv} \
  crates/seedbox-machine/{guest.nix,guest-static-elf.sh,guest-initramfs.py} \
  crates/seedbox-machine/{disk-test-fixtures.nix,pv-test-fixtures.nix,guest/progress/fixtures/cpu-loop.c} |
  "$client" run --rm -i --platform linux/arm64 -e "SUITE=$suite" \
    --mount "type=volume,source=seedbox-nix-${id:0:24},destination=/nix" "$image" sh -ec '
      mkdir /source
      cd /source
      tar -xf -
      export NIX_CONFIG="experimental-features = nix-command flakes
sandbox = false"
      build_guest() { nix build --max-jobs 1 --no-link --print-out-paths -L "path:/source#$1"; }
      translator=$(build_guest machinePvTranslator)
      if [ "$SUITE" = bench ]; then
        fixtures=$(build_guest benchFixtures)
        mkdir -p /result/fixtures /result/assets
        cp "$fixtures"/* /result/fixtures/
        for f in kernel init command-line progress.tar; do cp "$translator/$f" /result/assets/; done
        tar -C /result -cf - .
        exit
      fi
      probe=$(build_guest machinePvBoundary)
      fixtures=$(build_guest machinePvTestFixtures)
      mkdir -p /result/pv/aarch64 /result/sdk/aarch64
      cd /result
      cp "$probe"/* .
      cp "$fixtures/bin/cpu-loop" .
      cp "$translator"/* pv/aarch64/
      printf %s aarch64-darwin >host-system
      tar --format=ustar --mtime=@0 --owner=0 --group=0 --mode=0444 \
        -cf runtime.tar host-system pv/aarch64/*
      gzip -n -1 <runtime.tar > sdk/aarch64/driver-runtime.tar.gz
      tar -cf - --exclude=runtime.tar .
    ' | tar -C "$run" -xf -

if [[ $suite == bench ]]; then
  cargo build --release --locked -p seedbox-bench -p seedbox-machine-pv \
    --features seedbox-machine-pv/arm64-translator --bin seedbox-bench --bin seedbox-pv-worker
  cp "$CARGO_TARGET_DIR/release/seedbox-pv-worker" "$run/worker"
  /usr/bin/codesign --force --sign - --entitlements crates/seedbox-machine/hvf.entitlements.plist "$run/worker"
  mkdir -p "$bench_dir"
  cp -Rf "$run"/{worker,assets,fixtures} "$CARGO_TARGET_DIR/release/seedbox-bench" "$bench_dir/"
  python3 - "$bench_dir" <<'PY'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1]).resolve()
(root / "variant.json").write_text(json.dumps({
    "name": "arm64", "worker": str(root / "worker"), "pv-assets": str(root / "assets"),
}))
PY
  measure "$@"
  exit
fi

cargo test --locked -p seedbox-pv-translator
cargo test --locked -p seedbox-machine-pv --features arm64-translator --lib machine::pv::factory::tests::archive_bytes
cargo build --locked -p seedbox-machine-pv --features arm64-translator --bin seedbox-pv-worker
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

export SEEDBOX_PV_ASSETS="$run/pv/aarch64" SEEDBOX_PV_PROGRESS_FIXTURE="$run/cpu-loop"
cargo test --locked -p seedbox-machine-pv --features arm64-translator --test pv_progress -- \
  --ignored --test-threads 1 --nocapture

if [[ -n "$suite" ]]; then
  # The Docker CLI resolves contexts, but the application tests use the
  # engine API directly. Keep both on the selected local socket.
  if [[ $client == docker && -z ${DOCKER_HOST:-} ]]; then
    endpoint=$(docker context inspect --format '{{.Endpoints.docker.Host}}')
    if [[ $endpoint == unix://* ]]; then export DOCKER_HOST="$endpoint"; fi
  fi
  cargo build --release --locked -p seedbox --features "seedbox-machine-pv/arm64-translator,$feature"
  export SEEDBOX_TEST_CLI="$run/seedbox" SEEDBOX_ASSET_DIR="$run/sdk"
  cp "$CARGO_TARGET_DIR/release/seedbox" "$SEEDBOX_TEST_CLI"
  /usr/bin/codesign --force --sign - --entitlements crates/seedbox-machine/hvf.entitlements.plist "$SEEDBOX_TEST_CLI"
  SEEDBOX_TEST_REPORT_DIR=$(mktemp -d "$CARGO_TARGET_DIR/arm64-application.XXXXXX")
  export SEEDBOX_TEST_REPORT_DIR
  echo "Application reports in $SEEDBOX_TEST_REPORT_DIR"
  cargo test --locked -p seedbox --features "$feature" --test "$suite" -- \
    --test-threads 1 --nocapture --exact "$@" 2>&1 | tee "$run/application-results"
  grep -Eq '^test result: ok\. [1-9][0-9]* passed' "$run/application-results"
fi
