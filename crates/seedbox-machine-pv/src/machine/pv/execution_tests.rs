//! Native ABI3 work fixture: the same load-once bounded charge loop as the PV
//! kernel. This is not a claim to price arbitrary uninstrumented instructions.
use super::*;
use crate::{
    clock::{Clock, SimulationClock},
    rng::SeededRng,
};
use seedbox_machine::execution::ExecutionConfig;
use std::collections::VecDeque;
fn at(n: u64) -> Timestamp {
    Timestamp::from_nanos(n)
}
fn input(name: &str) -> PathBuf {
    std::env::var_os(name)
        .unwrap_or_else(|| panic!("set {name}"))
        .into()
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires a native PV worker, current PV Linux kernel and fixture clang/linker"]
fn native_linux_task_initial_fp_encoding_preserves_live_fp_components() {
    use std::io::Read as _;

    let mut machine = PVMachine::from_boot_inputs(
        &input("SEEDBOX_PV_WORKER"),
        fs::read(input("SEEDBOX_PV_KERNEL")).unwrap(),
        linux::initrd_source(
            include_str!("../../../../seedbox-machine/src/pv/guest_x86_sse_task_fixture.c").into(),
        ),
    )
    .unwrap();
    let clock = SimulationClock::new(0);
    let mut rng = SeededRng::new(7);
    let guard = seedbox_test_time::HangGuard::new(
        "positive task FP handoffs and stopped bank capture",
        std::time::Duration::from_secs(60),
    );
    let ready = b"XSAVE_TASK_BANKS_READY";
    let mut handed_off = false;
    for tick in 1..=10_000 {
        guard
            .remaining()
            .expect("task FP handoff infrastructure hang");
        let stopped = run(&mut machine, &clock, &mut rng, 1000, tick * 1_000_000, []);
        clock.set(tick * 1_000_000);
        let console = String::from_utf8_lossy(&machine.console);
        assert!(
            !console.contains("XSAVE_TASK_ERROR:"),
            "task FP fixture prerequisites or handoff failed: {console}"
        );
        assert!(
            !matches!(stopped, StopReason::Exited { .. }),
            "task FP fixture exited before parking: {console}"
        );
        // Each receipt has already handed the single guest CPU away from its
        // worker. The controller need not have reached its own parking read:
        // these seven saved task banks are already stable at this rendezvous.
        if machine.console.windows(ready.len()).any(|w| w == ready) {
            handed_off = true;
            break;
        }
    }
    assert!(
        handed_off,
        "missing positive task handoffs: {}",
        String::from_utf8_lossy(&machine.console)
    );

    let directory = tempfile::tempdir().unwrap();
    let image = directory.path().join("task-banks");
    assert!(matches!(
        machine
            .worker()
            .unwrap()
            .call(Request::Capture(image.clone()))
            .unwrap(),
        Response::Captured
    ));
    let mut file = fs::File::open(image).unwrap();
    let header: serde_json::Value = protocol::receive(&mut file).unwrap().unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    let page = usize::try_from(header["page_bytes"].as_u64().unwrap()).unwrap();
    let ram = &bytes[page..];
    assert_eq!(ram.len() as u64, header["memory_bytes"].as_u64().unwrap());

    fn word(bytes: &[u8]) -> u64 {
        u64::from_le_bytes(bytes.try_into().unwrap())
    }
    // Locate live kernel fpstate allocations, not the fixture's user XRSTOR
    // images: size/user_size/xfeatures metadata precedes aligned XSAVE regs.
    // Tasks 0-4 own a distinct noninitial 80-bit x87 value, independent of
    // whether the SSE canonicalizer removes that task's stale XMM bytes;
    // tasks 5-6 hold initial x87 state beside a distinct live XMM value.
    let xmm_marker = |pattern: u8| (0..=255u8).map(move |i| i ^ pattern);
    let marker = |number: usize| {
        [
            0x31 + number as u8,
            0x71,
            0x52,
            0x93,
            0xb4,
            0xd5,
            0xe6,
            0x80,
            0x00,
            0x40,
        ]
    };
    let mut banks: [Vec<&[u8]>; 7] = std::array::from_fn(|_| Vec::new());
    for base in (64..ram.len().saturating_sub(832)).step_by(64) {
        let metadata = &ram[base - 64..base];
        let size = u32::from_le_bytes(metadata[..4].try_into().unwrap()) as usize;
        let user_size = u32::from_le_bytes(metadata[4..8].try_into().unwrap()) as usize;
        let features = word(&metadata[8..16]);
        let bank = &ram[base..base + 832];
        let present = word(&bank[512..520]);
        let compacted = word(&bank[520..528]);
        if !(832..=65536).contains(&size)
            || !(832..=65536).contains(&user_size)
            || features & 7 != 7
            || compacted != ((1 << 63) | features)
            || present & !features != 0
            || bank[528..576].iter().any(|byte| *byte != 0)
        {
            continue;
        }
        for (number, matches) in banks.iter_mut().enumerate() {
            let identified = match number {
                5 => bank[160..416].iter().copied().eq(xmm_marker(0x5a)),
                6 => bank[160..416].iter().copied().eq(xmm_marker(0x69)),
                _ => bank[32..42] == marker(number),
            };
            if identified {
                eprintln!(
                    "task FP bank {number}: RAM offset={base:#x} size={size} present={present:#x} compacted={compacted:#x} MXCSR={:#x}",
                    u32::from_le_bytes(bank[24..28].try_into().unwrap())
                );
                matches.push(bank);
            }
        }
    }
    let banks = banks.map(|matches| {
        assert_eq!(
            matches.len(),
            1,
            "expected one positively identified compacted kernel FP bank per live worker"
        );
        matches[0]
    });
    let mxcsr = |bank: &[u8]| u32::from_le_bytes(bank[24..28].try_into().unwrap());
    for &number in &[0, 1, 4] {
        let bank = banks[number];
        assert_eq!(
            word(&bank[512..520]) & 2,
            0,
            "bank {number}: initial SSE bit"
        );
        assert_eq!(mxcsr(bank), 0x1f80, "bank {number}: initial MXCSR");
        assert!(
            bank[160..416].iter().all(|byte| *byte == 0),
            "bank {number}: initial SSE retains ignored XMM storage"
        );
    }
    assert_eq!(banks[0][24..28], banks[1][24..28]);
    assert_eq!(banks[0][160..416], banks[1][160..416]);

    let xmm: Vec<_> = (0..256).map(|i| i as u8 ^ 0xa5).collect();
    let ymm: Vec<_> = (0..256).map(|i| i as u8 ^ 0x3c).collect();
    assert_eq!(word(&banks[2][512..520]) & 6, 6);
    assert_eq!(mxcsr(banks[2]), 0x5f80, "live SSE rounding mode changed");
    assert_eq!(banks[2][160..416], xmm, "live XMM payload changed");
    assert_eq!(banks[2][576..832], ymm, "live YMM payload changed");
    assert_eq!(word(&banks[3][512..520]) & 2, 2);
    assert_eq!(mxcsr(banks[3]), 0x1fa0, "live SSE precision flag changed");
    assert!(banks[3][160..416].iter().all(|byte| *byte == 0));
    assert_eq!(word(&banks[4][512..520]) & 4, 4);
    assert_eq!(banks[4][576..832], ymm, "SSE clearing damaged live YMM");

    for (number, pattern) in [(5, 0x5a), (6, 0x69)] {
        let bank = banks[number];
        assert_eq!(
            word(&bank[512..520]) & 3,
            2,
            "bank {number}: initial x87 bit"
        );
        assert_eq!(bank[..2], [0x7f, 0x03], "bank {number}: initial FCW");
        assert!(
            bank[2..24]
                .iter()
                .chain(&bank[32..160])
                .all(|byte| *byte == 0),
            "bank {number}: initial x87 retains ignored or stale storage"
        );
        assert_eq!(
            mxcsr(bank),
            0x1f80,
            "bank {number}: x87 clearing changed MXCSR"
        );
        assert!(
            bank[160..416].iter().copied().eq(xmm_marker(pattern)),
            "bank {number}: x87 clearing damaged live XMM"
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "requires a native PV worker, current PV Linux kernel and fixture clang/linker"]
fn native_linux_signal_frame_fp_encoding_is_canonical() {
    // The fixture checks each frame itself: zero YMM is recorded absent and
    // live YMM present, x87 and SSE stay present, and registers survive
    // sigreturn.
    let mut machine = PVMachine::from_boot_inputs(
        &input("SEEDBOX_PV_WORKER"),
        fs::read(input("SEEDBOX_PV_KERNEL")).unwrap(),
        linux::initrd_source(
            include_str!("../../../../seedbox-machine/src/pv/guest_x86_sigframe_fixture.c").into(),
        ),
    )
    .unwrap();
    let clock = SimulationClock::new(0);
    let mut rng = SeededRng::new(7);
    let guard = seedbox_test_time::HangGuard::new(
        "positive signal frame checks",
        std::time::Duration::from_secs(60),
    );
    let done = b"SIGFRAME_CANONICAL";
    for tick in 1..=10_000 {
        guard
            .remaining()
            .expect("signal frame fixture infrastructure hang");
        let stopped = run(&mut machine, &clock, &mut rng, 1000, tick * 1_000_000, []);
        clock.set(tick * 1_000_000);
        let console = String::from_utf8_lossy(&machine.console);
        assert!(
            !console.contains("SIGFRAME_ERROR:"),
            "signal frame FP state is not canonical: {console}"
        );
        assert!(
            !matches!(stopped, StopReason::Exited { .. }),
            "signal frame fixture exited before its checks: {console}"
        );
        if machine.console.windows(done.len()).any(|w| w == done) {
            return;
        }
    }
    panic!(
        "signal frame fixture never finished: {}",
        String::from_utf8_lossy(&machine.console)
    );
}

/// Charge two syscall-priced work units through bounded clock reads, writing
/// one console byte after each, then arm a timer 5000 ns after the last read,
/// idle, and power off.
fn image() -> Vec<u8> {
    #[cfg(target_arch = "aarch64")]
    let source = r#".text
.global _start
_start:
 movz x20, #0xa00, lsl #16
 movz x21, #0xa01, lsl #16
 movz x22, #0x900, lsl #16
 mov x24, #0
 mov x3, #3
 str x3, [x21, #32]
unit:
 ldr x19, [x20, #48]
charge:
 ldr x0, [x20]
 ldr x1, [x20, #8]
 cmp x0, x1
 b.hi candidate
 add x0, x1, #1
candidate:
 ldr x2, [x20, #16]
 cmp x0, x2
 b.ls charged
 str xzr, [x21, #24]
 b charge
charged:
 str x0, [x20, #8]
 subs x19, x19, #1
 b.ne charge
 add x24, x24, #1
 str w24, [x22]
 cmp x24, #2
 b.lt unit
 ldr x0, [x20, #8]
 add x0, x0, #4096
 add x0, x0, #904
 str x0, [x21]
 str xzr, [x21, #16]
 movz x0, #8
 movk x0, #0x8400, lsl #16
 hvc #0
"#;
    #[cfg(target_arch = "x86_64")]
    let source = r#".text
.code64
.global _start
_start:
 mov $0x0a000000, %r12d
 mov $0x0a010000, %r13d
 xor %r14d, %r14d
 movq $3, 32(%r13)
unit:
 mov 48(%r12), %rbx
charge:
 mov (%r12), %rax
 mov 8(%r12), %rcx
 cmp %rcx, %rax
 ja candidate
 lea 1(%rcx), %rax
candidate:
 mov 16(%r12), %rsi
 cmp %rsi, %rax
 jbe charged
 movq $0, 24(%r13)
 jmp charge
charged:
 mov %rax, 8(%r12)
 dec %rbx
 jnz charge
 inc %r14
 mov %r14d, %eax
 mov $0x3f8, %dx
 out %al, %dx
 cmp $2, %r14
 jb unit
 mov 8(%r12), %rax
 add $5000, %rax
 mov %rax, (%r13)
 movq $0, 16(%r13)
 movq $1, 40(%r13)
"#;
    super::test_image::assemble(source)
}
fn start(kernel: Vec<u8>) -> PVMachine {
    PVMachine::from_boot_inputs(&input("SEEDBOX_PV_WORKER"), kernel, b"initrd".to_vec()).unwrap()
}
fn run(
    machine: &mut PVMachine,
    clock: &SimulationClock,
    rng: &mut SeededRng,
    factor: u32,
    upto: u64,
    requests: impl IntoIterator<Item = seedbox_machine::pv::Request>,
) -> StopReason {
    let mut inbox: VecDeque<_> = requests
        .into_iter()
        .map(|payload| seedbox_machine::pv::Input {
            at: at(clock.now()),
            payload,
        })
        .collect();
    let mut outputs = Vec::new();
    let stopped = machine
        .run(
            &mut RunContext {
                worker: &mut (),
                clock,
                rng,
                execution: ExecutionConfig::new(factor).unwrap(),
                inbox: seedbox_machine::pv::Inbox::new(&mut inbox, at(clock.now())),
                outbox: seedbox_machine::pv::Outbox::new(&mut outputs, at(clock.now()), at(upto)),
            },
            at(upto),
        )
        .unwrap();
    assert!(inbox.is_empty());
    stopped
}
#[test]
#[ignore = "requires a native PV worker and fixture clang/linker"]
fn native_execution_price_partial_charge_restore_gap_and_sleep() {
    let kernel = image();
    let clock = SimulationClock::new(0);
    let mut rng = SeededRng::new(7);
    let mut machine = start(kernel);
    assert_eq!(
        run(&mut machine, &clock, &mut rng, 2000, 500, []),
        StopReason::BoundaryReached
    );
    assert!(machine.console.is_empty());
    clock.set(500);
    assert_eq!(
        run(&mut machine, &clock, &mut rng, 1001, 500, []),
        StopReason::BoundaryReached
    );
    let snapshot = machine.snapshot().unwrap();
    let saved_rng = rng.clone();
    assert_eq!(
        run(&mut machine, &clock, &mut rng, 1001, 2000, []),
        StopReason::BoundaryReached
    );
    assert_eq!(machine.console, [1]);
    assert_eq!(
        run(&mut machine, &clock, &mut rng, 1001, 3001, []),
        StopReason::BoundaryReached
    );
    assert_eq!(machine.console, [1, 2]);
    let StopReason::Blocked {
        deadline: Some(deadline),
        ..
    } = run(&mut machine, &clock, &mut rng, 1_000_000, 3002, [])
    else {
        panic!("fixture did not sleep")
    };
    assert_eq!(deadline, at(8001));
    clock.set(8001);
    assert_eq!(
        run(&mut machine, &clock, &mut rng, 1_000_000, 8001, []),
        StopReason::BoundaryReached
    );
    assert!(
        matches!(run(&mut machine,&clock,&mut rng,1_000_000,8002,[]),StopReason::Exited {reached,..} if reached==at(8001))
    );
    drop(machine);
    let mut branch = PVMachine::from_snapshot(&input("SEEDBOX_PV_WORKER"), &snapshot).unwrap();
    let branch_clock = SimulationClock::new(500);
    let mut branch_rng = saved_rng.clone();
    run(&mut branch, &branch_clock, &mut branch_rng, 3000, 2000, []);
    assert_eq!(branch.console, [1]);
    assert_eq!(
        run(&mut branch, &branch_clock, &mut branch_rng, 3000, 4999, []),
        StopReason::BoundaryReached
    );
    assert_eq!(branch.console, [1]);
    assert_eq!(
        run(&mut branch, &branch_clock, &mut branch_rng, 3000, 5000, []),
        StopReason::BoundaryReached
    );
    assert_eq!(branch.reached, 5000);
    assert_eq!(branch.console, [1, 2]);
    // A paused gap adopts canonical time without consuming the saved remaining
    // charge. A resumed progress read must pay from after the adopted point.
    let mut gap = PVMachine::from_snapshot(&input("SEEDBOX_PV_WORKER"), &snapshot).unwrap();
    let gap_clock = SimulationClock::new(10_000);
    let mut gap_rng = saved_rng;
    run(&mut gap, &gap_clock, &mut gap_rng, 3000, 10_000, []);
    assert!(gap.console.is_empty());
    run(&mut gap, &gap_clock, &mut gap_rng, 3000, 11_499, []);
    assert!(gap.console.is_empty());
    assert_eq!(
        run(&mut gap, &gap_clock, &mut gap_rng, 3000, 11_500, []),
        StopReason::BoundaryReached
    );
    assert_eq!(gap.console, [1]);
    run(&mut gap, &gap_clock, &mut gap_rng, 3000, 14_499, []);
    assert_eq!(gap.console, [1]);
    assert_eq!(
        run(&mut gap, &gap_clock, &mut gap_rng, 3000, 14_500, []),
        StopReason::BoundaryReached
    );
    assert_eq!(gap.console, [1, 2]);
}
#[test]
#[ignore = "requires a native PV worker and fixture clang/linker"]
fn native_execution_price_exact_subpercent_split_bounds_and_reboot() {
    let kernel = image();
    for factor in [1000, 1001, 1_000_000] {
        let clock = SimulationClock::new(0);
        let mut rng = SeededRng::new(7);
        let mut machine = start(kernel.clone());
        let total = u64::from(factor) * 2;
        run(&mut machine, &clock, &mut rng, factor, total, []);
        assert_eq!(machine.console, [1, 2]);
        assert_eq!(machine.reached, total);
        clock.set(total);
        run(
            &mut machine,
            &clock,
            &mut rng,
            factor,
            total,
            [seedbox_machine::pv::Request::Reboot],
        );
        // Console bytes already observed remain external history across reboot.
        assert_eq!(machine.console, [1, 2]);
        assert_eq!(
            run(&mut machine, &clock, &mut rng, factor, total * 2, []),
            StopReason::BoundaryReached
        );
        assert_eq!(machine.reached, total * 2);
        assert_eq!(machine.console, [1, 2, 1, 2]);
    }
    let clock = SimulationClock::new(0);
    let mut rng = SeededRng::new(7);
    let mut split = start(kernel);
    for bound in [1, 2, 17, 499, 500, 999, 1001, 1500, 2002] {
        run(&mut split, &clock, &mut rng, 1001, bound, []);
    }
    assert_eq!(split.console, [1, 2]);
    assert_eq!(split.reached, 2002);
}

use super::guest as linux;
#[test]
#[ignore = "requires a native PV worker, current PV Linux kernel and fixture clang/linker"]
fn native_linux_syscall_work_observes_subpercent_execution_price() {
    let initrd = linux::initrd_source(
        r#"
/* Freestanding Linux PID1: measure syscall progress, then power off. */
#include "pv-syscall.h"
enum {
    SYS_WRITE = 64, SYS_PPOLL = 73, SYS_CLOCK_GETTIME = 113,
    SYS_REBOOT = 142, SYS_GETPID = 172, CLOCK_MONOTONIC = 1,
    LINUX_REBOOT_MAGIC1 = 0xfee1dead,
    LINUX_REBOOT_MAGIC2 = 0x28121969,
    LINUX_REBOOT_CMD_POWER_OFF = 0x4321fedc,
};
__attribute__((noreturn)) void _start(void)
{
    long before[2], after[2];
    call(SYS_CLOCK_GETTIME, CLOCK_MONOTONIC, (long)before, 0, 0, 0, 0);
    for (unsigned i = 0; i < 1000; ++i) {
        call(SYS_GETPID, 0, 0, 0, 0, 0, 0);
    }
    call(SYS_CLOCK_GETTIME, CLOCK_MONOTONIC, (long)after, 0, 0, 0, 0);
    unsigned long delta = (after[0] - before[0]) * 1000000000UL
                        + after[1] - before[1];
    call(SYS_WRITE, 1, (long)"PV_RATE:", 8, 0, 0, 0);
    call(SYS_WRITE, 1, (long)&delta, sizeof(delta), 0, 0, 0);
    call(SYS_REBOOT, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
         LINUX_REBOOT_CMD_POWER_OFF, 0, 0, 0);
    for (;;) {
        call(SYS_PPOLL, 0, 0, 0, 0, 8, 0);
    }
}
"#
        .to_owned(),
    );
    let mut deltas = Vec::new();
    for factor in [1000, 1001] {
        let mut measurements = Vec::new();
        // The narrow bound repeatedly splits actual Linux syscall charges;
        // the prime interval also moves the split through successive charges.
        for quantum in [1_000_000, 997] {
            let mut machine = PVMachine::from_boot_inputs(
                &input("SEEDBOX_PV_WORKER"),
                fs::read(input("SEEDBOX_PV_KERNEL")).unwrap(),
                initrd.clone(),
            )
            .unwrap();
            let clock = SimulationClock::new(0);
            let mut rng = SeededRng::new(7);
            let guard = seedbox_test_time::HangGuard::new(
                "native CPU rate measurement must return",
                std::time::Duration::from_secs(60),
            );
            for tick in 1..=10_000_000_000 / quantum {
                guard
                    .remaining()
                    .expect("native CPU rate infrastructure hang");
                if matches!(
                    run(&mut machine, &clock, &mut rng, factor, tick * quantum, []),
                    StopReason::Exited { .. }
                ) {
                    break;
                }
                clock.set(tick * quantum);
            }
            let offset = machine
                .console
                .windows(8)
                .position(|bytes| bytes == b"PV_RATE:")
                .unwrap_or_else(|| {
                    panic!(
                        "no work measurement: {}",
                        String::from_utf8_lossy(&machine.console)
                    )
                })
                + 8;
            measurements.push(u64::from_le_bytes(
                machine.console[offset..offset + 8].try_into().unwrap(),
            ));
        }
        assert_eq!(
            measurements[0], measurements[1],
            "price {factor}: splitting syscall charges changed measured guest time"
        );
        deltas.push(measurements[0]);
    }
    // This measured Linux region contains 1000 getpid calls and the concluding
    // clock syscall, plus unscaled kernel clock reads. It proves a sub-percent
    // slowdown survives pricing, not exact pricing of every native instruction.
    assert!(deltas[1] > deltas[0], "{deltas:?}");
    assert!(
        (1000..=2000).contains(&(deltas[1] - deltas[0])),
        "{deltas:?}"
    );
}

/// The ARM kernel answers clock reads in its EL0 vector when the syscall would
/// make one unbounded read, and otherwise takes the syscall. Which path served
/// a read must not show: the guest reads every clock, with good and bad
/// buffers, once as it is and once under a seccomp filter that sends every
/// syscall down the full path, at a wide and a splitting bound. Each run hashes
/// every result and value it saw.
#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "requires a native PV worker, current PV Linux kernel and fixture clang/linker"]
fn native_linux_clock_reads_do_not_depend_on_the_kernel_path() {
    const SOURCE: &str = r#"
#include "pv-syscall.h"
enum {
    SYS_WRITE = 64, SYS_PPOLL = 73, SYS_CLOCK_GETTIME = 113, SYS_CLOCK_GETRES = 114,
    SYS_REBOOT = 142, SYS_PRCTL = 167, SYS_GETTIMEOFDAY = 169, SYS_GETPID = 172,
    SYS_MMAP = 222, SYS_MPROTECT = 226, SYS_SECCOMP = 277,
    PR_SET_NO_NEW_PRIVS = 38, SECCOMP_SET_MODE_FILTER = 1,
    PROT_NONE = 0, PROT_READ = 1, PROT_WRITE = 2, MAP_PRIVATE = 2, MAP_ANONYMOUS = 0x20,
    BLOCK = 65536,
    LINUX_REBOOT_MAGIC1 = 0xfee1dead, LINUX_REBOOT_MAGIC2 = 0x28121969,
    LINUX_REBOOT_CMD_POWER_OFF = 0x4321fedc,
};
#define FILTERED FILTERED_VALUE
struct sock_filter { unsigned short code; unsigned char jt, jf; unsigned int k; };
struct sock_fprog { unsigned short len; const struct sock_filter *filter; };
struct pair { long first, second; } __attribute__((packed, aligned(1)));
static unsigned long hash = 14695981039346656037UL, count;
static long special[12];
static void put(long value) {
    hash = (hash ^ (unsigned long)value) * 1099511628211UL;
    count++;
}
static void put_pair(long address) {
    const volatile struct pair *pair = (const volatile struct pair *)address;
    put(pair->first);
    put(pair->second);
}
static long gettime(long clock, long address) {
    long result = call(SYS_CLOCK_GETTIME, clock, address, 0, 0, 0, 0);
    put(result);
    return result;
}
/* A reservation does not survive a syscall: the store must fail. */
static long exclusive_gettime(long *word, long *buffer) {
    register long x0 __asm__("x0") = 1;
    register long x1 __asm__("x1") = (long)buffer;
    register long x8 __asm__("x8") = SYS_CLOCK_GETTIME;
    long value, status;
    __asm__ volatile("ldxr %[value], [%[word]]\n\tsvc 0\n\tstxr %w[status], %[value], [%[word]]"
                     : [value] "=&r"(value), [status] "=&r"(status), "+r"(x0)
                     : [word] "r"(word), "r"(x1), "r"(x8)
                     : "memory");
    put(x0);
    return status;
}
__attribute__((noreturn)) void _start(void) {
    static const struct sock_filter allow = { 0x06 /* BPF_RET | BPF_K */, 0, 0, 0x7fff0000 /* ALLOW */ };
    static const struct sock_fprog program = { 1, &allow };
    static const long clocks[] = { 0, 1, 4, 7, 6, 5, 2, 3 };
    static long words[4] __attribute__((aligned(16)));
    static char bytes[32] __attribute__((aligned(16)));
    static long word;
    call(SYS_PRCTL, PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0, 0);
    /* Without a program the same syscall fails, at the same price. */
    special[0] = call(SYS_SECCOMP, SECCOMP_SET_MODE_FILTER, 0, FILTERED ? (long)&program : 0, 0, 0, 0);
    long base = call(SYS_MMAP, 0, 4 * BLOCK, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    long region = (base + BLOCK - 1) & -(long)BLOCK;
    call(SYS_MPROTECT, region + BLOCK, BLOCK, PROT_NONE, 0, 0, 0);
    call(SYS_MPROTECT, region + 2 * BLOCK, BLOCK, PROT_READ, 0, 0, 0);
    for (unsigned round = 0; round < 64; ++round) {
        for (unsigned i = 0; i < sizeof(clocks) / sizeof(*clocks); ++i) {
            if (!gettime(clocks[i], (long)words)) {
                put(words[0]);
                put(words[1]);
            }
        }
        put(call(SYS_GETTIMEOFDAY, (long)words, 0, 0, 0, 0, 0));
        put(words[0]);
        put(words[1]);
        put(call(SYS_GETTIMEOFDAY, (long)words, (long)&words[2], 0, 0, 0, 0));
        put(words[0]);
        put(words[1]);
        put(words[2]);
        put(call(SYS_CLOCK_GETRES, 1, (long)words, 0, 0, 0, 0));
        put(words[0]);
        put(words[1]);
        if (round % 8 == 0)
            call(SYS_GETPID, 0, 0, 0, 0, 0, 0);
    }
    special[1] = gettime(1, 0);
    special[2] = gettime(1, (long)bytes + 4);
    put_pair((long)bytes + 4);
    /* The first store to two untouched pages faults in the middle. */
    special[3] = gettime(1, region + 4096 - 8);
    put_pair(region + 4096 - 8);
    special[4] = gettime(1, region + BLOCK - 8);
    put_pair(region + BLOCK - 16);
    special[5] = gettime(1, region + 2 * BLOCK);
    special[6] = gettime(100, (long)words);
    special[7] = gettime(1, (long)words | (0x5aL << 56));
    special[8] = call(SYS_GETTIMEOFDAY, 0, 0, 0, 0, 0, 0);
    put(special[8]);
    special[9] = exclusive_gettime(&word, words);
    put(words[0]);
    put(words[1]);
    special[10] = (long)count;
    special[11] = (long)hash;
    call(SYS_WRITE, 1, (long)"CLOCK_PATHS:", 12, 0, 0, 0);
    call(SYS_WRITE, 1, (long)special, sizeof(special), 0, 0, 0);
    call(SYS_REBOOT, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, LINUX_REBOOT_CMD_POWER_OFF, 0, 0, 0);
    for (;;)
        call(SYS_PPOLL, 0, 0, 0, 0, 8, 0);
}
"#;
    const EFAULT: i64 = -14;
    const EINVAL: i64 = -22;
    let mut traces = Vec::new();
    for filtered in [false, true] {
        let initrd = linux::initrd_source(
            SOURCE.replace("FILTERED_VALUE", if filtered { "1" } else { "0" }),
        );
        for quantum in [1_000_000, 997] {
            let mut machine = PVMachine::from_boot_inputs(
                &input("SEEDBOX_PV_WORKER"),
                fs::read(input("SEEDBOX_PV_KERNEL")).unwrap(),
                initrd.clone(),
            )
            .unwrap();
            let clock = SimulationClock::new(0);
            let mut rng = SeededRng::new(7);
            let guard = seedbox_test_time::HangGuard::new(
                "clock path fixture must return",
                std::time::Duration::from_secs(120),
            );
            for tick in 1..=10_000_000_000 / quantum {
                guard
                    .remaining()
                    .expect("clock path fixture infrastructure hang");
                if matches!(
                    run(&mut machine, &clock, &mut rng, 1000, tick * quantum, []),
                    StopReason::Exited { .. }
                ) {
                    break;
                }
                clock.set(tick * quantum);
            }
            let marker = b"CLOCK_PATHS:";
            let offset = machine
                .console
                .windows(marker.len())
                .position(|bytes| bytes == marker)
                .unwrap_or_else(|| {
                    panic!(
                        "no clock trace: {}",
                        String::from_utf8_lossy(&machine.console)
                    )
                })
                + marker.len();
            let words: Vec<i64> = machine.console[offset..offset + 12 * 8]
                .chunks(8)
                .map(|word| i64::from_le_bytes(word.try_into().unwrap()))
                .collect();
            assert_eq!(
                words[0],
                if filtered { 0 } else { EFAULT },
                "seccomp install, filtered {filtered}"
            );
            assert_eq!(
                words[1..10],
                [EFAULT, 0, 0, EFAULT, EFAULT, EINVAL, EFAULT, 0, 1],
                "filtered {filtered}, quantum {quantum}: NULL, unaligned, page-crossing, \
                 half-unmapped, read-only, bad clock, tagged, gettimeofday(NULL, NULL), \
                 store-exclusive status"
            );
            traces.push((filtered, quantum, words[10], words[11]));
        }
    }
    assert!(
        traces.iter().all(|trace| (trace.2, trace.3) == (traces[0].2, traces[0].3)),
        "clock reads depend on the kernel path or the bound (filtered, quantum, reads, hash): {traces:?}"
    );
}
