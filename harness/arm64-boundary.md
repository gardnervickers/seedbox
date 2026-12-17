# ARM64 kernel boundary probe

Run on Apple Silicon with Docker or Podman running and an ARM64 Linux builder.
From the checkout root, use

```sh
nix develop "$(bash tools/dev-flake.sh)" --command bash harness/check-arm64-boundary.sh
```

Set `SEEDBOX_ASSET_BUILDER=docker` to select Docker when both clients are
installed. The runner sends the kernel sources and a freestanding assembly
fixture to the builder, signs a temporary PV worker and boots it under HVF.
The `machinePvBoundary` flake output is isolated from normal machine assets.

## What crosses the boundary

[The fixture](../crates/seedbox-machine/tests/fixtures/pv-boundary.S) starts
as ordinary PID 1. It arms its next exec with a private prctl and executes
itself. The [test kernel](../crates/seedbox-machine/guest/kernel/boundary)
takes the ELF entry as the base of a fixed layout.

| Offset from entry | Role |
| --- | --- |
| 0 | Logical application addresses used by Linux, signal frames and rseq |
| 4096 | Hand-written code with a one-to-one address mapping back to the first page |
| 8192 | Two-instruction dispatcher, then syscall, progress and fetch gates |

The kernel saves the application's X16 per task and passes the logical PC
to the dispatcher in X16. The fixture reserves X17 for a gate's logical
successor. A syscall installs that successor before Linux processes the call.
A restart rewinds four bytes to the gate branch. Private BRKs charge one PV
progress event or fetch one aligned instruction word. Ordinary exceptions
recover the logical PC before return work. Illegal instructions also need
early recovery for the signal's fault address. After Linux chooses a new PC,
the kernel redirects through the dispatcher again.

## Interpreting a failure

The guest prints `BOUNDARY FAIL` and a stage number. Stage 1 checks entry,
TLS and fetch. Stage 2 checks six progress periods. Stage 3 checks clock
dispatch. Stages 4 and 5 inspect signal frames and resume after an illegal
instruction and a data fault. Stage 9 checks rseq abort and commit PCs.
Stages 6 through 8 cover clone, pipe reads and the signal sender. The sender
observes the blocked syscall through procfs and waits for an acknowledgement
before supplying data.

The host requires ordered markers and shutdown. It compares simulated end
time, execution evidence and the full-state digest across a boot, a branch
restored during metering and another fresh boot with different stop spacing.

This experiment requires a fixed static ELF and stable mappings. The first
page supplies logical addresses and an rseq signature. It does not contain
a general application. There is no decoder, arbitrary register allocation,
dynamic cache publication, invalidation or application-level replay here.
