# Seedbox

Run real Linux applications, inject failures, and replay the same execution.

![Inject and heal an etcd network partition in the Seedbox TUI](docs/assets/seedbox-tui.gif)

## Build

Requires Nix and a running Docker or Podman engine on Linux x86-64 or Apple
Silicon macOS. macOS also needs Apple's Command Line Tools.

```sh
git clone https://github.com/gardnervickers/seedbox.git
cd seedbox
seedbox_flake=$(bash tools/dev-flake.sh) && nix develop "$seedbox_flake"
cargo xtask build --release
alias seedbox="$PWD/target/release/seedbox"
```

Shell entry does not fetch DynamoRIO. The asset build initializes missing
submodules while preserving existing checkouts and local edits.

Inside `nix develop`, `bash harness/check.sh` runs the portable checks; `--help`
lists the native suites. On Linux x86-64, `bash harness/check-machine-tcg.sh`
prepares the native TCG fixtures and retained runtime, then runs portable and
native machine/public-service checks without KVM or an image engine.

The PV guest instruments application code with the Seedbox translator. Its
kernel-boundary checks are the [AMD64 KVM checks](harness/amd64-boundary.md)
and the [ARM64 HVF checks](harness/arm64-boundary.md).

## Run the etcd example

PV uses hardware virtualization (KVM on Linux, HVF on macOS); TCG emulates the
CPU in software and is slower but needs no hardware virtualization access.
Linux PV requires access to `/dev/kvm`.

```sh
seedbox server start

# PV
seedbox run examples/etcd --backend pv --paused --detach

# Or TCG
seedbox run examples/etcd --backend tcg --paused --detach
```

## Open the TUI

Use the simulation ID printed by `run`:

```sh
seedbox tui <sim-id>
```

Press **Space** to resume or pause, and **f** to inject or heal faults.

## `seedbox.yaml` format

`machines` defines the application nodes; `oracle` drives the workload and checks
the result. The oracle's exit code determines PASS (zero), INCOMPLETE (3, the
oracle could not decide) or FAIL (any other). Guest
[properties](docs/scenarios.md) can also fail a run, as can any process on any
machine dying of a crash signal or an out-of-memory kill, unless that machine
sets `allowCrashes: true`. Both use the same launch fields and require exactly
one of `image` or `build`.

For example, [the Redis project](examples/redis/seedbox.yaml) uses:

```yaml
name: redis-demo
machines:
  redis:
    image: docker.io/library/redis:7.2
    command: [redis-server, --appendonly, "yes", --save, ""]
oracle:
  build:
    context: ./workload
  environment:
    REDIS_ADDRESS: redis:6379
    SEEDBOX_PLANT_FAILURE: "0"
```

Machine names are hostnames on the simulated network. Build contexts are relative
to `seedbox.yaml`; `build.dockerfile` defaults to `Dockerfile`.

Optional launch fields are `entrypoint`, `command`, `environment`, `memoryMiB`,
`workingDirectory`, `user`, `files`, `volumes` and `allowCrashes`. `files` is a
list of `{source, target}` entries copied into the guest at preparation;
`volumes` maps names to `{target, size}` entries for writable disks that survive
machine crashes.
A machine's volumes share one disk: volumes without a `size` share one 1 GiB
allotment, and each `size` (whole MiB or GiB from `16MiB`, such as `size: 4GiB`)
adds to it, up to 64 GiB per machine. The disk is sparse: host memory, checkpoints and crash
transfers scale with written sectors, not the declared size.
See [the etcd project](examples/etcd/seedbox.yaml) for a three-node cluster with
persistent data disks.

The oracle can add a machine during a run: the Python client's
`World.spawn("replica", {"build": {"context": "./workload"}})` takes the same
entry as `machines`, with paths relative to `seedbox.yaml`. The simulation
waits while Seedbox prepares the image, and a failed preparation ends the run
with its error. The run keeps the prepared machine, so `replay` boots it without
building it again. With `--count`, each seed prepares what it spawns from the
project directory as it is at that moment, so editing the project during a long
range can make later seeds differ from a fresh run of the same seed; replaying a
seed still matches. See [the spawn project](examples/spawn/seedbox.yaml).

`network.latency` sets the one-way delay between machines and defaults to `1ms`.
`simulator.quantum` sets the step of paced playback and of single stepping; it
has no effect on results:

```yaml
network:
  latency: 2ms
simulator:
  quantum: 500us
```

`quantum` defaults to `1ms` and must be a positive duration in whole nanoseconds.
While playback is paced or single stepping, no parallel execution window crosses
a quantum boundary; otherwise network latency and scheduled events alone bound
it. The quantum is a host setting: where machines stop changes nothing they do,
so it does not change results. Comparison ignores a definition's quantum: edit
`quantumNs` in `seedbox show ID --view definition` output, run that file, and
`seedbox compare` reports MATCH. A project run again after changing `quantum`
in `seedbox.yaml` is NOT_COMPARABLE with the earlier run instead, because its
prepared inputs record the quantum. Replay and checkpoints retain the quantum,
and a checkpoint start refuses a different one.

The latency is also how long the simulator takes to act on a machine's request: an oracle
call takes effect, a property `flush` is answered and the run ends one `network.latency`
after the output that asked, so a larger latency delays each of them.

Choose the backend, seed and execution limits with CLI flags.
Every machine runs on the Driver's thread. TCG machines run one after another;
PV starts each VM process and drives them all from that thread, so they execute
concurrently. Each round waits for every running machine to reach its boundary.
