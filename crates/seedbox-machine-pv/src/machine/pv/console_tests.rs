//! Actual UART/lifecycle interleave through the stopped PV worker protocol.
use super::*;
use crate::{clock::SimulationClock, rng::SeededRng};
use seedbox_machine::pv::{Inbox, Outbox, Output, Response as GuestResponse};
use std::collections::VecDeque;

/// Two lifecycle TX descriptors made available separately around console
/// writes, with PV charges between them and power-off at 11 ns.
fn image() -> Vec<u8> {
    #[cfg(target_arch = "aarch64")]
    let source = r#".text
.global _start
_start:
 movz x20, #0xa00, lsl #16
 movz x21, #0xa01, lsl #16
 movz x22, #0x900, lsl #16
 movz x23, #0xb01, lsl #16
 mov x0, #4
 str x0, [x21, #32]
 // Two TX descriptors, made available separately around a UART write.
 adr x9, descriptors
 adr x0, message1
 str x0, [x9]
 mov w0, #14
 str w0, [x9, #8]
 adr x0, message2
 str x0, [x9, #16]
 mov w0, #14
 str w0, [x9, #24]
 mov w0, #1
 str w0, [x23, #0x30]
 mov w0, #2
 str w0, [x23, #0x38]
 str w9, [x23, #0x80]
 adr x10, available
 str w10, [x23, #0x90]
 adr x0, used
 str w0, [x23, #0xa0]
 mov w0, #1
 str w0, [x23, #0x44]
 mov w0, #4
 str w0, [x23, #0x70]
 mov x19, #1
 bl charge
 mov w0, #65
 str w0, [x22]
 mov w0, #1
 strh w0, [x10, #2]
 str w0, [x23, #0x50]
 mov w0, #67
 str w0, [x22]
 mov w0, #2
 strh w0, [x10, #2]
 mov w0, #1
 str w0, [x23, #0x50]
 mov x19, #4
 bl charge
 mov w0, #69
 str w0, [x22]
 mov x19, #6
 bl charge
 movz x0, #8
 movk x0, #0x8400, lsl #16
 hvc #0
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
 ret
.balign 16
descriptors: .zero 32
// Suppress TX used-ring IRQ: the fixture has no exception handler.
available: .hword 1,0,0,1,0
.balign 16
used: .zero 32
message1: .ascii "SBX_LOG1 1 42\n"
message2: .ascii "SBX_LOG1 2 44\n"
"#;
    #[cfg(target_arch = "x86_64")]
    let source = r#".text
.code64
.global _start
_start:
 mov $0x0a000000, %r12d
 mov $0x0a010000, %r13d
 mov $0x0b010000, %r15d
 movq $3, 32(%r13)
 # Two TX descriptors, made available separately around a UART write.
 lea descriptors(%rip), %r9
 lea message1(%rip), %rax
 mov %rax, (%r9)
 movl $14, 8(%r9)
 lea message2(%rip), %rax
 mov %rax, 16(%r9)
 movl $14, 24(%r9)
 movl $1, 0x30(%r15)
 movl $2, 0x38(%r15)
 mov %r9d, 0x80(%r15)
 lea available(%rip), %r10
 mov %r10d, 0x90(%r15)
 lea used(%rip), %rax
 mov %eax, 0xa0(%r15)
 movl $1, 0x44(%r15)
 movl $4, 0x70(%r15)
 mov $1, %rbx
 call charge
 mov $0x3f8, %dx
 mov $65, %al
 out %al, %dx
 movw $1, 2(%r10)
 movl $1, 0x50(%r15)
 mov $67, %al
 out %al, %dx
 movw $2, 2(%r10)
 movl $1, 0x50(%r15)
 mov $4, %rbx
 call charge
 mov $0x3f8, %dx
 mov $69, %al
 out %al, %dx
 mov $6, %rbx
 call charge
 movq $1, 40(%r13)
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
 ret
.balign 16
descriptors: .zero 32
# Suppress TX used-ring IRQ: the fixture has no exception handler.
available: .short 1,0,0,1,0
.balign 16
used: .zero 32
message1: .ascii "SBX_LOG1 1 42\n"
message2: .ascii "SBX_LOG1 2 44\n"
"#;
    super::test_image::assemble(source)
}
fn at(n: u64) -> Timestamp {
    Timestamp::from_nanos(n)
}
fn run(machine: &mut PVMachine, now: u64, upto: u64) -> Vec<Output> {
    let clock = SimulationClock::new(now);
    let mut rng = SeededRng::new(1);
    let mut inbox = VecDeque::new();
    let mut outputs = Vec::new();
    let stopped = machine
        .run(
            &mut RunContext {
                worker: &mut (),
                clock: &clock,
                rng: &mut rng,
                execution: Default::default(),
                inbox: Inbox::new(&mut inbox, at(now)),
                outbox: Outbox::new(&mut outputs, at(now), at(upto)),
            },
            at(upto),
        )
        .unwrap();
    let expected = if upto < 11 {
        StopReason::BoundaryReached
    } else {
        StopReason::Exited {
            reached: at(11),
            reason: ExitReason::Shutdown,
        }
    };
    assert_eq!(stopped, expected);
    outputs
}

#[test]
#[ignore = "requires a native SEEDBOX_PV_WORKER and SEEDBOX_PV_CLANG/SEEDBOX_PV_LD"]
fn native_shutdown_evidence_does_not_depend_on_the_last_console_batch() {
    let worker = guest::input("SEEDBOX_PV_WORKER");
    let image = image();
    let run_to_end = |split| {
        let mut vm =
            PVMachine::from_boot_inputs(&worker, image.clone(), b"initrd".to_vec()).unwrap();
        vm.configure_policy(
            "console",
            &BackendPolicy {
                full_state: true,
                ..Default::default()
            },
        )
        .unwrap();
        let mut outputs = run(&mut vm, 0, split);
        if split < 12 {
            outputs.extend(run(&mut vm, split, 12));
        }
        assert_eq!(vm.console, b"ACE");
        let witness = vm.execution_evidence().unwrap().unwrap();
        let state = vm.state_evidence().unwrap().unwrap().digest;
        (outputs, witness, state)
    };
    // All writes, one write, or no writes arrive with the final worker reply.
    let whole = run_to_end(12);
    assert_eq!(whole, run_to_end(3));
    assert_eq!(whole, run_to_end(10));
}
#[test]
#[ignore = "requires a native SEEDBOX_PV_WORKER and SEEDBOX_PV_CLANG/SEEDBOX_PV_LD"]
fn native_console_interleave_has_actual_times_across_partitions_and_restore() {
    let worker = PathBuf::from(std::env::var_os("SEEDBOX_PV_WORKER").unwrap());
    let image = image();
    let create =
        || PVMachine::from_boot_inputs(&worker, image.clone(), b"initrd".to_vec()).unwrap();
    let mut whole = create();
    let expected = run(&mut whole, 0, 10);
    assert_eq!(
        expected
            .iter()
            .map(|output| output.at.as_nanos())
            .collect::<Vec<_>>(),
        [1, 1, 1, 1, 5]
    );
    let bytes: Vec<_> = expected
        .iter()
        .flat_map(|output| match &output.payload {
            GuestResponse::BootConsole { bytes }
            | GuestResponse::ApplicationOutput { bytes, .. } => bytes.clone(),
            _ => panic!("unexpected response"),
        })
        .collect();
    assert_eq!(bytes, b"ABCDE");
    assert_eq!(whole.console, b"ACE");
    let mut split = create();
    let before = run(&mut split, 0, 3);
    let snapshot = split.snapshot().unwrap();
    let mut trace = before.clone();
    trace.extend(run(&mut split, 3, 10));
    assert_eq!(trace, expected);
    assert_eq!(split.console, b"ACE");
    for _ in 0..2 {
        let mut restored = PVMachine::from_snapshot(&worker, &snapshot).unwrap();
        let mut trace = before.clone();
        trace.extend(run(&mut restored, 3, 10));
        assert_eq!(trace, expected);
        // Historical observations remain with the caller, as before this change.
        assert_eq!(restored.console, b"E");
    }
}
