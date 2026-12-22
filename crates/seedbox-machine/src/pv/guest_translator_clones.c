/* Which tasks share a translation cache, and what a refused creation leaves.
 *
 * A task that shares its creator's address space shares its cache; one with
 * an address space of its own builds a new cache on its first return to user
 * mode. Both are judged by the statistics prctl, whose compilation count
 * belongs to the cache: a sharer continues its creator's count and the
 * creator then sees the sharer's, while a fork child starts far below it.
 * A sharer's exit or death, and the exit of the thread that built the cache,
 * must leave it to the tasks still using it.
 *
 * Linux can refuse a creation before it copies the task, after the copy but
 * before copy_thread, or after copy_thread, and frees a half-made task in the
 * last two. The ARM64 glue counts references to the translator's own file in
 * the task, so either state could put back one it never took. Each is refused
 * more times than this guest holds references, and then a fork child must
 * still map a translator and build a cache with it. Such a mistake shows up
 * most reliably in the sanitizer kernel. AMD64 keeps no such file; there the
 * same calls check that a freed task takes no cache with it.
 *
 * The raw children run on their parent's thread-local area. That is safe
 * because the parent does nothing but wait for them. */
#define _GNU_SOURCE
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/wait.h>
#define SB_FIXTURE "CLONES"
#include "guest_translator_support.h"

/* Older headers omit it. */
#ifndef CLONE_CLEAR_SIGHAND
#define CLONE_CLEAR_SIGHAND 0x100000000ULL
#endif

#define STACK_BYTES (1 << 16)
#define THREAD_FLAGS (CLONE_VM | CLONE_SIGHAND | CLONE_THREAD)

static int in_child(int (*body)(void))
{
    int status = -1;
    pid_t pid = fork();
    require(pid >= 0);
    if (!pid)
        _exit(body());
    require(waitpid(pid, &status, 0) == pid);
    return status;
}

/* Rewrites and calls one function, so every round compiles a new block. */
static int rewrite_rounds(int rounds)
{
    int good = 0;
    unsigned char *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE | PROT_EXEC,
                               MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(page != MAP_FAILED);
    for (int i = 0; i < rounds; i++) {
#if defined(__aarch64__)
        /* movz w0, #i; ret */
        uint32_t code[2] = {0x52800000u | (uint32_t)i << 5, 0xd65f03c0u};
        memcpy(page, code, sizeof(code));
        __builtin___clear_cache((char *)page, (char *)page + sizeof(code));
#else
        /* mov $i,%eax; ret */
        page[0] = 0xb8;
        memcpy(page + 1, &i, sizeof(i));
        page[5] = 0xc3;
#endif
        good += ((int (*)(void))(void *)page)() == i;
    }
    require(!munmap(page, 4096));
    return good == rounds;
}

/* True when this image has a cache of its own: one whose count is below its
 * predecessor's and grows as it compiles. */
static int own_cache(uint64_t predecessor)
{
    int active = armed();
    if (stats() != active)
        return 0;
    uint64_t first = counters.compiled;
    if (!rewrite_rounds(16) || stats() != active)
        return 0;
    if (active && (!first || first >= predecessor || counters.compiled <= first)) {
        fprintf(stderr, "cache count %llu then %llu, predecessor %llu\n",
                (unsigned long long)first, (unsigned long long)counters.compiled,
                (unsigned long long)predecessor);
        return 0;
    }
    return 1;
}

/* ---- What any process must still be able to do: start a thread, recompile
 * rewritten code beside it, and fork a child that builds its own cache. */
static volatile uint32_t parked, release;

static void *park(void *argument)
{
    __atomic_store_n(&parked, 1, __ATOMIC_RELEASE);
    futex_wake(&parked);
    futex_wait_while(&release, 0);
    return argument;
}

static uint64_t fork_predecessor;

static int fork_child(void)
{
    return !own_cache(fork_predecessor);
}

static int still_works(void)
{
    pthread_t thread;
    parked = release = 0;
    require(!pthread_create(&thread, NULL, park, NULL));
    futex_wait_while(&parked, 0);
    int ok = rewrite_rounds(100);
    fork_predecessor = counter().compiled;
    ok &= !in_child(fork_child);
    __atomic_store_n(&release, 1, __ATOMIC_RELEASE);
    futex_wake(&release);
    require(!pthread_join(thread, NULL));
    return ok && counter().compiled >= fork_predecessor;
}

/* ---- Raw clone, so the flags are exactly the ones under test. The child
 * runs `entry` on its own stack and exits with what it returns. */
#if defined(__aarch64__)
static long raw_clone(unsigned long flags, void *stack_top, int *tid, long (*entry)(void))
{
    register unsigned long x0 __asm__("x0") = flags;
    register void *x1 __asm__("x1") = stack_top;
    register int *x2 __asm__("x2") = tid;
    register unsigned long x3 __asm__("x3") = 0;
    register int *x4 __asm__("x4") = tid;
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
long raw_clone(unsigned long flags, void *stack_top, int *tid, long (*entry)(void));
__asm__(".text\n.p2align 4\n.type raw_clone,@function\n"
        "raw_clone:\n"
        " mov %rcx,%r9\n"  /* entry */
        " mov %rdx,%r10\n" /* child tid */
        " xor %r8d,%r8d\n"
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

/* Linux clears this word and wakes it when the task exits, after the glue has
 * released the task's use of the cache. The wake is not a private one. */
static void wait_for_exit(int *tid)
{
    int live;
    while ((live = __atomic_load_n(tid, __ATOMIC_ACQUIRE)))
        syscall(SYS_futex, tid, FUTEX_WAIT, live, NULL, NULL, 0);
}

static char raw_stack[STACK_BYTES] __attribute__((aligned(16)));
static struct stats raw_seen;
static int raw_armed;

static long child_stats(void)
{
    raw_armed = !prctl(SB_FIXTURE_STATS, &raw_seen, sizeof(raw_seen), 0, 0);
    return 7;
}

/* An unmapped address the compiler cannot fold into a known object. */
static volatile uintptr_t fault_address = 8;

static long child_fault(void)
{
    child_stats();
    *(volatile int *)fault_address = 1;
    return 0;
}

/* One raw child in this address space, and whether it shared this cache.
 * `status` is its expected wait status, without the core dump flag; a thread
 * has none. */
static int shares(unsigned long flags, long (*entry)(void), int status)
{
    static int tid;
    int got = 0;
    uint64_t before = counter().compiled;
    memset(&raw_seen, 0, sizeof(raw_seen));
    long rc = raw_clone(flags, raw_stack + STACK_BYTES, &tid, entry);
    if (rc <= 0) {
        fprintf(stderr, "raw clone %#lx returned %ld\n", flags, rc);
        return 0;
    }
    if (flags & CLONE_THREAD)
        wait_for_exit(&tid);
    else
        require(waitpid((pid_t)rc, &got, 0) == (pid_t)rc);
    uint64_t after = counter().compiled;
    if ((got & ~0x80) != status || raw_armed != sb_active || raw_seen.compiled < before ||
        after < raw_seen.compiled) {
        fprintf(stderr, "raw clone %#lx status=%#x cache count %llu, %llu, %llu\n", flags,
                got, (unsigned long long)before, (unsigned long long)raw_seen.compiled,
                (unsigned long long)after);
        return 0;
    }
    return 1;
}

/* The library's vfork, whose child runs on the caller's own stack. */
static pid_t __attribute__((noinline)) vfork_and_exit(int code)
{
    pid_t pid = vfork();
    if (!pid)
        _exit(code);
    return pid;
}

static int vforks(void)
{
    int good = 0;
    for (int round = 0; round < 4; round++) {
        int status = -1;
        pid_t pid = vfork_and_exit(3);
        require(pid > 0 && waitpid(pid, &status, 0) == pid);
        good += WIFEXITED(status) && WEXITSTATUS(status) == 3;
    }
    return good == 4;
}

/* ---- The thread that built the cache exits first. */
static int creator_tid;
static uint64_t creator_compiled;

static void *survivor(void *argument)
{
    wait_for_exit(&creator_tid);
    int ok = rewrite_rounds(16) && counter().compiled >= creator_compiled;
    _exit(ok ? 0 : 1);
    return argument;
}

static int creator_exits(void)
{
    pthread_t thread;
    creator_tid = (int)syscall(SYS_set_tid_address, &creator_tid);
    creator_compiled = counter().compiled;
    require(!pthread_create(&thread, NULL, survivor, NULL));
    syscall(SYS_exit, 0);
    return 1;
}

/* ---- Creations Linux refuses. */
struct clone3_args {
    uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls,
        set_tid, set_tid_size, cgroup;
};

#define REFUSALS 64

/* True when every one of `rounds` creations was refused with `error`. */
static int refused(uint64_t flags, uint64_t exit_signal, int *set_tid, int error, int rounds)
{
    struct clone3_args arguments = {
        .flags = flags,
        .exit_signal = exit_signal,
        .stack = flags & CLONE_VM ? (uintptr_t)raw_stack : 0,
        .stack_size = flags & CLONE_VM ? STACK_BYTES : 0,
        .set_tid = (uintptr_t)set_tid,
        .set_tid_size = set_tid != NULL,
    };
    for (int round = 0; round < rounds; round++) {
        errno = 0;
        long rc = syscall(SYS_clone3, &arguments, sizeof(arguments));
        if (!rc)
            _exit(99);
        if (rc != -1 || errno != error) {
            fprintf(stderr, "clone3 %#llx round %d returned %ld errno=%d\n",
                    (unsigned long long)flags, round, rc, errno);
            return 0;
        }
    }
    return 1;
}

/* An ordinary user at its process limit: the task is copied and freed again
 * without reaching copy_thread. */
static int at_process_limit(void)
{
    const struct rlimit one = {1, 1};
    require(!setrlimit(RLIMIT_NPROC, &one) && !setuid(4242));
    return !(refused(0, SIGCHLD, NULL, EAGAIN, REFUSALS) &&
             refused(THREAD_FLAGS, 0, NULL, EAGAIN, REFUSALS));
}

static void refusals(void)
{
    /* Allocating a taken identifier fails after copy_thread. */
    static int taken = 1;
    check("clone3 refuses CLONE_CLEAR_SIGHAND in a shared handler table",
          refused(CLONE_VM | CLONE_SIGHAND | CLONE_CLEAR_SIGHAND, SIGCHLD, NULL, EINVAL, 1));
    check("a refused CLONE_VM process leaves the process working", still_works());
    check("clone3 refuses a thread with an exit signal",
          refused(THREAD_FLAGS, SIGCHLD, NULL, EINVAL, 1));
    check("a refused thread leaves the process working", still_works());
    check("creations are refused at the process limit", !in_child(at_process_limit));
    check("refusals before copy_thread leave the process working", still_works());
    check("process creations are refused a taken identifier",
          refused(0, SIGCHLD, &taken, EEXIST, REFUSALS));
    check("thread creations are refused a taken identifier",
          refused(THREAD_FLAGS, 0, &taken, EEXIST, REFUSALS));
    check("refusals after copy_thread leave the process working", still_works());
}

int main(void)
{
    sb_begin();
    check("a raw thread shares the cache",
          shares(THREAD_FLAGS | CLONE_FS | CLONE_FILES | CLONE_SYSVSEM |
                     CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID,
                 child_stats, 0));
    check("a CLONE_VM process shares the cache",
          shares(CLONE_VM | SIGCHLD, child_stats, 7 << 8));
    check("a CLONE_VM and CLONE_VFORK process shares the cache",
          shares(CLONE_VM | CLONE_VFORK | SIGCHLD, child_stats, 7 << 8));
    check("a sharing process that dies of a fault leaves the cache",
          shares(CLONE_VM | CLONE_VFORK | SIGCHLD, child_fault, SIGSEGV));
    check("vfork children exit", vforks());
    check("the cache outlives the thread that built it", !in_child(creator_exits));
    check("a process whose sharers have gone still works", still_works());
    refusals();
    return sb_end();
}
