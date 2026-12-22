# AMD64 PV translator

The AMD64 translator is the PV guest for Linux x86-64 KVM, built by
`machinePvAssets`. It follows the same model as the ARM64 translator, so read
these sections of [its document](arm64-boundary.md) first:
[the model](arm64-boundary.md#the-model),
[layout and threads](arm64-boundary.md#layout-and-threads) for how a process
is armed and what `fork`, `clone` and `exec` do,
[sleeping and sibling threads](arm64-boundary.md#sleeping-and-sibling-threads)
and [executable mappings](arm64-boundary.md#executable-mappings). This
document covers what differs on x86-64.

The code is in [`src/amd64`](../crates/seedbox-pv-translator/src/amd64)
(`decode.rs`, `emit.rs`, `runtime.rs`), with the kernel adapter in
`amd64_kernel.rs` and the Linux glue in `amd64.c` and `amd64.py` under
[`guest/kernel/boundary`](../crates/seedbox-machine/guest/kernel/boundary). As
on ARM64, the kernel-side Rust is freestanding and audited at build time, here
for vector, x87, clock and entropy instructions.

## Run

`cargo test --locked -p seedbox-pv-translator` runs the host tests anywhere.
The guest needs a Linux x86-64 host with read and write access to `/dev/kvm`:

```sh
export CARGO_TARGET_DIR="$PWD/target"
nix develop "$(bash tools/dev-flake.sh)" --command bash harness/check-amd64-boundary.sh
```

With no argument this is the `native` mode: host tests and guest fixtures.
The script prepares the inputs and the `pv-translator-x86` suite selects the
guest fixtures. Ordinary CI runs this mode on its x86-64 KVM runner.
`applications [TEST…]`, `long_applications`, `determinism` and `all` run
`native` first and then the named suites, and need a local image engine
(`DOCKER_HOST` if it is not the default socket).

## Layout and launch

The compiler runs only in the kernel and there is no user-mode dispatcher. An
address space gets two sealed mappings:

| Region | Access | Holds |
| --- | --- | --- |
| Control page | read-write | One scratch register slot, a branch target and the credit counter. |
| Slots | read-execute | 8,192 fixed-size slots (4 MiB). Each holds a compiled block, its source bytes, its recovery rows and its hash-chain link. |

The hash table's bucket heads live in kernel memory. Generated code reaches
the control page RIP-relatively, so rewriting an access or testing the credit
needs neither the application's TLS nor its red zone. Filling the slots, or
revoking proven text, resets the whole cache.

Threads of an address space share both mappings and the table. The credit
counter in the control page belongs to whichever thread is running: kernel
entry saves it into that thread's state and each dispatch writes it back.

The `progress.tar` marker `amd64-kernel` selects a launch record with a period
and no runtime image, because the compiler is already in the kernel.
Translation starts at the first successful ELF entry, dynamic loader included.

## Kernel entry and recovery

Every kernel entry reconstructs the application's PC and registers from the
slot's recovery rows before Linux handles a syscall, signal, restart or fault.
Translation resumes only after pending work is done, and Linux may by then
have redirected the return to a signal handler, a `sigreturn` frame or an
`rseq` abort.

Generated code asks the kernel for service with `INT3`: at a direct exit that
is not yet linked, at an indirect jump, an indirect call, a `RET` or an
`IRETQ`, when the credit runs out, for a clock or entropy read, and after each
piece of a string instruction. Recovery tells these from the application's own `INT3` by the
recovery row at the trapping byte, so an application breakpoint still reaches
Linux.

Dispatch follows the pin, re-check, mutate rule with three differences from
ARM64. It pins only the candidate slot's page, because the table is in kernel
memory. Its re-check compares the task-switch count, the text counter and the
mapping generation. And charging progress has no seeded yield here, although
it can still schedule. Two guards protect a link that a thread set up before
it slept: the thread records the cache reset count it saw, so it cannot patch
a recycled slot, and an exit is linked only while it is still a trap, so two
threads cannot link it twice.

## Deterministic progress

A logical block ends at a control transfer, a syscall, an application
breakpoint, an invalid instruction or the 64th instruction. Unlike ARM64, a
conditional branch ends the block whether or not it is taken, and the
instructions that publish code (`CPUID`, `SERIALIZE`) end only the compiled
block, so the next instruction sees published code without a new debit.

- **Entry.** Dispatch from the kernel debits before the first fetch and enters
  the slot past its inline meter. A direct link enters at the meter, which
  stores the new credit before testing it for zero; the recovery row after the
  store tells recovery whether the debit happened.
- **String instructions.** A `REP` runs at most 256 elements per piece. Each
  further piece takes a debit, the only continuation of a paid block that
  does. Recovery reconstructs the complete count and honours an early compare
  exit, including on a piece's last element.
- **Links.** A direct link needs both ends in proven-immutable text, and a
  string slot is never a link target. All other text stays unlinked: every
  entry goes through the kernel, which re-checks permission and source bytes.

A fetch that fails reports what x86 Linux would for the same access. An
instruction that straddles a page reports its starting PC and the faulting
address separately. A non-executable page raises `SEGV_ACCERR`, with a
different page-fault error code for `PROT_NONE`; a file mapping truncated
under the instruction raises `SIGBUS`; and an instruction longer than 15 bytes
raises a general-protection fault.

## Instructions

| Handling | Instructions | Why |
| --- | --- | --- |
| Emulated or elided | `RDTSC`, `RDTSCP` (read PV time); `RDRAND`, `RDSEED` (a per-thread stream seeded by the guest kernel); `RDPID`, `MONITORX`, `MWAITX` | Their native result depends on the host. |
| Replaced by `UD2` | XOP, LWP and TBM (the XOP escape), `XBEGIN`, `XABORT`, `XEND`, `XTEST`, `RDPRU`, `UMONITOR`, `UMWAIT`, `TPAUSE` | The guest is not offered the feature, so the application takes `#UD` at the original instruction, as on a processor without it. |
| Copied, to fault natively | `INT n` other than 3, `SYSENTER`, `SYSEXIT`, `SYSRET`, `RDPMC`, `MONITOR`, `MWAIT` | Each already faults in this guest (no 32-bit entry, ring 0 only, or disabled), so Linux reports its own fault at the original PC. |
| Serviced by the kernel | `IRETQ` | CoreCLR restores a context with it. Generated code pops the five words into the control page; the kernel checks and commits them together. |
| Fatal | `IRET` without REX.W, `RETF`, far `CALL` and `JMP`, `IRETQ` to 32-bit code or an LDT segment, unknown VEX and EVEX maps | The narrower `IRET`s truncate RIP and RSP; a far transfer is only useful with a code segment this translator does not run; an unknown map can change instruction length and control flow. |

`IRETQ` returns only to the task's own CS and SS. It loads the flags the
processor loads at user privilege, leaving IF, IOPL and the virtual-8086 bits
alone, and loads TF as `POPFQ` does, with the same lack of support for
single-stepping. An unreadable stack word, any other selector, a
non-canonical RIP or a set NT flag raises the native fault at the `IRETQ` with
nothing popped. If several words are unreadable the fault names the lowest,
where a processor may name another. A return to the 32-bit user code segment or through the LDT
is fatal.

Hiding a feature in CPUID stops a well-behaved program selecting it but does
not disable its instructions, so [guest CPUID](../crates/seedbox-machine-pv/src/machine/pv/worker/x86_64/backend.rs)
and the [decoder](../crates/seedbox-pv-translator/src/amd64/decode.rs) have to
agree: every feature replaced by `UD2` is cleared in CPUID. FMA4 is cleared
too, but its encodings are ordinary VEX and are copied; the processor decides.
Unlike the ARM64 decoder, this one copies any instruction in a map it knows
and does not check each encoding.

A fatal instruction, an allocation failure or a broken internal invariant
prints a `pv-translator: amd64` line with the reason and exits the process
with status 125. Hardware single-stepping through generated code is outside
the supported workload model.
