# Technical details

## Bounded clock reads and progress

PV clock reads charge time but yield before crossing the VMM's published bound.
A computation-only loop instead advances through the translator's block-entry credit and charged syscalls.
Both kernels' cpu_relax hooks also charge bounded reads with interrupts masked; arbitrary assembly loops do not.
Each direct reclaim attempt in the page allocator costs 100 us. Allocators retry there until an
out-of-memory victim exits, and with the clock stopped neither the tick that schedules the victim
nor the OOM reaper's timer would come.
For the same reason a task that frees part of the directory cache sleeps while another task holds
entries there; Linux walks the tree until they are gone.
io_uring's submission polling thread sleeps, asking to be woken, as soon as it has nothing to
submit instead of after `sq_thread_idle`: no application can submit while it holds the processor.
Closing a ring sleeps while a worker runs one of its requests, until the last one is gone or for
the 50 ms after which Linux retries.
The [translator](../harness/arm64-boundary.md) documents metering, dispatch and recovery.

A guest loop that waits without a charge stops simulated time, and the run with it. On HVF the
[worker](../crates/seedbox-machine-pv/src/machine/pv/worker/stall.rs) then fails the run. It interrupts the
vCPU about once a second, which leaves no trace, and gives up once the vCPU thread has used 20 seconds of
CPU time while the guest clock stood still. The error names the guest's exception level, PC and link register.
A busy or suspended host uses up no CPU time. Translated application code charges as it runs; an untranslated
test guest that computes for that long without a system call fails too. KVM guests have no such guard.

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

Time syscalls are not application work at full price. The PV clock leaves the vDSO
without a clock on both architectures, so they (`clock_gettime`,
`clock_getres`, `gettimeofday`, and x86 `time`) cost only the clock read they make.
The translator runs in the guest kernel and makes no syscalls of its own.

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
(`utime` zero, `ITIMER_VIRTUAL` never firing). The translator charges a thread's spent
credit through a kernel entry of its own (`sb_boundary_charge`), and on both
architectures a tick that interrupts that charge directly counts as user time. RCU
and the scheduler still see kernel mode, and the charge itself is unchanged.
The exclusives workload's [CPU-time check](../harness/acceptance/images/exclusives/cputime.c)
requires compute to accrue user time and fire `ITIMER_VIRTUAL`, and syscalls to stay system time.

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
recipe, setup and clock; the backend's init and, for a machine with named volumes, its
formatter; and the image's `rootfs`. On PV the recipe follows the translator's launch
record. Linux unpacks each in turn; a trailer ends its hard-link table, so no link
crosses segments. Each segment ends with NULs up to a 16 KiB boundary, which Linux and the
engine skip, so every segment starts on a page of the archive and of guest RAM, and a
page-aligned file (above) aligns within its own segment. A runtime segment with a
formatter names `/seedbox` again, which Linux keeps, applying the same owner and mode.
The image segment depends on the view alone. Machines of one image share the image segment byte for byte, and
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
The [translator](../crates/seedbox-pv-translator/src/block/exclusive.rs) and kernel return hook assume one guest CPU.

## Performance A/B runner

`seedbox-bench` (crates/seedbox-bench) is an internal runner, not a user
interface. It compares two *variants* (JSON files naming a worker, a PV asset
directory, a `seedbox` binary with its `SEEDBOX_ASSET_DIR`, the budget and the
epoch) on fixed-work benches at two tiers: P runs a fixture in one PV machine
through `Factory` (no server or images), and J runs a pinned project
(`bench/projects`) through the CLI with one server per variant. To compare two
translator builds, keep the PV asset directory of the reference build; its launch
record and recipe must be the ones this checkout's factory writes.

Before any launch the runner hashes every input the tier reads, including each
member of a driver runtime, and refuses a pair that differs outside the
declared `--subject` (for example `progress.tar,kernel`). Guest assets from
two checkouts of one commit can differ, so P and J pairs share one kernel and
init and differ in what is under test.

The guest clock is simulated, so P times a window on the host: a fixture
writes `bench.start` and `bench.end` to `/dev/seedbox/break`, the machine holds
at each write, and the runner resumes it. The window includes the transport.
On macOS the worker's `proc_pid_rusage` counters count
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
alternates P launches with and without the translator's launch record and reports
time per operation of the start-up benches and their ratio to native.

```sh
seedbox-bench ab --tier p --a A.json --b B.json --subject progress.tar \
  --bench fib,exec,flush-empty-1 --fixtures <benchFixtures> --out <dir>
```

The `ret-*` and `flush-*` benches are written in ARM64 instructions and exist only there.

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
out). It holds the shipped Image, and its source and config built with `-g`,
accepted only if that loads as the shipped Image byte for byte.
A snapshot that booted another Image is refused.
Its System.map and `.text` must match, and only the kernel's and the vDSO's
GNU build IDs may differ, since the linker hashes debug sections too; the
shipped IDs are written into the vmlinux.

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
