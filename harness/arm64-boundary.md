# ARM64 kernel boundary probe

Run on Apple Silicon with Docker or Podman running and an ARM64 Linux builder.
For example, from a private worktree with the Colima Docker profile running,
start the full correctness pass with

```sh
export CARGO_TARGET_DIR="$PWD/target"
export SEEDBOX_ASSET_BUILDER=docker DOCKER_CONTEXT=colima-seedbox
nix develop "$(bash tools/dev-flake.sh)" --command cargo xtask arm64
```

The command builds the test guest once, runs host and native checks, then
shares a signed CLI and runtime across the application, determinism and
long application suites. Cargo's test harness owns each suite. The runner
uses one to six concurrent test slots based on CPU count and physical
memory. Override the count with `SEEDBOX_ARM64_JOBS` (1 for serial). Each
suite has its own log in the printed report directory. The runner waits
for every suite to finish and fails if any suite failed.

For just the host and native checks, use `cargo xtask arm64 native` or
`bash harness/check-arm64-boundary.sh` in the dev shell. The `debug` mode
runs the same boundary and progress fixtures on a kernel built with KASAN,
UBSAN, lockdep, atomic-sleep and VM checks, and fails on any of their
diagnostics. It skips the application suites, and because the sanitizers
change guest RAM it relaxes the full-state digest comparison. To follow a full
pass with host timings and alternating guest comparisons, run
`cargo xtask arm64 verify /path/to/reference/pv/aarch64`. The reference
directory must hold a separately supplied guest's kernel, init,
command-line and progress.tar; the shipped assets are the translator, so a
DynamoRIO reference comes from a checkout that still builds one. Before timing, the
runner checks exclusive updates at three progress budgets. The comparison
uses one signed worker and one set of fixtures for both guests. It defaults to
`indirect getppid-20 go-work`. Supply other case names after the directory
to change the set. Inspect `paired/report.md` for the performance verdicts.

Set `SEEDBOX_ASSET_BUILDER=docker` to select Docker when both clients are
installed. For application suites the runner passes the selected Docker
context's Unix socket to the engine client unless `DOCKER_HOST` is set.
The runner builds the ARM64 guest, signs a temporary PV worker
and boots the boundary and progress fixtures under HVF. Both test flake
outputs are independent of the production guest and its vendor checkout.

The first test build caches the configured Linux tree and its objects
before the final link. Edits to the Rust kernel policy, `boundary.c`,
`dynamic.c`, or `sb_text.c` reuse that tree. Kbuild compiles the adapters and links a new
image in a private copy. Linux sources, configuration, kernel hooks,
shared headers and build tools are inputs to the cached tree. The kernel
and vDSO audits still run on each newly linked image.

For a focused run, use `cargo xtask arm64 applications clock_reboot` or
`cargo xtask arm64 long_applications redis_aof etcd_lease`. Use
`cargo xtask arm64 determinism` to check fresh runs, replay, stops and
branching. Omit the test names to run the selected suite. The runner builds
a release CLI and prepares a private PV-only runtime package.
Each run keeps its application reports under the private Cargo target.

## Reading the results

`verify` runs the application suites on the shipped guest. It uses the
reference guest for paired benchmarks. Check the suite logs for replay
`MATCH` and fresh-run comparisons of the outcome, execution witness, full
state and fault history. Compare full state within a build. Guest RAM
includes the kernel image, and different implementations can also reach
different simulated times.

For a separate application comparison, alternate the guests with the same
signed worker, images, seed, fault plan and resources. Check that each guest
repeats its own timeline and simulated finish. Compare host execution times
only when the fault actions and workload evidence agree across guests. For
example, both guests can pass a time-limited test after different numbers
of iterations. Report boot time separately.

`host.log` measures Rust routines directly. In `paired/report.md`, A/B
compares the two guests and A/A measures variation with the reference on
both sides. Positive changes mean the candidate took longer. A small median
can still be inconclusive if the reference varies too much.

## Short benchmark runs

From the dev shell, measure the decoder, compiler and kernel decisions directly on the host.
The benchmark warms up each case and reports the
median and range of nine samples. Omit the names for all cases.

```sh
cargo bench --locked -p seedbox-pv-translator --bench arm64 -- --list
cargo bench --locked -p seedbox-pv-translator --bench arm64 -- decode loop checked indirect return
cargo bench --locked -p seedbox-pv-translator --bench arm64 -- pack branch recover
cargo bench --locked -p seedbox-pv-translator --bench arm64 -- publish reuse restore syscall syscall-hit
cargo bench --locked -p seedbox-pv-translator --bench arm64 -- cache-fit cache-cycle cache-mixed cache-packed cache-overflow cache-phases cache-stream cache-versions
```

`publish` packs and links a precompiled loop, including periodic arena
resets. `reuse` refreshes a matching version. `restore` finds the packed
block and restores the frame, while `recover` measures one recovery rule.
`syscall` measures register and credit transitions on an SVC that returns
through the dispatcher. `syscall-hit` returns directly to an immutable
successor at its debit, with the application's X17 still live.
The host supplies resident pages and omits Linux calls and cache maintenance.

The `cache-*` cases start each sample with an empty index. Each pass changes
the mapping generation to force checked source lookups. Times include the
Rust lookup, translation on a miss and publication. They exclude EL0 execution.
Compare compilations with distinct input versions to see repeated work.
`cache-fit` and `cache-cycle` revisit 8,192 and 24,576 sites.
`cache-mixed` revisits 49,152 functions of 2 to 64 instructions so the arena
turns over with both inline and shared source checks.
`cache-packed` uses the same lengths for 24,576 functions placed end to end
within each page. This varies the low address bits to expose collisions
even when the working set fits. Source addresses are prepared before timing.
`cache-overflow` cycles through 73,728 sites to exceed the entry limit even in
a large arena.
`cache-phases` revisits 15,360 and adds 5,120 new sites per pass. `cache-stream` visits
each site once. `cache-versions` cycles through 13 versions at each of 512
sites to exercise the bounded chain without filling the arena. Every sample
must reproduce the warm-up counters exactly.

For execution on Apple Silicon, `bench` refreshes a private release worker,
ARM64 guest and fixtures under `$CARGO_TARGET_DIR/arm64-bench`. Only the
named fixtures boot. Nix can reuse the kernel between compiler edits.
`rerun` measures the last prepared binaries without rebuilding anything,
so use `bench` again after an edit.

```sh
bash harness/check-arm64-boundary.sh bench int-10 indirect-4 ret-c-1
bash harness/check-arm64-boundary.sh rerun --repeat 3 ret-c-1 ret-g-2
bash harness/check-arm64-boundary.sh rerun fib-50 ret-a-1 getppid-1 clock-1 go-work-1
```

Each line covers one marked work window or a whole launch if unmarked.
Host time measures speed. Guest time is simulated. Repeated launches must
agree on their work check. Use the [paired runner](../docs/internals.md#performance-ab-runner)
with the same case names and the prepared `variant.json` for comparisons
with a reference build. Single samples carry no performance verdict.

## Dynamic translation

The second guest boots an unmarked supervisor, arms a child with a compiler
image and a nonzero period, and execs an independent ELF. Linux chooses its
entry PC. The host, guest init and kernel share the [launch rules](../crates/seedbox-pv-translator/src/launch.rs).
The image must include the first compiler instruction and fit below the
index. The [mapping plan](../crates/seedbox-pv-translator/src/policy/mapping.rs)
gives each address space one writable control page and stack, a read-only
index and an executable arena of up to 64 MiB. Linux reserves the span
before mapping the regions, leaving the guard page and unused compiler
pages inaccessible. Every thread of that address space shares the cache,
the arena and the control page, and keeps its own execution state, credit,
statistics and page descriptor. A `clone(CLONE_VM)` thread therefore enters
warm, while `fork` leaves the child with none of it. Child tasks share the
executable compiler image. A failed exec keeps the existing cache. A
committed exec replaces it.

### Dispatch and recovery

The [dispatcher](../crates/seedbox-pv-translator/guest/dispatch.S) runs
with the application's registers and condition flags live. X16 points to
the control page, X17 carries the target and W18 holds the credit. Rust
[recovers interrupted execution](../crates/seedbox-pv-translator/src/policy/recovery.rs)
using the exact instruction offset. Assembler assertions pin the
offsets immediately after each debit so recovery can tell whether the
entry has already consumed credit. Scalar `memcpy` and `memset` let the
freestanding compiler use scratch memory without touching live vector
registers. The [instruction audit](../crates/seedbox-pv-translator/guest/check-instructions.sh)
checks the compiler and policy for vector instructions. Both also use the
[kernel audit](../crates/seedbox-machine/guest/kernel/arm64/audit.py) for
hardware counters, entropy sources and timed waits.

The dispatcher debits one credit per logical entry. Ordinary hits check
the original PC, remaining instruction allowance, mapping generation and
source bytes in user mode. The dispatcher compares up to four words at
a time. It reads the entry address first, peeling a leading word for odd
lengths. A truncated mapping therefore reports the original PC in SIGBUS
even if the block was cached. An inline comparison that misses retries
the lookup with its credit already spent.

A miss fetches at most 64 executable words up to the page boundary, then
runs the [compiler](../crates/seedbox-pv-translator/src/block.rs) in the
kernel on private storage and validates its layout and recovery steps. The
same compiler is still mapped in the image for an EL0 round trip, which the
host tests drive through the control page's scratch block. Each entry packs the emitted code, aligned
literal pool, original instructions and recovery steps in a single page.
The kernel pins that page, so a fault can recover by walking its headers
without faulting again. The application has no writable code alias.
On exhaustion the task clears its index before reusing the arena.

The compiler, kernel and host tests share the same [Rust policy](../crates/seedbox-pv-translator/src/policy.rs).
The [runtime](../crates/seedbox-pv-translator/src/policy/runtime.rs) restores
the application frame before requesting a charge, a source read or a
publication. W18 holds the credit during execution. Rust saves it in
private task state across interrupts, compiler calls and system calls.
Linux sees the logical frame before syscall handling and pending return
work. These paths use a private snapshot for recovery. On the final
return, IRQs are masked on the sole vCPU. Rust can recover an interrupted
translation and set up dispatch in one short borrow of the pinned control
page.

The shared cache remembers up to sixteen syscall successors in immutable
text, direct-mapped by PC. An exact hit keeps the application's X17 live and enters the destination
at its usual debit. A restart resumes the already paid syscall. Signal
delivery cancels the restart, and revoking text or clearing the cache
invalidates the link.

Linux supplies mapping attributes and reads the requested words. Rust
chooses the fetch span, rechecks the mapping generation and task switch
count, reuses matching versions, packs new slots and resolves links.
The [page interface](../crates/seedbox-pv-translator/src/policy/cache.rs)
lets Linux pin storage and synchronize instructions. Rust publishes
the index head with a release store. Fault recovery can only borrow an already
pinned page and never follows pointers from the control page.

Pinning a cold page is the only storage call that can sleep, and Linux then
runs a sibling thread of the same address space. Publication therefore pins
the destination, the fast target and the bucket first, re-checks the task
switch count, and mutates nothing until every page it needs is resident. All
other accesses take the resident path, so a cold index page reads as an empty
bucket: it can hold nothing, because its page is pinned before the first
entry is published into it. For the same reason the kernel entry points hand
out the shared cache one span at a time, with every sleeping call between
spans, and each thread keeps its own descriptor and its own copy of the
statistics for Linux to copy out.

The [kernel adapter](../crates/seedbox-pv-translator/src/kernel.rs) calls
Linux directly. Recovery and final return use narrower Rust traits with
no allocation, publication or charging operations. The guest build checks
for vector instructions and limits imports to the
[Linux interface and scalar memory routines](../crates/seedbox-machine/guest/kernel/boundary/policy.imports). Run
`cargo test --locked -p seedbox-pv-translator` in the dev shell to exercise
the same path with in-memory pages and simulated Linux events.

### Linking and progress

Readable blocks with a full allowance can check the mapping generation
and original bytes inline. When the checks do not fit before the literals,
a three-instruction entry passes the header to the dispatcher without a
hash lookup. Both paths consume one credit before reading the first
instruction at the target PC. If the file was truncated, Linux reports
that address in SIGBUS. A failed comparison retries lookup with the
debit already paid. The dispatcher saves the original target so a miss
or interruption can recover it even after X17 advances.

Rust can link a direct branch when it publishes either end. It patches
one instruction while the owning thread is in Linux and synchronizes
the instruction cache. The address space keeps up to four unresolved
branches per bucket in a 256-bucket table (16 KiB). Publishing a target
can link several callers at once. If a bucket is full, Rust replaces the entry
with the lowest source offset. The displaced branch still reaches the
dispatcher. A cache reset clears both the table and the index.

After a progress payment, Rust can refresh a displaced indirect target
from the pinned index and code pages. It checks the full target PC and
keeps the destination's entry guard. A miss leaves the dispatcher path
intact. Refreshing the slot never triggers a payment or a source fetch.

A logical block ends at a taken transfer, a syscall, explicit code
publication or the 64th original instruction. An untaken conditional
continues the same paid block. Its taken exit records the source word,
even though its slow path lives after the body. A fragment has room for
fourteen such exits. Running out of space or reaching a page boundary resumes
with the exact unused allowance. Mutable and immutable mappings follow
the same accounting rule.

When an `ADR` or `ADRP` writes X16 or X18 and the next instruction loads
through that register, the [compiler](../crates/seedbox-pv-translator/src/block.rs)
can hold the address in the load destination. This requires an unsigned-offset
64-bit, 32-bit or byte load, including one that reloads the same reserved
register, whose destination is not the zero register. A `CBZ`, `CBNZ`, `TBZ`
or `TBNZ` on that register immediately after such a reload folds in as a side
exit. The compiler saves the logical address before the load. If the load
faults, recovery keeps that address, restores the old destination and
resumes at the load. Each original instruction counts once.

For immutable text a linked call can use a second entry to a short leaf
that ends in `RET X30`. Every preceding instruction must be directly
copyable and leave X16, X18 and X30 untouched. The caller saves its logical
link in the control page before a native BL. Recovery restores that link
at every point inside the leaf and at the return site. Indirect callers
and interrupted work use the ordinary entry with a logical link.

On its first ordinary return an immutable block traps after capturing
X30. Rust learns that target, leaves a second trap, and learns one more
before restoring the normal indirect lookup's register save permanently.
For each learned destination that is immutable and within reach, a guard
compares X30 with its full logical PC and branches to its X17 restore.
All other callers keep the normal lookup. A non-leaf `RET` can also carry
its own inline copy of the fast target lookup. Both instructions and the
destination belong to the same shared arena and expire together. The patch
is applied only after the trapping thread has recovered its registers out
of the shared control page.

### Changes to executable mappings

Linux invalidates execute checks when it changes the protection of an
executable VMA or removes it, including replacement and partial failure.
Readable mappings generally need a byte comparison at every entry because
another mapping can modify the same bytes. The kernel's vDSO and private,
read-only text in the initial executable can skip the comparison. Linux
identifies the vDSO by its mapping object and denies writes to the running
executable. A protection change, removal or forced write to either disables
fixed links for the address space.

The translator kernel also marks regular ramfs files unpacked from the boot
archive. A private, readable, executable mapping can use fixed links while
the file remains marked and there is no write permission, writer, writable
shared alias or private copy. Granting write access through any name
permanently clears the inode mark and advances a guest-wide counter before
the writer proceeds. Changes to executable mappings and forced private
writes advance a local counter for affected text. A file mapping cannot
have links before the first instruction fetch through that open file.
VMA splits and merges preserve that file reference.

On the single guest CPU, each task checks both counters on the final
interrupt-masked return, including syscall returns. It recovers any stopped
instruction before discarding stale links and keeps the unused part of a
paid block. Execute-only mappings require a fresh kernel fetch.

The mapping fixture runs on both tmpfs and ramfs. It checks a write through
a hard link from another process, shared writes after close, private copies,
truncation and the charge count across a write grant. It also replaces code
with identical bytes without execute permission and tests a signal handler
that repairs permissions. A misaligned indirect target must report its
original address in both the saved PC and the SIGBUS record, even after
a hit on the aligned address. For truncated three- and 35-word blocks the
fixture compares cold and warm fault addresses, cache misses and credits
spent, including the partially consumed period.

The [transition fixture](../crates/seedbox-machine/src/pv/guest_translator_transitions.c)
checks system-register reads into X16 and X18, successful and failed exec
after vfork, and a non-root launch of an execute-only file. It also checks
the original PC on a floating-point trap. For MOPS copy and set operations,
the fixture enters the middle or final instruction with the wrong operand
format and checks that Linux restarts at the original prologue. The guest
reports a skip for each unavailable CPU feature.

The [register fixture](../crates/seedbox-machine/src/pv/guest_translator_registers.c)
keeps application values in X16, X17 and X18 through every shape that
distinguishes their handling: loads and stores based on each register, loads
into and stores of it, moves, arithmetic, address formation, branches on and
through it, exclusives and atomics naming it, pair and writeback forms, cache
maintenance, and faults whose handler reads the saved register and rewrites
the one the retried instruction needs. Every shape also carries the other two
reserved registers, so a borrowed register or a spilled credit that escapes
shows up as a changed witness. A raw clone and four threads repeat the
shapes, and a sender thread interrupts a loop holding all three live, one
acknowledged signal at a time. The fixture prints the number of shapes it
checked and nothing else, so the untranslated run at period 0 and the
translated runs must print the same line; its own statistics prctl rejects a
translated run whose compiled blocks and debits did not grow.

X16 points at the control page and W18 counts remaining credits. Instructions
using application X16 temporarily borrow an unused register. Application
X18 accesses spill the credit to the control page while X18 is live. On a slow
transfer, X17 carries the original target. A direct call records the target
in its last literal, so Linux can resume at the callee after the link register
changes even if the branch skips X17 setup. Each emitted word has a two-byte recovery
step naming the original instruction and any displaced value. A physical
split, code miss or resolved fault resumes the paid block with its remaining
allowance. A branch to the same address incurs a new debit.

`DYNAMIC HOT` checks a period-one loop, its compilation count, direct and
indirect calls, live flags, and X16 through X18. An indirect branch to a
cold index page must preserve a live reservation through the first store
attempt. `DYNAMIC PRIVATE` checks that a `CLONE_VM` child reuses the shared
cache, compiling only its own new blocks, while its credits and charges stay
its own. `DYNAMIC SIMD` checks both halves of all 32 vector registers, FPCR
and FPSR across translation and system calls. The host restores a checkpoint
during the loop and compares another fresh run at different stop intervals.

The [charge fixture](../crates/seedbox-machine/tests/fixtures/pv-dynamic-charges.S)
runs the same loop with a one-entry cache and the default cache. Each
iteration crosses a page and exhausts the conditional exit slots before
an indirect call, a syscall and a direct call. The guest checks the charge
counter immediately before and after logical entry 98 in both runs.

### ARM64 instruction handling

| Instruction family | Guest behavior |
| --- | --- |
| Integer, FP, Advanced SIMD, crypto, address modes, acquire/release and LSE | Execute the original word. Expose application X16 and X18 for explicit and implicit operands. FP and SIMD never spill into the compiler. |
| ADR, ADRP and literals | Form original addresses. Integer and vector loads still access application memory and can fault there. |
| Branches, calls, returns, SVC | Dispatch using logical targets and link addresses. Linux sees the original syscall successor for restart. |
| UDF, HLT, DCPS1–3 and the other encodings the processor refuses | Deliver SIGILL at the original instruction. This lets a JIT invalidate an entry with a debug-only instruction and handle the trap in application code, and leaves a feature probe or a stale function pointer behaving as it does without translation. |
| TLS, counters, flags, wait hints | Leave application TLS, NZCV and Linux counter emulation intact. Return zero for TPIDRRO_EL0. Elide waits so a thread can still reach progress. |
| CTR_EL0, IC IVAU and DSB | Clear DIC in the guest-visible cache type. Execute maintenance and end the logical block at publication. |
| Load/store exclusive and CLREX | Retain the address, values, size and epoch. Compare under a fresh native exclusive pair, retry physical monitor loss, and recover successful stores without repeating them. |

A word no sub-decoder recognizes gets one of two answers. An encoding that
is architecturally unallocated, UNDEFINED at EL0, or part of an extension
this kernel does not offer becomes the permanently undefined word, so the
application takes its own SIGILL; the translator counts every such word in
its statistics, so a decoder gap cannot hide as an application bug, and the
guest kernel also logs a rate-limited `pv-undefined:` line naming the task,
PC and word. The counter is the record a test or the host asserts: that line
is a debugging aid, kept off the console by the default `loglevel=4` and not
among the `pv-translator:` diagnostics the supervisor forwards, printk's
limiter is per call site rather than per task, and a published block can hold
an undefined word that never executes.

An encoding the processor would execute, or whose behavior is
IMPLEMENTATION DEFINED, stays fatal: the thread group
exits with status 125 after a `pv-translator:` line naming the family
(unpredictable, system, atomic, load/store, or unmodelled), the application
PC and the word. That covers the reserved register fields and writeback
shapes, the unmodelled atomic extensions (LSE128, LRCPC3, THE, D128), the
system-register and cache-maintenance space outside the EL0 set, MOPS
without a model, and the tagged and three-source reserved fields. Faking
SIGILL there would hide an incomplete decoder. The remaining fatal reasons
name themselves too: an invalid compiler window, an arena out of branch
range, a logical address overflow, an invalid block and a compiler trap.

The guest kernel can advance a live reservation across a private trap or a
resolved fault on a translator page only if the epoch is unchanged and no
task switch intervened. Rust checks the fault address because translated
instructions can fault on application data. Signals, application syscalls
and application faults clear the reservation. The standalone
exclusive fixtures also cover overlap, discarded results, consumption,
read-only store faults and the original full-width status register.

## Fixed-layout recovery probe

The [decoder](../crates/seedbox-pv-translator/src/aarch64.rs) reads one
little-endian A64 instruction at a time. It reports the operation, original
target, register and flag dependencies, and memory access. Only explicitly
recognized address-independent instructions can be copied. The library
uses `no_std` and has no dependencies. For the decoder and emission unit
tests, run `cargo test -p seedbox-pv-translator --locked` in the dev shell.

Inside the guest, the [launcher](../crates/seedbox-pv-translator/examples/boundary/main.rs)
translates up to 64 instructions from the template. Its test emitter relocates
ADR, ADRP and literal loads, fixes direct branches after layout, and routes
SVC through the syscall gate. Indirect transfers use a checked table of local
targets. Calls place the original return address in X30. An interruption
between updating X30 and taking the branch recovers the old link from X16.
The launcher writes the finished ELF to the guest filesystem and execs it.
Both Rust targets forbid unsafe code.

## What crosses the boundary

[The fixture](../crates/seedbox-machine/tests/fixtures/pv-boundary.S) runs
the source program natively first. It then arms its next exec with a private
prctl and executes itself. The [test kernel](../crates/seedbox-machine/guest/kernel/boundary)
takes the ELF entry as the base of a fixed layout.

| Offset from entry | Role |
| --- | --- |
| 0 | Logical application addresses used by Linux, signal frames and rseq |
| 4096 | Emitted code whose instruction ranges map back to the first page |
| 8192 | Two-instruction dispatcher, then syscall, progress and fetch gates |

The [Rust probe](../crates/seedbox-pv-translator/src/policy/probe.rs)
saves the application's X16 per task. It selects the cache offset
for Linux's logical PC and passes the rebased target to the dispatcher in
X16. The fixture reserves X17 for a gate's logical successor. A syscall
installs that successor before Linux processes the call.
A restart rewinds four bytes to the gate branch. Private BRKs charge one PV
progress event or fetch one aligned instruction word. Ordinary exceptions
recover the logical PC before return work. Illegal instructions also need
early recovery for the signal's fault address. After Linux chooses a new PC,
the kernel redirects through the dispatcher again.

## Recovery rows

The arming prctl copies up to 64 eight-byte rows into the task. Each names
a half-open byte range in the cache, a logical byte offset, a kind and a
register. The cache ranges exactly cover one page. Logical entry ranges
are ordered and disjoint. Validation happens before arming. No user pointer
or lookup that can fault survives into the IRQ-masked return path.

* A linear row pairs each emitted word with a successive logical instruction.
* An expansion maps all its words to one instruction. Restart enters at
  the first word.
* A restore row recovers the specified register from physical X16 before
  restoring application X16. It cannot be a dispatch target. It names the
  original instruction before a store commits and its successor afterward.

## Interpreting a failure

The guest prints `BOUNDARY FAIL` and a stage number. Stage 1 checks entry,
TLS and fetch. Stage 2 checks six progress periods. Stage 3 checks clock
dispatch. Stages 4 and 5 inspect signal frames and resume after an illegal
instruction and a data fault. Stage A interrupts an expanded store before,
during and after the write. The signal handler edits the borrowed register
and supplies a valid data address on retry. The final pointer and adjacent
word check that the store committed once. Stage B runs the generated code
with the same result checks as the native pass, including a backward branch
over a call, BLR X30, flags, X18 and a real syscall. A deliberate data fault
after the syscall must resume at the translated load using an edited register.
Stage 9 checks rseq abort and commit PCs.
Stages 6 through 8 cover clone, pipe reads and the signal sender. The sender
observes the blocked syscall through procfs and waits for an acknowledgement
before supplying data.

The host requires ordered markers and shutdown. It compares simulated end
time, execution evidence and the full-state digest across a boot, a branch
restored during metering and another fresh boot with different stop spacing.

The fixed-layout test emitter requires a fixed ELF, a stable 512-byte output slot and
local branches. It rejects uses of X16 and X17. The surrounding supervisor,
progress loop, gates and signal handlers remain hand-written. These
constraints only apply to the fixed-layout fixture.
