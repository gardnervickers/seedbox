#!/usr/bin/env bash
# Run drgn against a guest core with the guest kernel's debug vmlinux:
#
#   tools/guest-inspect/drgn.sh KERNEL_DIR CORE [SCRIPT [ARGS...]]
#
# KERNEL_DIR is the machinePvKernelDebug output; CORE comes from the vmcore
# example of seedbox-machine-pv. SCRIPT is a path, or the name of a script in
# this directory (tasks.py, futex.py, dmesg.py, vmas.py, sockets.py); without
# one drgn starts its interactive shell. drgn is built from drgn.nix with the
# flake's pinned nixpkgs. Linux runs it directly; macOS runs it in a Linux
# container (SEEDBOX_ASSET_BUILDER, else podman or docker) that shares the
# Nix volume `cargo xtask build-assets` uses, and mounts $HOME read-only, so
# KERNEL_DIR, CORE and SCRIPT must be under $HOME there.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
kernel=$(cd "$1" && pwd); core=$(cd "$(dirname "$2")" && pwd)/$(basename "$2"); shift 2
script=()
if [ $# -gt 0 ]; then
  case $1 in */*) script=("$(cd "$(dirname "$1")" && pwd)/$(basename "$1")");; *) script=("$here/$1");; esac
  shift
fi
rev=$(sed -n '/"nixpkgs": {/,/}/s/.*"rev": "\([0-9a-f]*\)".*/\1/p' "$root/flake.lock" | head -1)
build='nix build --no-link --print-out-paths --impure --extra-experimental-features "nix-command flakes" --expr "import '"$here"'/drgn.nix { pkgs = (builtins.getFlake \"github:NixOS/nixpkgs/'"$rev"'\").legacyPackages.\${builtins.currentSystem}; }"'
run='drgn=$('"$build"')/bin/drgn; exec "$drgn" -q -c "$0" -s "$1/vmlinux" "${@:2}"'
if [ "$(uname -s)" = Linux ]; then
  exec bash -c "$run" "$core" "$kernel" ${script[@]+"${script[@]}"} "$@"
fi
client=${SEEDBOX_ASSET_BUILDER:-}
if [ -z "$client" ]; then
  for candidate in podman docker; do
    if "$candidate" info >/dev/null 2>&1; then client=$candidate; break; fi
  done
fi
[ -n "$client" ] || { echo "start Podman or Docker to run drgn on macOS" >&2; exit 1; }
image=docker.io/nixos/nix:latest
"$client" image inspect "$image" >/dev/null 2>&1 || "$client" pull --platform linux/arm64 "$image" >/dev/null
id=$("$client" image inspect "$image" --format '{{.Id}}'); id=${id#sha256:}
tty=(); [ -t 0 ] && [ ${#script[@]} -eq 0 ] && tty=(-t)
# macOS's bash 3.2 treats an empty array as unset under set -u.
exec "$client" run --rm -i ${tty[@]+"${tty[@]}"} --platform linux/arm64 \
  --mount "type=volume,source=seedbox-nix-${id:0:24},destination=/nix" \
  -v "$HOME:$HOME:ro" "$image" bash -c "$run" "$core" "$kernel" ${script[@]+"${script[@]}"} "$@"
