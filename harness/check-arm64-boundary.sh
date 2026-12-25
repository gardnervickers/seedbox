#!/usr/bin/env bash
# From the Seedbox dev shell on Apple Silicon, with Docker or Podman running.
# The native suite also runs on Linux ARM64 with KVM, which needs neither.
set -euo pipefail
orig_pwd=$PWD
abspath() {
  python3 -c 'import os, sys; print(os.path.normpath(os.path.join(sys.argv[1], sys.argv[2])))' "$orig_pwd" "$1"
}
cd "$(dirname "$0")/.."
if [[ -n ${CARGO_TARGET_DIR:-} ]]; then
  CARGO_TARGET_DIR=$(abspath "$CARGO_TARGET_DIR")
else
  CARGO_TARGET_DIR="$PWD/target"
fi
export CARGO_TARGET_DIR
bench_dir="$CARGO_TARGET_DIR/arm64-bench"
measure() {
  "$bench_dir/seedbox-bench" micro --a "$bench_dir/variant.json" \
    --fixtures "$bench_dir/fixtures" "$@"
}
suite=${1:-}
case "$suite" in
  ''|native|debug)
    if (( $# > 1 )); then
      echo "$suite takes no test filters" >&2
      exit 1
    fi
    if [[ $suite != debug ]]; then
      suite=''
    fi
    ;;
  all|verify)
    shift
    jobs=${SEEDBOX_ARM64_JOBS:-1}
    if [[ ! $jobs =~ ^[1-6]$ ]]; then
      echo "SEEDBOX_ARM64_JOBS must be between 1 and 6" >&2
      exit 1
    fi
    if [[ $suite == verify ]]; then
      if [[ $# == 0 ]]; then
        echo "verify requires a reference ARM64 PV asset directory" >&2
        exit 1
      fi
      reference=$(abspath "$1")
      if [[ ! -f $reference/kernel || ! -f $reference/init || ! -f $reference/progress.tar || ! -f $reference/command-line ]]; then
        echo "verify requires a reference ARM64 PV asset directory" >&2
        exit 1
      fi
      if [[ $reference -ef $bench_dir/assets ]]; then
        echo "the reference must be separate from the candidate bench assets" >&2
        exit 1
      fi
      shift
    elif (( $# )); then
      echo "all takes no test filters" >&2
      exit 1
    fi
    ;;
  bench)
    shift
    if (( $# == 0 )); then
      echo "bench requires at least one case name" >&2
      exit 1
    fi
    ;;
  rerun) shift; measure "$@"; exit ;;
  applications|long_applications|determinism) shift ;;
  *) echo "usage: $0 [native | debug | all | verify reference-dir [case...] | applications|long_applications|determinism [test names...] | bench|rerun case...]" >&2; exit 1 ;;
esac
host=$(uname -sm)
if [[ $host == "Linux aarch64" ]]; then
  if [[ -n $suite ]]; then
    echo "only the native suite runs on Linux ARM64" >&2
    exit 1
  fi
  if [[ ! -r /dev/kvm || ! -w /dev/kvm ]]; then
    echo "the boundary runner requires access to /dev/kvm" >&2
    exit 1
  fi
elif [[ $host != "Darwin arm64" ]]; then
  echo "the boundary runner requires an Apple Silicon HVF or Linux ARM64 KVM host" >&2
  exit 1
fi
run=$(mktemp -d)
trap 'rm -rf "$run"' EXIT

prepare_kvm_guest() {
  local flake translator probe fixtures
  flake=$(bash tools/dev-flake.sh)
  build_guest() { nix build --no-link --print-out-paths -L "$flake#$1"; }
  translator=$(build_guest machinePvAssets)
  probe=$(build_guest machinePvBoundary)
  fixtures=$(build_guest machinePvTestFixtures)
  mkdir -p "$run/pv/aarch64"
  cp --no-preserve=mode "$probe"/* "$fixtures/bin/cpu-loop" "$run/"
  cp --no-preserve=mode "$translator"/* "$run/pv/aarch64/"
}

prepare_hvf_guest() {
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

  echo "Preparing the ARM64 test guest with $client"
  # Share the asset builder's Linux Nix cache.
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
        if [ "$SUITE" = debug ]; then
          translator=$(build_guest machinePvAssetsDebug)
        else
          translator=$(build_guest machinePvAssets)
        fi
        if [ "$SUITE" = bench ] || [ "$SUITE" = verify ]; then
          fixtures=$(build_guest benchFixtures)
          mkdir -p /result/fixtures /result/assets
          cp "$fixtures"/* /result/fixtures/
          for f in kernel init command-line progress.tar mke2fs; do
            if [ -f "$translator/$f" ]; then cp "$translator/$f" /result/assets/; fi
          done
        fi
        if [ "$SUITE" = bench ]; then
          tar -C /result -cf - .
          exit
        fi
        probe=$(build_guest machinePvBoundary)
        fixtures=$(build_guest machinePvTestFixtures)
        mkdir -p /result/pv/aarch64 /result/sdk/aarch64
        cd /result
        cp "$probe"/* .
        if [ "$SUITE" = debug ]; then
          cp "$translator/kernel" ./kernel
        fi
        cp "$fixtures/bin/cpu-loop" .
        cp "$translator"/* pv/aarch64/
        printf %s aarch64-darwin >host-system
        tar --format=ustar --mtime=@0 --owner=0 --group=0 --mode=0444 \
          -cf runtime.tar host-system pv/aarch64/*
        gzip -n -1 <runtime.tar > sdk/aarch64/driver-runtime.tar.gz
        tar -cf - --exclude=runtime.tar .
      ' | tar -C "$run" -xf -
}

if [[ $host == Linux* ]]; then prepare_kvm_guest; else prepare_hvf_guest; fi

prepare_bench() {
  cargo build --release --locked -p seedbox-bench -p seedbox-machine-pv \
    --bin seedbox-bench --bin seedbox-pv-worker
  cp "$CARGO_TARGET_DIR/release/seedbox-pv-worker" "$run/worker"
  /usr/bin/codesign --force --sign - --entitlements crates/seedbox-machine/hvf.entitlements.plist "$run/worker"
  mkdir -p "$bench_dir"
  rm -rf "$bench_dir"/{worker,seedbox-bench,assets,fixtures}
  cp -Rf "$run"/{worker,assets,fixtures} "$CARGO_TARGET_DIR/release/seedbox-bench" "$bench_dir/"
  if [[ $suite == verify && ! -f $reference/mke2fs ]]; then
    rm -f "$bench_dir/assets/mke2fs"
  fi
  python3 - "$bench_dir" "${reference:-}" <<'PY'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1]).resolve()
def variant(file, name, assets):
    (root / file).write_text(json.dumps({
        "name": name, "worker": str(root / "worker"), "pv-assets": str(assets),
    }))
variant("variant.json", "arm64", root / "assets")
if sys.argv[2]:
    variant("reference.json", "reference", pathlib.Path(sys.argv[2]).resolve())
PY
}

if [[ $suite == bench ]]; then
  prepare_bench
  measure "$@"
  exit
fi

cargo test --locked -p seedbox-pv-translator
cargo test --locked -p seedbox-machine-pv --lib machine::pv::factory::tests::archive_bytes
cargo build --locked -p seedbox-machine-pv --bin seedbox-pv-worker
export SEEDBOX_PV_WORKER="$run/worker"
cp "$CARGO_TARGET_DIR/debug/seedbox-pv-worker" "$SEEDBOX_PV_WORKER"
if [[ $host == Darwin* ]]; then
  /usr/bin/codesign --force --sign - --entitlements crates/seedbox-machine/hvf.entitlements.plist "$SEEDBOX_PV_WORKER"
fi
export SEEDBOX_BOUNDARY_KERNEL="$run/kernel" SEEDBOX_BOUNDARY_INIT="$run/init"
export SEEDBOX_BOUNDARY_TEMPLATE="$run/template"
export SEEDBOX_DYNAMIC_ASSETS="$run"
if [[ $suite == debug ]]; then
  export SEEDBOX_BOUNDARY_DEBUG=1
fi
cargo test --locked -p seedbox-machine-pv --lib -- \
  --ignored machine::pv::boundary_tests:: --test-threads 1 --nocapture 2>&1 | tee "$run/results"
# A filter matching zero tests also exits successfully.
grep -q '^BOUNDARY PASS' "$run/results"
grep -q '^DYNAMIC PASS' "$run/results"
if [[ $suite == debug ]] && grep -Ei '(BUG:|KASAN:|UBSAN:|WARNING: CPU:|possible .*lock|sleeping function called from invalid context)' "$run/results"; then
  echo "kernel sanitizer/lockdep diagnostic detected in debug run" >&2
  exit 1
fi

export SEEDBOX_PV_ASSETS="$run/pv/aarch64" SEEDBOX_PV_PROGRESS_FIXTURE="$run/cpu-loop"
cargo test --locked -p seedbox-machine-pv --test pv_progress -- \
  --ignored --test-threads 1 --nocapture 2>&1 | tee "$run/progress-results"
if [[ $suite == debug ]] && grep -Ei '(BUG:|KASAN:|UBSAN:|WARNING: CPU:|possible .*lock|sleeping function called from invalid context)' "$run/progress-results"; then
  echo "kernel sanitizer/lockdep diagnostic detected in pv_progress debug run" >&2
  exit 1
fi

application_suite() {
  local name=$1 jobs=$2
  shift 2
  local log="$SEEDBOX_TEST_REPORT_DIR/$name.log"
  echo "Running $name (test threads = $jobs), logging to $name.log"
  if ! cargo test --locked -p seedbox --features "$feature" --test "$name" -- \
       --test-threads "$jobs" --nocapture --exact "$@" >"$log" 2>&1 ||
     ! grep -E '^test result: ok\. [1-9][0-9]* passed' "$log"; then
    tail -n 40 "$log" >&2
    return 1
  fi
}

all_applications() {
  local jobs=$1 failed=0
  local long_pid='' determinism_pid=''
  # Give the long suite half the slots, rounded up. With only one
  # remaining slot, run determinism and ordinary applications in series.
  local long_jobs=$(( (jobs + 1) / 2 ))
  if (( jobs > 1 )); then
    application_suite long_applications "$long_jobs" &
    long_pid=$!
  else
    application_suite long_applications 1 || failed=1
  fi
  if (( jobs >= 4 )); then
    application_suite determinism "$(( jobs - long_jobs - 1 ))" &
    determinism_pid=$!
  else
    application_suite determinism 1 || failed=1
  fi
  application_suite applications 1 || failed=1
  if [[ -n $long_pid ]]; then wait "$long_pid" || failed=1; fi
  if [[ -n $determinism_pid ]]; then wait "$determinism_pid" || failed=1; fi
  return "$failed"
}

if [[ -n "$suite" && "$suite" != debug ]]; then
  # A focused rerun and the full pass use the same signed CLI build.
  feature=application-tests,long-application-tests
  # The Docker CLI resolves contexts, but the application tests use the
  # engine API directly. Keep both on the selected local socket.
  if [[ $client == docker && -z ${DOCKER_HOST:-} ]]; then
    endpoint=$(docker context inspect --format '{{.Endpoints.docker.Host}}')
    if [[ $endpoint == unix://* ]]; then export DOCKER_HOST="$endpoint"; fi
  fi
  cargo build --release --locked -p seedbox --features "$feature"
  export SEEDBOX_TEST_CLI="$run/seedbox" SEEDBOX_ASSET_DIR="$run/sdk"
  cp "$CARGO_TARGET_DIR/release/seedbox" "$SEEDBOX_TEST_CLI"
  /usr/bin/codesign --force --sign - --entitlements crates/seedbox-machine/hvf.entitlements.plist "$SEEDBOX_TEST_CLI"
  SEEDBOX_TEST_REPORT_DIR=$(mktemp -d "$CARGO_TARGET_DIR/arm64-application.XXXXXX")
  export SEEDBOX_TEST_REPORT_DIR
  report=${SEEDBOX_TEST_REPORT_DIR#"$PWD"/}
  echo "Application reports in $report"
  if [[ $suite == all || $suite == verify ]]; then
    cargo test --locked -p seedbox --features "$feature" --no-run \
      --test applications --test long_applications --test determinism
    all_applications "$jobs"
  else
    application_suite "$suite" 1 "$@"
  fi
fi

if [[ $suite == verify ]]; then
  # Measure only when all guest workers have finished.
  unset SEEDBOX_TEST_CLI SEEDBOX_ASSET_DIR SEEDBOX_PV_WORKER SEEDBOX_PV_ASSETS
  prepare_bench
  "$bench_dir/seedbox-bench" guard g1 --a "$bench_dir/variant.json" --fixtures "$bench_dir/fixtures"
  cargo bench --locked -p seedbox-pv-translator --bench arm64 2>&1 | tee "$SEEDBOX_TEST_REPORT_DIR/host.log"
  if (( $# == 0 )); then set -- indirect getppid-20 go-work; fi
  echo "Comparing with $reference"
  echo "Performance report in $report/paired/report.md"
  "$bench_dir/seedbox-bench" ab --tier p --a "$bench_dir/reference.json" \
    --b "$bench_dir/variant.json" --fixtures "$bench_dir/fixtures" \
    --subject pv/init,pv/kernel,pv/progress.tar --bench "$(IFS=,; echo "$*")" \
    --out "$SEEDBOX_TEST_REPORT_DIR/paired"
fi
