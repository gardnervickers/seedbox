/* Pending signal queues, temporary masks and stop and continue.
 *
 * The translator runs the application's instructions from a private cache
 * and uses the breakpoint exception for its own service calls, so Linux's
 * signal bookkeeping has to keep working underneath it: a queued realtime
 * signal must be accepted, counted, ordered and delivered once with its
 * payload intact; a temporary mask must unblock exactly what it names and
 * leave the rest pending; a signal that lands between two translated
 * blocks, or on a block's exit, must still interrupt the blocking system
 * call the next block issues; and a breakpoint the application itself
 * executes must not be mistaken for one the translator emitted. This
 * fixture checks that from the application's side.
 *
 * Temporary masks. rt_sigsuspend, ppoll, pselect6, epoll_pwait and
 * epoll_pwait2 each run with both SIGUSR1 and SIGUSR2 blocked and pending
 * and a temporary mask that unblocks only SIGUSR1: the interrupted forms
 * must deliver exactly SIGUSR1 and report EINTR, the forms that find a
 * descriptor already readable must return it and deliver nothing, and the
 * forms whose arguments are rejected must fail without delivering
 * anything. In every case the original mask comes back and whatever the
 * temporary mask did not unblock is still pending, so unblocking
 * afterwards delivers each signal exactly once. The restart fixture owns
 * the plain already-pending property of pselect6 and rt_sigsuspend; what
 * is checked here is the selective mask, the pending residue and the
 * restoration.
 *
 * Realtime queues. Three hundred signals queued to a blocked thread under
 * a limit set for the purpose: a queue hundreds deep is accepted, every
 * send past the limit reports EAGAIN and none is accepted after one does,
 * and unblocking delivers all of them once, in order, each with SI_QUEUE,
 * the sender's identity and its own payload. Then ordering
 * across numbers: a batch drawn from the fixture's own stream over four
 * numbers, queued while all four are blocked, must come back grouped by
 * ascending signal number and in send order within each number. Then the
 * queue across fork: the signals pending at fork stay with the parent,
 * the child's queue starts empty, and signals the parent then sends to
 * the child reach only the child. Then the same depth through a
 * nonblocking signalfd, drained in four different read sizes, in order,
 * then EAGAIN.
 *
 * Waiting for a signal. rt_sigtimedwait must return a blocked signal that
 * is already pending, one that arrives while the thread is positively
 * observed inside the call, and one queued after a handled signal
 * interrupted the same wait; and with several numbers pending it must
 * return the lowest first and leave the others queued.
 *
 * Routing. With the signal blocked everywhere but one thread, a
 * process-directed signal must reach that thread and only that thread,
 * once per send. A thread-directed queue to a thread that blocks the
 * signal stays with that thread -- no other thread may take it -- and
 * arrives in order when that thread unblocks. A process-directed queue
 * sent while every thread blocks the signal waits in the shared queue and
 * goes, in order, to the first thread that unblocks.
 *
 * Stop and continue. A child whose threads publish JIT-style code, run
 * translated compute and take process-directed signals is stopped and
 * continued against positive waitid receipts, between observations that
 * its publication and compute counters have moved. Four waitid record
 * kinds are required across the phase: CLD_STOPPED, CLD_CONTINUED,
 * CLD_EXITED from the child that finishes, and CLD_KILLED from a second
 * child killed while it publishes.
 *
 * Interrupted reads. Two signals queued at one blocked read settle it
 * exactly once: the first handler to run decides between a restart and
 * EINTR, the other's frame nests on it, both run before the thread goes
 * on, and a handler whose frame shows the read already failed with EINTR
 * is followed by the read failing so. Every frame at that read must name
 * the application's own syscall instruction or its successor. Separately,
 * a sender that keeps one signal in flight against a tight loop of short
 * blocks -- a call and its return, then a raw read -- must have every one
 * of its signals acknowledged, from a program counter inside that loop:
 * a signal that landed on a block exit and stayed queued while the next
 * block's read blocked would never be acknowledged at all.
 *
 * Shared signal numbers. The application handles the numbers the
 * translator's own traps use. A sender queues SI_QUEUE signals of those
 * numbers while the main thread executes genuine undefined instructions,
 * genuine breakpoints -- including one whose immediate is the
 * translator's own return trap -- and a genuine unmapped store, and a
 * third thread publishes code throughout. Every queued signal is
 * delivered in order with its payload, every genuine fault is reported at
 * its own instruction, and nothing is attributed to the wrong source.
 *
 * Dispositions. A raw read system call, issued from the application's own
 * instruction so no library retry can hide an EINTR, is not disturbed by
 * a signal with SA_RESTART, one set to SIG_IGN, one whose default action
 * is to ignore it, or one that is blocked while it arrives and handled
 * after the read completes.
 *
 * Adaptations from the original populations: the signal counts of the
 * interrupted-read and shared-number phases are reduced by more than an
 * order of magnitude, and the stop and continue cycles from two hundred to
 * thirty-two, because each run here is a guest boot rather than a host
 * process. The between-blocks phase is cut hardest, from four hundred
 * thousand signals to two hundred, and can afford to be: the original
 * needed that many because a signal rarely found its thread between two
 * blocks, while here the stretch of blocks before each read means every
 * one of the two hundred does. The original's four timed waiters under
 * stop and continue are not repeated: interrupted waits, their restarts
 * and stop and continue while blocked belong to the restart fixture, which
 * also owns a wait held open while a peer compiles fresh blocks.
 *
 * Left out: the realtime queue under a lowered limit with a slow handler,
 * whose accepted count is a property of the host rather than of the
 * translator and so cannot be printed; and anything that measures elapsed
 * time, which in a guest whose only clock is simulated time is not an
 * oracle.
 *
 * The fixture checks itself and prints only a check count, so the same
 * binary at period 0 (no translation), period 1 and period 97 must print
 * identical bytes; the readiness marker before the metered work is there
 * for the host's mid-run checkpoint. Every printed number is fixed by the
 * fixture's own populations: no count of how much work a thread did
 * between two handshakes, and no split between a restart and an EINTR,
 * reaches the report. The statistics prctl is the counter oracle: it must
 * refuse an untranslated run and report growing compiled blocks and
 * debits in a translated one.
 *
 * Nothing is paced or timed. Every send waits for a positive
 * acknowledgement of the previous one, every observation of a blocked
 * thread reads the kernel's own view through procfs, and a loop that
 * spins publishes its readiness before any sender is released and yields,
 * so one guest CPU runs both sides. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/signalfd.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <ucontext.h>
#include <unistd.h>
#if defined(__aarch64__)
#include "dynamic.h"
/* hits, misses, compilations, resets, charges, ..., debits, undefined. */
#define STAT_COMPILED 2
#define STAT_DEBITS 14
#define FRAME_PC(uc) ((uint64_t)((const ucontext_t *)(uc))->uc_mcontext.pc)
#define SET_FRAME_PC(uc, to) (((ucontext_t *)(uc))->uc_mcontext.pc = (uint64_t)(to))
#define FRAME_RESULT(uc) ((long)((const ucontext_t *)(uc))->uc_mcontext.regs[0])
#else
#include "amd64.h"
#define SB_STATS SB_AMD64_STATS
#define SB_STATS_BYTES SB_AMD64_STATS_BYTES
/* charges, compiled, hits, links, resets, draws, pieces, debits. */
#define STAT_COMPILED 1
#define STAT_DEBITS 7
#define FRAME_PC(uc) ((uint64_t)((const ucontext_t *)(uc))->uc_mcontext.gregs[REG_RIP])
#define SET_FRAME_PC(uc, to) \
    (((ucontext_t *)(uc))->uc_mcontext.gregs[REG_RIP] = (greg_t)(to))
#define FRAME_RESULT(uc) ((long)((const ucontext_t *)(uc))->uc_mcontext.gregs[REG_RAX])
#endif

/* The same number on both architectures; older libc headers omit it. */
#ifndef SYS_epoll_pwait2
#define SYS_epoll_pwait2 441
#endif

#define STR_(x) #x
#define STR(x) STR_(x)
#define SIGBIT(s) (1ull << ((s) - 1))

static int failures, checks;
static void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "QUEUES FAIL %s\n", what);
        failures++;
    }
}

/* A broken prerequisite of the fixture, not a translator result. */
#define require(test) do { if (!(test)) { \
    fprintf(stderr, "queues prerequisite at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

static uint64_t stats_values[SB_STATS_BYTES / 8];
static int stats(void)
{
    const int rc = prctl(SB_STATS, stats_values, sizeof(stats_values), 0, 0);
    require(!rc || errno == EINVAL);
    return !rc;
}

/* The fixture's own stream, so every period draws the same plan. Only the
 * main thread draws from it. */
static uint64_t stream = 0x9e3779b97f4a7c15ull;
static uint64_t next_value(void)
{
    stream ^= stream << 13;
    stream ^= stream >> 7;
    stream ^= stream << 17;
    return stream;
}

static pid_t this_thread(void)
{
    return (pid_t)syscall(SYS_gettid);
}

/* The kernel's own view of these sets: the C library hides the signals it
 * reserves for itself from the sigprocmask and sigpending wrappers. */
static uint64_t blocked_mask(void)
{
    uint64_t mask = 0;
    require(!syscall(SYS_rt_sigprocmask, SIG_BLOCK, NULL, &mask, 8));
    return mask;
}

static uint64_t pending_mask(void)
{
    uint64_t mask = 0;
    require(!syscall(SYS_rt_sigpending, &mask, 8));
    return mask;
}

static void block_signals(uint64_t mask)
{
    require(!syscall(SYS_rt_sigprocmask, SIG_BLOCK, &mask, NULL, 8));
}

static void unblock_signals(uint64_t mask)
{
    require(!syscall(SYS_rt_sigprocmask, SIG_UNBLOCK, &mask, NULL, 8));
}

static void futex_wake(volatile uint32_t *word)
{
    syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, INT32_MAX, NULL, NULL, 0);
}

/* Wait until a word a peer thread publishes with `publish` reaches at
 * least `value`. A lost wake-up is a hang the host's containment timeout
 * reports, never a quietly accepted result. */
static void futex_await(volatile uint32_t *word, uint32_t value)
{
    for (;;) {
        const uint32_t seen = __atomic_load_n(word, __ATOMIC_ACQUIRE);
        if (seen >= value)
            return;
        syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, seen, NULL, NULL, 0);
    }
}

static void publish(volatile uint32_t *word, uint32_t value)
{
    __atomic_store_n(word, value, __ATOMIC_RELEASE);
    futex_wake(word);
}

/* The same wait for words nobody wakes -- one a translated loop stores to
 * from its own instructions, and ones shared with another process, where
 * a private futex does not reach. One guest CPU runs both sides, so the
 * yield is what lets the publisher run. */
static void spin_until(volatile uint32_t *word, uint32_t value)
{
    while (__atomic_load_n(word, __ATOMIC_ACQUIRE) < value)
        sched_yield();
}

static void spin_until_long(volatile long *word, long value)
{
    while (__atomic_load_n(word, __ATOMIC_ACQUIRE) < value)
        sched_yield();
}

/* A thread-directed SI_QUEUE signal carrying a payload, as sigqueue sends
 * it, and its process-directed form. */
static long queue_to_thread(pid_t tid, int sig, int payload)
{
    siginfo_t information;
    memset(&information, 0, sizeof(information));
    information.si_signo = sig;
    information.si_code = SI_QUEUE;
    information.si_pid = getpid();
    information.si_uid = getuid();
    information.si_value.sival_int = payload;
    return syscall(SYS_rt_tgsigqueueinfo, getpid(), tid, sig, &information);
}

static long queue_to_process(pid_t pid, int sig, int payload)
{
    siginfo_t information;
    memset(&information, 0, sizeof(information));
    information.si_signo = sig;
    information.si_code = SI_QUEUE;
    information.si_pid = getpid();
    information.si_uid = getuid();
    information.si_value.sival_int = payload;
    return syscall(SYS_rt_sigqueueinfo, pid, sig, &information);
}

/* Was this delivery sent by the fixture, with the payload it sent? */
static int queued_as(const siginfo_t *info, int payload)
{
    return info->si_code == SI_QUEUE && info->si_pid == getpid() &&
        info->si_uid == getuid() && info->si_value.sival_int == payload;
}

/* `also` names the signals the handler blocks on top of its own. Linux
 * stacks a frame for every pending signal its predecessor does not block
 * before any of them runs, so a family that wants to observe its own
 * delivery order has to name the whole family here. */
static void install(int sig, void (*entry)(int, siginfo_t *, void *), int flags,
                    uint64_t also)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = entry;
    action.sa_flags = SA_SIGINFO | flags;
    sigemptyset(&action.sa_mask);
    for (int number = 1; number < 64; number++)
        if (also & SIGBIT(number))
            require(!sigaddset(&action.sa_mask, number));
    require(!sigaction(sig, &action, NULL));
}

static void restore(int sig)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = SIG_DFL;
    sigemptyset(&action.sa_mask);
    require(!sigaction(sig, &action, NULL));
}

/* The kernel's own account of where a thread is. Every interruption in
 * this fixture is raised only after this says the target really is inside
 * the call it is about to interrupt. */
static void observe(pid_t tid, long number)
{
    char path[64], text[256];
    snprintf(path, sizeof(path), "/proc/self/task/%d/syscall", (int)tid);
    for (;;) {
        const int fd = open(path, O_RDONLY | O_CLOEXEC);
        ssize_t got;
        require(fd >= 0);
        got = read(fd, text, sizeof(text) - 1);
        require(got >= 0 && !close(fd));
        text[got] = 0;
        if (strtol(text, NULL, 10) == number)
            return;
        sched_yield();
    }
}

/* The per-user pending-signal limit decides how deep a queue can get, so
 * the fixture sets it rather than reading it: an accepted count must be a
 * property of the populations below and not of the host. */
static void sigpending_limit(rlim_t wanted)
{
    struct rlimit limit;
    require(!getrlimit(RLIMIT_SIGPENDING, &limit));
    if (limit.rlim_max < wanted)
        limit.rlim_max = wanted;
    limit.rlim_cur = wanted;
    require(!setrlimit(RLIMIT_SIGPENDING, &limit));
    require(!getrlimit(RLIMIT_SIGPENDING, &limit) && limit.rlim_cur == wanted);
}

#define QUEUE_HEADROOM 2048

/* ---- A JIT-style publisher: rewrite a slot, make it visible to the
 * instruction stream, call it. Under translation each publication revokes
 * whatever was compiled from that page. */
struct publisher {
    uint32_t *page;
    long calls, stale;
    volatile uint32_t stop;
    pthread_t thread;
};

static void emit_slot(uint32_t *slot, unsigned value)
{
#if defined(__aarch64__)
    slot[0] = 0x52800000u | (value & 0xffffu) << 5; /* mov w0, #value */
    slot[1] = 0xd65f03c0u;                          /* ret */
#else
    unsigned char *bytes = (unsigned char *)slot;
    bytes[0] = 0xb8; /* mov $value,%eax */
    memcpy(bytes + 1, &value, sizeof(value));
    bytes[5] = 0xc3; /* ret */
#endif
}

static void publish_once(struct publisher *writer, long round)
{
    uint32_t *slot = writer->page + (round % 64) * 4;
    const unsigned value = (unsigned)(round * 7 + 3) & 0xffffu;
    emit_slot(slot, value);
    __builtin___clear_cache((char *)slot, (char *)slot + 8);
    writer->stale += ((unsigned (*)(void))(uintptr_t)slot)() != value;
    writer->calls++;
}

static void *publisher_body(void *argument)
{
    struct publisher *writer = argument;
    for (long round = 0; !__atomic_load_n(&writer->stop, __ATOMIC_ACQUIRE); round++) {
        publish_once(writer, round);
        sched_yield();
    }
    return NULL;
}

static uint32_t *executable_page(void)
{
    uint32_t *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE | PROT_EXEC,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(page != MAP_FAILED);
    return page;
}

static void publisher_start(struct publisher *writer)
{
    memset(writer, 0, sizeof(*writer));
    writer->page = executable_page();
    require(!pthread_create(&writer->thread, NULL, publisher_body, writer));
}

static void publisher_stop(struct publisher *writer)
{
    __atomic_store_n(&writer->stop, 1, __ATOMIC_RELEASE);
    require(!pthread_join(writer->thread, NULL) && !munmap(writer->page, 4096));
}

/* ---- The application's own instructions.
 *
 * A raw read, so no library retry can hide an EINTR and so a handler can
 * name the exact instruction Linux interrupted; a tight loop of short
 * blocks whose body is a call, its return and that read, with a readiness
 * word stored from inside the judged range; and the four faulting sites
 * whose signal numbers the translator's own traps share. The loop runs a
 * stretch of short blocks before each read, because on one CPU with
 * simulated time a peer only runs when this thread blocks or the timer
 * preempts it, and the timer only fires when time has moved: under
 * translation every one of those blocks moves it, so a delivery can land at
 * a block boundary, which is the case the recovery rule exists for.
 * Untranslated the stretch moves no time at all and every delivery is taken
 * at the read, which is why no count of the split is a result. The breakpoint
 * sites differ in immediate on ARM64, where the second one is the
 * translator's own return trap, and only in address on AMD64, whose INT3
 * carries no immediate to collide with. An AMD64 breakpoint reports the
 * instruction after INT3, so its site resumes where it was interrupted;
 * every other site reports its own instruction and is stepped over. */
volatile uint32_t pv_stub_live;

/* Short blocks the loop runs before each read. Long enough that under
 * translation the thread is in the cache when its signal becomes pending,
 * so Linux takes the delivery at a translated program counter the kernel
 * has to recover rather than at the read: with this stretch every one of
 * the phase's deliveries does, and with a tenth of it none did. */
#define STUB_SPIN 30000

#if defined(__aarch64__)
__asm__(".text\n"
        ".p2align 2\n"
        ".globl pv_raw_read, pv_read_svc, pv_read_after\n"
        "pv_raw_read:\n"
        " mov x8, #" STR(SYS_read) "\n"
        "pv_read_svc: svc #0\n"
        "pv_read_after:\n"
        " ret\n"
        ".globl pv_stub_begin, pv_stub_leaf, pv_stub_loop, pv_stub_svc\n"
        ".globl pv_stub_after, pv_stub_end\n"
        "pv_stub_begin:\n"
        "pv_stub_leaf:\n"
        " .rept 8\n nop\n .endr\n"
        " ret\n"
        "pv_stub_loop:\n"
        " sub sp, sp, #48\n"
        " stp x29, x30, [sp]\n"
        " stp x19, x20, [sp, #16]\n"
        " str x21, [sp, #32]\n"
        " mov x19, x0\n"
        " mov x20, x1\n"
        " adrp x9, pv_stub_live\n add x9, x9, #:lo12:pv_stub_live\n"
        " mov w10, #1\n stlr w10, [x9]\n"
        "1: mov x21, #" STR(STUB_SPIN) "\n"
        "2: sub x21, x21, #1\n"
        " .rept 4\n nop\n .endr\n"
        " cbnz x21, 2b\n"
        " bl pv_stub_leaf\n"
        " mov x0, x19\n mov x1, x20\n mov x2, #1\n"
        " mov x8, #" STR(SYS_read) "\n"
        "pv_stub_svc: svc #0\n"
        "pv_stub_after:\n"
        " cmn x0, #4\n"
        " b.eq 1b\n"
        "pv_stub_end:\n"
        " ldr x21, [sp, #32]\n"
        " ldp x19, x20, [sp, #16]\n"
        " ldp x29, x30, [sp]\n"
        " add sp, sp, #48\n"
        " ret\n"
        ".globl pv_fault_undefined, pv_undefined_at, pv_undefined_next\n"
        "pv_fault_undefined:\n"
        "pv_undefined_at: .inst 0x00000000\n"
        "pv_undefined_next: ret\n"
        ".globl pv_fault_break, pv_break_at, pv_break_next\n"
        "pv_fault_break:\n"
        "pv_break_at: brk #0x5\n"
        "pv_break_next: ret\n"
        ".globl pv_fault_break2, pv_break2_at, pv_break2_next\n"
        "pv_fault_break2:\n"
        "pv_break2_at: brk #0x525\n"
        "pv_break2_next: ret\n"
        ".globl pv_fault_store, pv_store_at, pv_store_next\n"
        "pv_fault_store:\n"
        " mov x1, #0\n"
        "pv_store_at: str x1, [x1]\n"
        "pv_store_next: ret\n");
#else
__asm__(".text\n"
        ".p2align 4\n"
        ".globl pv_raw_read, pv_read_svc, pv_read_after\n"
        "pv_raw_read:\n"
        " xor %eax, %eax\n"
        "pv_read_svc: syscall\n"
        "pv_read_after:\n"
        " ret\n"
        ".globl pv_stub_begin, pv_stub_leaf, pv_stub_loop, pv_stub_svc\n"
        ".globl pv_stub_after, pv_stub_end\n"
        "pv_stub_begin:\n"
        "pv_stub_leaf:\n"
        " .rept 8\n nop\n .endr\n"
        " ret\n"
        "pv_stub_loop:\n"
        " push %rbx\n push %r12\n push %r13\n"
        " mov %edi, %ebx\n mov %rsi, %r12\n"
        " movl $1, pv_stub_live(%rip)\n"
        "1: mov $" STR(STUB_SPIN) ", %r13d\n"
        "2: dec %r13d\n"
        " .rept 4\n nop\n .endr\n"
        " jnz 2b\n"
        " call pv_stub_leaf\n"
        " mov %ebx, %edi\n mov %r12, %rsi\n mov $1, %edx\n xor %eax, %eax\n"
        "pv_stub_svc: syscall\n"
        "pv_stub_after:\n"
        " cmp $-4, %rax\n"
        " je 1b\n"
        "pv_stub_end:\n"
        " pop %r13\n pop %r12\n pop %rbx\n"
        " ret\n"
        ".globl pv_fault_undefined, pv_undefined_at, pv_undefined_next\n"
        "pv_fault_undefined:\n"
        "pv_undefined_at: ud2\n"
        "pv_undefined_next: ret\n"
        ".globl pv_fault_break, pv_break_at, pv_break_next\n"
        "pv_fault_break:\n"
        "pv_break_at: int3\n"
        "pv_break_next: ret\n"
        ".globl pv_fault_break2, pv_break2_at, pv_break2_next\n"
        "pv_fault_break2:\n"
        "pv_break2_at: int3\n"
        "pv_break2_next: ret\n"
        ".globl pv_fault_store, pv_store_at, pv_store_next\n"
        "pv_fault_store:\n"
        " xor %eax, %eax\n"
        "pv_store_at: mov %rax, (%rax)\n"
        "pv_store_next: ret\n");
#endif

extern long pv_raw_read(int fd, void *buffer, unsigned long size);
extern long pv_stub_loop(int fd, void *buffer);
extern void pv_stub_leaf(void);
extern void pv_fault_undefined(void);
extern void pv_fault_break(void);
extern void pv_fault_break2(void);
extern void pv_fault_store(void);
extern char pv_read_svc[], pv_read_after[];
extern char pv_stub_begin[], pv_stub_svc[], pv_stub_after[], pv_stub_end[];
extern char pv_undefined_at[], pv_undefined_next[];
extern char pv_break_at[], pv_break_next[];
extern char pv_break2_at[], pv_break2_next[];
extern char pv_store_at[], pv_store_next[];

/* ---- Temporary masks. */
enum {
    TM_SUSPEND, TM_SUSPEND_BAD, TM_PPOLL, TM_PPOLL_READY, TM_PPOLL_BAD,
    TM_PSELECT, TM_PSELECT_READY, TM_PSELECT_BAD, TM_EPOLL, TM_EPOLL_READY,
    TM_EPOLL_BAD, TM_EPOLL2, TM_EPOLL2_READY, TM_EPOLL2_BAD, TM_N
};

static const char *const tm_name[TM_N] = {
    "rt_sigsuspend takes only what its temporary mask unblocks",
    "rt_sigsuspend with a bad set size delivers nothing",
    "ppoll takes only what its temporary mask unblocks",
    "ppoll with a ready descriptor delivers nothing",
    "ppoll with a bad timeout delivers nothing",
    "pselect6 takes only what its temporary mask unblocks",
    "pselect6 with a ready descriptor delivers nothing",
    "pselect6 with a bad timeout delivers nothing",
    "epoll_pwait takes only what its temporary mask unblocks",
    "epoll_pwait with a ready descriptor delivers nothing",
    "epoll_pwait with a bad descriptor delivers nothing",
    "epoll_pwait2 takes only what its temporary mask unblocks",
    "epoll_pwait2 with a ready descriptor delivers nothing",
    "epoll_pwait2 with a bad descriptor delivers nothing",
};

/* Every counter a handler writes is volatile: the C library declares its
 * system-call wrappers leaf, so a plain static stays in a register across
 * the very call the handler interrupts. */
static volatile int tm_usr1, tm_usr2;
static void tm_handler(int sig, siginfo_t *info, void *context)
{
    (void)info;
    (void)context;
    if (sig == SIGUSR1)
        tm_usr1++;
    else
        tm_usr2++;
}

struct tm_outcome {
    long result;
    int error, ran1, ran2, restored;
    uint64_t pending;
};

static void temporary_masks(void)
{
    enum { ROUNDS = 8 };
    const uint64_t both = SIGBIT(SIGUSR1) | SIGBIT(SIGUSR2);
    const pid_t self = this_thread();
    int quiet[2], ready, epoll_quiet, epoll_ready;
    struct epoll_event interest;

    install(SIGUSR1, tm_handler, 0, 0);
    install(SIGUSR2, tm_handler, 0, 0);
    require(!pipe(quiet));
    ready = (int)syscall(SYS_eventfd2, 1, 0);
    epoll_quiet = epoll_create1(0);
    epoll_ready = epoll_create1(0);
    require(ready >= 0 && epoll_quiet >= 0 && epoll_ready >= 0);
    memset(&interest, 0, sizeof(interest));
    interest.events = EPOLLIN;
    require(!epoll_ctl(epoll_quiet, EPOLL_CTL_ADD, quiet[0], &interest) &&
            !epoll_ctl(epoll_ready, EPOLL_CTL_ADD, ready, &interest));

    for (int variant = 0; variant < TM_N; variant++) {
        const int readable = variant == TM_PPOLL_READY || variant == TM_PSELECT_READY ||
            variant == TM_EPOLL_READY || variant == TM_EPOLL2_READY;
        const int rejected = variant == TM_SUSPEND_BAD || variant == TM_PPOLL_BAD ||
            variant == TM_PSELECT_BAD || variant == TM_EPOLL_BAD ||
            variant == TM_EPOLL2_BAD;
        const int interrupted = !readable && !rejected;
        const int wanted = interrupted                                          ? EINTR
            : variant == TM_EPOLL_BAD || variant == TM_EPOLL2_BAD               ? EBADF
            : readable                                                          ? 0
                                                                                : EINVAL;
        struct tm_outcome first;
        long agreed = 0, correct = 0;
        memset(&first, 0, sizeof(first));
        for (int round = 0; round < ROUNDS; round++) {
            const int fd = readable ? ready : quiet[0];
            const int epoll_fd = variant == TM_EPOLL_BAD || variant == TM_EPOLL2_BAD ? -1
                : readable                                                          ? epoll_ready
                                                                                    : epoll_quiet;
            struct timespec limit = {0, 50000000}, broken = {0, -1};
            struct pollfd watched = {fd, POLLIN, 0};
            struct epoll_event seen;
            struct {
                const uint64_t *set;
                size_t length;
            } selection;
            struct tm_outcome outcome;
            uint64_t original, temporary;
            fd_set readers;
            long result;

            memset(&outcome, 0, sizeof(outcome));
            block_signals(both);
            original = blocked_mask();
            temporary = original & ~SIGBIT(SIGUSR1);
            selection.set = &temporary;
            selection.length = 8;
            FD_ZERO(&readers);
            FD_SET(fd, &readers);
            memset(&seen, 0, sizeof(seen));
            tm_usr1 = tm_usr2 = 0;
            require(!syscall(SYS_tgkill, getpid(), self, SIGUSR1) &&
                    !syscall(SYS_tgkill, getpid(), self, SIGUSR2));
            errno = 0;
            switch (variant) {
            case TM_SUSPEND:
                result = syscall(SYS_rt_sigsuspend, &temporary, 8);
                break;
            case TM_SUSPEND_BAD:
                result = syscall(SYS_rt_sigsuspend, &temporary, 4);
                break;
            case TM_PPOLL:
            case TM_PPOLL_READY:
                result = syscall(SYS_ppoll, &watched, 1, &limit, &temporary, 8);
                break;
            case TM_PPOLL_BAD:
                result = syscall(SYS_ppoll, &watched, 1, &broken, &temporary, 8);
                break;
            case TM_PSELECT:
            case TM_PSELECT_READY:
                result = syscall(SYS_pselect6, fd + 1, &readers, NULL, NULL, &limit,
                                 &selection);
                break;
            case TM_PSELECT_BAD:
                result = syscall(SYS_pselect6, fd + 1, &readers, NULL, NULL, &broken,
                                 &selection);
                break;
            case TM_EPOLL:
            case TM_EPOLL_READY:
            case TM_EPOLL_BAD:
                result = syscall(SYS_epoll_pwait, epoll_fd, &seen, 1, 50, &temporary, 8);
                break;
            default:
                result = syscall(SYS_epoll_pwait2, epoll_fd, &seen, 1, &limit, &temporary,
                                 8);
                break;
            }
            outcome.result = result;
            outcome.error = result < 0 ? errno : 0;
            outcome.ran1 = tm_usr1;
            outcome.ran2 = tm_usr2;
            outcome.restored = blocked_mask() == original;
            outcome.pending = pending_mask() & both;
            unblock_signals(both);
            if (!round)
                first = outcome;
            agreed += !memcmp(&first, &outcome, sizeof(outcome));
            correct += (readable ? result == 1 : result == -1 && outcome.error == wanted) &&
                outcome.ran1 == interrupted && !outcome.ran2 && outcome.restored &&
                outcome.pending == (interrupted ? SIGBIT(SIGUSR2) : both) &&
                tm_usr1 == 1 && tm_usr2 == 1;
        }
        check(tm_name[variant], correct == ROUNDS && agreed == ROUNDS);
        if (correct != ROUNDS || agreed != ROUNDS)
            fprintf(stderr,
                    "queues tempmask %d: result %ld errno %d ran %d/%d restored %d "
                    "pending %#llx correct %ld agreed %ld\n",
                    variant, first.result, first.error, first.ran1, first.ran2,
                    first.restored, (unsigned long long)first.pending, correct, agreed);
    }
    restore(SIGUSR1);
    restore(SIGUSR2);
    require(!close(quiet[0]) && !close(quiet[1]) && !close(ready) &&
            !close(epoll_quiet) && !close(epoll_ready));
}

/* ---- Queue depth, acceptance limit, order and payloads. */
#define QUEUE_DEPTH 300
#define QUEUE_EXCESS 8
#define QUEUE_FLOOR 200

static volatile int depth_count, depth_order, depth_identity;
static void depth_handler(int sig, siginfo_t *info, void *context)
{
    (void)sig;
    (void)context;
    depth_order += info->si_value.sival_int == depth_count;
    depth_identity += queued_as(info, depth_count);
    depth_count++;
}

static void queue_depth(void)
{
    const pid_t self = this_thread();
    long accepted = 0, refused = 0;

    /* The limit counts every signal pending for this user, so this phase
     * runs before the fixture forks anything: a child's notification
     * would take a slot and move the boundary. */
    require(!pending_mask());
    sigpending_limit(QUEUE_DEPTH);
    install(SIGRTMIN, depth_handler, SA_RESTART, 0);
    block_signals(SIGBIT(SIGRTMIN));
    for (int i = 0; i < QUEUE_DEPTH + QUEUE_EXCESS; i++) {
        errno = 0;
        if (!queue_to_thread(self, SIGRTMIN, i))
            accepted++;
        else
            refused += errno == EAGAIN;
    }
    unblock_signals(SIGBIT(SIGRTMIN));
    restore(SIGRTMIN);
    sigpending_limit(QUEUE_HEADROOM);
    /* Which send crosses the boundary depends on what else this user has
     * pending, which in a guest is nothing and on a host container is not
     * the fixture's business; what must hold everywhere is that the
     * refusal is EAGAIN, that nothing is accepted after it, and that a
     * queue hundreds deep was built before it. */
    check("a queue hundreds deep is accepted and the limit then reports EAGAIN",
          accepted >= QUEUE_FLOOR && refused == QUEUE_DEPTH + QUEUE_EXCESS - accepted &&
              refused >= QUEUE_EXCESS);
    check("every accepted signal is delivered once, in order",
          depth_count == accepted && depth_order == accepted);
    check("every delivery carries the sender's identity and its own payload",
          depth_identity == accepted);
    if (depth_count != accepted || depth_order != accepted)
        fprintf(stderr, "queues depth accepted %ld refused %ld delivered %d order %d\n",
                accepted, refused, depth_count, depth_order);
}

/* ---- Order across several numbers: first in, first out within a number,
 * lowest number first across them. The handler blocks the whole family,
 * so Linux builds one frame at a time and the order the handlers run in
 * is the order it dequeued them. */
#define ORDER_ROUNDS 20
#define ORDER_BATCH 24
#define ORDER_NUMBERS 4

static volatile int order_count, order_identity;
static volatile int order_signal[ORDER_BATCH], order_payload[ORDER_BATCH];
static void order_handler(int sig, siginfo_t *info, void *context)
{
    (void)context;
    if (order_count < ORDER_BATCH) {
        order_signal[order_count] = sig;
        order_payload[order_count] = info->si_value.sival_int;
        order_identity += queued_as(info, info->si_value.sival_int);
    }
    order_count++;
}

static void queue_order(void)
{
    const pid_t self = this_thread();
    unsigned char plan[ORDER_BATCH];
    uint64_t set = 0;
    long ordered = 0, identical = 0;

    for (int k = 0; k < ORDER_NUMBERS; k++)
        set |= SIGBIT(SIGRTMIN + k);
    for (int k = 0; k < ORDER_NUMBERS; k++)
        install(SIGRTMIN + k, order_handler, SA_RESTART, set);
    for (int round = 0; round < ORDER_ROUNDS; round++) {
        int expected[ORDER_BATCH], wanted = 0, good;
        for (int i = 0; i < ORDER_BATCH; i++)
            plan[i] = (unsigned char)(next_value() % ORDER_NUMBERS);
        for (int k = 0; k < ORDER_NUMBERS; k++)
            for (int i = 0; i < ORDER_BATCH; i++)
                if (plan[i] == k)
                    expected[wanted++] = i;
        order_count = order_identity = 0;
        block_signals(set);
        for (int i = 0; i < ORDER_BATCH; i++)
            require(!queue_to_thread(self, SIGRTMIN + plan[i], i));
        unblock_signals(set);
        good = order_count == ORDER_BATCH;
        for (int i = 0; good && i < ORDER_BATCH; i++)
            good = order_payload[i] == expected[i] &&
                order_signal[i] == SIGRTMIN + plan[expected[i]];
        ordered += good;
        identical += order_identity == ORDER_BATCH;
        if (!good)
            fprintf(stderr, "queues order round %d delivered %d of %d\n", round,
                    order_count, ORDER_BATCH);
    }
    for (int k = 0; k < ORDER_NUMBERS; k++)
        restore(SIGRTMIN + k);
    check("a blocked batch arrives lowest number first, in send order within each",
          ordered == ORDER_ROUNDS);
    check("every batched delivery keeps its own payload", identical == ORDER_ROUNDS);
}

/* ---- The queue across fork. The signals pending at fork stay with the
 * parent; the child's queue starts empty and takes only what the parent
 * sends it afterwards. Each side tags its own payloads. */
#define FORK_DEPTH 257
#define PARENT_TAG 1
#define CHILD_TAG 2

static volatile int fork_count;
static volatile int fork_log[FORK_DEPTH];
static void fork_handler(int sig, siginfo_t *info, void *context)
{
    (void)sig;
    (void)context;
    if (fork_count < FORK_DEPTH)
        fork_log[fork_count] = info->si_value.sival_int;
    __atomic_add_fetch(&fork_count, 1, __ATOMIC_RELEASE);
}

/* Counts of this tag, of them being in order, and of the other tag, once
 * `wanted` deliveries have arrived. */
static void fork_tally(int tag, int wanted, int out[3])
{
    while (__atomic_load_n(&fork_count, __ATOMIC_ACQUIRE) < wanted)
        sched_yield();
    out[0] = 0;
    out[1] = 1;
    out[2] = 0;
    for (int i = 0; i < fork_count && i < FORK_DEPTH; i++) {
        if (fork_log[i] >> 16 != tag) {
            out[2]++;
            continue;
        }
        out[1] &= (fork_log[i] & 0xffff) == out[0];
        out[0]++;
    }
}

static void queue_fork(void)
{
    const int sig = SIGRTMIN + 2;
    int release[2], report[2], mine[3], theirs[3] = {-1, -1, -1};
    pid_t child;
    int status = 0;

    install(sig, fork_handler, SA_RESTART, 0);
    block_signals(SIGBIT(sig));
    for (int i = 0; i < FORK_DEPTH; i++)
        require(!queue_to_thread(this_thread(), sig, PARENT_TAG << 16 | i));
    require(!pipe(release) && !pipe(report));
    child = fork();
    require(child >= 0);
    if (!child) {
        int out[3];
        char byte = 0;
        if (close(release[1]) || close(report[0]) ||
            read(release[0], &byte, 1) != 1 || byte != 'G')
            _exit(21);
        fork_count = 0;
        unblock_signals(SIGBIT(sig));
        fork_tally(CHILD_TAG, FORK_DEPTH, out);
        _exit(write(report[1], out, sizeof(out)) == (ssize_t)sizeof(out) ? 0 : 22);
    }
    require(!close(release[0]) && !close(report[1]));
    for (int i = 0; i < FORK_DEPTH; i++)
        require(!queue_to_process(child, sig, CHILD_TAG << 16 | i));
    require(write(release[1], "G", 1) == 1);
    fork_count = 0;
    unblock_signals(SIGBIT(sig));
    fork_tally(PARENT_TAG, FORK_DEPTH, mine);
    require(read(report[0], theirs, sizeof(theirs)) == (ssize_t)sizeof(theirs));
    require(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
            !WEXITSTATUS(status));
    require(!close(release[1]) && !close(report[0]));
    restore(sig);
    check("the queue pending at fork stays with the parent, in order",
          mine[0] == FORK_DEPTH && mine[1] && !mine[2]);
    check("the child takes only what was sent to it after the fork, in order",
          theirs[0] == FORK_DEPTH && theirs[1] && !theirs[2]);
    if (mine[0] != FORK_DEPTH || theirs[0] != FORK_DEPTH)
        fprintf(stderr,
                "queues fork parent %d/%d order %d other %d child %d order %d other %d\n",
                mine[0], FORK_DEPTH, mine[1], mine[2], theirs[0], theirs[1], theirs[2]);
}

/* ---- The same depth read out through a signalfd in four read sizes. */
#define SFD_DEPTH 600

static void queue_signalfd(void)
{
    const int sig = SIGRTMIN + 3;
    const uint64_t set = SIGBIT(sig);
    const int sizes[4] = {1, 7, 3, 16};
    struct signalfd_siginfo records[16];
    long accepted = 0, read_back = 0;
    int ordered = 1, drained = 0, fd;

    block_signals(set);
    for (int i = 0; i < SFD_DEPTH; i++)
        accepted += !queue_to_process(getpid(), sig, i);
    fd = (int)syscall(SYS_signalfd4, -1, &set, 8, SFD_NONBLOCK | SFD_CLOEXEC);
    require(fd >= 0);
    for (int step = 0; step < SFD_DEPTH + 8; step++) {
        const ssize_t got =
            read(fd, records, (size_t)sizes[step % 4] * sizeof(records[0]));
        if (got < 0) {
            drained = errno == EAGAIN;
            break;
        }
        if (got % (ssize_t)sizeof(records[0]))
            ordered = 0;
        for (ssize_t i = 0; i < got / (ssize_t)sizeof(records[0]); i++) {
            ordered &= records[i].ssi_int == (int32_t)read_back &&
                records[i].ssi_code == SI_QUEUE && records[i].ssi_signo == (uint32_t)sig;
            read_back++;
        }
    }
    require(!close(fd));
    unblock_signals(set);
    check("a signalfd reads a deep queue back in order, then reports EAGAIN",
          accepted == SFD_DEPTH && read_back == SFD_DEPTH && ordered && drained);
    if (read_back != SFD_DEPTH)
        fprintf(stderr, "queues signalfd accepted %ld read %ld order %d eagain %d\n",
                accepted, read_back, ordered, drained);
}

/* ---- Waiting for a signal.
 *
 * These waits pass no timeout: a signal the kernel lost would hang the
 * guest, which the host's containment timeout reports, rather than
 * returning EAGAIN after a stretch of simulated time that no oracle here
 * can interpret. */
#define WAIT_ROUNDS 4
#define WAIT_SIG (SIGRTMIN + 5)

enum { WAIT_PENDING, WAIT_ARRIVES, WAIT_AFTER_EINTR, WAIT_MODES };

static volatile uint32_t wait_phase;
static pid_t wait_thread_id;
static int wait_mode, wait_usr1;

static void wait_usr1_handler(int sig, siginfo_t *info, void *context)
{
    (void)sig;
    (void)info;
    (void)context;
    wait_usr1++;
}

static long take_signal(siginfo_t *info)
{
    const uint64_t set = SIGBIT(WAIT_SIG);
    memset(info, 0, sizeof(*info));
    return syscall(SYS_rt_sigtimedwait, &set, info, NULL, 8);
}

static void *wait_sender(void *unused)
{
    (void)unused;
    for (int round = 0; round < WAIT_ROUNDS; round++) {
        futex_await(&wait_phase, (uint32_t)(2 * round + 1));
        observe(wait_thread_id, SYS_rt_sigtimedwait);
        if (wait_mode == WAIT_AFTER_EINTR) {
            require(!syscall(SYS_tgkill, getpid(), wait_thread_id, SIGUSR1));
            futex_await(&wait_phase, (uint32_t)(2 * round + 2));
            observe(wait_thread_id, SYS_rt_sigtimedwait);
        }
        require(!queue_to_thread(wait_thread_id, WAIT_SIG, round));
    }
    return NULL;
}

static void signal_waits(void)
{
    const pid_t self = this_thread();
    siginfo_t info;

    install(SIGUSR1, wait_usr1_handler, 0, 0);
    block_signals(SIGBIT(WAIT_SIG));
    wait_thread_id = self;
    for (wait_mode = 0; wait_mode < WAIT_MODES; wait_mode++) {
        pthread_t sender;
        long taken = 0, interrupted = 0;
        wait_phase = 0;
        wait_usr1 = 0;
        if (wait_mode != WAIT_PENDING)
            require(!pthread_create(&sender, NULL, wait_sender, NULL));
        for (int round = 0; round < WAIT_ROUNDS; round++) {
            if (wait_mode == WAIT_PENDING) {
                require(!queue_to_thread(self, WAIT_SIG, round));
            } else {
                publish(&wait_phase, (uint32_t)(2 * round + 1));
                if (wait_mode == WAIT_AFTER_EINTR) {
                    const long first = take_signal(&info);
                    interrupted += first < 0 && errno == EINTR;
                    publish(&wait_phase, (uint32_t)(2 * round + 2));
                }
            }
            taken += take_signal(&info) == WAIT_SIG && queued_as(&info, round);
        }
        if (wait_mode != WAIT_PENDING)
            require(!pthread_join(sender, NULL));
        check(wait_mode == WAIT_PENDING
                  ? "rt_sigtimedwait returns a signal that is already queued"
              : wait_mode == WAIT_ARRIVES
                  ? "rt_sigtimedwait returns a signal queued while it waits"
                  : "rt_sigtimedwait waits again after a handled signal interrupts it",
              taken == WAIT_ROUNDS &&
                  (wait_mode != WAIT_AFTER_EINTR ||
                   (interrupted == WAIT_ROUNDS && wait_usr1 == WAIT_ROUNDS)));
        if (taken != WAIT_ROUNDS)
            fprintf(stderr, "queues wait mode %d took %ld interrupted %ld\n", wait_mode,
                    taken, interrupted);
    }
    unblock_signals(SIGBIT(WAIT_SIG));
    restore(SIGUSR1);

    /* Lowest number first, the rest still queued. */
    {
        uint64_t set = 0;
        long ordered = 0;
        for (int k = 0; k < 3; k++)
            set |= SIGBIT(SIGRTMIN + k);
        block_signals(set);
        for (int k = 2; k >= 0; k--)
            require(!queue_to_thread(self, SIGRTMIN + k, 40 + k));
        for (int k = 0; k < 3; k++) {
            uint64_t waited = set;
            memset(&info, 0, sizeof(info));
            ordered += syscall(SYS_rt_sigtimedwait, &waited, &info, NULL, 8) ==
                    SIGRTMIN + k &&
                queued_as(&info, 40 + k);
        }
        require(!pending_mask());
        unblock_signals(set);
        check("rt_sigtimedwait takes the lowest queued number first", ordered == 3);
    }
}

/* ---- Routing between threads. */
#define ROUTE_DIRECTED 48
#define ROUTE_QUEUED 20
#define ROUTE_SHARED 8
#define ROUTE_PROCESS SIGUSR1
#define ROUTE_PRIVATE (SIGRTMIN + 4)
#define ROUTE_DEFERRED (SIGRTMIN + 5)

static struct {
    volatile uint32_t taken, ready, release, quit;
    pid_t taker, blocker;
    volatile long elsewhere, private_count, private_order, shared_count, shared_order;
} route;

static void route_arrived(volatile uint32_t *word)
{
    __atomic_add_fetch(word, 1, __ATOMIC_SEQ_CST);
    futex_wake(word);
}

static void route_handler(int sig, siginfo_t *info, void *context)
{
    const pid_t here = this_thread();
    (void)context;
    if (sig == ROUTE_PROCESS) {
        route.elsewhere += here != route.taker;
        route_arrived(&route.taken);
        return;
    }
    if (sig == ROUTE_PRIVATE) {
        route.private_order += here == route.blocker &&
            info->si_value.sival_int == route.private_count;
        __atomic_add_fetch(&route.private_count, 1, __ATOMIC_RELEASE);
        return;
    }
    route.shared_order +=
        here == route.taker && info->si_value.sival_int == route.shared_count;
    __atomic_add_fetch(&route.shared_count, 1, __ATOMIC_RELEASE);
}

/* The taker is the only thread that unblocks the process-directed number,
 * and the first to unblock the deferred one. Both others keep everything
 * blocked, and one of them owns the thread-directed queue. */
static void *route_taker(void *unused)
{
    (void)unused;
    route.taker = this_thread();
    unblock_signals(SIGBIT(ROUTE_PROCESS));
    route_arrived(&route.ready);
    futex_await(&route.release, 1);
    unblock_signals(SIGBIT(ROUTE_DEFERRED));
    route_arrived(&route.ready);
    while (!__atomic_load_n(&route.quit, __ATOMIC_ACQUIRE))
        sched_yield();
    return NULL;
}

static void *route_blocker(void *argument)
{
    const long index = (long)argument;
    if (!index)
        route.blocker = this_thread();
    route_arrived(&route.ready);
    if (!index) {
        futex_await(&route.release, 2);
        unblock_signals(SIGBIT(ROUTE_PRIVATE));
        route_arrived(&route.ready);
    }
    while (!__atomic_load_n(&route.quit, __ATOMIC_ACQUIRE))
        sched_yield();
    return NULL;
}

static void routing(void)
{
    const uint64_t all =
        SIGBIT(ROUTE_PROCESS) | SIGBIT(ROUTE_PRIVATE) | SIGBIT(ROUTE_DEFERRED);
    pthread_t taker, owner, idle;
    long directed = 0;

    memset(&route, 0, sizeof(route));
    install(ROUTE_PROCESS, route_handler, SA_RESTART, 0);
    install(ROUTE_PRIVATE, route_handler, SA_RESTART, 0);
    install(ROUTE_DEFERRED, route_handler, SA_RESTART, 0);
    block_signals(all);
    require(!pthread_create(&taker, NULL, route_taker, NULL) &&
            !pthread_create(&owner, NULL, route_blocker, (void *)0L) &&
            !pthread_create(&idle, NULL, route_blocker, (void *)1L));
    futex_await(&route.ready, 3);

    /* Process-directed, with one thread able to take it. */
    for (int i = 0; i < ROUTE_DIRECTED; i++) {
        const uint32_t before = __atomic_load_n(&route.taken, __ATOMIC_ACQUIRE);
        require(!kill(getpid(), ROUTE_PROCESS));
        futex_await(&route.taken, before + 1);
        directed += __atomic_load_n(&route.taken, __ATOMIC_ACQUIRE) == before + 1;
    }
    check("a process-directed signal reaches the one thread that can take it",
          directed == ROUTE_DIRECTED && !route.elsewhere &&
              route.taken == ROUTE_DIRECTED);

    /* Process-directed while every thread blocks it: the shared queue
     * holds it until a thread unblocks. */
    for (int i = 0; i < ROUTE_SHARED; i++)
        require(!queue_to_process(getpid(), ROUTE_DEFERRED, i));
    check("a process-directed queue waits while every thread blocks it",
          !__atomic_load_n(&route.shared_count, __ATOMIC_ACQUIRE));
    publish(&route.release, 1);
    futex_await(&route.ready, 4);
    spin_until_long(&route.shared_count, ROUTE_SHARED);
    check("the first thread to unblock takes the shared queue in order",
          route.shared_count == ROUTE_SHARED && route.shared_order == ROUTE_SHARED);

    /* Thread-directed to a thread that blocks it: nobody else may take it. */
    for (int i = 0; i < ROUTE_QUEUED; i++)
        require(!queue_to_thread(route.blocker, ROUTE_PRIVATE, i));
    check("a thread-directed queue stays with its own thread",
          !__atomic_load_n(&route.private_count, __ATOMIC_ACQUIRE));
    publish(&route.release, 2);
    futex_await(&route.ready, 5);
    spin_until_long(&route.private_count, ROUTE_QUEUED);
    check("that thread takes its own queue, in order, once it unblocks",
          route.private_count == ROUTE_QUEUED && route.private_order == ROUTE_QUEUED);

    publish(&route.quit, 1);
    require(!pthread_join(taker, NULL) && !pthread_join(owner, NULL) &&
            !pthread_join(idle, NULL));
    unblock_signals(all);
    restore(ROUTE_PROCESS);
    restore(ROUTE_PRIVATE);
    restore(ROUTE_DEFERRED);
    if (directed != ROUTE_DIRECTED || route.elsewhere)
        fprintf(stderr, "queues routing directed %ld elsewhere %ld shared %ld private %ld\n",
                directed, route.elsewhere, route.shared_count, route.private_count);
}

/* ---- Stop and continue a process that is publishing code and computing.
 *
 * The parent only stops the child once its publication and compute
 * counters have moved since the last cycle, so every stop lands on a
 * child that is really running translated work, and it takes positive
 * waitid receipts for the stop and the continue. */
#define STOP_CYCLES 32
#define STOP_SIGNALS (STOP_CYCLES / 4)
#define COMPUTE_TERM 20000

struct stopped {
    volatile uint32_t quit, ready, handled;
    long publications, stale, computations, wrong;
};

static struct stopped *stop_shared;

static void stop_handler(int sig, siginfo_t *info, void *context)
{
    (void)info;
    (void)context;
    if (sig != SIGUSR1)
        _exit(31);
    __atomic_add_fetch(&stop_shared->handled, 1, __ATOMIC_SEQ_CST);
}

static void *stop_publisher(void *unused)
{
    struct publisher writer;
    (void)unused;
    memset(&writer, 0, sizeof(writer));
    writer.page = executable_page();
    __atomic_add_fetch(&stop_shared->ready, 1, __ATOMIC_SEQ_CST);
    for (long round = 0; !__atomic_load_n(&stop_shared->quit, __ATOMIC_ACQUIRE);
         round++) {
        publish_once(&writer, round);
        __atomic_store_n(&stop_shared->stale, writer.stale, __ATOMIC_RELEASE);
        __atomic_add_fetch(&stop_shared->publications, 1, __ATOMIC_RELEASE);
        sched_yield();
    }
    require(!munmap(writer.page, 4096));
    return NULL;
}

static void *stop_computer(void *unused)
{
    uint64_t expected = 0;
    (void)unused;
    __atomic_add_fetch(&stop_shared->ready, 1, __ATOMIC_SEQ_CST);
    while (!__atomic_load_n(&stop_shared->quit, __ATOMIC_ACQUIRE)) {
        uint64_t sum = 0;
        for (volatile uint64_t x = 0; x < COMPUTE_TERM; x++)
            sum += (x * x) ^ 0x5eedu;
        if (!expected)
            expected = sum;
        if (sum != expected)
            __atomic_add_fetch(&stop_shared->wrong, 1, __ATOMIC_RELEASE);
        __atomic_add_fetch(&stop_shared->computations, 1, __ATOMIC_RELEASE);
        sched_yield();
    }
    return NULL;
}

static void stop_child(int forever)
{
    const uint64_t usr1 = SIGBIT(SIGUSR1);
    pthread_t writer, computer;
    install(SIGUSR1, stop_handler, SA_RESTART, 0);
    block_signals(usr1);
    if (pthread_create(&writer, NULL, stop_publisher, NULL) ||
        pthread_create(&computer, NULL, stop_computer, NULL))
        _exit(32);
    unblock_signals(usr1);
    /* The doomed child is killed while it publishes, for the fourth
     * waitid record, and never reaches the join. */
    while (forever || !__atomic_load_n(&stop_shared->quit, __ATOMIC_ACQUIRE))
        sched_yield();
    if (pthread_join(writer, NULL) || pthread_join(computer, NULL))
        _exit(33);
    _exit(0);
}

static void stop_continue(void)
{
    long stopped = 0, continued = 0, sent = 0;
    long publications = 0, computations = 0, stale = 0, wrong = 0;
    int exited = 0, killed = 0;
    pid_t child, doomed;
    siginfo_t record;

    stop_shared =
        mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    require(stop_shared != MAP_FAILED);
    memset(stop_shared, 0, sizeof(*stop_shared));
    child = fork();
    require(child >= 0);
    if (!child)
        stop_child(0);
    spin_until(&stop_shared->ready, 2);
    for (int cycle = 0; cycle < STOP_CYCLES; cycle++) {
        spin_until_long(&stop_shared->publications, publications + 1);
        spin_until_long(&stop_shared->computations, computations + 1);
        publications = __atomic_load_n(&stop_shared->publications, __ATOMIC_ACQUIRE);
        computations = __atomic_load_n(&stop_shared->computations, __ATOMIC_ACQUIRE);
        memset(&record, 0, sizeof(record));
        require(!kill(child, SIGSTOP) && !waitid(P_PID, child, &record, WSTOPPED));
        stopped += record.si_code == CLD_STOPPED && record.si_status == SIGSTOP &&
            record.si_pid == child;
        memset(&record, 0, sizeof(record));
        require(!kill(child, SIGCONT) && !waitid(P_PID, child, &record, WCONTINUED));
        continued += record.si_code == CLD_CONTINUED && record.si_status == SIGCONT;
        if (cycle % 4 == 0) {
            const uint32_t before =
                __atomic_load_n(&stop_shared->handled, __ATOMIC_ACQUIRE);
            require(!kill(child, SIGUSR1));
            spin_until(&stop_shared->handled, before + 1);
            sent += __atomic_load_n(&stop_shared->handled, __ATOMIC_ACQUIRE) ==
                before + 1;
        }
    }
    __atomic_store_n(&stop_shared->quit, 1, __ATOMIC_RELEASE);
    memset(&record, 0, sizeof(record));
    require(!waitid(P_PID, child, &record, WEXITED));
    exited = record.si_code == CLD_EXITED && !record.si_status;
    stale = __atomic_load_n(&stop_shared->stale, __ATOMIC_ACQUIRE);
    wrong = __atomic_load_n(&stop_shared->wrong, __ATOMIC_ACQUIRE);

    /* A second child, killed while it publishes. */
    memset(stop_shared, 0, sizeof(*stop_shared));
    doomed = fork();
    require(doomed >= 0);
    if (!doomed)
        stop_child(1);
    spin_until(&stop_shared->ready, 2);
    spin_until_long(&stop_shared->publications, 1);
    memset(&record, 0, sizeof(record));
    require(!kill(doomed, SIGKILL) && !waitid(P_PID, doomed, &record, WEXITED));
    killed = record.si_code == CLD_KILLED && record.si_status == SIGKILL;
    stale += __atomic_load_n(&stop_shared->stale, __ATOMIC_ACQUIRE);
    wrong += __atomic_load_n(&stop_shared->wrong, __ATOMIC_ACQUIRE);

    check("every stop and continue of a publishing child has its waitid receipt",
          stopped == STOP_CYCLES && continued == STOP_CYCLES);
    check("a process-directed signal reaches the continued child, once per send",
          sent == STOP_SIGNALS);
    check("the four waitid record kinds all appear", exited && killed);
    check("published code is never stale across a stop", !stale);
    check("translated compute is never wrong across a stop", !wrong);
    if (stopped != STOP_CYCLES || continued != STOP_CYCLES || sent != STOP_SIGNALS)
        fprintf(stderr, "queues stop %ld continue %ld signals %ld exited %d killed %d\n",
                stopped, continued, sent, exited, killed);
    require(!munmap(stop_shared, 4096));
}

/* ---- Two signals at one interrupted read.
 *
 * The first handler to run settles the read -- a restart for the
 * SA_RESTART signal, EINTR for the other -- and the second nests on it.
 * Which of the two runs first is Linux's choice and never reaches the
 * report; what is checked is that both ran once, that the mask comes
 * back, that at least one frame a round names the application's own
 * syscall instruction or its successor and no frame names anywhere else,
 * and that a handler which saw the read already failed with EINTR is
 * followed by the read failing so. */
#define SETTLE_ROUNDS 64
#define SETTLE_LOW (SIGRTMIN + 1)
#define SETTLE_HIGH (SIGRTMIN + 2)

static struct {
    volatile uint32_t ready, acknowledged;
    volatile long low, high, frame_bad, at_read, saw_eintr;
    unsigned char turns[SETTLE_ROUNDS];
    pid_t subject;
    int pipe[2];
} settle;

static void settle_low(int sig, siginfo_t *info, void *context);

/* Where a delivery of this round may have found the thread. Linux dequeues
 * the lower number first, so when both are pending at one exit it builds
 * the low signal's frame on the read and the high signal's on top of it,
 * naming the low handler's own entry; the high handler then runs first.
 * When instead the high signal arrives alone, its frame names the read, it
 * blocks the low one for the length of its own body, and the low one is
 * delivered at the read the kernel resumed. Nothing else is a place this
 * thread can be, so anything else -- a translated address above all -- is
 * recorded. */
static void settle_frame(void *context)
{
    const uint64_t pc = FRAME_PC(context);
    if (pc == (uint64_t)(uintptr_t)pv_read_svc ||
        pc == (uint64_t)(uintptr_t)pv_read_after) {
        settle.at_read++;
        if (pc == (uint64_t)(uintptr_t)pv_read_after && FRAME_RESULT(context) == -EINTR)
            __atomic_store_n(&settle.saw_eintr, 1, __ATOMIC_RELEASE);
    } else if (pc != (uint64_t)(uintptr_t)settle_low) {
        settle.frame_bad++;
    }
}

static void settle_low(int sig, siginfo_t *info, void *context)
{
    (void)sig;
    (void)info;
    settle_frame(context);
    settle.low++;
}

static void settle_high(int sig, siginfo_t *info, void *context)
{
    (void)sig;
    (void)info;
    settle_frame(context);
    settle.high++;
    __atomic_add_fetch(&settle.acknowledged, 1, __ATOMIC_SEQ_CST);
    futex_wake(&settle.acknowledged);
}

static void *settle_sender(void *unused)
{
    (void)unused;
    for (int round = 0; round < SETTLE_ROUNDS; round++) {
        futex_await(&settle.ready, (uint32_t)round + 1);
        observe(settle.subject, SYS_read);
        require(!syscall(SYS_tgkill, getpid(), settle.subject, SETTLE_HIGH));
        /* Vary where the second signal finds the first one's delivery.
         * The outcome does not depend on it, and a yield is what lets the
         * one guest CPU run the subject in between. */
        for (int turn = settle.turns[round]; turn > 0; turn--)
            sched_yield();
        require(!syscall(SYS_tgkill, getpid(), settle.subject, SETTLE_LOW));
        futex_await(&settle.acknowledged, (uint32_t)round + 1);
        require(write(settle.pipe[1], "x", 1) == 1);
    }
    return NULL;
}

static void two_at_one_read(void)
{
    pthread_t sender;
    long settled = 0, consistent = 0;

    memset(&settle, 0, sizeof(settle));
    for (int round = 0; round < SETTLE_ROUNDS; round++)
        settle.turns[round] = (unsigned char)(next_value() % 17);
    install(SETTLE_LOW, settle_low, 0, 0);
    /* The high handler blocks the low signal for the length of its own
     * body, so a delivery can only find this thread at the read or at the
     * low handler's entry. */
    install(SETTLE_HIGH, settle_high, SA_RESTART, SIGBIT(SETTLE_LOW));
    require(!pipe(settle.pipe));
    settle.subject = this_thread();
    require(!pthread_create(&sender, NULL, settle_sender, NULL));
    for (int round = 1; round <= SETTLE_ROUNDS; round++) {
        char byte = 0;
        long result;
        __atomic_store_n(&settle.saw_eintr, 0, __ATOMIC_RELEASE);
        publish(&settle.ready, (uint32_t)round);
        result = pv_raw_read(settle.pipe[0], &byte, 1);
        consistent += !(__atomic_load_n(&settle.saw_eintr, __ATOMIC_ACQUIRE) &&
                        result != -EINTR);
        if (result == -EINTR)
            result = pv_raw_read(settle.pipe[0], &byte, 1);
        settled += result == 1 && byte == 'x' && settle.low == round &&
            settle.high == round &&
            !(blocked_mask() & (SIGBIT(SETTLE_LOW) | SIGBIT(SETTLE_HIGH)));
    }
    require(!pthread_join(sender, NULL));
    restore(SETTLE_LOW);
    restore(SETTLE_HIGH);
    require(!close(settle.pipe[0]) && !close(settle.pipe[1]));
    check("both handlers run once per interrupted read and the mask comes back",
          settled == SETTLE_ROUNDS);
    check("a read whose handler saw EINTR does not go on", consistent == SETTLE_ROUNDS);
    check("every frame at the interrupted read names the application's own syscall",
          !settle.frame_bad && settle.at_read >= SETTLE_ROUNDS);
    if (settled != SETTLE_ROUNDS || settle.frame_bad)
        fprintf(stderr,
                "queues settle %ld of %d low %ld high %ld at read %ld frames %ld\n",
                settled, SETTLE_ROUNDS, settle.low, settle.high, settle.at_read,
                settle.frame_bad);
}

/* ---- A signal between two translated blocks.
 *
 * The subject runs a loop of short blocks -- a counted stretch of them, a
 * call, its return and a raw read of an empty pipe -- and stores its
 * readiness from inside that loop before any signal is sent. The sender
 * keeps one signal in flight and waits for the handler's acknowledgement,
 * so every delivery belongs to the loop and must name a logical program
 * counter inside it; one that landed on the stretch's or the call's exit
 * and stayed queued while the next block's read blocked would never be
 * acknowledged, and the guest would hang. Where in the loop each delivery
 * lands is the schedule's business and no part of the report, but the
 * fixture counts how many were taken at the read so a run that never
 * reached a translated program counter can be told apart. */
#define STUB_SIGNALS 200
#define STUB_SIG (SIGRTMIN + 3)

static struct {
    volatile uint32_t acknowledged;
    volatile long handled, frame_bad, at_syscall;
    pid_t subject;
    int pipe[2];
} stub;

static void stub_handler(int sig, siginfo_t *info, void *context)
{
    const uint64_t pc = FRAME_PC(context);
    (void)sig;
    (void)info;
    stub.frame_bad += pc < (uint64_t)(uintptr_t)pv_stub_begin ||
        pc > (uint64_t)(uintptr_t)pv_stub_end;
    /* How the loop divides between a delivery Linux took at the read and
     * one it took between two of the loop's blocks is its own schedule's
     * business and no part of the report, but a run where the second never
     * happens is not testing what this phase is for. */
    stub.at_syscall += pc == (uint64_t)(uintptr_t)pv_stub_svc ||
        pc == (uint64_t)(uintptr_t)pv_stub_after;
    stub.handled++;
    __atomic_add_fetch(&stub.acknowledged, 1, __ATOMIC_SEQ_CST);
    futex_wake(&stub.acknowledged);
}

static void *stub_sender(void *unused)
{
    (void)unused;
    spin_until(&pv_stub_live, 1);
    for (int i = 0; i < STUB_SIGNALS; i++) {
        require(!syscall(SYS_tgkill, getpid(), stub.subject, STUB_SIG));
        futex_await(&stub.acknowledged, (uint32_t)i + 1);
    }
    require(write(stub.pipe[1], "e", 1) == 1);
    return NULL;
}

static void between_blocks(void)
{
    pthread_t sender;
    char byte = 0;
    long result;

    memset(&stub, 0, sizeof(stub));
    pv_stub_live = 0;
    install(STUB_SIG, stub_handler, 0, 0);
    require(!pipe(stub.pipe));
    stub.subject = this_thread();
    require(!pthread_create(&sender, NULL, stub_sender, NULL));
    result = pv_stub_loop(stub.pipe[0], &byte);
    require(!pthread_join(sender, NULL));
    restore(STUB_SIG);
    require(!close(stub.pipe[0]) && !close(stub.pipe[1]));
    check("every signal in a loop of short blocks is taken and interrupts its read",
          result == 1 && byte == 'e' && stub.handled == STUB_SIGNALS);
    check("every such delivery names a program counter inside the loop",
          !stub.frame_bad);
    if (stub.handled != STUB_SIGNALS || stub.frame_bad)
        fprintf(stderr,
                "queues stub handled %ld of %d result %ld frames %ld at syscall %ld\n",
                stub.handled, STUB_SIGNALS, result, stub.frame_bad, stub.at_syscall);
}

/* ---- Signal numbers the translator's own traps share.
 *
 * Queued SI_QUEUE signals of the fault numbers interleave with genuine
 * application faults of the same numbers, while a third thread publishes
 * code. A genuine fault is recognised only by the instruction it names;
 * anything else of those numbers is foreign. */
#define SHARE_ROUNDS 160
#define SHARE_GENUINE_EVERY 8
#define SHARE_NUMBERS 3
#define SHARE_SITES 4
#define SHARE_WORK 2000

static const int share_signal[SHARE_NUMBERS] = {SIGILL, SIGTRAP, SIGSEGV};

static struct {
    volatile uint32_t acknowledged, request, done, quit;
    volatile long queued[SHARE_NUMBERS], ordered[SHARE_NUMBERS], next[SHARE_NUMBERS];
    volatile long site[SHARE_SITES], foreign;
    pid_t subject;
} share;

static void share_handler(int sig, siginfo_t *info, void *context)
{
    /* Where each site's frame must point, and where it resumes. An AMD64
     * breakpoint reports the instruction after INT3, so that site resumes
     * where it was interrupted. */
    const char *const reported[SHARE_SITES] = {
        pv_undefined_at,
#if defined(__aarch64__)
        pv_break_at, pv_break2_at,
#else
        pv_break_next, pv_break2_next,
#endif
        pv_store_at,
    };
    const char *const resumed[SHARE_SITES] = {pv_undefined_next, pv_break_next,
                                              pv_break2_next, pv_store_next};
    const uint64_t pc = FRAME_PC(context);
    if (info->si_code == SI_QUEUE) {
        for (int k = 0; k < SHARE_NUMBERS; k++)
            if (share_signal[k] == sig) {
                share.ordered[k] += info->si_value.sival_int == share.next[k] &&
                    info->si_pid == getpid();
                share.next[k] = info->si_value.sival_int + 1;
                share.queued[k]++;
                __atomic_add_fetch(&share.acknowledged, 1, __ATOMIC_SEQ_CST);
                futex_wake(&share.acknowledged);
                return;
            }
        share.foreign++;
        return;
    }
    for (int k = 0; k < SHARE_SITES; k++)
        if (pc == (uint64_t)(uintptr_t)reported[k]) {
            share.site[k]++;
            SET_FRAME_PC(context, (uintptr_t)resumed[k]);
            return;
        }
    share.foreign++;
}

static void *share_sender(void *unused)
{
    (void)unused;
    for (int round = 0; round < SHARE_ROUNDS; round++) {
        for (int k = 0; k < SHARE_NUMBERS; k++) {
            const uint32_t before =
                __atomic_load_n(&share.acknowledged, __ATOMIC_ACQUIRE);
            require(!queue_to_thread(share.subject, share_signal[k], round));
            futex_await(&share.acknowledged, before + 1);
        }
        if (round % SHARE_GENUINE_EVERY == 0) {
            const uint32_t want = (uint32_t)(round / SHARE_GENUINE_EVERY) + 1;
            publish(&share.request, want);
            futex_await(&share.done, want);
        }
    }
    publish(&share.quit, 1);
    return NULL;
}

static void shared_numbers(void)
{
    struct publisher writer;
    pthread_t sender;
    long genuine = 0;

    memset(&share, 0, sizeof(share));
    for (int k = 0; k < SHARE_NUMBERS; k++)
        install(share_signal[k], share_handler, SA_RESTART, 0);
    share.subject = this_thread();
    publisher_start(&writer);
    require(!pthread_create(&sender, NULL, share_sender, NULL));
    while (!__atomic_load_n(&share.quit, __ATOMIC_ACQUIRE)) {
        const uint32_t want = __atomic_load_n(&share.request, __ATOMIC_ACQUIRE);
        if (want != __atomic_load_n(&share.done, __ATOMIC_ACQUIRE)) {
            pv_fault_undefined();
            pv_fault_break();
            pv_fault_break2();
            pv_fault_store();
            genuine++;
            publish(&share.done, want);
        } else {
            volatile unsigned long work = 1;
            for (long i = 0; i < SHARE_WORK; i++)
                work = work * 1664525 + 1013904223;
            (void)work;
            sched_yield();
        }
    }
    require(!pthread_join(sender, NULL));
    publisher_stop(&writer);
    for (int k = 0; k < SHARE_NUMBERS; k++)
        restore(share_signal[k]);
    check("every queued signal of a shared number arrives once, in order",
          share.queued[0] == SHARE_ROUNDS && share.queued[1] == SHARE_ROUNDS &&
              share.queued[2] == SHARE_ROUNDS && share.ordered[0] == SHARE_ROUNDS &&
              share.ordered[1] == SHARE_ROUNDS && share.ordered[2] == SHARE_ROUNDS);
    check("every genuine undefined instruction is reported at its own instruction",
          share.site[0] == genuine);
    check("every genuine breakpoint is reported at its own instruction",
          share.site[1] == genuine && share.site[2] == genuine);
    check("every genuine unmapped store is reported at its own instruction",
          share.site[3] == genuine);
    check("nothing of a shared number is attributed to the wrong source",
          !share.foreign && !writer.stale && writer.calls > 0 && genuine > 0);
    if (share.foreign || share.site[0] != genuine)
        fprintf(stderr,
                "queues share queued %ld/%ld/%ld genuine %ld sites %ld/%ld/%ld/%ld "
                "foreign %ld stale %ld\n",
                share.queued[0], share.queued[1], share.queued[2], genuine, share.site[0],
                share.site[1], share.site[2], share.site[3], share.foreign, writer.stale);
}

/* ---- Ignored, defaulted and blocked signals against a raw read. */
#define DISPOSE_ROUNDS 48
enum { DISPOSE_RESTART, DISPOSE_IGNORED, DISPOSE_DEFAULT, DISPOSE_BLOCKED, DISPOSE_N };

static const char *const dispose_name[DISPOSE_N] = {
    "a restarting handler does not disturb a raw read",
    "a signal set to SIG_IGN does not disturb a raw read",
    "a signal whose default action is to ignore it does not disturb a raw read",
    "a signal blocked while it arrives does not disturb a raw read",
};

static struct {
    volatile uint32_t handled;
    volatile long interrupted, identity;
    pid_t subject;
    int mode, number, request[2], payload[2];
} dispose;

static void dispose_handler(int sig, siginfo_t *info, void *context)
{
    (void)context;
    dispose.identity += sig == dispose.number && info->si_pid == getpid();
    __atomic_add_fetch(&dispose.handled, 1, __ATOMIC_SEQ_CST);
    futex_wake(&dispose.handled);
}

static void *dispose_sender(void *unused)
{
    (void)unused;
    for (int round = 0; round < DISPOSE_ROUNDS; round++) {
        const unsigned char expected = (unsigned char)(round * 37 + 11);
        const uint32_t before = __atomic_load_n(&dispose.handled, __ATOMIC_ACQUIRE);
        unsigned char request = 0;
        require(read(dispose.request[0], &request, 1) == 1 &&
                request == (unsigned char)round);
        observe(dispose.subject, SYS_read);
        require(!syscall(SYS_tgkill, getpid(), dispose.subject, dispose.number));
        if (dispose.mode == DISPOSE_RESTART)
            futex_await(&dispose.handled, before + 1);
        require(write(dispose.payload[1], &expected, 1) == 1);
    }
    return NULL;
}

static void dispositions(void)
{
    for (dispose.mode = 0; dispose.mode < DISPOSE_N; dispose.mode++) {
        const int blocking = dispose.mode == DISPOSE_BLOCKED;
        struct sigaction action;
        pthread_t sender;
        long reads = 0, payloads = 0;

        dispose.number = dispose.mode == DISPOSE_DEFAULT ? SIGWINCH
            : blocking                                   ? SIGUSR2
                                                         : SIGUSR1;
        dispose.handled = 0;
        dispose.interrupted = dispose.identity = 0;
        memset(&action, 0, sizeof(action));
        switch (dispose.mode) {
        case DISPOSE_IGNORED:
            action.sa_handler = SIG_IGN;
            break;
        case DISPOSE_DEFAULT:
            action.sa_handler = SIG_DFL;
            break;
        default:
            action.sa_sigaction = dispose_handler;
            action.sa_flags = SA_SIGINFO | SA_RESTART;
            break;
        }
        sigemptyset(&action.sa_mask);
        require(!sigaction(dispose.number, &action, NULL));
        require(!pipe(dispose.request) && !pipe(dispose.payload));
        dispose.subject = this_thread();
        require(!pthread_create(&sender, NULL, dispose_sender, NULL));
        for (int round = 0; round < DISPOSE_ROUNDS; round++) {
            const unsigned char want = (unsigned char)(round * 37 + 11);
            const unsigned char ask = (unsigned char)round;
            unsigned char byte = 0;
            long result;
            if (blocking)
                block_signals(SIGBIT(SIGUSR2));
            require(write(dispose.request[1], &ask, 1) == 1);
            result = pv_raw_read(dispose.payload[0], &byte, 1);
            dispose.interrupted += result == -EINTR;
            reads += result == 1;
            payloads += byte == want;
            if (blocking) {
                const uint32_t before =
                    __atomic_load_n(&dispose.handled, __ATOMIC_ACQUIRE);
                require(pending_mask() & SIGBIT(SIGUSR2));
                unblock_signals(SIGBIT(SIGUSR2));
                futex_await(&dispose.handled, before + 1);
            }
        }
        require(!pthread_join(sender, NULL));
        restore(dispose.number);
        require(!close(dispose.request[0]) && !close(dispose.request[1]) &&
                !close(dispose.payload[0]) && !close(dispose.payload[1]));
        check(dispose_name[dispose.mode],
              reads == DISPOSE_ROUNDS && payloads == DISPOSE_ROUNDS &&
                  !dispose.interrupted &&
                  (dispose.mode == DISPOSE_RESTART || blocking
                       ? dispose.handled == DISPOSE_ROUNDS &&
                           dispose.identity == DISPOSE_ROUNDS
                       : !dispose.handled));
        if (reads != DISPOSE_ROUNDS || dispose.interrupted)
            fprintf(stderr,
                    "queues dispose %d reads %ld payloads %ld eintr %ld handled %u\n",
                    dispose.mode, reads, payloads, dispose.interrupted, dispose.handled);
    }
}

int main(void)
{
    uint32_t settings[2] = {0};
    uint64_t compiled, debits;
    char path[80];
    int active, fd;
    setbuf(stdout, NULL);
    fd = open("/settings", O_RDONLY | O_CLOEXEC);
    require(fd >= 0 && read(fd, settings, sizeof(settings)) == sizeof(settings) &&
            !close(fd));
    active = settings[0] != 0;
    require(stats() == active);
    compiled = stats_values[STAT_COMPILED];
    debits = stats_values[STAT_DEBITS];
    require(!active || (compiled && debits));
    /* The guest's root is flat, so procfs has to be mounted here. A host
     * container used to pre-check the fixture already has one and
     * refuses; the readable file below is the actual requirement either
     * way. */
    if (!mkdir("/proc", 0755) || errno == EEXIST)
        (void)mount("proc", "/proc", "proc", 0, NULL);
    snprintf(path, sizeof(path), "/proc/self/task/%d/syscall", (int)this_thread());
    fd = open(path, O_RDONLY | O_CLOEXEC);
    require(fd >= 0 && !close(fd));
    puts("DYNAMIC READY");

    temporary_masks();
    queue_depth();
    queue_order();
    queue_fork();
    queue_signalfd();
    signal_waits();
    routing();
    stop_continue();
    two_at_one_read();
    between_blocks();
    shared_numbers();
    dispositions();

    require(stats() == active);
    /* The counter oracle: an unarmed run would pass every check above. */
    require(!active ||
            (stats_values[STAT_COMPILED] > compiled && stats_values[STAT_DEBITS] > debits));
    if (failures) {
        fprintf(stderr, "QUEUES failures=%d of %d\n", failures, checks);
        return 86;
    }
    printf("DYNAMIC QUEUES %d\n", checks);
    return 0;
}
