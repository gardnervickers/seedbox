#!/usr/bin/env bash
# Inside nix develop on a Linux x86-64 host with KVM.
set -euo pipefail
cd "$(dirname "$0")/.."
suite=${1:-native}
case "$suite" in
  native|all) if (( $# > 1 )); then echo "$suite takes no filters" >&2; exit 1; fi ;;
  applications|long_applications|determinism) shift ;;
  *) echo "usage: $0 [native | all | applications|long_applications|determinism [TEST...]]" >&2; exit 1 ;;
esac
if [[ $(uname -sm) != "Linux x86_64" || ! -r /dev/kvm || ! -w /dev/kvm ]]; then
  echo "AMD64 boundary tests require Linux x86-64 with access to /dev/kvm" >&2
  exit 1
fi
CARGO_TARGET_DIR=$(realpath -m "${CARGO_TARGET_DIR:-"$PWD/target"}")
export CARGO_TARGET_DIR
flake=$(bash tools/dev-flake.sh)
build_guest() { nix build --no-link --print-out-paths -L "$flake#$1"; }
assets=$(build_guest machinePvTranslator)
probe=$(build_guest machinePvBoundary)
fixtures=$(build_guest machinePvTestFixtures)

cargo test --locked -p seedbox-pv-translator
cargo test --locked -p seedbox-machine-pv --features pv-translator --lib machine::pv::factory::tests
cargo build --locked --release -p seedbox-machine-pv --features pv-translator --bin seedbox-pv-worker
export SEEDBOX_PV_WORKER="$CARGO_TARGET_DIR/release/seedbox-pv-worker"
export SEEDBOX_PV_ASSETS="$assets" SEEDBOX_PV_PROGRESS_FIXTURE="$fixtures/bin/cpu-loop"
export SEEDBOX_BOUNDARY_KERNEL="$assets/kernel" SEEDBOX_DYNAMIC_ASSETS="$probe"
export SEEDBOX_PV_CLANG="$probe/clang" SEEDBOX_PV_LD="$probe/ld.lld"

# A Rust test filter that matches no tests would otherwise pass.
run=$(mktemp -d "$CARGO_TARGET_DIR/amd64-boundary.XXXXXX")
echo "AMD64 test logs in $run"
check() {
  local log="$run/$1.log"
  shift
  cargo test --locked "$@" --nocapture --test-threads 1 2>&1 | tee "$log"
  grep -Eq '^test result: ok\. [1-9][0-9]* passed' "$log"
}
check boundary -p seedbox-machine-pv --features pv-translator --lib -- \
  --ignored machine::pv::boundary_tests::
check progress -p seedbox-machine-pv --features pv-translator --test pv_progress -- --ignored
check instructions -p seedbox-driver --features seedbox-machine-pv/pv-translator --test pv_instructions -- --ignored

if [[ $suite == native ]]; then exit 0; fi

# Opt-in, PV-only SDK for fresh application runs, replay and checkpoint tests.
unset SEEDBOX_PV_WORKER SEEDBOX_PV_ASSETS SEEDBOX_PV_PROGRESS_FIXTURE \
  SEEDBOX_BOUNDARY_KERNEL SEEDBOX_DYNAMIC_ASSETS SEEDBOX_PV_CLANG SEEDBOX_PV_LD
feature=application-tests,long-application-tests
cargo build --release --locked -p seedbox --features "seedbox-machine-pv/pv-translator,$feature"
export SEEDBOX_TEST_CLI="$CARGO_TARGET_DIR/release/seedbox"
export SEEDBOX_ASSET_DIR="$run/sdk" SEEDBOX_TEST_REPORT_DIR="$run"
mkdir -p "$run/pv/x86_64" "$run/sdk/x86_64"
cp --no-preserve=mode "$assets"/* "$run/pv/x86_64/"
(
  cd "$run"
  printf %s x86_64-linux >host-system
  tar --format=ustar --mtime=@0 --owner=0 --group=0 --mode=0444 \
    -cf - host-system pv/x86_64/* | gzip -n -1 >sdk/x86_64/driver-runtime.tar.gz
)
if [[ $suite == all ]]; then
  for name in applications long_applications determinism; do
    check "$name" -p seedbox --features "$feature" --test "$name" --
  done
elif (( $# > 0 )); then
  check "$suite" -p seedbox --features "$feature" --test "$suite" -- --exact "$@"
else
  check "$suite" -p seedbox --features "$feature" --test "$suite" --
fi
