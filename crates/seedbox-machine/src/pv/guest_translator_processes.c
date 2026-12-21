/* Process lifecycle -- fork, vfork, clone, clone3, exec -- together with
 * descriptor and asynchronous-I/O ownership.
 *
 * The translator arms a process for its next exec; children inherit the
 * policy and acquire their own translation cache on first return to user
 * mode, a CLONE_VM thread shares the process-wide cache, a fork child starts
 * with an empty one, a failed exec keeps the cache and a committed exec
 * replaces it. Everything below is the application-visible half of that
 * contract: every clone shape and every rollback path (a raw clone with and
 * without CLONE_VM, CLONE_VFORK, CLONE_SIGHAND and CLONE_CLEAR_SIGHAND, a
 * clone3 argument table the kernel rejects, a failed CLONE_VM followed by
 * fork, code rewriting and thread creation, a vfork child that exits, faults
 * or is denied the call, signal masks and dispositions in the child); exec
 * from the leader and from a non-leader thread, from a memfd, through a
 * script interpreter, with close_range with and without CLOEXEC, with signal
 * dispositions and queued realtime signals carried across it, from a static
 * PIE that relocates itself at the same address in every pass, and a failed
 * exec that leaves the process intact; the lifecycle edges around them
 * (pidfd, MADV_WIPEONFORK, thread-local destructors on return, pthread_exit
 * and cancellation, process exit while threads are still being created,
 * SIGCHLD with SA_NOCLDSTOP and SA_NOCLDWAIT, a seccomp SIGSYS whose
 * si_call_addr is the application's own syscall site and never a translator
 * address); and RLIMIT_NOFILE visible through set/get/prlimit across fork and
 * exec, a signalfd that survives a limit change, and SIGIO ownership moving
 * between a pipe, a socket, individual threads, the process and reused
 * descriptor numbers.
 *
 * The fixture checks itself and prints only the facilities this kernel
 * offers, the kernel's clone3 rejection letters and a check count, so the
 * same binary at period 0 (no translation), period 1 and period 97 must
 * print identical bytes; the readiness marker precedes the metered work for
 * the host's mid-run checkpoint. A facility the kernel does not offer is a
 * named skip on the facilities line, never a silent pass.
 *
 * The statistics prctl is the counter oracle, and here it is per image: it
 * must refuse an untranslated run, report growing compiled blocks and debits
 * in a translated one, and -- the direct check that children acquire their
 * own cache -- a fork child and an exec'd image must each see a cache of
 * their own, below the count their predecessor had reached and growing as
 * they work, while a CLONE_VM thread sees the process-wide cache it shares.
 *
 * Nothing is paced or timed. Readiness, ordering and completion come from
 * pipes, futexes, semaphores, wait status and signal state only; the two
 * zero-timeout signal waits check state the kernel already established
 * inside the sending system call that would have generated the signal, not
 * an elapsed interval.
 *
 * Deliberately not here: interrupted waits and syscall restart, which belong
 * to the restart family; a successful and a failed exec after vfork and the
 * non-root launch of an execute-only file, which belong to the transitions
 * fixture; procfs scanners racing process exit, condition-variable
 * cancellation and glibc's _Fork, which are either runtime-specific or add
 * no translator risk beyond the cases above. */
#define _GNU_SOURCE
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/filter.h>
#include <linux/futex.h>
#include <linux/seccomp.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <semaphore.h>
#include <setjmp.h>
#include <signal.h>
#include <spawn.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/personality.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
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
#else
#include "amd64.h"
#define SB_STATS SB_AMD64_STATS
#define SB_STATS_BYTES SB_AMD64_STATS_BYTES
/* charges, compiled, hits, links, resets, draws, pieces, debits. */
#define STAT_COMPILED 1
#define STAT_DEBITS 7
#endif

/* Older headers omit these; the numbers are the same on both architectures. */
#ifndef CLONE_PIDFD
#define CLONE_PIDFD 0x1000
#endif
#ifndef CLONE_CLEAR_SIGHAND
#define CLONE_CLEAR_SIGHAND 0x100000000ULL
#endif
#ifndef SYS_clone3
#define SYS_clone3 435
#endif
#ifndef SYS_close_range
#define SYS_close_range 436
#endif
#ifndef SYS_pidfd_open
#define SYS_pidfd_open 434
#endif
#ifndef SYS_pidfd_send_signal
#define SYS_pidfd_send_signal 424
#endif
#ifndef CLOSE_RANGE_CLOEXEC
#define CLOSE_RANGE_CLOEXEC 4
#endif
#ifndef MADV_WIPEONFORK
#define MADV_WIPEONFORK 18
#endif
#ifndef P_PIDFD
#define P_PIDFD 3
#endif

/* The program the supervisor launched, and its static-PIE sibling. */
#define SELF "/app"
#define PIE "/pie"
#define SCRIPT "/script"
/* The guest root is a flat initramfs with no device nodes, so descriptors
 * the cases open and inherit come from an ordinary file of their own. */
#define SCRATCH "/scratch"

static int failures, checks;
static void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "PROCESSES FAIL %s\n", what);
        failures++;
    }
}

/* A broken prerequisite of the fixture, not a translator result. */
#define require(test) do { if (!(test)) { \
    fprintf(stderr, "processes prerequisite at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

static uint64_t stats_values[SB_STATS_BYTES / 8];
static int stats(void)
{
    int rc = prctl(SB_STATS, stats_values, sizeof(stats_values), 0, 0);
    require(!rc || errno == EINVAL);
    return !rc;
}

/* Every image reads its own translation period, so a child and an exec'd
 * image judge their own statistics without being told. */
static int armed(void)
{
    uint32_t settings[2] = {0};
    int fd = open("/settings", O_RDONLY | O_CLOEXEC);
    require(fd >= 0 && read(fd, settings, sizeof(settings)) == sizeof(settings) &&
            !close(fd));
    return settings[0] != 0;
}

static uint64_t compiled_now(void)
{
    return stats() ? stats_values[STAT_COMPILED] : 0;
}

/* ---- Code this image has not run before, so a fresh cache must compile new
 * blocks for it. Never inlined, so the block count cannot collapse. */
static uint64_t __attribute__((noinline)) spin(uint64_t rounds)
{
    uint64_t h = 1469598103934665603ull;
    for (uint64_t i = 0; i < rounds; i++)
        h = (h ^ i) * 1099511628211ull + (h >> 7);
    return h;
}

#define FRESH_STEP(n) \
    static uint64_t __attribute__((noinline)) fresh_##n(uint64_t v) \
    { \
        return v * ((n) + 3) + spin(300 + (n)); \
    }
FRESH_STEP(0)
FRESH_STEP(1)
FRESH_STEP(2)
FRESH_STEP(3)
FRESH_STEP(4)
FRESH_STEP(5)
FRESH_STEP(6)
FRESH_STEP(7)

static uint64_t fresh_work(uint64_t seed)
{
    uint64_t v = fresh_0(seed);
    v = fresh_1(v);
    v = fresh_2(v);
    v = fresh_3(v);
    v = fresh_4(v);
    v = fresh_5(v);
    v = fresh_6(v);
    return fresh_7(v);
}

static uint64_t work_result;

/* The image's own cache did work: a count below what its predecessor had
 * reached, growing once this image runs code of its own. */
static int own_cache(uint64_t predecessor)
{
    if (!armed())
        return stats() == 0;
    if (!stats())
        return 0;
    uint64_t first = stats_values[STAT_COMPILED];
    if (!first || first >= predecessor) {
        fprintf(stderr, "cache compiled=%llu predecessor=%llu\n",
                (unsigned long long)first, (unsigned long long)predecessor);
        return 0;
    }
    work_result += fresh_work(first);
    if (!stats() || stats_values[STAT_COMPILED] <= first) {
        fprintf(stderr, "cache did not grow past %llu\n", (unsigned long long)first);
        return 0;
    }
    return 1;
}

/* ---- Futex and pipe plumbing. Every wait below is for a value another
 * thread or process stores, never for an interval. */
static void futex_wake(volatile uint32_t *word)
{
    syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, INT_MAX, NULL, NULL, 0);
}

static void futex_wait_while(volatile uint32_t *word, uint32_t value)
{
    while (__atomic_load_n(word, __ATOMIC_ACQUIRE) == value)
        syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, value, NULL, NULL, 0);
}

static int read_exact(int fd, void *buffer, size_t bytes)
{
    char *out = buffer;
    size_t done = 0;
    while (done < bytes) {
        ssize_t got = read(fd, out + done, bytes - done);
        if (got < 0) {
            if (errno == EINTR)
                continue;
            return 0;
        }
        if (!got)
            return 0;
        done += (size_t)got;
    }
    return 1;
}

static int write_exact(int fd, const void *buffer, size_t bytes)
{
    return write(fd, buffer, bytes) == (ssize_t)bytes;
}

/* Run one case in a child process, so dispositions, descriptors, resource
 * limits and seccomp filters it installs belong to that process alone. A
 * zero exit is the case's verdict; its own diagnostics go to stderr. */
static int in_child(int (*body)(void))
{
    pid_t pid = fork();
    require(pid >= 0);
    if (!pid)
        _exit(body());
    int status = -1;
    require(waitpid(pid, &status, 0) == pid);
    if (WIFEXITED(status))
        return WEXITSTATUS(status);
    return 128 + (WIFSIGNALED(status) ? WTERMSIG(status) : 0);
}

/* ---- A page the image rewrites and calls, so a cache turnover follows the
 * lifecycle step under test. */
static uint32_t *code_page(void)
{
    void *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE | PROT_EXEC,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    return page == MAP_FAILED ? NULL : page;
}

static int emit_and_call(uint32_t *page, int value)
{
#if defined(__aarch64__)
    page[0] = 0x52800000u | ((uint32_t)(value & 0xffff) << 5); /* movz w0, #value */
    page[1] = 0xd65f03c0u;                                     /* ret */
    __builtin___clear_cache((char *)page, (char *)(page + 2));
#else
    unsigned char *bytes = (unsigned char *)page;
    bytes[0] = 0xb8;                                           /* mov $imm32,%eax */
    memcpy(bytes + 1, &value, sizeof(value));
    bytes[5] = 0xc3;                                           /* ret */
#endif
    int (*entry)(void) = (int (*)(void))(void *)page;
    return entry();
}

/* Rewrite and call the same page many times with a live sibling thread, the
 * step a failed clone used to hang. */
static int rewrite_rounds(int rounds)
{
    uint32_t *page = code_page();
    if (!page)
        return 0;
    int good = 0;
    for (int i = 0; i < rounds; i++)
        good += emit_and_call(page, i) == i;
    return good == rounds && !munmap(page, 4096);
}

/* A thread whose only job is to exist and return what it was given. */
static void *echo_thread(void *argument)
{
    return argument;
}

/* ---- A thread parked on a futex, for the cases that need a live sibling. */
static volatile uint32_t park_release;
static sem_t park_started;

static void *parked(void *argument)
{
    (void)argument;
    require(!sem_post(&park_started));
    futex_wait_while(&park_release, 0);
    return NULL;
}

static pthread_t park_start(void)
{
    pthread_t thread;
    require(!pthread_create(&thread, NULL, parked, NULL));
    while (sem_wait(&park_started) && errno == EINTR) {
    }
    return thread;
}

static void park_stop(pthread_t thread)
{
    __atomic_store_n(&park_release, 1, __ATOMIC_RELEASE);
    futex_wake(&park_release);
    require(!pthread_join(thread, NULL));
    __atomic_store_n(&park_release, 0, __ATOMIC_RELEASE);
}

/* ---- Raw clone, so the flags are exactly the ones under test.
 *
 * The child runs `entry` on its own stack and exits with what it returns.
 * Children of a CLONE_VM clone without a thread-local area of their own may
 * use system calls only, since the C library's per-thread state belongs to
 * the parent. */
#if defined(__aarch64__)
static long raw_clone(unsigned long flags, void *stack_top, int *parent_tid,
                      unsigned long tls, int *child_tid, long (*entry)(void))
{
    register unsigned long x0 __asm__("x0") = flags;
    register void *x1 __asm__("x1") = stack_top;
    register int *x2 __asm__("x2") = parent_tid;
    register unsigned long x3 __asm__("x3") = tls;
    register int *x4 __asm__("x4") = child_tid;
    register long (*x5)(void) __asm__("x5") = entry;
    register long x8 __asm__("x8") = SYS_clone;
    __asm__ volatile("svc #0\n cbnz x0, 1f\n"
                     " mov x29, xzr\n mov x30, xzr\n blr x5\n"
                     " mov x8, #93\n svc #0\n brk #0\n1:"
                     : "+r"(x0)
                     : "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5), "r"(x8)
                     : "memory", "cc");
    return (long)x0;
}
#else
long raw_clone(unsigned long flags, void *stack_top, int *parent_tid, unsigned long tls,
               int *child_tid, long (*entry)(void));
__asm__(".text\n.p2align 4\n.type raw_clone,@function\n"
        "raw_clone:\n"
        " mov %r8,%r10\n"  /* child_tid */
        " mov %rcx,%r8\n"  /* tls */
        " mov $56,%eax\n"
        " syscall\n"
        " test %rax,%rax\n"
        " jnz 1f\n"
        " xor %ebp,%ebp\n"
        " call *%r9\n"
        " mov %rax,%rdi\n"
        " mov $60,%eax\n"
        " syscall\n"
        " ud2\n"
        "1: ret\n"
        ".size raw_clone,.-raw_clone\n");
#endif

static uint64_t raw_child_mask;

/* The blocked mask the parent held, read with the raw system call. */
static long child_read_mask(void)
{
#if defined(__aarch64__)
    register long x0 __asm__("x0") = SIG_BLOCK;
    register long x1 __asm__("x1") = 0;
    register long x2 __asm__("x2") = (long)(intptr_t)&raw_child_mask;
    register long x3 __asm__("x3") = 8;
    register long x8 __asm__("x8") = SYS_rt_sigprocmask;
    __asm__ volatile("svc #0"
                     : "+r"(x0)
                     : "r"(x1), "r"(x2), "r"(x3), "r"(x8)
                     : "memory");
#else
    register long rax __asm__("rax") = SYS_rt_sigprocmask;
    register long rdi __asm__("rdi") = SIG_BLOCK;
    register long rsi __asm__("rsi") = 0;
    register long rdx __asm__("rdx") = (long)(intptr_t)&raw_child_mask;
    register long r10 __asm__("r10") = 8;
    __asm__ volatile("syscall"
                     : "+r"(rax)
                     : "r"(rdi), "r"(rsi), "r"(rdx), "r"(r10)
                     : "rcx", "r11", "memory");
#endif
    return 7;
}

/* An unmapped address the compiler cannot fold into a known object. */
static volatile uintptr_t fault_address = 8;

static long child_exit3(void)
{
    return 3;
}

static long child_fault(void)
{
    *(volatile int *)fault_address = 1;
    return 0;
}

/* vfork, with nothing of the caller's live across it. */
static pid_t __attribute__((noinline)) vfork_and_exit(int code)
{
    pid_t pid = vfork();
    if (!pid)
        _exit(code);
    return pid;
}

static char *clone_stack(void)
{
    void *stack = mmap(NULL, 1 << 18, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_STACK, -1, 0);
    require(stack != MAP_FAILED);
    return (char *)stack + (1 << 18);
}

/* ---- clone3. */
struct clone3_args {
    uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size,
        tls, set_tid, set_tid_size, cgroup;
};

static long clone3(struct clone3_args *arguments, size_t size)
{
    return syscall(SYS_clone3, arguments, size);
}

/* ---- Facilities. A kernel that does not offer one names it on the report
 * line instead of passing its cases silently. */
static struct {
    int clone3, pidfd, memfd, wipeonfork, close_range, seccomp, script, staticpie,
        signalfd_old, vfork_call;
} offered;

static int facility_clone3(void)
{
    struct clone3_args probe = {.flags = CLONE_CLEAR_SIGHAND, .exit_signal = 200};
    long rc = clone3(&probe, sizeof(probe));
    require(rc < 0);
    return errno != ENOSYS;
}

static int facility_close_range(void)
{
    return syscall(SYS_close_range, 1000000u, 1000001u, 0) == 0 || errno != ENOSYS;
}

static int facility_memfd(void)
{
    int fd = (int)syscall(SYS_memfd_create, "probe", 0u);
    if (fd < 0)
        return 0;
    require(!close(fd));
    return 1;
}

static int facility_wipeonfork(void)
{
    void *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE,
                      MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (page == MAP_FAILED)
        return 0;
    int ok = madvise(page, 4096, MADV_WIPEONFORK) == 0;
    require(!munmap(page, 4096));
    return ok;
}

static int facility_seccomp(void)
{
    /* Ask for a filter mode without installing one: a kernel without
     * CONFIG_SECCOMP_FILTER refuses the mode, not the argument. */
    return prctl(PR_GET_SECCOMP, 0, 0, 0, 0) >= 0;
}

static void detect_facilities(void)
{
    offered.clone3 = facility_clone3();
    offered.close_range = facility_close_range();
    offered.memfd = facility_memfd();
    offered.wipeonfork = facility_wipeonfork();
    offered.seccomp = facility_seccomp();
    offered.pidfd = (int)syscall(SYS_pidfd_open, 0, 0u) != -1 || errno != ENOSYS;
    int persona = personality(0xffffffffUL);
    offered.staticpie = access(PIE, X_OK) == 0 && persona >= 0 &&
        personality((unsigned long)persona | ADDR_NO_RANDOMIZE) >= 0;
    if (persona >= 0)
        require(personality((unsigned long)persona) >= 0);
    offered.script = 1;
#ifdef SYS_signalfd
    offered.signalfd_old = 1;
#endif
#ifdef SYS_vfork
    offered.vfork_call = 1;
#endif
    if (offered.pidfd) {
        /* pidfd_open(0, 0) either refused the pid or returned a descriptor. */
        int fd = (int)syscall(SYS_pidfd_open, getpid(), 0u);
        offered.pidfd = fd >= 0;
        if (fd >= 0)
            require(!close(fd));
    }
}

/* ===================================================================
 * Clone shapes and rollback paths.
 * =================================================================== */

/* A raw CLONE_THREAD child inherits the blocked mask; the parent waits for
 * the kernel to clear and wake the child-tid word. */
static int raw_thread_mask(void)
{
    static uint64_t area[64] __attribute__((aligned(64)));
    static int tid_word;
    sigset_t blocked;
    sigemptyset(&blocked);
    sigaddset(&blocked, SIGUSR1);
    require(!pthread_sigmask(SIG_BLOCK, &blocked, NULL));
    raw_child_mask = 0;
    tid_word = 0;
    long rc = raw_clone(CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND |
                            CLONE_THREAD | CLONE_SYSVSEM | CLONE_SETTLS |
                            CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID,
                        clone_stack(), &tid_word, (unsigned long)(uintptr_t)&area[32],
                        &tid_word, child_read_mask);
    if (rc > 0) {
        for (;;) {
            int live = __atomic_load_n(&tid_word, __ATOMIC_ACQUIRE);
            if (!live)
                break;
            /* The exit may clear and wake the word before this wait, which
             * then returns EAGAIN instead of sleeping on a stale value. */
            if (syscall(SYS_futex, &tid_word, FUTEX_WAIT, live, NULL, NULL, 0) < 0 &&
                errno != EAGAIN && errno != EINTR)
                return 2;
        }
    }
    require(!pthread_sigmask(SIG_UNBLOCK, &blocked, NULL));
    uint64_t mask = __atomic_load_n(&raw_child_mask, __ATOMIC_ACQUIRE);
    if (rc <= 0 || !(mask & (1ull << (SIGUSR1 - 1)))) {
        fprintf(stderr, "raw CLONE_THREAD rc=%ld errno=%d mask=%#llx\n", rc, errno,
                (unsigned long long)mask);
        return 3;
    }
    return 0;
}

/* A raw CLONE_VM child with its own stack and thread pointer, reaped as an
 * ordinary child because it carries an exit signal. */
static int raw_vm_child(void)
{
    static uint64_t area[64] __attribute__((aligned(64)));
    sigset_t blocked;
    sigemptyset(&blocked);
    sigaddset(&blocked, SIGUSR1);
    require(!pthread_sigmask(SIG_BLOCK, &blocked, NULL));
    raw_child_mask = 0;
    long rc = raw_clone(CLONE_VM | CLONE_SETTLS | (unsigned long)SIGCHLD, clone_stack(),
                        NULL, (unsigned long)(uintptr_t)&area[32], NULL,
                        child_read_mask);
    int status = -1;
    if (rc > 0)
        require(waitpid((pid_t)rc, &status, __WALL) == (pid_t)rc);
    require(!pthread_sigmask(SIG_UNBLOCK, &blocked, NULL));
    uint64_t mask = __atomic_load_n(&raw_child_mask, __ATOMIC_ACQUIRE);
    if (rc <= 0 || !WIFEXITED(status) || WEXITSTATUS(status) != 7) {
        fprintf(stderr, "raw CLONE_VM rc=%ld errno=%d status=%#x\n", rc, errno, status);
        return 2;
    }
    return (mask & (1ull << (SIGUSR1 - 1))) ? 0 : 3;
}

/* vfork whose child exits without exec, in each shape: the library call, a
 * raw CLONE_VM|CLONE_VFORK clone on its own stack, a posix_spawn of a
 * program that does not exist, and a child that faults instead of exiting. */
static int vfork_shapes(void)
{
    int bad = 0;
    for (int round = 0; round < 4; round++) {
        int status = -1;
        pid_t pid = vfork_and_exit(3);
        bad += pid <= 0 || waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
            WEXITSTATUS(status) != 3;
    }
    for (int round = 0; round < 4; round++) {
        int status = -1;
        long rc = raw_clone(CLONE_VM | CLONE_VFORK | (unsigned long)SIGCHLD,
                            clone_stack(), NULL, 0, NULL, child_exit3);
        bad += rc <= 0 || waitpid((pid_t)rc, &status, 0) != (pid_t)rc ||
            !WIFEXITED(status) || WEXITSTATUS(status) != 3;
    }
    for (int round = 0; round < 2; round++) {
        pid_t pid = -1;
        char *arguments[] = {(char *)"missing", NULL};
        char *environment[] = {NULL};
        bad += posix_spawn(&pid, "/nonexistent-seedbox/missing", NULL, NULL, arguments,
                           environment) != ENOENT;
    }
    /* A vfork child that faults: SIGSEGV is at its default here, so the
     * kernel kills the child and releases the suspended parent. */
    {
        int status = -1;
        long rc = raw_clone(CLONE_VM | CLONE_VFORK | (unsigned long)SIGCHLD,
                            clone_stack(), NULL, 0, NULL, child_fault);
        bad += rc <= 0 || waitpid((pid_t)rc, &status, 0) != (pid_t)rc ||
            !WIFSIGNALED(status) || WTERMSIG(status) != SIGSEGV;
    }
    if (bad)
        fprintf(stderr, "vfork shapes bad=%d\n", bad);
    return bad ? 1 : 0;
}

#ifdef SYS_vfork
/* The dedicated vfork system call denied by the process's own seccomp
 * filter. A rolled-back vfork must leave fork, code rewriting and thread
 * creation available; the translator used to count a thread that never
 * started, and every later synchronisation waited for it. */
static int vfork_denied(void)
{
    struct sock_filter filter[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_vfork, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | EAGAIN),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog program = {sizeof(filter) / sizeof(filter[0]), filter};
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ||
        prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &program))
        return 2;
    errno = 0;
    pid_t pid = vfork_and_exit(99);
    if (pid != -1 || errno != EAGAIN)
        return 3;
    pid = fork();
    if (pid == 0)
        _exit(7);
    int status = 0;
    if (pid < 0 || waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 7)
        return 4;
    if (!rewrite_rounds(100))
        return 5;
    pthread_t thread;
    void *result = NULL;
    if (pthread_create(&thread, NULL, echo_thread, &status) ||
        pthread_join(thread, &result) || result != &status)
        return 6;
    return 0;
}
#endif

/* One clone the kernel rejects, then the work that used to hang. */
static int failed_first, failed_then;

static int failed_clone_case(void)
{
    static const char *const first_name[] = {"none", "vm",    "thread",
                                             "vfork", "clone", "fork"};
    char *stack_top = clone_stack();
    struct clone3_args arguments = {
        .stack = (uintptr_t)(stack_top - (1 << 18)),
        .stack_size = 1 << 18,
    };
    long rc = 0;
    int wanted = 1;
    switch (failed_first) {
    case 0:
        wanted = 0;
        break;
    case 1:
        arguments.flags = CLONE_VM | CLONE_SIGHAND | CLONE_CLEAR_SIGHAND;
        arguments.exit_signal = SIGCHLD;
        break;
    case 2:
        arguments.flags = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD;
        arguments.exit_signal = SIGCHLD;
        break;
    case 3:
        arguments.flags = CLONE_VM | CLONE_VFORK;
        arguments.exit_signal = 200;
        break;
    case 4:
        rc = syscall(SYS_clone, CLONE_VM | CLONE_THREAD, stack_top, NULL, NULL, NULL);
        if (rc == 0)
            _exit(99);
        break;
    default:
        arguments.flags = 0;
        arguments.exit_signal = 200;
        arguments.stack = arguments.stack_size = 0;
        break;
    }
    if (wanted && failed_first != 4) {
        if (!offered.clone3)
            return 0;
        rc = clone3(&arguments, sizeof(arguments));
        if (rc == 0)
            _exit(99);
    }
    if (wanted && (rc != -1 || errno != EINVAL)) {
        fprintf(stderr, "first %s rc=%ld errno=%d\n", first_name[failed_first], rc, errno);
        return 2;
    }
    switch (failed_then) {
    case 0: {
        if (!offered.clone3)
            return 0;
        struct clone3_args forked = {.exit_signal = SIGCHLD};
        long child = clone3(&forked, sizeof(forked));
        if (child == 0)
            _exit(7);
        int status = -1;
        if (child < 0 || waitpid((pid_t)child, &status, 0) != (pid_t)child ||
            !WIFEXITED(status) || WEXITSTATUS(status) != 7)
            return 3;
        return 0;
    }
    case 1: {
        pthread_t idle = park_start();
        int ok = rewrite_rounds(100);
        park_stop(idle);
        return ok ? 0 : 4;
    }
    default: {
        pthread_t thread;
        void *result = NULL;
        if (pthread_create(&thread, NULL, echo_thread, (void *)1))
            return 5;
        if (pthread_join(thread, &result) || result != (void *)1)
            return 6;
        return 0;
    }
    }
}

/* The clone3 argument sets the kernel rejects, and the ones it accepts. */
static volatile sig_atomic_t usr1_seen;
static void on_usr1(int signal_number)
{
    (void)signal_number;
    usr1_seen++;
}

static char clone3_letters[16];

static char errno_letter(int number)
{
    switch (number) {
    case EINVAL:
        return 'I';
    case EFAULT:
        return 'F';
    case EPERM:
        return 'P';
    case EEXIST:
        return 'E';
    case ENOSYS:
        return 'N';
    case EAGAIN:
        return 'A';
    default:
        return 'O';
    }
}

static int clone3_letters_fd = -1;

static int clone3_rejections(void)
{
    struct sigaction installed;
    memset(&installed, 0, sizeof(installed));
    installed.sa_handler = on_usr1;
    require(!sigaction(SIGUSR1, &installed, NULL));
    char *stack_top = clone_stack();
    uint64_t stack = (uintptr_t)(stack_top - (1 << 18)), size = 1 << 18;
    static int tid_word;
    pid_t own = getpid();
    const uint64_t thread_flags = CLONE_VM | CLONE_SIGHAND | CLONE_THREAD |
        CLONE_SETTLS | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
    struct {
        const char *name;
        struct clone3_args arguments;
        size_t size;
        int bad_pointer;
    } rejected[] = {
        {"vm_sighand_clear",
         {.flags = CLONE_VM | CLONE_SIGHAND | CLONE_CLEAR_SIGHAND,
          .exit_signal = SIGCHLD,
          .stack = stack,
          .stack_size = size},
         0, 0},
        {"thread_clear",
         {.flags = thread_flags | CLONE_CLEAR_SIGHAND,
          .stack = stack,
          .stack_size = size,
          .parent_tid = (uintptr_t)&tid_word,
          .child_tid = (uintptr_t)&tid_word},
         0, 0},
        {"thread_exitsig",
         {.flags = thread_flags,
          .exit_signal = SIGCHLD,
          .stack = stack,
          .stack_size = size,
          .parent_tid = (uintptr_t)&tid_word,
          .child_tid = (uintptr_t)&tid_word},
         0, 0},
        {"thread_nosighand",
         {.flags = CLONE_VM | CLONE_THREAD, .stack = stack, .stack_size = size},
         0, 0},
        {"vfork_clear_badsig",
         {.flags = CLONE_VM | CLONE_VFORK | CLONE_CLEAR_SIGHAND,
          .exit_signal = 200,
          .stack = stack,
          .stack_size = size},
         0, 0},
        {"clear_badsig", {.flags = CLONE_CLEAR_SIGHAND, .exit_signal = 200}, 0, 0},
        {"small_size", {.flags = CLONE_CLEAR_SIGHAND, .exit_signal = SIGCHLD}, 32, 0},
        {"stack_size_only",
         {.flags = CLONE_CLEAR_SIGHAND, .exit_signal = SIGCHLD, .stack_size = 4096},
         0, 0},
        {"unknown_flag",
         {.flags = CLONE_CLEAR_SIGHAND | (1ull << 40), .exit_signal = SIGCHLD},
         0, 0},
        {"set_tid_size",
         {.flags = CLONE_CLEAR_SIGHAND,
          .exit_signal = SIGCHLD,
          .set_tid = (uintptr_t)&own,
          .set_tid_size = 33},
         0, 0},
        {"efault", {0}, 0, 1},
    };
    const int count = (int)(sizeof(rejected) / sizeof(rejected[0]));
    int bad = 0;
    for (int i = 0; i < count; i++) {
        struct clone3_args arguments = rejected[i].arguments;
        errno = 0;
        long rc = syscall(SYS_clone3,
                          rejected[i].bad_pointer ? (void *)(uintptr_t)16 : (void *)&arguments,
                          rejected[i].size ? rejected[i].size : sizeof(arguments));
        if (rc == 0)
            _exit(99); /* an unexpected child of a call that must fail */
        if (rc > 0) {
            int status = -1;
            require(waitpid((pid_t)rc, &status, __WALL) == (pid_t)rc);
            clone3_letters[i] = 'O';
            bad++;
            continue;
        }
        clone3_letters[i] = errno_letter(errno);
    }
    clone3_letters[count] = 0;
    require(write_exact(clone3_letters_fd, clone3_letters, sizeof(clone3_letters)));
    /* The parent's own signal state is untouched by every rejection. */
    struct sigaction current;
    require(!sigaction(SIGUSR1, NULL, &current));
    if (current.sa_handler != on_usr1)
        bad++;
    int before = usr1_seen;
    require(!raise(SIGUSR1));
    if (usr1_seen != before + 1)
        bad++;
    return bad ? 1 : 0;
}

/* CLONE_CLEAR_SIGHAND resets handled dispositions and keeps ignored ones,
 * and the accepted shapes behave as the kernel documents. */
static int clone3_acceptances(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = on_usr1;
    require(!sigaction(SIGUSR1, &action, NULL));
    action.sa_handler = SIG_IGN;
    require(!sigaction(SIGHUP, &action, NULL));
    int bad = 0;
    const struct {
        const char *name;
        uint64_t flags, exit_signal;
        int cleared, die, pidfd;
    } accepted[] = {
        {"plain", 0, SIGCHLD, 0, 0, 0},
        {"clear", CLONE_CLEAR_SIGHAND, SIGCHLD, 1, 0, 0},
        {"vfork", CLONE_VFORK, SIGCHLD, 0, 0, 0},
        {"vfork_clear", CLONE_VFORK | CLONE_CLEAR_SIGHAND, SIGCHLD, 1, 0, 0},
        {"clear_die", CLONE_CLEAR_SIGHAND, SIGCHLD, 1, 1, 0},
        {"pidfd_clear", CLONE_PIDFD | CLONE_CLEAR_SIGHAND, 0, 1, 0, 1},
    };
    for (size_t i = 0; i < sizeof(accepted) / sizeof(accepted[0]); i++) {
        int descriptor = -1;
        struct clone3_args arguments = {
            .flags = accepted[i].flags,
            .exit_signal = accepted[i].exit_signal,
            .pidfd = accepted[i].pidfd ? (uintptr_t)&descriptor : 0,
        };
        long child = clone3(&arguments, sizeof(arguments));
        if (child == 0) {
            struct sigaction handled, ignored;
            if (sigaction(SIGUSR1, NULL, &handled) || sigaction(SIGHUP, NULL, &ignored))
                _exit(20);
            int reset = handled.sa_handler == SIG_DFL;
            int kept = ignored.sa_handler == SIG_IGN;
            if (reset != accepted[i].cleared || !kept)
                _exit(21);
            if (accepted[i].die) {
                raise(SIGUSR1); /* now the default action: terminate */
                _exit(22);
            }
            _exit(42);
        }
        if (child < 0) {
            fprintf(stderr, "clone3 %s failed errno=%d\n", accepted[i].name, errno);
            bad++;
            continue;
        }
        int status = -1;
        if (accepted[i].pidfd) {
            struct pollfd waiting = {descriptor, POLLIN, 0};
            siginfo_t information;
            memset(&information, 0, sizeof(information));
            if (descriptor < 0 || poll(&waiting, 1, -1) != 1 ||
                waitid(P_PIDFD, (id_t)descriptor, &information, WEXITED | __WALL) ||
                information.si_code != CLD_EXITED || information.si_status != 42) {
                fprintf(stderr, "clone3 %s fd=%d code=%d status=%d errno=%d\n",
                        accepted[i].name, descriptor, information.si_code,
                        information.si_status, errno);
                bad++;
            }
            if (descriptor >= 0)
                require(!close(descriptor));
            continue;
        }
        int wrong = 0;
        if (waitpid((pid_t)child, &status, 0) != (pid_t)child)
            wrong = 1;
        else if (accepted[i].die)
            wrong = !WIFSIGNALED(status) || WTERMSIG(status) != SIGUSR1;
        else
            wrong = !WIFEXITED(status) || WEXITSTATUS(status) != 42;
        if (wrong) {
            fprintf(stderr, "clone3 %s status=%#x\n", accepted[i].name, status);
            bad++;
        }
    }
    action.sa_handler = SIG_DFL;
    require(!sigaction(SIGHUP, &action, NULL));
    return bad ? 1 : 0;
}

/* A CLONE_CLEAR_SIGHAND child of a parent that has another thread, with and
 * without a rejected clone of the same kind first, exiting, faulting under
 * its own handler, or rewriting code while it has a thread of its own. */
static int clear_sighand_mode, clear_sighand_fail;
static sigjmp_buf clear_sighand_jump;

static void on_segv_jump(int signal_number)
{
    (void)signal_number;
    siglongjmp(clear_sighand_jump, 1);
}

static int clear_sighand_child(void)
{
    struct sigaction current;
    if (sigaction(SIGUSR1, NULL, &current) || current.sa_handler != SIG_DFL)
        return 30;
    if (clear_sighand_mode == 1) {
        pthread_t idle = park_start();
        int ok = rewrite_rounds(200);
        park_stop(idle);
        if (!ok)
            return 31;
    } else if (clear_sighand_mode == 2) {
        struct sigaction action;
        memset(&action, 0, sizeof(action));
        action.sa_handler = on_segv_jump;
        if (sigaction(SIGSEGV, &action, NULL))
            return 32;
        if (!sigsetjmp(clear_sighand_jump, 1))
            *(volatile int *)fault_address = 1;
        else
            return 7;
        return 33;
    }
    return 7;
}

static int clear_sighand_case(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = on_usr1;
    require(!sigaction(SIGUSR1, &action, NULL));
    pthread_t idle = park_start();
    if (clear_sighand_fail) {
        struct clone3_args rejected = {.flags = CLONE_CLEAR_SIGHAND, .exit_signal = 200};
        long rc = clone3(&rejected, sizeof(rejected));
        if (rc == 0)
            _exit(99);
        if (rc != -1 || errno != EINVAL) {
            park_stop(idle);
            return 34;
        }
    }
    struct clone3_args arguments = {.flags = CLONE_CLEAR_SIGHAND, .exit_signal = SIGCHLD};
    long child = clone3(&arguments, sizeof(arguments));
    if (child == 0)
        _exit(clear_sighand_child());
    park_stop(idle);
    if (child < 0)
        return 35;
    int status = -1;
    require(waitpid((pid_t)child, &status, 0) == (pid_t)child);
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 7) {
        fprintf(stderr, "clear_sighand mode=%d fail=%d status=%#x\n", clear_sighand_mode,
                clear_sighand_fail, status);
        return 36;
    }
    return 0;
}

static void clones(void)
{
    check("a raw CLONE_THREAD child inherits the blocked mask",
          !in_child(raw_thread_mask));
    check("a raw CLONE_VM child exits as an ordinary child", !in_child(raw_vm_child));
    check("vfork children that exit, spawn and fault", !in_child(vfork_shapes));
#ifdef SYS_vfork
    check("a denied vfork rolls back and leaves fork, code and threads",
          !offered.seccomp || !in_child(vfork_denied));
#else
    /* No dedicated vfork system call in this architecture's Linux UAPI;
     * the facilities line names it. */
    check("a denied vfork rolls back and leaves fork, code and threads", 1);
#endif
    for (failed_first = 0; failed_first < 6; failed_first++)
        for (failed_then = 0; failed_then < 3; failed_then++) {
            char what[80];
            snprintf(what, sizeof(what), "rejected clone %d then work %d", failed_first,
                     failed_then);
            check(what, !in_child(failed_clone_case));
        }
    if (offered.clone3) {
        int letters[2];
        require(!pipe(letters));
        clone3_letters_fd = letters[1];
        int verdict = in_child(clone3_rejections);
        require(!close(letters[1]));
        int got = read_exact(letters[0], clone3_letters, sizeof(clone3_letters));
        clone3_letters[sizeof(clone3_letters) - 1] = 0;
        require(!close(letters[0]));
        check("the clone3 argument sets the kernel rejects", !verdict && got);
    } else {
        check("the clone3 argument sets the kernel rejects", 1);
    }
    check("the clone3 argument sets the kernel accepts",
          !offered.clone3 || !in_child(clone3_acceptances));
    for (clear_sighand_mode = 0; clear_sighand_mode < 3; clear_sighand_mode++)
        for (clear_sighand_fail = 0; clear_sighand_fail < 2; clear_sighand_fail++) {
            char what[80];
            snprintf(what, sizeof(what), "CLONE_CLEAR_SIGHAND child mode %d fail %d",
                     clear_sighand_mode, clear_sighand_fail);
            check(what, !offered.clone3 || !in_child(clear_sighand_case));
        }
}

/* ===================================================================
 * Exec.
 * =================================================================== */

/* Descriptor numbers the exec'd image inspects: one kept across the exec and
 * one the kernel must close for it. */
#define EXEC_KEEP 20
#define EXEC_CLOSED 21
#define SPAWN_CLOSE 22
#define SPAWN_OPEN 23

/* A word no one ever stores to: a thread parked here waits to be destroyed
 * by an exec or killed by a signal, and nothing depends on when that is. */
static volatile uint32_t never;

/* ---- Signal dispositions across exec: ignored stays ignored, handled
 * resets to the default. */
static int dispositions_helper(int fd)
{
    static const int signals[4] = {SIGPIPE, SIGINT, SIGHUP, SIGUSR1};
    char letters[5];
    for (int i = 0; i < 4; i++) {
        struct sigaction current;
        require(!sigaction(signals[i], NULL, &current));
        letters[i] = current.sa_handler == SIG_DFL
            ? 'D'
            : current.sa_handler == SIG_IGN ? 'I' : 'H';
    }
    letters[4] = 0;
    require(write_exact(fd, letters, sizeof(letters)));
    return 0;
}

static int exec_dispositions(void)
{
    int pipes[2];
    require(!pipe(pipes));
    pid_t pid = fork();
    if (!pid) {
        require(!close(pipes[0]));
        require(signal(SIGPIPE, SIG_IGN) != SIG_ERR &&
                signal(SIGINT, SIG_IGN) != SIG_ERR &&
                signal(SIGHUP, SIG_IGN) != SIG_ERR &&
                signal(SIGUSR1, on_usr1) != SIG_ERR);
        char fdtext[16];
        snprintf(fdtext, sizeof(fdtext), "%d", pipes[1]);
        char *arguments[] = {(char *)SELF, (char *)"dispositions", fdtext, NULL};
        char *environment[] = {NULL};
        execve(SELF, arguments, environment);
        _exit(39);
    }
    require(pid > 0 && !close(pipes[1]));
    char letters[5] = {0};
    int got = read_exact(pipes[0], letters, sizeof(letters));
    int status = -1;
    require(waitpid(pid, &status, 0) == pid && !close(pipes[0]));
    if (!got || strcmp(letters, "IIID") || !WIFEXITED(status) || WEXITSTATUS(status))
        return 40;
    return 0;
}

/* ---- Exec from the leader and from a non-leader thread, after a failed
 * exec, from a memfd and through a script interpreter. */
struct exec_report {
    int pid_is_tgid;
    int kept_open;
    int cloexec_closed;
    int own_cache;
};

static int exec_helper(int fd, long tgid, unsigned long long predecessor)
{
    struct exec_report report;
    memset(&report, 0, sizeof(report));
    report.pid_is_tgid = (long)getpid() == tgid;
    report.kept_open = fcntl(EXEC_KEEP, F_GETFD) >= 0;
    report.cloexec_closed = fcntl(EXEC_CLOSED, F_GETFD) < 0 && errno == EBADF;
    /* The counter oracle for this image: the exec replaced the cache, so the
     * new image must see one of its own, below what its predecessor reached
     * and growing once it runs code of its own. */
    report.own_cache = own_cache(predecessor);
    require(write_exact(fd, &report, sizeof(report)));
    return 0;
}

static int exec_variant;
static int exec_write_fd;
static uint64_t exec_predecessor;

static int exec_memfd(void)
{
    int source = open(SELF, O_RDONLY | O_CLOEXEC);
    int image = (int)syscall(SYS_memfd_create, "processes", 0u);
    require(source >= 0 && image >= 0);
    char buffer[65536];
    ssize_t got;
    while ((got = read(source, buffer, sizeof(buffer))) > 0)
        require(write(image, buffer, (size_t)got) == got);
    require(!got && !close(source));
    return image;
}

static void exec_now(void)
{
    char fdtext[16], tgidtext[24], predecessortext[24];
    snprintf(fdtext, sizeof(fdtext), "%d", exec_write_fd);
    snprintf(tgidtext, sizeof(tgidtext), "%ld", (long)getpid());
    snprintf(predecessortext, sizeof(predecessortext), "%llu",
             (unsigned long long)exec_predecessor);
    char *environment[] = {NULL};
    char *arguments[] = {(char *)SELF,      (char *)"execinfo", fdtext,
                         tgidtext,          predecessortext,    NULL};
    if (exec_variant == 2) {
        char *missing[] = {(char *)SELF, NULL};
        execve("/nonexistent-seedbox/image", missing, environment);
        if (errno != ENOENT)
            _exit(41);
    }
    if (exec_variant == 3) {
        int image = exec_memfd();
        syscall(SYS_execveat, image, "", arguments, environment, AT_EMPTY_PATH);
        _exit(42);
    }
    if (exec_variant == 4) {
        char *script[] = {(char *)SCRIPT, fdtext, tgidtext, predecessortext, NULL};
        execve(SCRIPT, script, environment);
        _exit(43);
    }
    execve(SELF, arguments, environment);
    _exit(44);
}

static void *exec_thread(void *argument)
{
    (void)argument;
    exec_now();
    return NULL;
}

static int exec_shape_child(void)
{
    int null = open(SCRATCH, O_RDONLY);
    require(null >= 0 && dup2(null, EXEC_KEEP) == EXEC_KEEP &&
            dup3(null, EXEC_CLOSED, O_CLOEXEC) == EXEC_CLOSED && !close(null));
    /* A sibling the exec must destroy, in every variant. */
    pthread_t blocker = park_start();
    (void)blocker;
    if (exec_variant >= 1 && exec_variant <= 3) {
        pthread_t execer;
        require(!pthread_create(&execer, NULL, exec_thread, NULL));
        /* The leader waits here to be replaced by the non-leader's exec. */
        futex_wait_while(&never, 0);
        return 45;
    }
    exec_now();
    return 46;
}

static void exec_shapes(void)
{
    static const char *const name[] = {
        "exec by the leader",
        "exec by a non-leader thread",
        "exec by a non-leader after a failed exec",
        "exec of a memfd image",
        "exec through a script interpreter",
    };
    for (exec_variant = 0; exec_variant < 5; exec_variant++) {
        if ((exec_variant == 3 && !offered.memfd) ||
            (exec_variant == 4 && !offered.script)) {
            check(name[exec_variant], 1);
            continue;
        }
        int pipes[2];
        require(!pipe(pipes));
        exec_write_fd = pipes[1];
        exec_predecessor = compiled_now();
        pid_t pid = fork();
        if (!pid) {
            require(!close(pipes[0]));
            _exit(exec_shape_child());
        }
        require(pid > 0 && !close(pipes[1]));
        struct exec_report report;
        memset(&report, 0, sizeof(report));
        int got = read_exact(pipes[0], &report, sizeof(report));
        int status = -1;
        require(waitpid(pid, &status, 0) == pid && !close(pipes[0]));
        if (!got || !report.pid_is_tgid || !report.kept_open || !report.cloexec_closed ||
            !report.own_cache || !WIFEXITED(status) || WEXITSTATUS(status))
            fprintf(stderr,
                    "%s: got=%d tgid=%d keep=%d cloexec=%d cache=%d status=%#x\n",
                    name[exec_variant], got, report.pid_is_tgid, report.kept_open,
                    report.cloexec_closed, report.own_cache, status);
        check(name[exec_variant],
              got && report.pid_is_tgid && report.kept_open && report.cloexec_closed &&
                  report.own_cache && WIFEXITED(status) && !WEXITSTATUS(status));
    }
}

/* ---- close_range with and without CLOEXEC, then ordinary work. */
static int close_range_cloexec;

static int close_range_case(void)
{
    int first = open(SCRATCH, O_RDONLY), spare = -1;
    require(first >= 0);
    spare = dup2(first, 30);
    require(spare == 30);
    long rc = syscall(SYS_close_range, 3, ~0u,
                      close_range_cloexec ? (unsigned)CLOSE_RANGE_CLOEXEC : 0u);
    if (rc)
        return 50;
    if (!close_range_cloexec) {
        if (fcntl(first, F_GETFD) >= 0 || errno != EBADF)
            return 51;
        int opened = open(SCRATCH, O_RDONLY);
        if (opened != 3)
            return 52;
        require(!close(opened));
    } else {
        if (fcntl(first, F_GETFD) != FD_CLOEXEC || fcntl(spare, F_GETFD) != FD_CLOEXEC)
            return 53;
    }
    pthread_t thread;
    void *result = NULL;
    if (pthread_create(&thread, NULL, echo_thread, (void *)1) ||
        pthread_join(thread, &result) || result != (void *)1)
        return 54;
    if (!rewrite_rounds(20))
        return 55;
    pid_t pid = fork();
    if (!pid) {
        char *arguments[] = {(char *)SELF, (char *)"exitwith", (char *)"42", NULL};
        char *environment[] = {NULL};
        execve(SELF, arguments, environment);
        _exit(127);
    }
    int status = -1;
    if (pid < 0 || waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status) != 42)
        return 56;
    return 0;
}

/* ---- Signal state across exec: the blocked mask, queued realtime values,
 * dispositions and the alternate stack, with a failed exec in between that
 * must change none of it. */
#define ES_A (SIGRTMIN + 4)
#define ES_B (SIGRTMIN + 5)
#define ES_C (SIGRTMIN + 6)
#define ES_RACE_VALUES 32

struct es_state {
    char letters[8];
    int alt_disabled;
    int usr1_blocked, a_blocked, b_blocked, c_blocked;
    int usr1_pending, a_pending, c_pending;
};

struct es_drain {
    struct es_state state;
    int armed_cache, drained, usr1, queued, c_seen, in_order, late, first_value,
        last_value;
};

struct es_after {
    int got_b, value, from_parent, from_queue;
};

static uint64_t kernel_mask(void)
{
    uint64_t mask = 0;
    require(!syscall(SYS_rt_sigprocmask, SIG_BLOCK, NULL, &mask, 8));
    return mask;
}

static uint64_t kernel_pending(void)
{
    uint64_t mask = 0;
    require(!syscall(SYS_rt_sigpending, &mask, 8));
    return mask;
}

static int mask_bit(uint64_t mask, int signal_number)
{
    return (int)((mask >> (signal_number - 1)) & 1);
}

static void es_snapshot(struct es_state *out)
{
    static const int signals[6] = {SIGUSR2, SIGHUP, SIGWINCH, SIGPIPE, SIGINT, SIGTERM};
    memset(out, 0, sizeof(*out));
    for (int i = 0; i < 6; i++) {
        struct sigaction current;
        require(!sigaction(signals[i], NULL, &current));
        out->letters[i] = current.sa_handler == SIG_DFL
            ? 'D'
            : current.sa_handler == SIG_IGN ? 'I' : 'H';
    }
    stack_t alternate;
    require(!sigaltstack(NULL, &alternate));
    out->alt_disabled = (alternate.ss_flags & SS_DISABLE) != 0;
    uint64_t mask = kernel_mask(), pending = kernel_pending();
    out->usr1_blocked = mask_bit(mask, SIGUSR1);
    out->a_blocked = mask_bit(mask, ES_A);
    out->b_blocked = mask_bit(mask, ES_B);
    out->c_blocked = mask_bit(mask, ES_C);
    out->usr1_pending = mask_bit(pending, SIGUSR1);
    out->a_pending = mask_bit(pending, ES_A);
    out->c_pending = mask_bit(pending, ES_C);
}

static volatile sig_atomic_t es_late;
static void es_late_handler(int signal_number)
{
    (void)signal_number;
    es_late++;
}

static void es_nop(int signal_number)
{
    (void)signal_number;
}

static int es_queue(pid_t tid, int signal_number, int value)
{
    siginfo_t information;
    memset(&information, 0, sizeof(information));
    information.si_signo = signal_number;
    information.si_code = SI_QUEUE;
    information.si_pid = getpid();
    information.si_uid = getuid();
    information.si_value.sival_int = value;
    return (int)syscall(SYS_rt_tgsigqueueinfo, (long)getpid(), (long)tid,
                        (long)signal_number, &information);
}

static int es_helper(int ackfd, int race, int gatefd)
{
    struct es_drain report;
    memset(&report, 0, sizeof(report));
    es_snapshot(&report.state);
    report.armed_cache = stats() == armed();
    report.in_order = 1;
    report.first_value = -1;
    report.last_value = -1;
    if (race) {
        char byte = 0;
        require(read_exact(gatefd, &byte, 1) && byte == 'D');
    }
    sigset_t wanted;
    sigemptyset(&wanted);
    sigaddset(&wanted, SIGUSR1);
    sigaddset(&wanted, ES_A);
    sigaddset(&wanted, ES_C);
    /* A zero timeout reports what is already pending and never waits: the
     * kernel queued every one of these inside the sender's own system call. */
    struct timespec zero = {0, 0};
    siginfo_t information;
    int got, previous = -1;
    while (report.drained < 128) {
        memset(&information, 0, sizeof(information));
        got = sigtimedwait(&wanted, &information, &zero);
        if (got < 0)
            break;
        report.drained++;
        if (got == SIGUSR1) {
            report.usr1++;
        } else if (got == ES_A) {
            report.queued++;
            if (information.si_code != SI_QUEUE ||
                information.si_value.sival_int <= previous)
                report.in_order = 0;
            previous = information.si_value.sival_int;
            if (report.first_value < 0)
                report.first_value = previous;
            report.last_value = previous;
        } else {
            report.c_seen++;
        }
    }
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = es_late_handler;
    require(!sigaction(SIGUSR1, &action, NULL) && !sigaction(ES_A, &action, NULL) &&
            !sigaction(ES_C, &action, NULL));
    require(!sigprocmask(SIG_UNBLOCK, &wanted, NULL));
    report.late = (int)es_late;
    require(write_exact(ackfd, &report, sizeof(report)));
    /* The parent queues one more value only after reading that report, and
     * this wait has no timeout: the value itself releases it. */
    sigset_t only_b;
    sigemptyset(&only_b);
    sigaddset(&only_b, ES_B);
    memset(&information, 0, sizeof(information));
    got = sigwaitinfo(&only_b, &information);
    struct es_after after;
    memset(&after, 0, sizeof(after));
    after.got_b = got == ES_B;
    after.value = information.si_value.sival_int;
    after.from_parent = information.si_pid == getppid();
    after.from_queue = information.si_code == SI_QUEUE;
    require(write_exact(ackfd, &after, sizeof(after)));
    return 0;
}

static int es_race;
static int es_ack_fd, es_go_fd, es_gate_fd;
static pid_t es_sibling_tid;
static volatile uint32_t es_sibling_ready;

static void *es_sibling(void *argument)
{
    (void)argument;
    es_sibling_tid = (pid_t)syscall(SYS_gettid);
    __atomic_store_n(&es_sibling_ready, 1, __ATOMIC_RELEASE);
    futex_wake(&es_sibling_ready);
    futex_wait_while(&never, 0);
    return NULL;
}

static int es_child(void)
{
    sigset_t blocked;
    sigemptyset(&blocked);
    sigaddset(&blocked, SIGUSR1);
    sigaddset(&blocked, ES_A);
    sigaddset(&blocked, ES_B);
    sigaddset(&blocked, ES_C);
    require(!pthread_sigmask(SIG_BLOCK, &blocked, NULL));
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = es_nop;
    require(!sigaction(SIGUSR2, &action, NULL) && !sigaction(SIGWINCH, &action, NULL));
    action.sa_flags = SA_ONSTACK;
    require(!sigaction(SIGHUP, &action, NULL));
    require(signal(SIGPIPE, SIG_IGN) != SIG_ERR && signal(SIGINT, SIG_IGN) != SIG_ERR);
    static char alternate[65536] __attribute__((aligned(16)));
    stack_t stack = {.ss_sp = alternate, .ss_flags = 0, .ss_size = sizeof(alternate)};
    require(!sigaltstack(&stack, NULL));
    pthread_t sibling;
    require(!pthread_create(&sibling, NULL, es_sibling, NULL));
    futex_wait_while(&es_sibling_ready, 0);
    if (!es_race) {
        pid_t own = (pid_t)syscall(SYS_gettid);
        require(!kill(getpid(), SIGUSR1));
        require(!es_queue(own, ES_A, 11));
        require(!es_queue(own, ES_A, 12));
        require(!es_queue(es_sibling_tid, ES_C, 22));
    }
    struct es_state before, after_failure;
    es_snapshot(&before);
    char *environment[] = {NULL};
    char *missing[] = {(char *)SELF, NULL};
    require(execve("/nonexistent-seedbox/helper", missing, environment) == -1 &&
            errno == ENOENT);
    es_snapshot(&after_failure);
    if (memcmp(&before, &after_failure, sizeof(before))) {
        fprintf(stderr, "a failed exec changed the signal state\n");
        return 60;
    }
    char ack[16], racetext[4], gate[16];
    snprintf(ack, sizeof(ack), "%d", es_ack_fd);
    snprintf(racetext, sizeof(racetext), "%d", es_race);
    snprintf(gate, sizeof(gate), "%d", es_gate_fd);
    char *arguments[] = {(char *)SELF, (char *)"execsig", ack, racetext, gate, NULL};
    if (es_race)
        require(write_exact(es_go_fd, "E", 1));
    execve(SELF, arguments, environment);
    return 61;
}

static void exec_signal_state(int race)
{
    int ack[2], go[2], gate[2];
    require(!pipe(ack) && !pipe(go) && !pipe(gate));
    es_race = race;
    es_ack_fd = ack[1];
    es_go_fd = go[1];
    es_gate_fd = gate[0];
    pid_t pid = fork();
    if (!pid) {
        require(!close(ack[0]) && !close(go[0]) && !close(gate[1]));
        _exit(es_child());
    }
    require(pid > 0 && !close(ack[1]) && !close(go[1]) && !close(gate[0]));
    int queued = 0;
    if (race) {
        char byte = 0;
        require(read_exact(go[0], &byte, 1) && byte == 'E');
        for (int i = 0; i < ES_RACE_VALUES; i++) {
            union sigval value = {.sival_int = 100 + i};
            queued += sigqueue(pid, ES_A, value) == 0;
            if (i % 8 == 0)
                require(!kill(pid, SIGWINCH));
        }
        require(write_exact(gate[1], "D", 1));
    }
    struct es_drain report;
    memset(&report, 0, sizeof(report));
    int got = read_exact(ack[0], &report, sizeof(report));
    struct es_after after;
    memset(&after, 0, sizeof(after));
    int got_after = 0;
    if (got) {
        union sigval value = {.sival_int = 77};
        require(!sigqueue(pid, ES_B, value));
        got_after = read_exact(ack[0], &after, sizeof(after));
    }
    int status = -1;
    require(waitpid(pid, &status, 0) == pid);
    require(!close(ack[0]) && !close(go[0]) && !close(gate[1]));
    const char *what = race ? "exec with signals queued during it"
                            : "exec carrying masks, dispositions and a queue";
    int expected_queued = race ? ES_RACE_VALUES : 2;
    int expected_usr1 = race ? 0 : 1;
    int state_ok = got && !strcmp(report.state.letters, "DDDIID") &&
        report.state.alt_disabled && report.state.usr1_blocked &&
        report.state.a_blocked && report.state.b_blocked && report.state.c_blocked &&
        report.state.usr1_pending == expected_usr1 && report.state.a_pending &&
        !report.state.c_pending && report.armed_cache;
    int queue_ok = got && report.queued == expected_queued && report.usr1 == expected_usr1 &&
        !report.c_seen && report.in_order && !report.late &&
        report.first_value == (race ? 100 : 11) &&
        report.last_value == (race ? 100 + ES_RACE_VALUES - 1 : 12);
    int after_ok = got_after && after.got_b && after.value == 77 && after.from_parent &&
        after.from_queue;
    if (!state_ok || !queue_ok || !after_ok || !WIFEXITED(status) || WEXITSTATUS(status) ||
        (race && queued != ES_RACE_VALUES))
        fprintf(stderr,
                "%s: disp=%s alt=%d drained=%d usr1=%d queued=%d c=%d order=%d late=%d "
                "values=%d..%d after=%d/%d/%d/%d status=%#x sent=%d\n",
                what, report.state.letters, report.state.alt_disabled, report.drained,
                report.usr1, report.queued, report.c_seen, report.in_order, report.late,
                report.first_value, report.last_value, after.got_b, after.value,
                after.from_parent, after.from_queue, status, queued);
    check(what,
          state_ok && queue_ok && after_ok && WIFEXITED(status) && !WEXITSTATUS(status) &&
              (!race || queued == ES_RACE_VALUES));
}

/* ---- A static PIE that applies its own relocations before any library
 * code runs, re-executed so that every pass must land at the same address. */
#define PIE_PASSES 3

static int pie_value = 42;
static int *pie_pointer = &pie_value;
static int pie_seven(void)
{
    return 7;
}
static int (*pie_function)(void) = pie_seven;
extern const Elf64_Ehdr __ehdr_start;

struct pie_report {
    int pass, relocated, value, result, no_randomize, interpreter, et_dyn, phdr_in_image,
        armed_cache;
    uint64_t base;
};

static int pie_pass(int pass, int fd)
{
    struct pie_report report;
    memset(&report, 0, sizeof(report));
    const Elf64_Phdr *headers = (const Elf64_Phdr *)(uintptr_t)getauxval(AT_PHDR);
    unsigned long count = getauxval(AT_PHNUM);
    int persona = personality(0xffffffffUL);
    report.pass = pass;
    report.relocated = pie_pointer == &pie_value;
    report.value = *pie_pointer;
    report.result = pie_function();
    report.no_randomize = persona >= 0 && (persona & ADDR_NO_RANDOMIZE) != 0;
    for (unsigned long i = 0; i < count; i++)
        if (headers[i].p_type == PT_INTERP)
            report.interpreter = 1;
    report.et_dyn = __ehdr_start.e_type == ET_DYN;
    report.phdr_in_image =
        (uintptr_t)headers == (uintptr_t)&__ehdr_start + __ehdr_start.e_phoff;
    report.base = (uint64_t)(uintptr_t)&__ehdr_start;
    report.armed_cache = stats() == armed();
    require(write_exact(fd, &report, sizeof(report)));
    if (pass < PIE_PASSES) {
        char next[16], fdtext[16];
        snprintf(next, sizeof(next), "%d", pass + 1);
        snprintf(fdtext, sizeof(fdtext), "%d", fd);
        char *arguments[] = {(char *)PIE, (char *)"pie", next, fdtext, NULL};
        char *environment[] = {NULL};
        execve(PIE, arguments, environment);
        return 70;
    }
    return 0;
}

static int pie_start(int fd)
{
    int persona = personality(0xffffffffUL);
    if (persona < 0 || personality((unsigned long)persona | ADDR_NO_RANDOMIZE) < 0)
        return 71;
    char fdtext[16];
    snprintf(fdtext, sizeof(fdtext), "%d", fd);
    char *arguments[] = {(char *)PIE, (char *)"pie", (char *)"1", fdtext, NULL};
    char *environment[] = {NULL};
    execve(PIE, arguments, environment);
    return 72;
}

static void static_pie(void)
{
    const char *what = "a static PIE relocates itself at one address across execs";
    if (!offered.staticpie) {
        check(what, 1);
        return;
    }
    int pipes[2];
    require(!pipe(pipes));
    pid_t pid = fork();
    if (!pid) {
        require(!close(pipes[0]));
        char fdtext[16];
        snprintf(fdtext, sizeof(fdtext), "%d", pipes[1]);
        char *arguments[] = {(char *)PIE, (char *)"pie", (char *)"start", fdtext, NULL};
        char *environment[] = {NULL};
        execve(PIE, arguments, environment);
        _exit(73);
    }
    require(pid > 0 && !close(pipes[1]));
    struct pie_report passes[PIE_PASSES];
    int got = 1;
    for (int i = 0; i < PIE_PASSES; i++) {
        memset(&passes[i], 0, sizeof(passes[i]));
        got &= read_exact(pipes[0], &passes[i], sizeof(passes[i]));
    }
    int status = -1;
    require(waitpid(pid, &status, 0) == pid && !close(pipes[0]));
    int ok = got && WIFEXITED(status) && !WEXITSTATUS(status);
    for (int i = 0; ok && i < PIE_PASSES; i++)
        ok = passes[i].pass == i + 1 && passes[i].relocated && passes[i].value == 42 &&
            passes[i].result == 7 && passes[i].no_randomize && !passes[i].interpreter &&
            passes[i].et_dyn && passes[i].phdr_in_image && passes[i].armed_cache &&
            passes[i].base == passes[0].base;
    if (!ok)
        fprintf(stderr, "static pie got=%d status=%#x base=%#llx/%#llx/%#llx\n", got,
                status, (unsigned long long)passes[0].base,
                (unsigned long long)passes[1].base, (unsigned long long)passes[2].base);
    check(what, ok);
}

/* ---- A failed exec keeps the existing cache; a fork child starts with an
 * empty one of its own while a CLONE_VM thread shares the process-wide one. */
static uint64_t thread_seen_compiled;
static int thread_seen_stats;

static void *cache_thread(void *argument)
{
    (void)argument;
    thread_seen_stats = stats();
    thread_seen_compiled = thread_seen_stats ? stats_values[STAT_COMPILED] : 0;
    return NULL;
}

static uint64_t fork_predecessor;

static int fork_cache_child(void)
{
    return own_cache(fork_predecessor) ? 0 : 75;
}

static void caches(void)
{
    int active = armed();
    uint64_t before = compiled_now();
    char *missing[] = {(char *)SELF, NULL};
    char *environment[] = {NULL};
    require(execve("/nonexistent-seedbox/image", missing, environment) == -1 &&
            errno == ENOENT);
    uint64_t after = compiled_now();
    check("a failed exec keeps the cache the process had",
          stats() == active && (!active || after >= before));

    pthread_t thread;
    uint64_t at_start = compiled_now();
    require(!pthread_create(&thread, NULL, cache_thread, NULL) &&
            !pthread_join(thread, NULL));
    check("a thread sharing the address space shares the cache",
          thread_seen_stats == active &&
              (!active || thread_seen_compiled >= at_start));

    fork_predecessor = compiled_now();
    check("a fork child acquires an empty cache of its own",
          !in_child(fork_cache_child));
}

/* ===================================================================
 * Lifecycle edges.
 * =================================================================== */

static int pidfd_case(void)
{
    int ready[2];
    require(!pipe(ready));
    pid_t pid = fork();
    if (!pid) {
        require(!close(ready[0]) && write_exact(ready[1], "R", 1));
        futex_wait_while(&never, 0);
        _exit(0);
    }
    require(pid > 0 && !close(ready[1]));
    char byte = 0;
    require(read_exact(ready[0], &byte, 1) && byte == 'R' && !close(ready[0]));
    int fd = (int)syscall(SYS_pidfd_open, (long)pid, 0u);
    if (fd < 0) {
        require(!kill(pid, SIGKILL) && waitpid(pid, NULL, 0) == pid);
        return 80;
    }
    if (syscall(SYS_pidfd_send_signal, (long)fd, (long)SIGTERM, NULL, 0u))
        return 81;
    struct pollfd waiting = {fd, POLLIN, 0};
    if (poll(&waiting, 1, -1) != 1)
        return 82;
    siginfo_t information;
    memset(&information, 0, sizeof(information));
    if (waitid(P_PIDFD, (id_t)fd, &information, WEXITED) ||
        information.si_code != CLD_KILLED || information.si_status != SIGTERM)
        return 83;
    require(!close(fd));
    return 0;
}

static int wipeonfork_case(void)
{
    char *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS,
                      -1, 0);
    require(page != MAP_FAILED);
    if (madvise(page, 4096, MADV_WIPEONFORK))
        return 85;
    int bad = 0;
    for (int round = 0; round < 4; round++) {
        page[0] = 42;
        pid_t pid = fork();
        if (!pid)
            _exit(page[0] == 0 ? 7 : 1);
        int status = -1;
        bad += pid < 0 || waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
            WEXITSTATUS(status) != 7 || page[0] != 42;
    }
    require(!munmap(page, 4096));
    return bad ? 86 : 0;
}

/* ---- Thread-local destructors on return, on pthread_exit and on
 * cancellation, which must all run the same way. */
static pthread_key_t tls_key[2];
static char tls_log[64];
static int tls_length;
static pthread_mutex_t tls_lock = PTHREAD_MUTEX_INITIALIZER;
static sem_t tls_ready;
static int tls_block_fd;

static void tls_record(char letter)
{
    require(!pthread_mutex_lock(&tls_lock));
    if (tls_length < 63)
        tls_log[tls_length++] = letter;
    tls_log[tls_length] = 0;
    require(!pthread_mutex_unlock(&tls_lock));
}

static void tls_destroy_a(void *value)
{
    (void)value;
    tls_record('a');
}

static void tls_destroy_b(void *value)
{
    (void)value;
    tls_record('b');
}

static void *tls_worker(void *argument)
{
    long mode = (long)(intptr_t)argument;
    require(!pthread_setspecific(tls_key[0], (void *)1) &&
            !pthread_setspecific(tls_key[1], (void *)1));
    tls_record('s');
    if (mode == 1)
        pthread_exit(NULL);
    if (mode == 2) {
        char byte;
        require(!sem_post(&tls_ready));
        /* A cancellation point with no data and no deadline. */
        while (read(tls_block_fd, &byte, 1) < 0 && errno == EINTR) {
        }
        return NULL;
    }
    return NULL;
}

static int tls_destructors(void)
{
    int block[2];
    require(!pthread_key_create(&tls_key[0], tls_destroy_a) &&
            !pthread_key_create(&tls_key[1], tls_destroy_b));
    require(!sem_init(&tls_ready, 0, 0) && !pipe(block));
    tls_block_fd = block[0];
    char first[3][64] = {{0}, {0}, {0}};
    const int rounds = 8;
    int same = 0;
    for (int round = 0; round < rounds; round++)
        for (long mode = 0; mode < 3; mode++) {
            tls_length = 0;
            memset(tls_log, 0, sizeof(tls_log));
            pthread_t worker;
            require(!pthread_create(&worker, NULL, tls_worker, (void *)(intptr_t)mode));
            if (mode == 2) {
                while (sem_wait(&tls_ready) && errno == EINTR) {
                }
                require(!pthread_cancel(worker));
            }
            void *result = NULL;
            require(!pthread_join(worker, &result));
            if (mode == 2 && result != PTHREAD_CANCELED)
                return 90;
            if (!round)
                snprintf(first[mode], sizeof(first[mode]), "%s", tls_log);
            same += !strcmp(first[mode], tls_log);
        }
    require(!close(block[0]) && !close(block[1]));
    if (same != 3 * rounds)
        return 91;
    if (strcmp(first[0], first[1]) || strcmp(first[1], first[2]) || !first[0][0])
        return 92;
    if (!strchr(first[0], 'a') || !strchr(first[0], 'b'))
        return 93;
    return 0;
}

/* ---- Cancelling a thread blocked in a cancellation point runs its cleanup
 * handler exactly once. */
static int cancel_cleaned;
static int cancel_ready_fd, cancel_block_fd;

static void cancel_cleanup(void *argument)
{
    (void)argument;
    __atomic_add_fetch(&cancel_cleaned, 1, __ATOMIC_RELAXED);
}

static void *cancel_worker(void *argument)
{
    (void)argument;
    char byte;
    pthread_cleanup_push(cancel_cleanup, NULL);
    if (write(cancel_ready_fd, "r", 1) == 1)
        while (read(cancel_block_fd, &byte, 1) < 0 && errno == EINTR) {
        }
    pthread_cleanup_pop(1);
    return NULL;
}

static int cancel_case(void)
{
    int ready[2], block[2];
    require(!pipe(ready) && !pipe(block));
    cancel_ready_fd = ready[1];
    cancel_block_fd = block[0];
    const int rounds = 40;
    int canceled = 0;
    for (int round = 0; round < rounds; round++) {
        pthread_t worker;
        char byte = 0;
        require(!pthread_create(&worker, NULL, cancel_worker, NULL));
        require(read_exact(ready[0], &byte, 1) && byte == 'r');
        require(!pthread_cancel(worker));
        void *result = NULL;
        require(!pthread_join(worker, &result));
        canceled += result == PTHREAD_CANCELED;
    }
    require(!close(ready[0]) && !close(ready[1]) && !close(block[0]) && !close(block[1]));
    return canceled == rounds && cancel_cleaned == rounds ? 0 : 94;
}

/* ---- The process exits while other threads keep creating threads, so a new
 * thread is often between its clone and its first instruction. */
#define EXIT_SPAWNERS 2
#define EXIT_LIVE_LEAVES 8
#define EXIT_CREATED_BEFORE 64

static sem_t exit_ready, exit_slots;
static long exit_created;

static void *exit_leaf(void *argument)
{
    require(!sem_post(&exit_slots));
    return argument;
}

static void *exit_spawner(void *argument)
{
    (void)argument;
    pthread_attr_t attributes;
    require(!pthread_attr_init(&attributes) &&
            !pthread_attr_setdetachstate(&attributes, PTHREAD_CREATE_DETACHED));
    for (;;) {
        while (sem_wait(&exit_slots) && errno == EINTR) {
        }
        pthread_t leaf;
        int rc = pthread_create(&leaf, &attributes, exit_leaf, NULL);
        if (rc == EAGAIN) {
            require(!sem_post(&exit_slots));
            continue;
        }
        require(!rc);
        if (__atomic_add_fetch(&exit_created, 1, __ATOMIC_RELAXED) ==
            EXIT_CREATED_BEFORE)
            require(!sem_post(&exit_ready));
    }
    return NULL;
}

static int exit_during_clone(void)
{
    require(!sem_init(&exit_ready, 0, 0) &&
            !sem_init(&exit_slots, 0, EXIT_LIVE_LEAVES));
    exit_created = 0;
    for (int i = 0; i < EXIT_SPAWNERS; i++) {
        pthread_t spawner;
        require(!pthread_create(&spawner, NULL, exit_spawner, NULL));
    }
    while (sem_wait(&exit_ready) && errno == EINTR) {
    }
    /* The spawners are still creating threads here. */
    exit(7);
}

static int exit_during_clone_rounds(void)
{
    for (int round = 0; round < 10; round++)
        if (in_child(exit_during_clone) != 7)
            return 95;
    return 0;
}

/* ---- SIGCHLD dispositions the kernel itself acts on. */
static int sigchld_mode;
static volatile sig_atomic_t sigchld_seen;

static void on_sigchld(int signal_number)
{
    (void)signal_number;
    sigchld_seen++;
}

static int sigchld_case(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = sigchld_mode == 0 ? SIG_IGN : on_sigchld;
    action.sa_flags = sigchld_mode == 1 ? SA_NOCLDWAIT
                                        : sigchld_mode == 2 ? SA_NOCLDSTOP : 0;
    require(!sigaction(SIGCHLD, &action, NULL));
    if (sigchld_mode == 2) {
        sigset_t blocked, previous, pending;
        sigemptyset(&blocked);
        sigaddset(&blocked, SIGCHLD);
        require(!sigprocmask(SIG_BLOCK, &blocked, &previous));
        pid_t pid = fork();
        if (!pid) {
            syscall(SYS_kill, (long)getpid(), (long)SIGSTOP);
            _exit(3);
        }
        int status = -1;
        require(pid > 0 && waitpid(pid, &status, WUNTRACED) == pid &&
                WIFSTOPPED(status));
        /* waitpid acknowledged the stop; at that completed transition
         * SA_NOCLDSTOP forbids a pending or delivered SIGCHLD. */
        require(!sigpending(&pending));
        int at_stop = (int)sigchld_seen + sigismember(&pending, SIGCHLD);
        require(!sigprocmask(SIG_SETMASK, &previous, NULL));
        require(!kill(pid, SIGCONT) && waitpid(pid, &status, 0) == pid);
        if (at_stop || !WIFEXITED(status) || WEXITSTATUS(status) != 3)
            return 100;
        return 0;
    }
    for (int i = 0; i < 3; i++)
        if (fork() == 0)
            _exit(0);
    int reaped = 0;
    for (;;) {
        if (wait(NULL) > 0) {
            reaped++;
            continue;
        }
        if (errno == EINTR)
            continue;
        break;
    }
    return reaped == 0 && errno == ECHILD ? 0 : 101;
}

/* ---- A seccomp SIGSYS reports the application's own syscall site. A
 * translator address in si_call_addr or in the frame is what this exists to
 * find: an emulator uses si_call_addr to locate the instruction. */
long raw_getppid(void);
extern const char after_syscall[];
#if defined(__aarch64__)
__asm__(".text\n.p2align 2\n"
        ".globl raw_getppid\n.type raw_getppid,%function\n"
        "raw_getppid: mov x8, #173\n svc #0\n"
        ".globl after_syscall\nafter_syscall: ret\n"
        ".size raw_getppid,.-raw_getppid\n");
#else
__asm__(".text\n.p2align 4\n"
        ".globl raw_getppid\n.type raw_getppid,@function\n"
        "raw_getppid: mov $110,%eax\n syscall\n"
        ".globl after_syscall\nafter_syscall: ret\n"
        ".size raw_getppid,.-raw_getppid\n");
#endif

static volatile uintptr_t sigsys_call_address, sigsys_pc;
static volatile int sigsys_number, sigsys_code, sigsys_count;

static void on_sigsys(int signal_number, siginfo_t *information, void *context)
{
    (void)signal_number;
    ucontext_t *frame = context;
    sigsys_call_address = (uintptr_t)information->si_call_addr;
    sigsys_number = information->si_syscall;
    sigsys_code = information->si_code;
    sigsys_count++;
#if defined(__aarch64__)
    sigsys_pc = (uintptr_t)frame->uc_mcontext.pc;
    frame->uc_mcontext.regs[0] = 1234;
#else
    sigsys_pc = (uintptr_t)frame->uc_mcontext.gregs[REG_RIP];
    frame->uc_mcontext.gregs[REG_RAX] = 1234;
#endif
}

static int sigsys_case(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = on_sigsys;
    action.sa_flags = SA_SIGINFO;
    require(!sigaction(SIGSYS, &action, NULL));
    struct sock_filter filter[] = {
        BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, nr)),
        BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, SYS_getppid, 0, 1),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_TRAP),
        BPF_STMT(BPF_RET | BPF_K, SECCOMP_RET_ALLOW),
    };
    struct sock_fprog program = {sizeof(filter) / sizeof(filter[0]), filter};
    if (prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) ||
        prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &program))
        return 105;
    const int rounds = 20, bulk = 200;
    int bad = 0;
    for (int round = 0; round < rounds; round++) {
        long result = raw_getppid();
        /* si_code 1 is SYS_SECCOMP. */
        bad += result != 1234 || sigsys_code != 1 || sigsys_number != SYS_getppid ||
            sigsys_pc != (uintptr_t)after_syscall ||
            sigsys_call_address != (uintptr_t)after_syscall;
    }
    if (bad)
        fprintf(stderr, "sigsys bad=%d pc=%#lx call=%#lx want=%#lx\n", bad,
                (unsigned long)sigsys_pc, (unsigned long)sigsys_call_address,
                (unsigned long)(uintptr_t)after_syscall);
    /* The library's own syscall site is emulated just as well, in bulk. */
    long sum = 0;
    for (int round = 0; round < bulk; round++)
        sum += syscall(SYS_getppid);
    if (sum != 1234L * bulk || sigsys_count != rounds + bulk)
        bad++;
    return bad ? 106 : 0;
}

/* ---- pthread_atfork handlers around fork, with a thread contending for the
 * mutexes they take. */
static pthread_mutex_t atfork_lock[3] = {PTHREAD_MUTEX_INITIALIZER,
                                         PTHREAD_MUTEX_INITIALIZER,
                                         PTHREAD_MUTEX_INITIALIZER};
static char atfork_trace[32];
static int atfork_length;
static volatile uint32_t atfork_stop;

static void atfork_record(char letter)
{
    if (atfork_length < 31)
        atfork_trace[atfork_length++] = letter;
    atfork_trace[atfork_length] = 0;
}

#define ATFORK_SET(i) \
    static void atfork_prepare_##i(void) \
    { \
        atfork_record((char)('a' + (i))); \
        require(!pthread_mutex_lock(&atfork_lock[i])); \
    } \
    static void atfork_parent_##i(void) \
    { \
        atfork_record((char)('A' + (i))); \
        require(!pthread_mutex_unlock(&atfork_lock[i])); \
    } \
    static void atfork_child_##i(void) \
    { \
        atfork_record((char)('x' + (i))); \
        require(!pthread_mutex_unlock(&atfork_lock[i])); \
    }
ATFORK_SET(0)
ATFORK_SET(1)
ATFORK_SET(2)

static void *atfork_contender(void *argument)
{
    (void)argument;
    uint64_t state = 1;
    while (!__atomic_load_n(&atfork_stop, __ATOMIC_ACQUIRE)) {
        int which = (int)(state % 3);
        state = state * 6364136223846793005ull + 1;
        require(!pthread_mutex_lock(&atfork_lock[which]));
        require(!pthread_mutex_unlock(&atfork_lock[which]));
        /* One guest processor: the prepare handler needs its turn, and
         * nothing here depends on how long a turn takes. */
        sched_yield();
    }
    return NULL;
}

static void *atfork_lock_all(void *argument)
{
    (void)argument;
    for (int i = 0; i < 3; i++) {
        require(!pthread_mutex_lock(&atfork_lock[i]));
        require(!pthread_mutex_unlock(&atfork_lock[i]));
    }
    return (void *)1;
}

static int atfork_case(void)
{
    require(!pthread_atfork(atfork_prepare_0, atfork_parent_0, atfork_child_0) &&
            !pthread_atfork(atfork_prepare_1, atfork_parent_1, atfork_child_1) &&
            !pthread_atfork(atfork_prepare_2, atfork_parent_2, atfork_child_2));
    pthread_t contender;
    require(!pthread_create(&contender, NULL, atfork_contender, NULL));
    int bad = 0;
    for (int round = 0; round < 20; round++) {
        int pipes[2];
        require(!pipe(pipes));
        atfork_length = 0;
        atfork_trace[0] = 0;
        pid_t pid = fork();
        if (!pid) {
            require(!close(pipes[0]));
            int ok = 1;
            /* The handlers released every mutex, so this process takes
             * them all, in its first thread and in a new one. */
            for (int i = 0; i < 3; i++)
                ok &= !pthread_mutex_lock(&atfork_lock[i]) &&
                    !pthread_mutex_unlock(&atfork_lock[i]);
            pthread_t helper;
            void *result = NULL;
            ok &= !pthread_create(&helper, NULL, atfork_lock_all, NULL) &&
                !pthread_join(helper, &result) && result == (void *)1;
            char message[48];
            int length = snprintf(message, sizeof(message), "%s/%d", atfork_trace, ok);
            _exit(write_exact(pipes[1], message, (size_t)length + 1) ? 0 : 2);
        }
        require(pid > 0 && !close(pipes[1]));
        char parent_trace[32], child_trace[48] = {0};
        snprintf(parent_trace, sizeof(parent_trace), "%s", atfork_trace);
        ssize_t got = read(pipes[0], child_trace, sizeof(child_trace) - 1);
        int status = -1;
        require(waitpid(pid, &status, 0) == pid && !close(pipes[0]));
        if (got <= 0 || strcmp(parent_trace, "cbaABC") ||
            strcmp(child_trace, "cbaxyz/1") || !WIFEXITED(status) || WEXITSTATUS(status)) {
            if (bad < 3)
                fprintf(stderr, "atfork round %d parent=\"%s\" child=\"%s\" status=%#x\n",
                        round, parent_trace, child_trace, status);
            bad++;
        }
    }
    __atomic_store_n(&atfork_stop, 1, __ATOMIC_RELEASE);
    require(!pthread_join(contender, NULL));
    return bad ? 110 : 0;
}

/* ---- posix_spawn applies the attributes and file actions it was given. */
struct spawn_report {
    int mask_set, term_default, pgroup, session, closed, opened;
};

static int spawn_check(int fd)
{
    struct spawn_report report;
    sigset_t mask;
    struct sigaction term;
    memset(&report, 0, sizeof(report));
    require(!sigprocmask(SIG_BLOCK, NULL, &mask) && !sigaction(SIGTERM, NULL, &term));
    report.mask_set = sigismember(&mask, SIGUSR2);
    report.term_default = term.sa_handler == SIG_DFL;
    report.pgroup = getpgid(0) == getpid();
    report.session = getsid(0) == getpid();
    report.closed = fcntl(SPAWN_CLOSE, F_GETFD) < 0;
    report.opened = fcntl(SPAWN_OPEN, F_GETFD) >= 0;
    require(write_exact(fd, &report, sizeof(report)));
    return 0;
}

static int spawn_attributes(void)
{
    posix_spawnattr_t attributes;
    posix_spawn_file_actions_t actions;
    sigset_t mask, defaults;
    int pipes[2], null;
    require(signal(SIGTERM, SIG_IGN) != SIG_ERR && !pipe(pipes));
    require(!posix_spawnattr_init(&attributes) &&
            !posix_spawn_file_actions_init(&actions));
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR2);
    sigemptyset(&defaults);
    sigaddset(&defaults, SIGTERM);
    require(!posix_spawnattr_setsigmask(&attributes, &mask) &&
            !posix_spawnattr_setsigdefault(&attributes, &defaults) &&
            !posix_spawnattr_setflags(&attributes,
                                      POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETSIGDEF |
                                          POSIX_SPAWN_SETSID));
    null = open(SCRATCH, O_RDONLY);
    require(null >= 0 && dup2(null, SPAWN_CLOSE) == SPAWN_CLOSE && !close(null));
    require(!posix_spawn_file_actions_addclose(&actions, SPAWN_CLOSE) &&
            !posix_spawn_file_actions_addopen(&actions, SPAWN_OPEN, SCRATCH,
                                              O_RDONLY, 0));
    char fdtext[16];
    snprintf(fdtext, sizeof(fdtext), "%d", pipes[1]);
    char *arguments[] = {(char *)SELF, (char *)"spawncheck", fdtext, NULL};
    char *environment[] = {NULL};
    pid_t pid = -1;
    int rc = posix_spawn(&pid, SELF, &actions, &attributes, arguments, environment);
    require(!close(pipes[1]));
    posix_spawnattr_destroy(&attributes);
    posix_spawn_file_actions_destroy(&actions);
    if (rc)
        return 115;
    struct spawn_report report;
    memset(&report, 0, sizeof(report));
    int got = read_exact(pipes[0], &report, sizeof(report));
    int status = -1;
    require(waitpid(pid, &status, 0) == pid && !close(pipes[0]));
    if (!got || !report.mask_set || !report.term_default || !report.pgroup ||
        !report.session || !report.closed || !report.opened || !WIFEXITED(status) ||
        WEXITSTATUS(status))
        return 116;
    return 0;
}

static int fork_exec_exit_codes(void)
{
    int bad = 0;
    for (int round = 0; round < 16; round++) {
        char code[8];
        snprintf(code, sizeof(code), "%d", round);
        pid_t pid = fork();
        if (!pid) {
            char *arguments[] = {(char *)SELF, (char *)"exitwith", code, NULL};
            char *environment[] = {NULL};
            execve(SELF, arguments, environment);
            _exit(127);
        }
        int status = -1;
        bad += pid < 0 || waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
            WEXITSTATUS(status) != round;
    }
    return bad ? 120 : 0;
}

/* ===================================================================
 * Descriptors and asynchronous-I/O ownership.
 * =================================================================== */

static int rlimit_matches(rlim_t soft, rlim_t hard)
{
    struct rlimit library, kernel;
    if (getrlimit(RLIMIT_NOFILE, &library) ||
        syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, NULL, &kernel))
        return 0;
    return library.rlim_cur == soft && library.rlim_max == hard &&
        kernel.rlim_cur == soft && kernel.rlim_max == hard;
}

static int rlimit_helper(const char *soft, const char *hard)
{
    rlim_t want_soft = (rlim_t)strtoull(soft, NULL, 10);
    rlim_t want_hard = (rlim_t)strtoull(hard, NULL, 10);
    if (!rlimit_matches(want_soft, want_hard))
        return 121;
    return stats() == armed() ? 0 : 122;
}

static int rlimit_case(void)
{
    struct rlimit current;
    require(!getrlimit(RLIMIT_NOFILE, &current));
    if (current.rlim_cur < 64)
        return 125;
    if (!rlimit_matches(current.rlim_cur, current.rlim_max))
        return 126;
    struct rlimit halved = {.rlim_cur = current.rlim_cur / 2,
                            .rlim_max = current.rlim_max};
    if (syscall(SYS_setrlimit, RLIMIT_NOFILE, &halved) ||
        !rlimit_matches(halved.rlim_cur, current.rlim_max))
        return 127;
    struct rlimit quartered = {.rlim_cur = current.rlim_cur / 4,
                               .rlim_max = current.rlim_max},
                  previous;
    if (prlimit(0, RLIMIT_NOFILE, &quartered, &previous) ||
        previous.rlim_cur != halved.rlim_cur || previous.rlim_max != current.rlim_max ||
        !rlimit_matches(quartered.rlim_cur, current.rlim_max))
        return 128;
    char soft[32], hard[32];
    snprintf(soft, sizeof(soft), "%llu", (unsigned long long)quartered.rlim_cur);
    snprintf(hard, sizeof(hard), "%llu", (unsigned long long)current.rlim_max);
    pid_t pid = fork();
    if (!pid) {
        if (!rlimit_matches(quartered.rlim_cur, current.rlim_max))
            _exit(129);
        char *arguments[] = {(char *)SELF, (char *)"rlimit", soft, hard, NULL};
        char *environment[] = {NULL};
        execve(SELF, arguments, environment);
        _exit(130);
    }
    int status = -1;
    if (pid < 0 || waitpid(pid, &status, 0) != pid || !WIFEXITED(status) ||
        WEXITSTATUS(status))
        return 131;
    char *missing[] = {(char *)"missing", NULL};
    char *environment[] = {NULL};
    if (execve("/seedbox-no-such-executable", missing, environment) != -1 ||
        errno != ENOENT)
        return 132;
    if (!rlimit_matches(quartered.rlim_cur, current.rlim_max))
        return 133;
    return 0;
}

/* An existing signalfd keeps its flags and its delivery when the descriptor
 * limit drops below its own number and its mask is updated in place. */
static int signalfd_old_form;

static int signalfd_case(void)
{
    long number = SYS_signalfd4;
    if (signalfd_old_form) {
#ifdef SYS_signalfd
        number = SYS_signalfd;
#else
        /* No old signalfd in this architecture's UAPI; never report a pass. */
        return 135;
#endif
    }
    sigset_t wanted, blocked;
    sigemptyset(&wanted);
    sigaddset(&wanted, SIGUSR1);
    blocked = wanted;
    sigaddset(&blocked, SIGUSR2);
    require(!sigprocmask(SIG_BLOCK, &blocked, NULL));
    int low = signalfd(-1, &wanted, SFD_CLOEXEC | SFD_NONBLOCK);
    if (low < 0)
        return 136;
    int fd = fcntl(low, F_DUPFD_CLOEXEC, 50);
    if (fd < 50 || close(low))
        return 137;
    struct rlimit limit;
    require(!getrlimit(RLIMIT_NOFILE, &limit));
    limit.rlim_cur = 32;
    if (setrlimit(RLIMIT_NOFILE, &limit))
        return 138;
    /* Kernel signal masks are eight bytes, unlike sigset_t; the old form
     * takes three arguments and ignores a fourth. Zero flags on an update
     * must preserve the descriptor's CLOEXEC and NONBLOCK. */
    uint64_t kernel_set = (1ull << (SIGUSR1 - 1)) | (1ull << (SIGUSR2 - 1));
    long result = syscall(number, fd, &kernel_set, (long)8, (long)0);
    if (fcntl(fd, F_GETFD) != FD_CLOEXEC)
        return 139;
    if (!(fcntl(fd, F_GETFL) & O_NONBLOCK))
        return 140;
    if (result != fd)
        return 141;
    static const int signals[2] = {SIGUSR1, SIGUSR2};
    for (int i = 0; i < 2; i++) {
        struct signalfd_siginfo information;
        /* Both signals are blocked, so the send establishes pending state
         * and the read observes the delivery itself. */
        if (kill(getpid(), signals[i]))
            return 142;
        if (read(fd, &information, sizeof(information)) != (ssize_t)sizeof(information))
            return 143;
        if (information.ssi_signo != (unsigned)signals[i] ||
            information.ssi_pid != (unsigned)getpid())
            return 144;
    }
    if (fcntl(fd, F_GETFD) != FD_CLOEXEC || close(fd))
        return 145;
    return 0;
}

/* ---- SIGIO ownership. Exactly one thread is waiting for the signal at any
 * moment and the others keep it blocked, so which thread receives it is the
 * kernel's ownership decision and never a scheduling accident. */
#define SIO_SIG (SIGRTMIN + 7)
#define SIO_WORKERS 3

struct sio_worker {
    pthread_t thread;
    pid_t tid;
    volatile uint32_t go, done, ready;
    int quit;
    int signo, fd, band, code;
};

static struct sio_worker sio[SIO_WORKERS];

static void *sio_body(void *argument)
{
    struct sio_worker *worker = argument;
    sigset_t only;
    uint32_t seen = 0;
    sigemptyset(&only);
    sigaddset(&only, SIO_SIG);
    worker->tid = (pid_t)syscall(SYS_gettid);
    __atomic_store_n(&worker->ready, 1, __ATOMIC_RELEASE);
    futex_wake(&worker->ready);
    for (;;) {
        futex_wait_while(&worker->go, seen);
        seen = __atomic_load_n(&worker->go, __ATOMIC_ACQUIRE);
        if (worker->quit)
            break;
        siginfo_t information;
        memset(&information, 0, sizeof(information));
        int got = sigwaitinfo(&only, &information);
        worker->signo = got;
        worker->fd = information.si_fd;
        worker->band = (int)information.si_band;
        worker->code = information.si_code;
        __atomic_add_fetch(&worker->done, 1, __ATOMIC_RELEASE);
        futex_wake(&worker->done);
    }
    return NULL;
}

static int sio_own(int fd, int type, pid_t who, int asynchronous)
{
    struct f_owner_ex owner;
    memset(&owner, 0, sizeof(owner));
    owner.type = type;
    owner.pid = who;
    int flags = fcntl(fd, F_GETFL);
    if (flags < 0)
        return 0;
    if (asynchronous)
        flags |= O_ASYNC;
    else
        flags &= ~O_ASYNC;
    return !fcntl(fd, F_SETOWN_EX, &owner) && !fcntl(fd, F_SETSIG, SIO_SIG) &&
        !fcntl(fd, F_SETFL, flags);
}

static int sio_expect(struct sio_worker *worker, int fd)
{
    uint32_t before = __atomic_load_n(&worker->done, __ATOMIC_ACQUIRE);
    __atomic_add_fetch(&worker->go, 1, __ATOMIC_RELEASE);
    futex_wake(&worker->go);
    futex_wait_while(&worker->done, before);
    return worker->signo == SIO_SIG && worker->fd == fd &&
        worker->band == (POLLIN | POLLRDNORM) && worker->code == POLL_IN;
}

static int sio_case(void)
{
    sigset_t only;
    sigemptyset(&only);
    sigaddset(&only, SIO_SIG);
    require(!pthread_sigmask(SIG_BLOCK, &only, NULL));
    for (int k = 0; k < SIO_WORKERS; k++) {
        memset(&sio[k], 0, sizeof(sio[k]));
        require(!pthread_create(&sio[k].thread, NULL, sio_body, &sio[k]));
        futex_wait_while(&sio[k].ready, 0);
    }
    int pipes[2], pair[2], bad = 0, owners = 0, reused = 0;
    require(!pipe(pipes) && !socketpair(AF_UNIX, SOCK_STREAM, 0, pair));
    const int rounds = 3;
    for (int round = 0; round < rounds; round++) {
        char byte = 'x';
        /* A pipe owned by one thread, then a socket owned by another. */
        owners += sio_own(pipes[0], F_OWNER_TID, sio[0].tid, 1);
        require(write_exact(pipes[1], &byte, 1));
        bad += !sio_expect(&sio[0], pipes[0]);
        require(read_exact(pipes[0], &byte, 1));
        owners += sio_own(pair[0], F_OWNER_TID, sio[1].tid, 1);
        require(write_exact(pair[1], &byte, 1));
        bad += !sio_expect(&sio[1], pair[0]);
        require(read_exact(pair[0], &byte, 1));
        /* The same pipe, moved to a third thread. */
        owners += sio_own(pipes[0], F_OWNER_TID, sio[2].tid, 1);
        require(write_exact(pipes[1], &byte, 1));
        bad += !sio_expect(&sio[2], pipes[0]);
        require(read_exact(pipes[0], &byte, 1));
        /* Owned by the process: every worker keeps the signal blocked and is
         * parked, so this thread is the only one that can take it. */
        owners += sio_own(pipes[0], F_OWNER_PID, getpid(), 1);
        require(write_exact(pipes[1], &byte, 1));
        siginfo_t information;
        memset(&information, 0, sizeof(information));
        int got = sigwaitinfo(&only, &information);
        bad += got != SIO_SIG || information.si_fd != pipes[0] ||
            information.si_band != (POLLIN | POLLRDNORM) ||
            information.si_code != POLL_IN;
        require(read_exact(pipes[0], &byte, 1));
        /* Closed and reopened, so the numbers come back; ownership must
         * belong to the new descriptors, not to the numbers. */
        int old_pipes[2] = {pipes[0], pipes[1]}, old_pair[2] = {pair[0], pair[1]};
        require(!close(pipes[0]) && !close(pipes[1]) && !close(pair[0]) &&
                !close(pair[1]));
        require(!pipe(pipes) && !socketpair(AF_UNIX, SOCK_STREAM, 0, pair));
        reused += pipes[0] == old_pipes[0] && pipes[1] == old_pipes[1] &&
            pair[0] == old_pair[0] && pair[1] == old_pair[1];
        owners += sio_own(pipes[0], F_OWNER_TID, sio[1].tid, 1);
        require(write_exact(pipes[1], &byte, 1));
        bad += !sio_expect(&sio[1], pipes[0]);
        require(read_exact(pipes[0], &byte, 1));
        /* A descriptor whose O_ASYNC is cleared generates nothing. The
         * kernel would have queued the signal inside the write below, so a
         * zero timeout afterwards reports state, not elapsed time. */
        owners += sio_own(pair[0], F_OWNER_TID, sio[0].tid, 0);
        require(write_exact(pair[1], &byte, 1));
        struct timespec zero = {0, 0};
        memset(&information, 0, sizeof(information));
        bad += sigtimedwait(&only, &information, &zero) >= 0 || errno != EAGAIN;
        require(read_exact(pair[0], &byte, 1));
    }
    for (int k = 0; k < SIO_WORKERS; k++) {
        sio[k].quit = 1;
        __atomic_add_fetch(&sio[k].go, 1, __ATOMIC_RELEASE);
        futex_wake(&sio[k].go);
        require(!pthread_join(sio[k].thread, NULL));
    }
    require(!close(pipes[0]) && !close(pipes[1]) && !close(pair[0]) && !close(pair[1]));
    require(!pthread_sigmask(SIG_UNBLOCK, &only, NULL));
    if (bad || owners != 6 * rounds || reused != rounds)
        fprintf(stderr, "sigio bad=%d owners=%d/%d reused=%d/%d\n", bad, owners,
                6 * rounds, reused, rounds);
    return bad || owners != 6 * rounds || reused != rounds ? 150 : 0;
}

/* =================================================================== */

static void executions(void)
{
    check("ignored dispositions survive exec and handled ones reset",
          !in_child(exec_dispositions));
    exec_shapes();
    for (close_range_cloexec = 0; close_range_cloexec < 2; close_range_cloexec++)
        check(close_range_cloexec ? "close_range with CLOEXEC, then ordinary work"
                                  : "close_range, then ordinary work",
              !offered.close_range || !in_child(close_range_case));
    exec_signal_state(0);
    exec_signal_state(1);
    static_pie();
    caches();
}

static void lifecycle(void)
{
    check("a pidfd signals, polls and reports its process",
          !offered.pidfd || !in_child(pidfd_case));
    check("MADV_WIPEONFORK clears the child's copy",
          !offered.wipeonfork || !in_child(wipeonfork_case));
    check("thread-local destructors on return, exit and cancellation",
          !in_child(tls_destructors));
    check("cancelling a blocked thread runs its cleanup once",
          !in_child(cancel_case));
    check("process exit while threads are being created",
          !exit_during_clone_rounds());
    for (sigchld_mode = 0; sigchld_mode < 3; sigchld_mode++) {
        static const char *const name[] = {"SIGCHLD ignored reaps children",
                                           "SA_NOCLDWAIT reaps children",
                                           "SA_NOCLDSTOP sends nothing at a stop"};
        check(name[sigchld_mode], !in_child(sigchld_case));
    }
    check("a seccomp SIGSYS names the application's own syscall site",
          !offered.seccomp || !in_child(sigsys_case));
    check("pthread_atfork handlers run in order around fork", !in_child(atfork_case));
    check("posix_spawn applies its attributes and file actions",
          !in_child(spawn_attributes));
    check("fork and exec round-trip every exit code", !in_child(fork_exec_exit_codes));
}

static void descriptors(void)
{
    check("RLIMIT_NOFILE is kernel-visible across fork and exec",
          !in_child(rlimit_case));
    for (signalfd_old_form = 0; signalfd_old_form < 2; signalfd_old_form++) {
        const char *what = signalfd_old_form
            ? "the old signalfd form updates an existing descriptor"
            : "signalfd4 updates an existing descriptor under a lower limit";
        check(what, (signalfd_old_form && !offered.signalfd_old) ||
                        !in_child(signalfd_case));
    }
    check("SIGIO ownership follows threads, the process and reused numbers",
          !in_child(sio_case));
}

/* The scratch file and the script interpreter line the cases need. */
static void prepare_files(void)
{
    static const char line[] = "#!" SELF " execscript\n";
    int fd = open(SCRATCH, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    require(fd >= 0 && write_exact(fd, "scratch\n", 8) && !close(fd));
    fd = open(SCRIPT, O_WRONLY | O_CREAT | O_TRUNC, 0755);
    if (fd < 0) {
        offered.script = 0;
        return;
    }
    offered.script = write_exact(fd, line, sizeof(line) - 1) && !close(fd);
    if (!offered.script)
        return;
    /* Confirm this kernel runs an interpreter line at all. */
    pid_t pid = fork();
    require(pid >= 0);
    if (!pid) {
        char *arguments[] = {(char *)SCRIPT, (char *)"probe", NULL};
        char *environment[] = {NULL};
        execve(SCRIPT, arguments, environment);
        _exit(1);
    }
    int status = -1;
    require(waitpid(pid, &status, 0) == pid);
    offered.script = WIFEXITED(status) && !WEXITSTATUS(status);
}

int main(int argc, char **argv)
{
    setbuf(stdout, NULL);
    /* Helper images this fixture execs. Each reads its own period, so none
     * of them has to be told whether it is translated. */
    if (argc >= 2) {
        if (!strcmp(argv[1], "exitwith") && argc == 3)
            return atoi(argv[2]);
        if (!strcmp(argv[1], "dispositions") && argc == 3)
            return dispositions_helper(atoi(argv[2]));
        if (!strcmp(argv[1], "execinfo") && argc == 5)
            return exec_helper(atoi(argv[2]), atol(argv[3]), strtoull(argv[4], NULL, 10));
        if (!strcmp(argv[1], "execscript") && argc >= 3) {
            if (argc == 4 && !strcmp(argv[3], "probe"))
                return 0;
            if (argc == 6)
                return exec_helper(atoi(argv[3]), atol(argv[4]),
                                   strtoull(argv[5], NULL, 10));
            return 2;
        }
        if (!strcmp(argv[1], "execsig") && argc == 5)
            return es_helper(atoi(argv[2]), atoi(argv[3]), atoi(argv[4]));
        if (!strcmp(argv[1], "spawncheck") && argc == 3)
            return spawn_check(atoi(argv[2]));
        if (!strcmp(argv[1], "rlimit") && argc == 4)
            return rlimit_helper(argv[2], argv[3]);
        if (!strcmp(argv[1], "pie") && argc == 4) {
            if (!strcmp(argv[2], "start"))
                return pie_start(atoi(argv[3]));
            return pie_pass(atoi(argv[2]), atoi(argv[3]));
        }
        return 2;
    }

    int active = armed();
    require(stats() == active);
    uint64_t compiled = stats_values[STAT_COMPILED], debits = stats_values[STAT_DEBITS];
    require(!active || (compiled && debits));
    require(!sem_init(&park_started, 0, 0));
    detect_facilities();
    prepare_files();
    puts("DYNAMIC READY");

    clones();
    executions();
    lifecycle();
    descriptors();

    require(stats() == active);
    /* The counter oracle: an unarmed run would pass every check above. */
    require(!active ||
            (stats_values[STAT_COMPILED] > compiled && stats_values[STAT_DEBITS] > debits));
    printf("DYNAMIC PROCESSES FACILITIES clone3=%d pidfd=%d memfd=%d wipeonfork=%d "
           "close_range=%d seccomp=%d script=%d staticpie=%d signalfd_old=%d "
           "vfork_call=%d\n",
           offered.clone3, offered.pidfd, offered.memfd, offered.wipeonfork,
           offered.close_range, offered.seccomp, offered.script, offered.staticpie,
           offered.signalfd_old, offered.vfork_call);
    printf("DYNAMIC PROCESSES CLONE3 %s\n",
           offered.clone3 ? clone3_letters : "unavailable");
    if (failures) {
        fprintf(stderr, "PROCESSES failures=%d of %d (work %llu)\n", failures, checks,
                (unsigned long long)work_result);
        return 86;
    }
    printf("DYNAMIC PROCESSES %d checks\n", checks);
    return 0;
}
