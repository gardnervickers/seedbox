# AMD64 PV translator

The AMD64 translator is the PV guest for Linux x86-64 KVM: `machinePvAssets`
builds it and the ordinary suites run it. Both translators use the existing
progress budget. The [ARM64 harness](arm64-boundary.md) exercises the other ISA.

## Run

On a Linux x86-64 host with read/write access to `/dev/kvm`, use a private
Cargo target directory and the pinned shell.

```sh
export CARGO_TARGET_DIR="$PWD/target"
nix develop "$(bash tools/dev-flake.sh)" --command bash harness/check-amd64-boundary.sh
```

This builds the guest and worker, runs the translator's host tests, and then
hands its prepared inputs to the `pv-translator-x86` suite, which selects the
boundary, factory progress and public Driver instruction tests. Ordinary CI
runs this same runner on its x86-64 KVM runner, because no development host
here has one. The tests compare independent
boots and a checkpoint restore with different stop intervals. They check
execution witnesses, full machine state, output and simulated finish time.
The cache tests measure logical debits directly, including a failed fetch,
a page split, a cache with just one slot and partial string operations.

With a local image engine available, the same runner can prepare a private
PV-only SDK and run application suites. Set `DOCKER_HOST` to the engine
socket when it differs from the default. In the dev shell, use

```sh
bash harness/check-amd64-boundary.sh applications clock_reboot
bash harness/check-amd64-boundary.sh determinism
bash harness/check-amd64-boundary.sh all
```

`all` includes the long application tests. Application suite logs and the SDK
stay in the printed directory under the Cargo target. Compare replay and fresh
runs within a single build. A change in the guest's kernel or accounting
implementation can change simulated time and the contents of guest RAM.

## Launch and recovery

Provide the `machinePvAssets` guest. The single `amd64-kernel` file
in `progress.tar` selects a launch record carrying the period and no
compiler image. Init arms the application child before exec. The kernel
starts translation at the first successful ELF entry, including the
dynamic loader. The supervisor runs normally. Children inherit the policy, and a child
with its own address space acquires its own cache on first return to
userspace, while a `clone(CLONE_VM)` thread shares the one its address
space already has.

The [compiler](../crates/seedbox-pv-translator/src/amd64/emit.rs) emits
native code into executable, read-only slots. Each slot retains its source
bytes and a recovery row for each distinct architectural state. Every
thread of the address space shares those slots, the index over them and the
one separate writable page, which holds temporary registers, a branch target
and the credit counter. Each thread keeps its own credit, entropy, recovery
state and statistics; kernel entry saves the shared credit counter into the
thread's own state and dispatch restores it, so the count stays per thread. Calls push application addresses. Rewriting a RIP-relative
access or testing credits uses neither application TLS nor the red zone.

Pinning a cold slot page is the only storage call that can sleep, and
Linux then runs a sibling thread. Dispatch therefore pins the candidate slot
before it mutates the index, re-checks the task switch count and the text
generation, and borrows the shared cache one span at a time with every
sleeping call between spans. A stale pending edge cannot patch a recycled
slot, because each thread records the reset count it saw, and an exit is
linked only while it is still a trap.

The [register fixture](../crates/seedbox-machine/src/pv/guest_translator_registers.c)
is the analogue of the ARM64 reserved-register cases: nothing the translator
does may reach the application's general registers or the red zone it owns
below RSP. It keeps a sentinel in every general register across direct and
indirect calls, returns, direct and conditional jumps and a syscall, keeps a
pattern in the red zone across a syscall, a rewritten RIP-relative access and
an indirect jump, jumps and calls indirectly through each register in turn,
reads and writes its datum through every RIP-relative form including one that
faults, and repeats the whole set in two threads that share the writable
page. A sender thread then interrupts a loop holding both the sentinels and
the red-zone pattern, one acknowledged signal at a time. The fixture prints
only the number of shapes it checked, so the untranslated run at period 0 and
the translated runs must print the same line.

On kernel entry, recovery reconstructs the application PC and registers
before Linux handles a syscall, signal, restart or fault. A private INT3
is consumed only at its recorded exit. An application's own INT3 reaches
Linux. Linux can redirect a return to a signal handler or an rseq abort.
Translation resumes only after the kernel has serviced pending work.

## Deterministic progress

A logical block ends at a control transfer, a syscall or 64 original
instructions. The entry debit precedes the first fetch, even when that
fetch fails. A page boundary, slot limit, lookup retry or eviction carries
the remaining instruction count into the next slot. A linked entry stores
the new credit count before testing for zero, so recovery knows whether
the debit committed. Exhaustion uses the same bounded PV charge and user
tick accounting as ordinary progress calls.

Repeated string instructions run at most 256 elements at once. Each
additional piece takes a debit. Recovery reconstructs the complete count
and honors early compare termination, including on the last element of a
piece. Clock instructions read PV time. RDRAND and RDSEED draw from a
per-task stream seeded by the deterministic guest kernel. No host clock or
entropy instruction supplies those results.

Only proven immutable mappings can receive direct links. Both architectures
share [the executable mapping rules](../crates/seedbox-pv-translator/src/text.rs).
Other entries recheck execute permission and source bytes. CPUID and
SERIALIZE end the physical slot so a following instruction sees published
edits without a new block debit. A straddling instruction reports its
starting PC and the fault address on the failing page separately. An
inaccessible page and a present, nonexecutable page both raise SEGV_ACCERR
with distinct x86 page-fault error codes.

The target is ordinary 64-bit Linux user code. An instruction belonging to a
feature the guest is not offered is replaced by the faulting form, so the
application takes `#UD` at the original instruction exactly as it would on a
processor without the feature: the XOP escape, which carries XOP, LWP and
TBM, and the four transactional instructions `XBEGIN`, `XABORT`, `XEND` and
`XTEST`. Guest CPUID clears XOP, LWP, FMA4 and TBM in leaf 0x8000_0001 and
RTM and HLE in leaf 7, which is what stops a program selecting those paths;
hiding a feature never disables its instructions, and FMA4 is VEX-encoded,
so FMA4 encodings are still copied and the processor decides. Only the XOP
escape byte and its map selector are decoded, because the faulting form ends
the slot.
A transition that faults on the kernel the guest actually has is copied
instead, so Linux reports that fault at the original PC: `int $0x80` has no
gate without `CONFIG_IA32_EMULATION`, `SYSENTER` finds an invalid
`SYSENTER_CS`, and `SYSEXIT` and `SYSRET` are ring-0 instructions. Far
control transfers, unknown VEX and EVEX maps, a cache page that cannot be
allocated and an internal invariant stay fatal: a far destination selector
needs a second code segment this guest cannot have, and an unknown map can
change both the length and the control-flow rules. Hardware single-stepping
through generated code is outside the supported workload model.
