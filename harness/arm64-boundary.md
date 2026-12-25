# ARM64 PV translator

Seedbox advances a guest's simulated time by how much user code it has run, so
the guest has to count its own execution, and count it the same way on every
run. The translator does the counting. It lives in the guest kernel and
rewrites application code on demand so that each piece pays for itself before
it runs. It is the PV guest that `machinePvAssets` builds.

The decisions are safe Rust in
[`seedbox-pv-translator`](../crates/seedbox-pv-translator/src/lib.rs), so host
tests exercise the code the guest runs. The Linux glue is C in
[`guest/kernel/boundary`](../crates/seedbox-machine/guest/kernel/boundary),
where `apply.py` splices the hooks into Linux's entry, signal and `exec` paths.
This document covers the model both architectures share and the ARM64
mechanisms; [the AMD64 document](amd64-boundary.md) covers what differs there.

## Run

On Apple Silicon, with Docker or Podman able to build ARM64 Linux images:

```sh
export CARGO_TARGET_DIR="$PWD/target"
nix develop "$(bash tools/dev-flake.sh)" --command cargo xtask arm64
```

That builds the guest, runs the host and guest checks under HVF, then the
application, determinism and long application suites. Narrower runs:

| Command | Runs |
| --- | --- |
| `cargo test --locked -p seedbox-pv-translator` | Host tests only: decoder, compiler, cache and recovery against in-memory pages. |
| `cargo xtask arm64 native` | Host tests and the guest fixtures. |
| `cargo xtask arm64 debug` | The same on a kernel with KASAN, UBSAN, lockdep, sleep and VM checks. Any diagnostic fails the run. |
| `cargo xtask arm64 applications [TEST…]` | `native`, then that suite or the named tests from it. Also `long_applications`, `determinism`. |
| `cargo xtask arm64 verify REFERENCE_DIR [CASE…]` | Everything, plus host microbenchmarks and paired guest timings against another guest's assets. |
| `cargo xtask arm64 bench CASE…` | Guest microbenchmarks; `rerun` repeats them without rebuilding. |

`native` also runs on a Linux ARM64 host with read and write access to
`/dev/kvm`, where Nix builds the guest directly and no image engine is needed.
KVM cannot snapshot an ARM64 machine, so there each run is compared only with
another fresh boot.

The full pass and `verify` size their parallelism from the machine
(`SEEDBOX_ARM64_JOBS` overrides it). `debug` still compares restores and fresh
runs, but skips the full-RAM digest because the sanitizers record data that
depends on where a run was stopped. `verify` needs the asset directory of another
translator build, whose `command-line` matches the build under test, whose init
reads the same launch formats and whose kernel, init or `progress.tar` differs;
[the A/B runner](../docs/internals.md#performance-ab-runner)
explains its report. Host microbenchmarks alone are
`cargo bench --locked -p seedbox-pv-translator --bench arm64`.

## The model

Both architectures share these rules.

- **Period, credit, charge.** A launch arms a process with a *period*. Each
  thread holds a *credit* that starts at the period. Entering a logical block
  *debits* one credit. At zero the kernel *charges* one unit of PV progress
  and refills the credit. Block metering moves simulated time only on a
  charge.
- **Logical block.** The unit that pays: at most 64 original instructions,
  ending at a control transfer or a syscall. Each architecture's section says
  exactly where. A signal, a `sigreturn` or an `rseq` abort also starts a new
  one. It depends on what the application executes, never on the cache.
- **Compiled block.** What the translator emits for part of a logical block.
  A page boundary or a full buffer can split one logical block across several
  compiled blocks. A split, a cache miss, an eviction or a fault the kernel
  resolves resumes the same paid block with its exact unused *allowance*; none
  of them costs a debit. That keeps the charge independent of cache size, host
  timing and where a run was stopped.
- **The debit comes before the fetch.** A block is paid for before its first
  instruction is read, so code that cannot be fetched costs the same whether
  or not it was cached.
- **Logical state.** The application never sees translated addresses. Before
  Linux handles a syscall, a signal, a fault or other pending work, the kernel
  recovers the thread from translated code to its original PC and registers.
- **A decoder gap is not an application bug.** An instruction the translator
  knows it cannot model either faults as it would natively or stops the
  process with a named reason.

## Layout and threads

On the first return to user mode after `exec` or `fork`, the kernel reserves a
span in the address space and maps five regions, sealed against remapping:

| Region | Access | Holds |
| --- | --- | --- |
| Control page | read-write | The application's displaced registers, the current target and the state the dispatcher shares with the kernel. |
| Compiler stack | read-write | A stack for the user-mode compiler. |
| Runtime | read-execute | The [dispatcher](../crates/seedbox-pv-translator/guest/dispatch.S), and a user-mode copy of the compiler. The kernel always compiles; the copy remains for the user-mode round trip that host tests model. |
| Index | read-only | A hash table from original PC to compiled block, and a direct-mapped table of block entries that the dispatcher tries first. |
| Arena | read-execute | Compiled blocks, up to 64 MiB. When it fills, the whole cache is reset. |

The application has no writable view of the runtime, the index or the arena.
Every thread of an address space shares all five regions, so a
`clone(CLONE_VM)` thread starts warm. Each thread keeps its own credit and
recovery state. `fork` stays armed but gives the child a fresh, empty cache; a
failed `exec` keeps the cache and a committed `exec` replaces it.

The [launch record](../crates/seedbox-pv-translator/src/launch.rs) carries a
non-zero period and the runtime image. Guest init arms the application child
with it just before `exec`; the supervisor itself is not translated. The
fixtures' own supervisor skips arming when its period setting is zero, which
is how they compare translated with native execution in one guest.

## Dispatch and recovery

Translated code runs with the application's registers, flags and vector state
live. It reserves X16 for the control page and W18 for the credit, and borrows
X17 across transfers and address rewrites. An instruction that uses the
application's X16 or X18 borrows a temporary or swaps through the control page.

A logical block ends at a taken transfer, a syscall, an instruction that
publishes code (`IC IVAU`, `DSB`, `ISB`) or its 64th instruction. An untaken
conditional branch continues the same block.

A hit stays in user mode. The dispatcher finds the target in the index and
jumps to the block's entry, which debits and then, for code that could have
changed, compares the mapping generation and the original bytes; proven-
immutable text skips both. A miss traps to the kernel, which fetches up to 64
words. If a matching block exists it only refreshes it; otherwise it runs the
[compiler](../crates/seedbox-pv-translator/src/block.rs), validates the result
and publishes it.

Each compiled block shares one pinned page with its original instructions and
a two-byte [recovery step](../crates/seedbox-pv-translator/src/policy/recovery.rs)
per emitted word, which names the original instruction and any displaced
register. An interrupt at any emitted word can therefore be mapped back to
logical state by walking pinned memory, with no fault and no lock. The
dispatcher is recovered by its exact instruction offset; a build-time audit
checks that it changes no flags and writes only through X16.

One path returns to translated code without recovery because it never looks at
the PC: the PV fast clock vector. Keep that in mind when changing syscall
dispatch.

The compiler and the kernel policy are freestanding Rust with no vector
instructions and an [import allowlist](../crates/seedbox-machine/guest/kernel/boundary/policy.imports),
both checked at build time, so the kernel side can run without saving the
application's vector registers.

## Coverage

A search can ask which application code ran
([docs](../docs/search.md#guiding-a-search-by-application-code)). The kernel
then makes a hypercall for each block it publishes, naming the file, the offset
in it and the length. The worker answers before any clock, device or witness
sees the exit, so a recorded run is the unrecorded one. It asks the worker once
per boot whether to report at all.

## Sleeping and sibling threads

The guest has one CPU and no kernel preemption, so two threads of an address
space interleave only where kernel code sleeps or yields. Four translator calls
can: charging progress (which on ARM64 yields by design, on a seeded draw),
looking up a mapping, reading source bytes and pinning a cold page. Two rules
follow.

- **Recover before anything that can sleep.** While a thread runs translated
  code its live state sits in the shared control page. It leaves that state
  before any call above, and before Linux handles a fault.
- **Pin, re-check, then mutate.** Publishing a block first pins every page it
  will write, then re-checks the task-switch count and mapping generation, and
  only then changes shared state. Nothing after the first change can sleep. An
  index page that is not pinned reads as an empty bucket, which is correct
  because a page is pinned before anything is published into it.

The Rust entry points borrow the shared cache one sleep-free span at a time.

## Executable mappings

Shared with AMD64 ([`text.rs`](../crates/seedbox-pv-translator/src/text.rs)).
Code can change under a cached translation: a JIT rewrites it, or another
mapping of the same file writes to it. Checking the bytes on every entry is
safe but slow, so the kernel proves some text immutable and lets blocks there
skip the check:

- the vDSO;
- private, read-only text of the initial executable, which Linux denies writes
  to while it runs;
- private, read-only mappings of files unpacked from the boot archive into
  ramfs, while the file has no writer, no writable shared mapping and no
  private copy.

Two counters revoke a proof. Granting write access to a boot file clears its
mark for good and advances a guest-wide counter before the writer proceeds.
Changing, unmapping or force-writing proven text advances a per-address-space
one. When their sum has moved, a thread resets the whole cache before it next
returns to user mode. Separately, any change to an executable mapping advances
the *mapping generation*, which checked blocks compare.

Everything else is checked text. On ARM64 a checked block compares the mapping
generation and its original bytes in user mode on entry; execute-only text
cannot be read there, so the kernel fetches it each time. On AMD64 every entry
to checked text goes through the kernel, which re-reads and compares the
bytes.

## Fast paths

These remove dispatcher round trips without changing what is charged.

- **Direct links.** When either end of a direct branch is published, Rust
  patches the branch to jump to its target's entry, where a checked block
  still runs its check. Unresolved branches wait in a small table; one that is
  evicted still reaches the dispatcher.
- **Returns.** A block in immutable text learns its first two return targets
  by trapping once for each. For a target that is also immutable and within
  branch reach it then compares X30 inline.
- **Leaf calls.** A call between immutable blocks can use a native `BL` and
  `RET` when the callee is a short leaf that leaves X16, X18 and X30 alone,
  with the logical link saved for recovery.
- **Syscall successors.** The cache remembers a few syscall return sites in
  immutable text and re-enters them without a lookup.
- **Fewer spills.** Runs of instructions that use X16 or X18 share one spill,
  and an `ADR` or `ADRP` into a reserved register folds into the load after it.

## Instructions

| Family | Handling |
| --- | --- |
| Integer, loads and stores, FP, Advanced SIMD, crypto, atomics, MOPS, EL0 system registers | Execute the original word. |
| `ADR`, `ADRP`, literal loads | Form the original address; the load still touches application memory and can fault there. |
| Branches, calls, returns, `SVC` | Dispatch on logical targets and links. Linux sees the original syscall successor for restart. |
| Exclusives and `CLREX` | Emulated. A host interrupt would clear the hardware monitor at a time the guest cannot reproduce, so the translator records the address, shape, value and an epoch, and commits under a fresh native pair. The kernel advances the epoch on every return to user mode, and the translator carries a saved reservation across its own traps, so a charge or a cache miss between load and store does not break the pair. |
| `IC IVAU`, `DSB`, `ISB` | Run natively and end the logical block. |
| `CTR_EL0` | Reads a value with DIC cleared, so a JIT cannot skip the invalidation the translator relies on. |
| `WFE`, `WFI` and timed waits | Elided, so a waiting thread still reaches progress. |
| `TPIDRRO_EL0` | Reads as zero; the kernel uses it for the exclusive epoch. |

A word the decoder does not recognise gets one of two answers.

- **Undefined.** The word is unallocated, undefined at EL0, or belongs to an
  extension this kernel does not offer, such as SVE or MTE. The application
  takes its own SIGILL at the original instruction, so a feature probe or a
  JIT guard word behaves as it does natively. The translator statistics count
  each such word when the block holding it is published.
- **Unmodelled.** The processor would execute it but the translator has no
  model: reserved register fields, overlapping writeback, the system-register
  space outside the EL0 set, and newer atomic, memory and branch extensions.
  The process exits with status 125 after a `pv-translator:` line naming the
  family, the application PC and the word. Delivering SIGILL here would hide
  an incomplete decoder.

## Fixed-layout probe

An older fixture, [`pv-boundary.S`](../crates/seedbox-machine/tests/fixtures/pv-boundary.S),
tests the kernel's recovery and dispatch contract without the cache or the
compiler: signals, `rseq`, syscall restart and `clone` across the boundary. It
runs a small program natively, then arms itself with recovery rows for an
ahead-of-time translation of the same program and re-executes. It prints
`BOUNDARY FAIL` and a stage number; the stages are in that file.
