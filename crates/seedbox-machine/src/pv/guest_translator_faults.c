/* The faulting instruction's own program counter and address.
 *
 * A translated block runs from the compiler's own code, so every fault it
 * takes has to be reported against the application instruction that caused
 * it. The shapes here are the ones where a translator is most likely to
 * report its cache instead: an indirect call or jump whose target pointer is
 * read through a null or unmapped address, an indirect transfer to an address
 * that is unmapped or not executable (where the program counter and the fault
 * address are both the target, and a call must still have pushed or linked
 * the right return address), a faulting access in the middle of a block whose
 * handler repairs a register and resumes, and a seccomp-trapped system call,
 * whose SIGSYS must name the application's own call site in si_call_addr.
 *
 * Scenarios ported from the application legs of the DynamoRIO fork's
 * seedbox-tests/dynamorio/unix/fault_context/fault.c and
 * unix/sigsys_call_addr.c -- the cases
 * `fault_context_release_preserves_original_application_pc`,
 * `public_observer_retains_raw_fault_without_changing_delivery` and
 * `sigsys_call_addr`, all Seedbox-authored -- written fresh against the
 * Linux ABI. The x86 half is the application side of a real DR mangling bug
 * in `core/arch/x86/mangle.c`: a copied indirect control transfer that read
 * its target through a null pointer reported the code cache's address.
 *
 * The protection matrix for a fetch fault at a direct entry, and the
 * instruction that straddles a page, stay with `guest_amd64_memory.c`; the
 * original PC on an FP trap and a misaligned indirect target stay with
 * `guest_translator_transitions.c`.
 *
 * Every case is checked in one process: the handler either repairs the
 * faulting register and returns, or skips out of the shape, and the fixture
 * carries on. The same binary at period 0 (no translation), period 1 and
 * period 97 must print identical bytes, and the statistics prctl is the
 * counter oracle: it must refuse an untranslated run and report growing
 * compiled blocks and debits in a translated one. Nothing is timed, and the
 * only loop is the metered repair loop the host's checkpoint lands inside. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <setjmp.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <ucontext.h>
#include <unistd.h>
#if defined(__aarch64__)
#include "dynamic.h"
/* hits, misses, compilations, resets, charges, ..., debits, undefined. */
#define STAT_COMPILED 2
#define STAT_DEBITS 14
#define AUDIT_ARCH 0xc00000b7u /* AUDIT_ARCH_AARCH64 */
#else
#include "amd64.h"
#define SB_STATS SB_AMD64_STATS
#define SB_STATS_BYTES SB_AMD64_STATS_BYTES
/* charges, compiled, hits, links, resets, draws, pieces, debits. */
#define STAT_COMPILED 1
#define STAT_DEBITS 7
#define AUDIT_ARCH 0xc000003eu /* AUDIT_ARCH_X86_64 */
#endif

#define PAGE 4096
/* The metered work: every iteration takes a fault in the middle of a block,
 * runs the handler, and resumes the repaired block. */
#define REPAIRS 2048

static int failures, checks;
static void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "FAULTS FAIL %s\n", what);
        failures++;
    }
}

/* A broken prerequisite of the fixture, not a translator result. */
#define require(test)                                                          \
    do {                                                                       \
        if (!(test)) {                                                         \
            fprintf(stderr, "faults prerequisite at line %d failed, errno=%d\n", \
                    __LINE__, errno);                                          \
            _exit(1);                                                          \
        }                                                                      \
    } while (0)

static uint64_t stats_values[SB_STATS_BYTES / 8];
static int stats(void)
{
    int rc = prctl(SB_STATS, stats_values, sizeof(stats_values), 0, 0);
    require(!rc || errno == EINVAL);
    return !rc;
}

/* One page of its own in the data segment, so the fixture can take its
 * address away while an instruction names it as a memory operand. */
__asm__("  .data\n"
        "  .balign 4096\n"
        "  .globl fault_slot_page\n"
        "fault_slot_page:\n"
        "  .space 4096\n");
extern void *fault_slot_page[PAGE / sizeof(void *)];

#if defined(__aarch64__)
/* Each shape keeps the caller's return address in x2, so the handler can tell
 * a link register the transfer wrote from one it left alone. */
__asm__("  .text\n"
        "  .balign 16\n"
        /* uint64_t a64_pointer_call(void **slot) */
        "  .globl a64_pointer_call\n"
        "  .globl a64_pointer_call_pc\n"
        "a64_pointer_call:\n"
        "  mov x2, x30\n"
        "a64_pointer_call_pc:\n"
        "  ldr x1, [x0]\n"
        "  blr x1\n"
        "  mov x30, x2\n"
        "  ret\n"
        /* uint64_t a64_pointer_jump(void **slot) */
        "  .globl a64_pointer_jump\n"
        "  .globl a64_pointer_jump_pc\n"
        "a64_pointer_jump:\n"
        "  mov x2, x30\n"
        "a64_pointer_jump_pc:\n"
        "  ldr x1, [x0]\n"
        "  br x1\n"
        /* uint64_t a64_slot_call(void): the slot's address formed by ADRP,
         * which the translator has to relocate. */
        "  .globl a64_slot_call\n"
        "  .globl a64_slot_call_pc\n"
        "a64_slot_call:\n"
        "  mov x2, x30\n"
        "  adrp x1, fault_slot_page\n"
        "  add x1, x1, :lo12:fault_slot_page\n"
        "a64_slot_call_pc:\n"
        "  ldr x1, [x1]\n"
        "  blr x1\n"
        "  mov x30, x2\n"
        "  ret\n"
        /* uint64_t a64_call_target(void *target) */
        "  .globl a64_call_target\n"
        "  .globl a64_call_target_after\n"
        "a64_call_target:\n"
        "  mov x2, x30\n"
        "  blr x0\n"
        "a64_call_target_after:\n"
        "  mov x30, x2\n"
        "  ret\n"
        /* uint64_t a64_jump_target(void *target) */
        "  .globl a64_jump_target\n"
        "a64_jump_target:\n"
        "  mov x2, x30\n"
        "  br x0\n"
        /* uint64_t a64_mid_block(void *store, const uint64_t *load): the
         * third instruction faults; a repaired x0 finishes the block. */
        "  .globl a64_mid_block\n"
        "  .globl a64_mid_block_pc\n"
        "a64_mid_block:\n"
        "  ldr x3, [x1]\n"
        "  add x3, x3, #1\n"
        "a64_mid_block_pc:\n"
        "  str x3, [x0]\n"
        "  ldr x0, [x0]\n"
        "  ret\n"
        /* long a64_trapped_syscall(long number) */
        "  .globl a64_trapped_syscall\n"
        "  .globl a64_syscall_site\n"
        "  .globl a64_syscall_after\n"
        "a64_trapped_syscall:\n"
        "  mov x8, x0\n"
        "  mov x0, xzr\n"
        "  mov x1, xzr\n"
        "  mov x2, xzr\n"
        "a64_syscall_site:\n"
        "  svc #0\n"
        "a64_syscall_after:\n"
        "  ret\n");
uint64_t a64_pointer_call(void **slot);
uint64_t a64_pointer_jump(void **slot);
uint64_t a64_slot_call(void);
uint64_t a64_call_target(void *target);
uint64_t a64_jump_target(void *target);
uint64_t a64_mid_block(void *store, const uint64_t *load);
long a64_trapped_syscall(long number);
extern const char a64_pointer_call_pc[], a64_pointer_jump_pc[], a64_slot_call_pc[],
    a64_call_target_after[], a64_mid_block_pc[], a64_syscall_site[], a64_syscall_after[];
#define MID_BLOCK_PC a64_mid_block_pc
#define mid_block a64_mid_block
#else
/* Each shape keeps the caller's stack pointer in %rsi, so the handler can see
 * whether the transfer pushed a return address. */
__asm__("  .text\n"
        "  .p2align 4\n"
        /* uint64_t x86_pointer_call(void **slot) */
        "  .globl x86_pointer_call\n"
        "  .globl x86_pointer_call_pc\n"
        "x86_pointer_call:\n"
        "x86_pointer_call_pc:\n"
        "  callq *(%rdi)\n"
        "  ret\n"
        /* uint64_t x86_pointer_jump(void **slot) */
        "  .globl x86_pointer_jump\n"
        "  .globl x86_pointer_jump_pc\n"
        "x86_pointer_jump:\n"
        "x86_pointer_jump_pc:\n"
        "  jmpq *(%rdi)\n"
        /* uint64_t x86_slot_call(void): the RIP-relative form the translator
         * has to rewrite when it copies the instruction. */
        "  .globl x86_slot_call\n"
        "  .globl x86_slot_call_pc\n"
        "x86_slot_call:\n"
        "x86_slot_call_pc:\n"
        "  callq *fault_slot_page(%rip)\n"
        "  ret\n"
        /* uint64_t x86_call_target(void *target) */
        "  .globl x86_call_target\n"
        "  .globl x86_call_target_after\n"
        "x86_call_target:\n"
        "  movq %rsp, %rsi\n"
        "  callq *%rdi\n"
        "x86_call_target_after:\n"
        "  ret\n"
        /* uint64_t x86_jump_target(void *target) */
        "  .globl x86_jump_target\n"
        "x86_jump_target:\n"
        "  movq %rsp, %rsi\n"
        "  jmpq *%rdi\n"
        /* uint64_t x86_mid_block(void *store, const uint64_t *load) */
        "  .globl x86_mid_block\n"
        "  .globl x86_mid_block_pc\n"
        "x86_mid_block:\n"
        "  movq (%rsi), %rax\n"
        "  addq $1, %rax\n"
        "x86_mid_block_pc:\n"
        "  movq %rax, (%rdi)\n"
        "  movq (%rdi), %rax\n"
        "  ret\n"
        /* long x86_trapped_syscall(long number) */
        "  .globl x86_trapped_syscall\n"
        "  .globl x86_syscall_site\n"
        "  .globl x86_syscall_after\n"
        "x86_trapped_syscall:\n"
        "  movq %rdi, %rax\n"
        "  xorl %edi, %edi\n"
        "  xorl %esi, %esi\n"
        "  xorl %edx, %edx\n"
        "x86_syscall_site:\n"
        "  syscall\n"
        "x86_syscall_after:\n"
        "  ret\n");
uint64_t x86_pointer_call(void **slot);
uint64_t x86_pointer_jump(void **slot);
uint64_t x86_slot_call(void);
uint64_t x86_call_target(void *target);
uint64_t x86_jump_target(void *target);
uint64_t x86_mid_block(void *store, const uint64_t *load);
long x86_trapped_syscall(long number);
extern const char x86_pointer_call_pc[], x86_pointer_jump_pc[], x86_slot_call_pc[],
    x86_call_target_after[], x86_mid_block_pc[], x86_syscall_site[], x86_syscall_after[];
#define MID_BLOCK_PC x86_mid_block_pc
#define mid_block x86_mid_block
#endif

struct record {
    int seen, signal, code;
    uintptr_t pc, address, link, kept, stack, pushed;
};
static volatile struct record fault;
static sigjmp_buf escape;
/* What the handler does with the fault: skip out of the shape, or point the
 * faulting access at `repair` and let the instruction run again. */
static volatile int repairing;
static volatile uintptr_t repair;

static void clear(void)
{
    struct record empty = {0};
    fault = empty;
}

static void on_fault(int signal, siginfo_t *info, void *context)
{
    ucontext_t *uc = context;
    fault.seen++;
    fault.signal = signal;
    fault.code = info->si_code;
    fault.address = (uintptr_t)info->si_addr;
#if defined(__aarch64__)
    fault.pc = uc->uc_mcontext.pc;
    fault.link = uc->uc_mcontext.regs[30];
    fault.kept = uc->uc_mcontext.regs[2];
    if (repairing) {
        uc->uc_mcontext.regs[0] = repair;
        return;
    }
#else
    greg_t *registers = uc->uc_mcontext.gregs;
    fault.pc = (uintptr_t)registers[REG_RIP];
    fault.stack = (uintptr_t)registers[REG_RSP];
    fault.kept = (uintptr_t)registers[REG_RSI];
    if (repairing) {
        registers[REG_RDI] = (greg_t)repair;
        return;
    }
    /* The interrupted stack pointer is the application's own, so the word a
     * faulting call left there is readable. */
    fault.pushed = *(const uintptr_t *)fault.stack;
#endif
    siglongjmp(escape, 1);
}

/* Run `shape` and come back whether it faulted or not; a shape that returns
 * without faulting leaves `seen` at -1, which every check rejects. */
#define ATTEMPT(shape)                                                         \
    do {                                                                       \
        clear();                                                               \
        if (sigsetjmp(escape, 1) == 0) {                                       \
            shape;                                                             \
            fault.seen = -1;                                                   \
        }                                                                      \
    } while (0)

static int reported(int signal, int code, const void *pc, const void *address)
{
    return fault.seen == 1 && fault.signal == signal && fault.code == code &&
           fault.pc == (uintptr_t)pc && fault.address == (uintptr_t)address;
}

/* ---- The seccomp-trapped system call. The filter traps one number the
 * fixture never needs and allows everything else, so the run continues. */
static volatile int sigsys_seen;
static volatile uintptr_t sigsys_call_addr, sigsys_pc;
static volatile int sigsys_number, sigsys_arch, sigsys_code;

static void on_sigsys(int signal, siginfo_t *info, void *context)
{
    ucontext_t *uc = context;
    (void)signal;
    sigsys_seen++;
    sigsys_code = info->si_code;
    sigsys_call_addr = (uintptr_t)info->si_call_addr;
    sigsys_number = info->si_syscall;
    sigsys_arch = (int)info->si_arch;
#if defined(__aarch64__)
    sigsys_pc = uc->uc_mcontext.pc;
#else
    sigsys_pc = (uintptr_t)uc->uc_mcontext.gregs[REG_RIP];
#endif
}

/* classic BPF, spelled out so neither toolchain needs the UAPI headers */
struct filter_instruction {
    uint16_t code;
    uint8_t jt, jf;
    uint32_t k;
};
struct filter_program {
    uint16_t length;
    struct filter_instruction *instructions;
};

static int install_filter(long number)
{
    struct filter_instruction instructions[] = {
        {0x20, 0, 0, 0},                        /* A = seccomp_data.nr */
        {0x15, 0, 1, (uint32_t)number},         /* if A != number, skip */
        {0x06, 0, 0, 0x00030000},               /* SECCOMP_RET_TRAP */
        {0x06, 0, 0, 0x7fff0000},               /* SECCOMP_RET_ALLOW */
    };
    struct filter_program program = {
        .length = sizeof(instructions) / sizeof(instructions[0]),
        .instructions = instructions,
    };
    if (prctl(38 /* PR_SET_NO_NEW_PRIVS */, 1, 0, 0, 0))
        return 0;
    return !prctl(22 /* PR_SET_SECCOMP */, 2 /* SECCOMP_MODE_FILTER */, &program, 0, 0);
}

static void architecture(void)
{
    static uint64_t source = 0x5150000000000000ull, scratch;
    void *guarded = mmap(NULL, PAGE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    void *unarmed = mmap(NULL, PAGE, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(guarded != MAP_FAILED && unarmed != MAP_FAILED);
    /* An address that is certainly not mapped: the middle of a reservation
     * whose neighbouring pages stay, carved after every other mapping this
     * fixture needs, so the kernel cannot hand the gap straight back. */
    unsigned char *reserved = mmap(NULL, 3 * PAGE, PROT_NONE,
                                   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(reserved != MAP_FAILED);
    void *hole = reserved + PAGE;
    require(!munmap(hole, PAGE));
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = on_fault;
    action.sa_flags = SA_SIGINFO;
    require(!sigaction(SIGSEGV, &action, NULL) && !sigaction(SIGBUS, &action, NULL));

#if defined(__aarch64__)
    ATTEMPT(a64_pointer_call(NULL));
    check("a target read through a null pointer faults at the application's load",
          reported(SIGSEGV, SEGV_MAPERR, a64_pointer_call_pc, NULL));
    ATTEMPT(a64_pointer_jump(hole));
    check("a tail call's target read from an unmapped address",
          reported(SIGSEGV, SEGV_MAPERR, a64_pointer_jump_pc, hole));
    require(!mprotect(fault_slot_page, PAGE, PROT_NONE));
    ATTEMPT(a64_slot_call());
    check("a target read through an ADRP-formed address",
          reported(SIGSEGV, SEGV_ACCERR, a64_slot_call_pc, fault_slot_page));
    require(!mprotect(fault_slot_page, PAGE, PROT_READ | PROT_WRITE));

    ATTEMPT(a64_call_target(hole));
    check("a call to an unmapped address faults at the target",
          reported(SIGSEGV, SEGV_MAPERR, hole, hole));
    check("the call linked the application's own return address",
          fault.link == (uintptr_t)a64_call_target_after && fault.kept != fault.link);
    ATTEMPT(a64_jump_target(hole));
    check("a tail call to an unmapped address faults at the target",
          reported(SIGSEGV, SEGV_MAPERR, hole, hole));
    check("the tail call left the link register alone", fault.link == fault.kept);
    ATTEMPT(a64_call_target(unarmed));
    check("a call to a page that is not executable",
          reported(SIGSEGV, SEGV_ACCERR, unarmed, unarmed));

    clear();
    repairing = 1;
    repair = (uintptr_t)&scratch;
    uint64_t result = mid_block(guarded, &source);
    repairing = 0;
    check("a faulting access in the middle of a block reports that instruction",
          reported(SIGSEGV, SEGV_ACCERR, a64_mid_block_pc, guarded));
    check("the repaired block finished with the application's own value",
          result == source + 1 && scratch == source + 1);
#else
    ATTEMPT(x86_pointer_call(NULL));
    check("a target read through a null pointer faults at the application's call",
          reported(SIGSEGV, SEGV_MAPERR, x86_pointer_call_pc, NULL));
    ATTEMPT(x86_pointer_jump(hole));
    check("a tail call's target read from an unmapped address",
          reported(SIGSEGV, SEGV_MAPERR, x86_pointer_jump_pc, hole));
    require(!mprotect(fault_slot_page, PAGE, PROT_NONE));
    ATTEMPT(x86_slot_call());
    check("a target read through a RIP-relative operand",
          reported(SIGSEGV, SEGV_ACCERR, x86_slot_call_pc, fault_slot_page));
    require(!mprotect(fault_slot_page, PAGE, PROT_READ | PROT_WRITE));

    ATTEMPT(x86_call_target(hole));
    check("a call to an unmapped address faults at the target",
          reported(SIGSEGV, SEGV_MAPERR, hole, hole));
    check("the call pushed the application's own return address",
          fault.pushed == (uintptr_t)x86_call_target_after &&
              fault.stack == fault.kept - sizeof(void *));
    ATTEMPT(x86_jump_target(hole));
    check("a tail call to an unmapped address faults at the target",
          reported(SIGSEGV, SEGV_MAPERR, hole, hole));
    check("the tail call pushed nothing", fault.stack == fault.kept);

    clear();
    repairing = 1;
    repair = (uintptr_t)&scratch;
    uint64_t result = mid_block(guarded, &source);
    repairing = 0;
    check("a faulting access in the middle of a block reports that instruction",
          reported(SIGSEGV, SEGV_ACCERR, x86_mid_block_pc, guarded));
    check("the repaired block finished with the application's own value",
          result == source + 1 && scratch == source + 1);
#endif

    /* The metered work: the same repair, often enough that the host's stop
     * intervals fall inside it. */
    int repaired = 0;
    repairing = 1;
    repair = (uintptr_t)&scratch;
    for (int round = 0; round < REPAIRS; round++) {
        clear();
        scratch = 0;
        uint64_t value = mid_block(guarded, &source);
        repaired += fault.seen == 1 && fault.pc == (uintptr_t)MID_BLOCK_PC &&
                    fault.address == (uintptr_t)guarded && value == source + 1;
    }
    repairing = 0;
    check("every repaired fault in the metered loop", repaired == REPAIRS);

    struct sigaction previous = {.sa_handler = SIG_DFL};
    require(!sigaction(SIGSEGV, &previous, NULL) && !sigaction(SIGBUS, &previous, NULL));
    require(!munmap(guarded, PAGE) && !munmap(unarmed, PAGE));

    /* A seccomp-trapped system call names the application's call site. */
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = on_sigsys;
    action.sa_flags = SA_SIGINFO;
    require(!sigaction(SIGSYS, &action, NULL));
    if (!install_filter(__NR_getcpu)) {
        fprintf(stderr, "faults: this guest kernel has no seccomp filter; "
                        "skipping the SIGSYS call site\n");
        return;
    }
#if defined(__aarch64__)
    long returned = a64_trapped_syscall(__NR_getcpu);
    const char *site = a64_syscall_site, *after = a64_syscall_after;
#else
    long returned = x86_trapped_syscall(__NR_getcpu);
    const char *site = x86_syscall_site, *after = x86_syscall_after;
#endif
    (void)returned;
    check("a trapped system call reports the application's own call site",
          sigsys_seen == 1 && sigsys_arch == (int)AUDIT_ARCH &&
              sigsys_number == __NR_getcpu && sigsys_code == 1 /* SYS_SECCOMP */ &&
              (sigsys_call_addr == (uintptr_t)site ||
               sigsys_call_addr == (uintptr_t)after) &&
              sigsys_pc == sigsys_call_addr);
}

int main(void)
{
    uint32_t settings[2] = {0};
    setbuf(stdout, NULL);
    int fd = open("/settings", O_RDONLY | O_CLOEXEC);
    require(fd >= 0 && read(fd, settings, sizeof(settings)) == sizeof(settings) && !close(fd));
    int active = settings[0] != 0;
    require(stats() == active);
    uint64_t compiled = stats_values[STAT_COMPILED], debits = stats_values[STAT_DEBITS];
    require(!active || (compiled && debits));
    puts("DYNAMIC READY");
    architecture();
    require(stats() == active);
    /* The counter oracle: an unarmed run would pass every check above. */
    require(!active ||
            (stats_values[STAT_COMPILED] > compiled && stats_values[STAT_DEBITS] > debits));
    if (failures) {
        fprintf(stderr, "FAULTS failures=%d of %d\n", failures, checks);
        return 86;
    }
    printf("DYNAMIC FAULTS %d\n", checks);
    return 0;
}
