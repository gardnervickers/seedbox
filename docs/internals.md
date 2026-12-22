# Technical details

## Bounded clock reads and progress

PV clock reads charge time but yield before crossing the VMM's published bound.
A computation-only loop instead advances through DynamoRIO block-entry budgets and charged syscalls.
x86 kernel cpu_relax hooks also charge bounded reads with interrupts masked; arbitrary assembly loops do not.
Each direct reclaim attempt in the page allocator costs 100 us. Allocators retry there until an
out-of-memory victim exits, and with the clock stopped neither the tick that schedules the victim
nor the OOM reaper's timer would come.
The [client](../crates/seedbox-machine/guest/progress/progress.c) also replaces x86 RDRAND/RDSEED with guest entropy.

Syscall charges sample their price once. Each segment keeps its first clock read
and interrupt unmask, then charges the remaining ticks together up to the published
bound. A stopped continuation retains the unpaid charge in guest state.

A yield only for the run's bound (before the machine's own wake, taking no deferred
interrupt) depends on where the host ends the run, so the [worker](../crates/seedbox-machine-pv/src/machine/pv/worker/mod.rs)
records nothing for it and advances no reservation epoch; a stopped page publishes the
machine's wake as its bound, and a run that delivers nothing adopts nothing.
Reads before the kernel maps the page count without a bound, so at clock setup the
guest charges them up to each published bound, yielding between runs. A guest that
goes idle blocks there, also exactly at the run's bound and before its own wake: a run
ending at the horizon would re-enter it for an idle exit of its own, and one that ran
on to the wake would take its timer before an input the host applies at that time.

Some syscalls are not application work at full price. The PV clock leaves the vDSO
without a clock on both architectures, so time syscalls (`clock_gettime`,
`clock_getres`, `gettimeofday`, and x86 `time`) cost only the clock read they make.
The translator also makes syscalls for itself: suspending threads to flush rewritten
code, returning from its signal handler and waiting on futexes. On ARM its syscall
stubs put a fixed mark in x7, which arm64 syscalls leave unused, and the kernel
charges a marked syscall a tenth of a syscall. A JVM makes millions of these while
it starts, and at full price they dominated simulated startup time. Marked `mmap`,
`munmap`, `mprotect` and `gettid` cost nothing: they commit the translator's heap
and code-cache pages and look up a thread's id before its TLS exists, so their
count follows the translator's own layout. Futex, yield and signal syscalls keep
the tenth, since the translator waits in loops of them. Some application requests
arrive as marked syscalls too, since the translator carries them out with its own
stubs: signal actions and masks, interval timers, `close_range`, and the
application's `brk`, which it emulates in a 4 MiB marked `mmap`. Growth short of
that mapping's end makes no syscall, growth to or past it is a marked `mremap`,
which keeps the tenth, and a shrink is a marked `munmap`, which the kernel cannot tell from the
translator's own, so it is free. No marked syscall takes a preempt fault draw.
The progress call is recognised first, whatever x7 holds. x86 has no such mark yet
and charges translator syscalls in full, as system time.
The fork asks a freshly exec'd process's thread id once, at early injection,
instead of once per lock DynamoRIO takes before the thread's TLS exists: on both
architectures, about 7,600 fewer `gettid` calls in every process start.

On ARM the guest kernel serves `clock_gettime` and `gettimeofday` in its EL0
synchronous vector, before the generic syscall entry
([vector](../crates/seedbox-machine/guest/kernel/arm64/seedbox_vector.S),
[fast path](../crates/seedbox-machine/guest/kernel/arm64/seedbox_fast.c)): the
syscall's one clock read, the timekeeper readers' arithmetic and a store through
the exception table. It declines without changing anything whenever the syscall
could behave differently: a read past the machine's own wake (the worker publishes
it beside the bound) or with a deferred interrupt, syscall work (seccomp, tracing,
single-step), pending return work, another clock, a timezone or a faulting store.
A read past only the run's bound yields there, masked, and goes on: declining
would leave a different kernel stack wherever the host ended a run. An interrupt
raised at that yield is deferred, and the syscall takes it. Values and charges are
the syscall's, so simulated time does not change. Interrupted kernel PCs feed the guest
RNG, so the code sits in the padding before the end of kernel text and its symbols
are left out of kallsyms: no existing kernel address moves.

Guest time advances only inside the kernel, so every timer tick interrupts kernel
mode and tick accounting would charge all translated compute as system time
(`utime` zero, `ITIMER_VIRTUAL` never firing). The progress client passes a fixed
first argument to its `getpid`, and on both architectures a tick that interrupts
that call's charge directly counts as user time. RCU and the scheduler still see
kernel mode, and the charge itself is unchanged.
The exclusives workload's [CPU-time check](../harness/acceptance/images/exclusives/cputime.c)
requires compute to accrue user time and fire `ITIMER_VIRTUAL`, and syscalls to stay system time.

Progress instrumentation decrements a per-thread block budget without changing
application flags. x86-64 keeps the budget in thread-local storage and charges
through RCX, saved there and restored before application execution. Every block
charges once, and the instrumentation keeps one length, so DynamoRIO's charged
syscalls for code-cache growth stay the same.

ARM keeps the budget in X18 (the fork's `dr_reserve_x18()`): each block charges
with `sub x18, x18, #1; cbz x18, tail`, no memory access. DynamoRIO treats X18
as an application register, so cache exits, clean calls, syscalls and signal
interruptions carry the budget for free. The application's own X18 lives in a
client slot. A block whose application instructions name X18 renames it there to
a register the block is about to overwrite, or else saves one, loads the
application's value into it and puts both back after the last user. A branch on
X18, a syscall between users or an instruction DynamoRIO rewrites instead swaps
the application's value into X18 around those instructions, never across a
syscall or the block's last instruction. The fork takes `br`/`blr`/`ret` targets
on X18 from the slot, shows the slot in signal frames, restores it from
`rt_sigreturn` frames while the register keeps the current budget (no refund for
the handler's blocks), and starts new threads with the full budget and the
parent's slot. The client's restore-state event repairs X18, the slot and a
borrowed register for a fault or suspension anywhere in a block, from the
instruction list or, for stored translations, from the fragment's own code.
The charge goes in as raw words, encoded once by DynamoRIO's encoder: process
start-up is mostly block building. The fork keeps such raw meta instructions'
notes and NULL translations if it ever decodes them, and its flags scan stops at
them rather than decoding.
The exhaustion stub is the block's cold tail: the fork puts the block's final
exit before the client's `DR_NOTE_COLD_TAIL` label, so the charge's branch falls
through on every entry but the exhausting one. Fragments are smaller than with a
padded inline stub, which changes the code cache's growth.

Exhaustion branches to one shared routine instead of emitting a context-save
sequence in every block. On x86-64 it first puts RCX back; on ARM it reloads X18
with the budget plus one. Its clean call then charges progress and resumes the
block from its start, refunding the repeated charge. A pending signal, JIT
synchronization or flush completes in DynamoRIO's dispatcher, so the client
redirects through it. On ARM, when the dispatcher would do nothing but look the
block up, the fork's `dr_redirect_entry()` finds the block's cache entry
instead, and the clean call returns into a routine DynamoRIO wrote at the end of
the client's page, which enters it, or leaves for the dispatcher after all if a
signal has arrived since. The routine is not among DynamoRIO's generated
routines, whose size decides how many pages it keeps committed.
`dr_redirect_entry()` never waits: it tries the locks the lookup needs and
refuses when one is held, as the dispatcher would wait for it. Neither path
makes a syscall of its own, short of waking a thread that began to wait for one
of those locks, so the guest sees the same charges. x86-64 always redirects
through the dispatcher.
Charge instructions have no application translation and cannot be relocation
points.

A syscall that DynamoRIO can ignore, and whose number its block sets, runs in
the code cache. By default DynamoRIO keeps such a block in the thread's private
cache, and a private block never links to or from a shared one, so every run of
it leaves the cache twice. On ARM the factory passes the fork's
`-shared_ignorable_syscall_bbs`, which shares those blocks; x86-64 does not
pass it. Syscalls DynamoRIO must see (signal masks and waits, memory maps,
descriptors, process control), and those whose number the block does not set,
still go through the dispatcher. The option is part of execution semantics: a
thread that builds no private syscall block does not commit its private code
cache or that cache's heap pages. DynamoRIO's memory syscalls for those pages
are free, but the option still moves multi-threaded runs.

## Reference TCG machine

TCG budgets QEMU icount steps, not retired instructions: REP I/O costs per iteration plus a final check.
The TSC and LAPIC timer both count guest nanoseconds, so the guest command line states both rates instead of calibrating them at boot: `tsc_early_khz`, and `lapic_timer_khz` from the TCG kernel's [patch](../crates/seedbox-machine/guest/kernel/tcg-x86_64.patch).
Idle reports its next virtual timer but cannot jump time itself; the Driver advances the shared clock.
A run's budget splits a translated block as a timer deadline does, and finds nothing newly pending there:
timers run between blocks, and an I/O instruction that raises an interrupt ends its block. A run that starts
where the last stopped, with nothing to deliver, adopts no time. A run too short to complete one instruction,
which a throttled machine can get, is charged to the next instruction only after its CPU has taken what was
pending at its start, and a CPU that stays halted is charged nothing. So where runs end leaves no trace.
The microvm board has no RNG-seed provider and QEMU's `-seed` never reaches the guest, so each boot appends
`seedbox.entropy=<boot seed>` to the kernel command line; Linux mixes the command line into its pool before
its first draw. PV instead passes the seed as a device-tree `rng-seed` (ARM) or `SETUP_RNG_SEED` (x86).
A bounded run has no host read timeout; only test-support adds a 600-second stuck-process watchdog.
The [adapter](../crates/seedbox-machine-tcg/src/machine/tcg.rs) merges frame, console and lifecycle output in occurrence order.

## Machine time bases and clock faults

Drift scales the whole machine, not just clock reads, using an exact piecewise mapping in 1e-9 ns units.
Inputs round down into machine time; outputs/deadlines map to the earliest simulation nanosecond reaching them.
Rate changes preserve accrued drift and remap pending timers; control payload times remain simulation time.
The [projection](../crates/seedbox-driver/src/clock/projection.rs) belongs to the Driver, outside Machine snapshots.

## Wall time across reboots

Fresh execution derives its epoch from the newest image creation time, not the host clock, with an 86400-second floor,
so rebuilding an image moves simulated time; replay keeps the epoch.
Every boot adds the machine counter and its own offset to that epoch; kernel monotonic time alone would restart at reboot.
The offset, within ±5 ms, [derives](../crates/seedbox-machine/src/clock.rs) from the boot seed and reaches the guest as `seedbox.clock_offset_ns`;
machines sharing one wall clock would seed clock-based randomness identically.
Realtime steps change kernel state and expire with the boot, whereas Driver-owned drift survives it.
The [supervisor](../crates/seedbox-machine/src/pv/guest_service_init.c) initializes realtime before announcing Ready.

## Staggered initial boots

Each initial machine but the oracle waits, switched off, for a seeded time below 50 ms before its first boot
([`Driver::stagger_boots`](../crates/seedbox-driver/src/driver.rs)), so services start in a varying order.
It drops the frames that arrive before its boot time, never later ones its first run has not reached yet;
a request admitted for it boots it early. Spawns and reboots boot at once.

## Prepared boot inputs

Repeated OCI preparation reuses finished boot archives and logical filesystem views
through content-store records. The [key](../crates/seedbox-driver-execution/src/driver_world/preparation/cache.rs)
covers runtime/engine bytes, the logical rootfs, resolved launch and mounted configs,
generated machine setup, epoch, progress budget and memory. Hits verify the boot
manifest, each of its segments and the view; missing objects render again. Image resolution, runtime validation, boot
memory checks and retention of the complete replay closure still run on every preparation.
A server hashes the engine and runtime files again only when their identity (inode,
length, times) has changed since it last did, and remembers a file only once its
last change is two seconds older than the hash: every change sets ctime to the current
time, which ordinary writes and timestamp calls cannot set back
([settled files](../crates/seedbox-driver-execution/src/settled.rs)).

## Page-aligned boot archive files

The boot archive [renderer](../crates/seedbox-machine/src/application.rs) starts the data of each regular
file of 16 KiB or more on a 4 KiB page of the archive, by padding the entry's name with NULs. Linux reads a
name as a C string and skips an entry whose name field is longer than PATH_MAX, so a file whose padding would
not fit stays unaligned. Tree, entry order and inode numbers are the unaligned archive's, and any newc reader
unpacks it; Seedbox's readers take a name up to its first NUL ([engine](../crates/seedbox-driver-execution/src/driver_world/boot.rs)).
The archive starts on a page of guest RAM, so such a file's whole pages lie on guest pages.

The ARM PV kernel's unpacker takes those pages in place: each whole page of a page-aligned file becomes that
ramfs file's page, as a write would leave it, and only tails, small and unaligned files are copied
([`initramfs_adopt.c`](../crates/seedbox-machine/guest/kernel/arm64/initramfs_adopt.c), spliced into
`init/initramfs.c` by `apply.py`). The pages no file took are freed without the 0xcc fill. The code is inlined
into `__init` functions and adds no symbol, and its one string is init data, so no kernel text or data address
moves (kallsyms lists init symbols too, and a new string literal is not shared with an identical one elsewhere);
`System.map` outside the init sections stays the same. The root the
guest sees is the same (contents, inode numbers, times, directory order, `statfs`). `MemFree` and `MemAvailable`
read higher after boot: the kernel frees fewer archive pages one by one, so fewer stay on the per-CPU free lists,
which those counters leave out; total free memory is the same.

## Boot segments

A machine's initramfs is three newc archives one after another
([`BootSegments`](../crates/seedbox-machine/src/application.rs)): the machine's
recipe, setup and clock; the backend's init, its formatter for a machine with named
volumes and, on PV, the protected runtime tree at `/seedbox/progress`; and the image's
`rootfs`. Linux unpacks each in turn; a trailer ends its hard-link table, so no link
crosses segments. Each segment ends with NULs up to a 16 KiB boundary, which Linux and the
engine skip, so every segment starts on a page of the archive and of guest RAM, and a
page-aligned file (above) aligns within its own segment. A runtime segment that puts files under `/seedbox` names it again,
which Linux keeps, applying the same owner and mode. A view without its own `/seedbox`
takes the runtime's directory, so the image segment depends on the runtime as well as
the view. Machines of one image and engine share the image segment byte for byte, and
machines of one engine with the same need for a formatter share the runtime segment.
The store keeps each once: sharing is by content digest only, never by the view or
engine a segment came from, and the prepared boot cache keys on the runtime.

A prepared machine's `bootArchive` names a small manifest: the segment digests and
lengths in order, and the digest and length of their concatenation
([`boot.rs`](../crates/seedbox-driver-execution/src/driver_world/boot.rs)). The
per-segment digests and the total length are the check; the concatenation's digest is
informational, and booting does not hash the composed bytes. The retained inventory
lists the segments as artifacts, so the closure, export and reclamation carry them like
any other input. A `bootArchive` that is a newc archive is booted whole, as its own
only segment; one replaced with a manifest the definition did not prepare is refused,
since its segments are outside the closure. The PV worker's Load maps each segment's
input (a link to its store object) at its place in guest RAM, as it maps a whole archive,
copying a segment only where it cannot start on a host page; machines of one image map
one image segment file and share its page cache. QEMU takes a single initramfs file, so TCG writes each machine's composed
archive into the run's scratch, one full-size file per machine per run; a whole archive
is read in place. The memory floor sizes the composed length.

## PV round execution

Every machine runs on the thread that steps the Driver. A TCG world runs its
machines inline, one after another. In a PV world the Driver starts each
runnable VM on its own request ring and sweeps the reply rings. A ready VM can
take its next lane input while another VM is executing.
The Driver stages each machine's outputs until the barrier, where occurrence
time and machine identity determine their order. One producer owns each ring.
It publishes a completed message with one commit, or streams an oversized
message in pieces as the reader frees space.

A VM increments a shared counter after publishing a reply or freeing room for
a partial request. The coordinator samples the counter before scanning, arms
the outstanding VMs for one sleep, then checks the counter again. The first
armed VM to claim that sleep writes its ticket to a shared pipe. The coordinator
also watches the individual worker pipes for EOF, including while a ticket is
owed. One Driver at a time holds the doorbell. Another in the same process
sleeps in its oldest run for that round, on that worker's own pipe. The default
spin ceiling is 200 µs in the coordinator. macOS ARM64 with timed WFE uses a
monitored wait and a 400 µs VM ceiling. Other hosts, including Macs without
FEAT_WFxT, use bounded spinning and a 1 ms VM ceiling. Both park sooner after consecutive unproductive spins.
A PV machine on a clock without drift has a timed inbox: its lane run goes to the round's end and is given
every frame that arrives for it before then, instead of ending at each arrival. The worker makes, inside the run,
exactly the runs the client would have made: to each frame's time with the frames due then, and on from a block at
its wake or the next frame, whichever comes first, also in a lane with no frames. Frames it did not reach (an exit,
a breakpoint, a held disk request) go back to the lane. Tests turn this off with `Driver::set_timed_inbox` and, for
whole runs, a submission's `noTimedInbox` option, which only a `test-support` build accepts.
[Round loop](../crates/seedbox-driver/src/driver/round.rs) ·
[Lanes](../crates/seedbox-driver/src/driver/lanes.rs) ·
[Wake protocol](../crates/seedbox-machine/src/host/doorbell.rs)

## Same-time controls

Outputs of one instant are ordered by machine, then emission, whatever the rounds: a commit holds output stamped
at or after the earliest time any machine can still emit, unless a timeline item, a frame for a paused
receiver or the end of the run is due at its barrier, or the host admits an input there. Such a needed barrier
commits everything held first: committed outputs precede due timeline items, then frames, then timer wakeups;
same-time items are FIFO. A run that only continues from any other barrier maps machine times from the nanosecond
before it, so a slow clock's shared machine nanosecond maps to its first simulation nanosecond.
A timer wake starts at the timer's machine deadline, which a fast clock can place inside the nanosecond it wakes at.
A running machine takes those frames and its due timer at the start of its next run, which starts there.
A paused receiver admits frames at their arrival's barrier in a zero-budget run, which starts at the barrier's
machine time even when a fast clock put its timer's deadline before it. A machine held at a breakpoint is held
from its hit, whichever commit carries the hit: it takes frames at their arrival in its lane, without a budget.
A running machine gets a zero-budget run, with its due timer, before a later item due then for it and before
final evidence is read.
A host input is prepared against the state its commit will see: output held at the barrier is applied to copies
of control and, when frames are held, of the network, and a held call that would fail the commit fails the
preparation instead.
Plans created by admission append behind existing items; delayed guest replies belong only to the calling boot.
What follows from a machine's output or exit (a guest call's admission, a reply, a released command, a flush reply)
is due one network latency after it, never at the commit that carried it, and queues in output order.
The [Driver](../crates/seedbox-driver/src/driver.rs) assigns fault IDs at admission, never for future overrides.
Where rounds end is the host's: policy [evidence](../crates/seedbox-driver/src/driver/evidence.rs) holds no quantum,
commit count or commit time, so evidence at one time is the same under any stops or quantum, as long as
each machine blocks where it goes idle (the `Machine::run` contract).
Tests end rounds at seeded times with a [stop policy](../crates/seedbox-driver/src/driver/stops.rs): scripted
machines in `tests/driver_stop_policy.rs`, and whole runs through a submission's `stopPolicy` seed, which only
a server built with test support (the long suites' CLI build) accepts; any other refuses the submission. The
worker writes the seed to its stderr (the run's `vmm.stderr` diagnostic); submitting it again repeats the stops.

## Machine network delivery

Partitions survive reboots and stack by handle, but do not retract frames already routed.
A frame stamped T routes before a partition/heal due at T.
Admission-run output after that effect sees the changed policy; zero-budget receive can wake a paused machine.
A blocked receiver is runnable from a frame's arrival, so rounds end within one network latency of the earliest start of any machine, networked or not, even if it does not wake.
The [network policy](../crates/seedbox-driver/src/driver/network.rs) checks cuts before random draws and FIFO reservation.

## Simulated DNS

Machine N is 10.0.0.N/16 in service-name order; `/etc/hosts` names only loopback and the machine itself.
`/etc/resolv.conf` points at a [nameserver](../crates/seedbox-engine-core/src/dns.rs) at 10.0.1.1 that the
driver network answers in place of routing: A and reverse PTR records for current members with TTL 0, NXDOMAIN for
machines not yet spawned. Replies arrive one global latency later and ignore partitions and link policy,
so name lookup never stands in for a network fault.

## Disk state at boot end

Device reset preserves durable and volatile overlays; boot end discards the volatile layer exactly once.
Shutdown merely requests guest cleanup: only guest FLUSH promotes writes, and background writeback may precede it.
Live snapshots retain both layers without promotion; terminal snapshots contain boot-end policy already applied.
The shared [store](../crates/seedbox-machine/src/machine/disk.rs) completes requests synchronously and retains completed prefixes on error.

## Guest out-of-memory reports

The supervisor retains `/dev/kmsg` before entering the application image and
relays the supported Linux kernel's OOM victim records on the management channel.
Reports carry the victim PID, task name and anonymous RSS, before the application
outcome. Only a report naming the supervised leader explains `137 (out of memory)`;
an ordinary SIGKILL remains `137`. Boot identity comes from the Driver; each outcome consumes its own pending
report, so restarted applications cannot reuse an earlier kill. The world retains
the newest 64 reports, including their boots; diagnostics suggests raising `memoryMiB`.
Lost kernel records fail supervision with an I/O error rather than guessing a victim.

## Guest property evidence

Every supervisor serves `/run/seedbox/guest.sock` (and an abstract-namespace twin) and numbers a boot's guest sessions and each session's records from 1; it reports each session that closes, so the ledger stays bounded.
The kmsg reader that relays OOM victims also relays fatal-signal reports, enabled by `print-fatal-signals`, one per crash; on a machine without `allowCrashes` each is a violation.
The Driver reduces frames in output order and queues each flush reply one network latency after its flush record, for the same boot only.
Its [ledger](../crates/seedbox-engine-core/src/properties.rs) keeps first violations, which IDs were required or evaluated, and lost evidence, never a tally; it is Driver checkpoint and policy-evidence state.
Unmet requirements are read from the final report, so a run's verdict changes only at completion.

## ARM exclusive reservations

Host interruption can clear a hardware reservation without any guest write, making raw store-exclusive failure nondeterministic.
Translation retains address/value/size/guest epoch and retries physical monitor loss inside the exclusive pair.
Guest boundaries advance the epoch; watchdog and maintenance exits and bound yields do not. Value equality alone misses ABA.
The [translator](../vendor/dynamorio/core/arch/aarchxx/mangle.c) and kernel return hook assume one guest CPU.

## ARM code-cache consistency

The ARM translator flushes rewritten code when the application issues `IC IVAU` (`-no_hw_cache_consistency`).
Translated `CTR_EL0` reads clear DIC (`-fake_ctr_dic`), so applications cannot omit it even where the CPU would allow.
DynamoRIO's AArch64 default instead write-protects code pages and sandboxes self-modifying code.
That mode grew a Kafka broker to about 2 GB until it was killed, against about 250 MB with `IC IVAU`.
HotSpot null checks in inline-cache code (the fork's `suite/tests/jvm` IcNull) also crashed there at pc 0.
The [options](../crates/seedbox-machine-pv/src/machine/pv/factory.rs) apply to every application.

## Translator code layout

A guest page fault returns through the guest kernel like any other exception, so it reaches simulated time.
A process faults the first time it runs each page of DynamoRIO's own code, at points set by where each
function lands: an unused function added to the translator moved NATS simulated time by one or two faults
per process. Start-up therefore reads every page of the library's executable segments
(`find_dynamo_library_vm_areas` in `core/unix/os.c`), which puts those faults at one fixed point.
First touches of DynamoRIO's stacks and heap, and the syscalls it makes for itself, still reach simulated
time, so a translator change that alters them moves it.

## Editing DynamoRIO

[vendor/dynamorio](../vendor/dynamorio) is the maintained
[Seedbox fork](https://github.com/gardnervickers/dynamorio/tree/seedbox/release_11.3.0-1-backports),
based on upstream `release_11.3.0-1` with the four existing Seedbox backports.
The gitlink selects its source; [the Nix recipe](../crates/seedbox-machine/dynamorio.nix)
applies packaging adjustments and builds the launcher, core, public extensions and
SDK together. The progress client and test clients use that exact build's generated
headers, CMake exports and libraries. Source version metadata can remain 11.3;
the selected gitlink, rather than a release archive label, identifies the API build.
The recipe preserves C-only compiler flags for the baseline's type probes and uses
RelWithDebInfo to match its public SDK exports.

Follow the [README setup](../README.md#build) after cloning or switching Seedbox
revisions. Shell entry excludes submodules: direnv and
[the local reference helper](../tools/dev-flake.sh) use a plain `git+file` reference.
The helper URL-encodes the current checkout root, including linked Git worktrees
and paths containing spaces or URL syntax characters.

`cargo xtask build` and `build-assets` initialize missing submodules before
preparing assets. The PV guest assets no longer read the submodule; for direct
Nix builds of the DR fixtures, initialize explicitly and request submodules on
the initial fetch so Nix includes live DR edits:

```sh
bash tools/bootstrap-submodules.sh
seedbox_flake="$(bash tools/dev-flake.sh)?submodules=1"
nix build "$seedbox_flake#dynamorioTestFixtures"
```

A bare `.#` reference excludes the fork's source. The maintained fork has
no nested gitlinks: Seedbox's SDK, progress client and test fixtures do not use
upstream's optional elfutils, libipt or zlib source checkouts. drsyms remains
excluded from the SDK build.

[Asset bootstrap](../tools/bootstrap-submodules.sh) reads NUL-delimited index
gitlinks and initializes each missing checkout separately, then visits its
descendants. Initialized checkouts are never updated, even when their HEAD differs
from the gitlink. To deliberately align sources with a Seedbox revision, first
save local work, then run `git submodule update --init vendor/dynamorio`.

For coordinated edits, switch the submodule to `seedbox/release_11.3.0-1-backports`,
edit and verify it with Seedbox's PV asset build, then commit and push DR first.
Commit `vendor/dynamorio` in Seedbox to record the published DR commit and push
the Seedbox branch. Add new DR files to its index so local Nix builds include them.
The Mac builder exports tracked submodule files with local edits, excluding Git
metadata and ignored build output, to its Linux container.

## External DynamoRIO tests

The `dynamorio` named suite runs native Linux x86-64/ARM64 application fixtures
from [the maintained DR fork](../vendor/dynamorio/seedbox-tests),
with native controls, the packaged `drrun`, and a public drmgr/drreg client.
The fork owns the case sources, corpora, clients and case-specific runners.
Seedbox's existing Cargo targets compile the fork's Rust entrypoints directly,
preserving libtest names and feature gates. The manually dispatched native
integration workflow runs both architectures; ordinary Seedbox CI remains automatic.
Nix packages fixtures directly from the selected submodule, using its matching
SDK/runtime. General Seedbox test support and guest/PV integration stay here.
The time policy scans only `seedbox-tests/` within the fork, including its Rust
helpers and the narrowly marked native syscall subjects.
It checks signal context/vector/mask/alternate-stack restoration, live registers
and flags under instrumentation, and ARM load/store-exclusive application semantics.
Source-derived clients also check public flush operations, finite concurrent
memory queries, managed-runtime result models and JVM JIT floors. ARM-only codec,
hardware-instruction and exclusive populations remain explicit architecture cases.
Fixture `origins.json` records source paths, commits, hashes and adaptations;
retained saved inputs alone are not replay coverage. Client execution is asserted
independently. These host tests do not validate the
Seedbox guest epoch or executable-FD handoff, nor require KVM, root or Docker.

From the checkout root inside the development shell:

```sh
bash tools/bootstrap-submodules.sh
seedbox_flake="$(bash tools/dev-flake.sh)?submodules=1"
export SEEDBOX_DYNAMORIO_FIXTURES=$(nix build "$seedbox_flake#dynamorioTestFixtures" --no-link --print-out-paths)
export SEEDBOX_DYNAMORIO_DEBUG_FIXTURES=$(nix build "$seedbox_flake#dynamorioDebugTestFixtures" --no-link --print-out-paths)
bash harness/check.sh dynamorio
```

The checker requires prepared fixtures before building and runs portable checks
first; portable's `--all-features --no-run` compiles the integration entrypoint.
Cargo discovers cases in the feature-gated target. For a focused development run,
use `cargo test -p seedbox-machine --features dynamorio-tests --test dynamorio`.
The separate debug fixture package builds its public SDK, runtime and clients
from the same source with `Debug`; `prof_pcs` and replay controls require that
explicit input. Shared IR and A64 selector controls run in public decoder and
standalone-core modes against both profiles. The original 50 saved inputs and
full eight transform populations require public decoder mode; their full
standalone populations remain manual supplemental diagnostics.
Signal storm and interval-timer models retain their source populations and pure
clock-input oracles. Live elapsed-clock timing equivalence remains incomplete.
[The hosted workflow](../.github/workflows/dynamorio-tests.yml) is manual-only
because the complete native suite is expensive. After updating `vendor/dynamorio`,
open **DynamoRIO integration** in GitHub Actions, choose **Run workflow**, select
the Seedbox ref containing the update, and require both the x86-64 and ARM64 jobs.
GitHub accepts a manual dispatch only when the workflow file is present on the
default branch, so a newly added workflow cannot run before that file is merged.

Ordinary Linux checker jobs share one sequential subreaper owner. Cancellation
first signals TERM so fixture supervisors can finish cleanup; after two seconds
it kills direct children and newly adopted descendants across process groups.
It requires the kernel's complete reaping receipt within ten seconds. Managed
runtime phases use the native supervisor too, retain bounded stdout/stderr, and
stream bounded phase diagnostics. DR libtest failures print immediately so a
later target timeout does not discard earlier assertion failures.

The separate `dynamorio-isolated` suite requires positive namespace and cgroup
preflights before any build. `seedbox-dr-isolate pid1 -- COMMAND...` creates a fresh
user/PID namespace and execs the application directly as PID1. On hosts restricting
unprivileged namespaces, `SEEDBOX_DYNAMORIO_PID1_LAUNCHER` may select the packaged
`seedbox-dr-pid1` wrapper: it first probes unprivileged support, then uses a scoped
sudo namespace controller whose child drops groups/UID/GID before exec. The suite
and builds run as the ordinary user.

For failed-clone process limits, `SEEDBOX_DYNAMORIO_CGROUP_ROOT` supplies an empty,
owned cgroup-v2 domain with `pids` delegated. The launcher creates a unique leaf,
gates its child until membership is installed, and records the actual
`pids.events max` delta; a missing limit hit fails. Its controller stays outside
the limit, terminates surviving owned descendants and removes the leaf.
[The CI supervisor](../tools/dynamorio-ci/cgroup.py) creates a unique domain and
unlimited controller subgroup, enables `pids` only inside that domain, and runs its
normal-user child there. It cleans that domain on completion or interruption. A
parent that has not already delegated `pids` is a setup failure; the helper never
changes shared controllers, global sysctls or unrelated process membership.
Ordinary `dynamorio` remains accessible without these isolated-fixture prerequisites.

## Performance A/B runner

`seedbox-bench` (crates/seedbox-bench) is an internal runner, not a user
interface. It compares two *variants* (JSON files naming a worker, a PV asset
directory, a progress.tar, a `seedbox` binary with its `SEEDBOX_ASSET_DIR`, the
budget, extra translator options and the epoch) on fixed-work benches at three
tiers: C runs a fixture under `drrun` and the progress client in Colima, P runs
it in one PV machine through `Factory` (no server or images), and J runs a
pinned project (`bench/projects`) through the CLI with one server per variant.
The shipped guest is the Seedbox translator, so tier C and any paired
comparison against DynamoRIO need a `progress.tar` and PV asset directory
supplied from a checkout that still builds them.

Before any launch the runner hashes every input the tier reads, including each
member of a driver runtime, and refuses a pair that differs outside the
declared `--subject` (for example `progress.tar,options`). Guest assets from
two checkouts of one commit can differ, so P and J pairs share one kernel and
init and differ in what is under test.

The guest clock is simulated, so P times a window on the host: a fixture
writes `bench.start` and `bench.end` to `/dev/seedbox/break`, the machine holds
at each write, and the runner resumes it. The window includes the transport.
The same fixtures time themselves with `CLOCK_MONOTONIC` in Colima, where the
device does not exist. On macOS the worker's `proc_pid_rusage` counters count
guest execution, including the guest kernel, so the report carries window
instructions and cycles as attribution, never as the verdict.

A session is fixed N: one discarded warm-up per variant, then blocks of four
launches (ABBA or BAAB at random) with A/A blocks interleaved, and the block
datum `½ Σ ln(B/A)`. The verdict is equivalent, benefit, harm or inconclusive
against a margin, and on a shared host the A/A interval must support it. P and
J hold `~/seedbox-campaigns/locks/macsuite` for one block of one bench at a
time. Timing never enters tests: fixtures are measurement-only programs in
`bench/fixtures` (flake output `benchFixtures`), and the crate's tests check
statistics, scheduling and the gate. `seedbox-bench guard g1` runs the budget-1
exclusive-update guard at budgets 1, 97 and 10,000. `seedbox-bench native`
alternates launches with and without the translator (C: the fixture as the
container entrypoint; P: the same boot archive with no prefix) and reports
time per operation of the start-up benches and their ratio to native.

```sh
seedbox-bench ab --tier p --a A.json --b B.json --subject progress.tar \
  --bench fib,exec,flush-empty-1 --fixtures <benchFixtures> --out <dir>
```

## ARM idle rendezvous

Making an interrupt pending while idle has interrupts masked can slide delivery past a later unmask.
That changes saved kernel state and entropy even when application output looks identical.
The patched idle path unmasks before the stopped PV rendezvous, then restores the caller's mask on return.
The [kernel hook](../crates/seedbox-machine/guest/kernel/arm64/seedbox.c) lets the VMM assert the line at that exact boundary.

## ARM transmit notify log

The ARM guest logs a NIC transmit notify in the PV page instead of trapping when the trap would deliver and
stop nothing: transmit interrupts suppressed, fewer than 64 chains outstanding, its clock before the bound, no
deferred interrupt, room in the log ([guest](../crates/seedbox-machine/guest/kernel/arm64/seedbox.c)). The
worker reads the log at the guest's next exit, stamping each frame with its notify's clock, and completes the
chains at the next semantic exit that is not a transmit notify, as it does for a notify that traps under the
same conditions ([worker](../crates/seedbox-machine-pv/src/machine/pv/worker/mod.rs)). A notify that would
interrupt the guest completes every chain at once, and so does one that would leave 64 outstanding: the
guest's ring never looks fuller than with each chain completed at its notify. At the run's end the notify
traps, so the next run's inputs reach the guest where they reached it before, and the worker treats it as a
bound yield. A trapped notify still stores in `vm_notify`, so it takes interrupts at the same address; the
hook sits in `.seedbox.text`, as the clock fast path does.

## ARM timer arm in the PV page

The ARM guest arms its clockevent without a trap: with interrupts masked and none deferred, it stores the
deadline in the PV page and lowers its own bound and wake to it, from host words that leave the timer out
([guest](../crates/seedbox-machine/guest/kernel/arm64/seedbox.c)). The worker takes the deadline at the guest's
next exit, before anything else there, and pulses the timer line, an edge like the virtio lines, when it is due;
the pulse is acknowledged at the guest's next exit ([worker](../crates/seedbox-machine-pv/src/machine/pv/worker/mod.rs)).
A trapped arm there would have delivered nothing: the guest is masked, so where a run ends inside its kernel
code changes no interrupt it takes. An arm traps as before while an interrupt is deferred (it drops a tick it
replaces), with interrupts enabled (`next_event` itself), and for every arm while a timer policy draws per arm.
The clock fast path installs the hook on its first call, so no existing kernel address moves.

## Canonical saved vector state

XSAVE buffers can restore identical initial x87, SSE or zero AVX state while differing in presence bits or ignored payload bytes.
Host interruptions can expose those differences in full-RAM comparison despite equivalent architectural state.
Kernel task-state saves canonicalize initial/absent x87 and zero/absent YMM and AVX-512; compacted saves also canonicalize initial/absent SSE, preserving noninitial XMM and MXCSR values.
Standard-format task SSE remains unchanged because its MXCSR restore rules differ.
A signal frame's standard-format XSAVE writes initial components as initial bytes but takes presence bits from XINUSE.
The kernel marks x87 and SSE present in every frame and sets PKRU itself; the patch marks each other always-written component present exactly when its bytes are nonzero.
AMX tile configuration and data, which a frame may leave unwritten when initial, and direct application XSAVE remain outside both hooks.
The [patch](../crates/seedbox-machine/guest/kernel/x86_64/apply.py) changes guest bytes, not the comparison's coverage.
Live vCPU vector evidence hashes each advertised component's effective value, substituting init state when absent.
The [digest](../crates/seedbox-machine-pv/src/machine/pv/worker/x86_64/backend/evidence.rs) omits XSTATE_BV, so host FPU save/restore cannot change it.

## Checkpoint capture

A held, admitted fault is capturable; a prepared but uncommitted intervention returns FaultPending.
Capture needs paused, application-ready execution at a committed boundary with no outstanding I/O cost.
It consumes the required commit handoff before optional publication, without waiting for observers or releasing held effects.
The [service envelope](../crates/seedbox-driver-execution/src/driver_world/checkpoint.rs) retains input authority, not observation history.
Each nonempty native snapshot body is one zstd frame ([framing](../crates/seedbox-machine/src/snapshot/body.rs)), except PV RAM: a [page run](../crates/seedbox-machine/src/snapshot/pages.rs) list with its own SHA-256, which the frame checksum does not cover, then one frame of the stored units. Frames are made on one thread with fixed parameters (a page frame's window is a function of the body's length) by the zstd that `Cargo.lock` pins, so equal body bytes encoded with the same frame kind give equal bytes on either architecture.
A zstd upgrade changes the digests of new captures; a test checks a fixed input's encoded digest so that the change shows in review.

## Guest kernel cores

An ARM64 PV snapshot (a checkpoint body, or `Barrier::snapshot` in a host
program) can be written as an ELF core for drgn, crash or gdb. In-guest
tools would add guest instructions; reading a snapshot changes nothing.

```sh
cargo run --release -p seedbox-machine-pv --example vmcore -- run.seedbox KERNEL_DIR cores/
tools/guest-inspect/drgn.sh KERNEL_DIR cores/n1.core tasks.py --stacks
```

`KERNEL_DIR` is `machinePvKernelDebug`, an `aarch64-linux` package (on a Mac,
build it in the Linux container `cargo xtask build-assets` uses and copy it
out). It builds the kernel without the translator, so it does not yet describe
the shipped Image; it holds that build's Image, and its source and config built
with `-g`, accepted only if it loads as that Image byte for byte.
A snapshot that booted another Image is refused.
Its System.map and `.text` must match, and only the kernel's and the vDSO's
GNU build IDs may differ, since the linker hashes debug sections too; the
shipped IDs are written into the vmlinux. stdenv links with `-rpath $out/lib`,
which the embedded vDSO records, so the debug build links with the shipped
kernel's output path.

The kernel has no crash support, so the [exporter](../crates/seedbox-machine-pv/src/machine/pv/vmcore.rs)
writes the VMCOREINFO itself. The kernel is built for 52-bit addresses (LPA2)
and runs with the 48 that TCR_EL1 enables, so its linear map stays at the
52-bit PAGE_OFFSET with a lowered `memstart_addr`; the core reports that as
PHYS_OFFSET, as the kernel's own vmcoreinfo would. The kernel's
`kimage_voffset` must match where the PV loader put the Image, and a snapshot
before the kernel set up its mappings is refused. The vCPU's NT_PRSTATUS
note has the pid CPU + 1, which drgn expects of a hypervisor's core.
[drgn.nix](../tools/guest-inspect/drgn.nix) packages drgn, which nixpkgs lacks.

## Owned objects

Checkpoint capture and imports create *owned* objects, kept in the server's session (`sessions/session-*/owned/sha256`) rather than the cache.
Once a fetch has pinned its checkpoint, it removes that checkpoint's body files from the attempt, so `checkpoint-<name>.json` then names files that are gone and every later fetch reads the objects, pinned while the source remains; run log retention skips bodies directories.
An ordinary put of the same bytes promotes an owned object into the cache as a reusable input: a link into the cache, then an unlink, so a reader always finds one of the two.
A promotion first hashes an owned copy this process does not trust exactly as it is now, ctime included, and refuses one that does not hash to its digest; trust carries across the link only from that stamp, so an edit that kept length and mtime is never promoted as verified.
Deletion removes owned objects that no resource, retained input, export of a remaining source, unreleased checkpoint upload or checkpoint file still streaming names; creators hold a reference lock until one does, and admission holds it too.
A file streaming while its source is deleted keeps its objects until it ends; the next reclamation after that removes them and records its own deletion, or nothing if it is the one at shutdown.
A file's writer can outlive its request once the client goes away, so `serve` refuses new exports and waits for every streaming file to drop its pin before returning, and the shutdown reclamation after it sees them all ended.
Any resource created after an upload that names all its content releases it, even the one being deleted, so an upload of the same file that was not yet submitted may be reclaimed with it.
Deletion holds the lock for writing from removing the catalogue entry until it records what it reclaimed, so concurrent imports and submissions see the catalogue either before or after.
A graceful stop releases unsubmitted uploads, reclaims, then promotes what a remaining resource or a remaining source's export still names, so a saved definition resubmits in a later session; after a crash or kill, owned objects go with the session, which the next start removes behind its lease barriers.
A promotion that fails keeps the session instead of removing it, so `server stop` reports its cleanup as incomplete; the next start removes it, owned objects included, as after a crash.
The exclusive server lock means only one process writes the cache, and each reclaims only its own session's objects.
The catalogue remembers which deletion reclaimed each object, so submitting a definition that names one fails before admission with that checkpoint and deletion; an upload or export that puts the object back clears the record, which also ends with the server.
The [reclamation](../crates/seedbox-server/src/execution/content.rs) over-approximates roots: any digest-shaped string counts.

## Connection incarnations

Connection selection follows observed IPv4 TCP sends, including packets later dropped, not the guest's TCP state.
Tuple reuse creates a new incarnation; a fault bound to the old one cannot silently attach to its replacement.
IPv6 and fragmented IPv4 bypass connection selection but still follow ordinary link policy.
The [classifier](../crates/seedbox-engine-core/src/connections.rs) counts actual drops; arming alone proves none occurred.

## Archive publication and cleanup

A complete import upload may publish after disconnect; retries are not idempotent and cannot be automatic.
Downloads publish by atomic no-clobber link; staging cleanup unlinks only its exclusively created payload.
Directory removal also requires proven ownership, safe parent permissions and absent ACLs; unprovable parents retain it.
The [transfer code](../crates/seedbox-client/src/transfers.rs) does not treat stat/remove as atomic against same-UID mutation.

## Build asset publication

`cargo xtask build` prepares assets, then forwards its options to `cargo build`.
Linux uses Nix directly; Mac uses Docker or Podman for guest inputs and native Nix
for host tools. `cargo xtask build-assets` prepares assets without compiling the CLI.
Unchanged bundles reuse `build/assets`; changed bundles retain the previous generation
for concurrent builds. With all Cargo builds stopped, `cargo xtask clean-assets`
removes old generations while keeping the current bundle. Built executables embed
their own assets. See [xtask](../crates/xtask/src/main.rs).

Rebuilding the same commit gives the same bundle bytes, so equal commits run equal
trajectories. The Mac builder runs Nix without a sandbox, in a random build directory
under a random container hostname. So the kernel recipes pin the kernel's builder user,
host and date, C builds map the build directory to the sandbox's `/build`, and the guest
helpers drop zig's libc debug information, which records that directory. The runtime
archive records only member paths, sizes and executable bits.

## Whole-run determinism oracles

[The oracles](../crates/seedbox/tests/determinism/main.rs) (`*-apps-long` suites) resolve
[a fixture](../harness/fixtures/determinism) once, add seeded loss, a throttle and its heal as
external inputs, and need the server's MATCH (witness, outcome, fault history and full
state) when that definition reruns under slowed or paused playback with stalled
followers, beside a concurrently controlled simulation, with checkpoints at each marker, after
fault previews, and with keyed controls whose clients disconnect. A lifecycle variant
with live controls replays from its retained timeline, and fresh reruns of the baseline,
lifecycle, controlled and branch documents reproduce every observed trace. Branches of
one checkpoint match each other and the source's suffix, including from a checkpoint file
in a second server session; fresh runs there repeat the first session's output. Edited inputs keep everything before their first changed time.
Position targets are reached in real time: the server samples playback every 250 ms.
