/* pid 1, pid namespaces, and the rollback of a refused process creation.
 *
 * Linux gives the first process in a pid namespace init semantics, and the
 * translator must not change them. A signal with the default disposition
 * that a process sends a namespace init -- one it raises at itself, one an
 * ancestor namespace sends, and SIGKILL from inside the namespace -- is
 * discarded and the init runs on; a signal it has a handler for is
 * delivered to that handler; only SIGKILL from an ancestor namespace ends
 * it; and a genuine synchronous fault is fatal and reaches the parent
 * namespace as that fault's own signal.
 *
 * The last part is the one a translator can get wrong. It rewrites the
 * instruction stream and takes traps of its own, so a real undefined
 * instruction, a real breakpoint and a real inaccessible instruction fetch
 * must still arrive as SIGILL, SIGTRAP and SIGSEGV with the status the
 * parent namespace reads -- never as the runtime's own trap, and never
 * blurred into "a signal some process sent", which an init discards. Every
 * row runs again in an ordinary process as the control, where the same
 * raise() that PID 1 discards is fatal.
 *
 * PID 1 here is the init of a pid namespace the fixture creates, not the
 * guest's own init. The supervisor that launches every dynamic fixture is
 * the guest's PID 1 and arms the child it execs, so a fixture is always a
 * child of it; and the fatal rows need a parent in an ancestor namespace to
 * read the exit status, which the guest's real init cannot have -- killing
 * it panics the kernel instead. A namespace's first process gets exactly
 * the semantics under test, at creation, before it runs an instruction.
 *
 * The namespace rows beyond signals: an init reaps the children it made and
 * the orphans Linux reparents to it, and once it has exited the namespace
 * is dying, so its remaining processes are killed and a further fork into
 * it fails with ENOMEM. Several rounds, each in a namespace of its own.
 *
 * The creation rows: a process, a thread and a clone3 argument table that
 * the kernel refuses for want of capacity must each fail with EAGAIN,
 * leave nothing behind, and succeed again once capacity is free. The
 * original attributed EAGAIN to a cgroup-v2 pids.max it owned. This guest
 * kernel is built from allnoconfig and has no CONFIG_CGROUPS -- the
 * facilities line reports cgroups=0, probed through the mount table, which
 * is the only thing that answers the question -- so the substitute the port
 * plan names stands in: RLIMIT_NPROC, which the kernel enforces for a
 * non-root uid holding neither CAP_SYS_RESOURCE nor CAP_SYS_ADMIN, reached
 * here with setuid. It is the same -EAGAIN out of the same copy_process
 * rollback, so the application-visible contract is unchanged; only the
 * attribution receipt, which was the launcher's, is gone. A sibling thread
 * rewrites and calls a page of its own throughout the refusals, so a
 * rollback that disturbed the shared translation cache would show up as a
 * wrong result or a cache that stopped compiling.
 *
 * The fixture checks itself and prints only the facilities this kernel
 * offers, the namespace round's own numbers and a check count, so the same
 * binary at period 0 (no translation), period 1 and period 97 must print
 * identical bytes; the readiness marker precedes the metered work for the
 * host's mid-run checkpoint. A facility the kernel does not offer is a
 * named skip on the facilities line, never a silent pass. The statistics
 * prctl is the counter oracle: it must refuse an untranslated run and
 * report growing compiled blocks and debits in a translated one.
 *
 * Nothing is paced or timed. Readiness, ordering and completion come from
 * pipes, futexes, a parent-death signal and wait status only. The capacity
 * an exited task held returns when the kernel frees its task structure,
 * which happens after a grace period rather than inside wait or join, so
 * the recovery rows retry until the kernel grants the creation: they wait
 * for that positive answer, not for an interval, and the loop is bounded so
 * a defect reports instead of running on.
 *
 * Deliberately not here: which PC and address a fault reports, which
 * belongs to the fault family; the clone flag matrix, exec and descriptor
 * ownership, which belong to the process family; and setns into a pid
 * namespace, which needs a mounted procfs for no contract the rows above
 * do not already establish. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/futex.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/wait.h>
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

/* Older headers omit this; the number is the same on both architectures. */
#ifndef SYS_clone3
#define SYS_clone3 435
#endif

#define COUNT(array) ((int)(sizeof(array) / sizeof(*(array))))

/* Verdicts, in a page every process of every namespace shares, so a check
 * a namespace's init makes is counted once in the fixture's own total
 * instead of being squeezed into an exit status. */
static struct shared {
    int checks, failures;
    /* The round in progress, and the first round as the report prints it. */
    struct round {
        int init_pid, init_ppid, child_status, orphan_parent, reaped, status_sum,
            init_exit, fork_errno;
    } round, first;
    int good_rounds;
} *shared;

static void check(const char *what, int ok)
{
    __atomic_fetch_add(&shared->checks, 1, __ATOMIC_RELAXED);
    if (!ok) {
        fprintf(stderr, "PID1 FAIL %s\n", what);
        __atomic_fetch_add(&shared->failures, 1, __ATOMIC_RELAXED);
    }
}

/* A broken prerequisite of the fixture, not a translator result. */
#define require(test) do { if (!(test)) { \
    fprintf(stderr, "pid1 prerequisite at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

static uint64_t stats_values[SB_STATS_BYTES / 8];
static int stats(void)
{
    int rc = prctl(SB_STATS, stats_values, sizeof(stats_values), 0, 0);
    require(!rc || errno == EINVAL);
    return !rc;
}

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

/* ---- Code of this image's own. One call and return an iteration, in a
 * function the compiler may not fold away, so a translated run charges at
 * least one logical block per iteration and the host has a span of metered
 * work to restore into. The total is the closed form the check compares
 * against: 3*n*(n-1)/2 + n. */
#define METERED_ROUNDS 20000
#define METERED_TOTAL 599990000ull

static uint64_t __attribute__((noinline)) step(uint64_t value)
{
    return value * 3 + 1;
}

static uint64_t metered(uint64_t rounds)
{
    uint64_t total = 0;
    for (uint64_t i = 0; i < rounds; i++)
        total += step(i);
    return total;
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

static int read_byte(int fd)
{
    char byte = 0;
    ssize_t got;
    while ((got = read(fd, &byte, 1)) < 0 && errno == EINTR) {
    }
    return got == 1;
}

static int write_byte(int fd)
{
    return write(fd, "x", 1) == 1;
}

/* Run one case in a child process, so the namespaces, dispositions and
 * resource limits it installs belong to that process alone. A zero exit is
 * the case's verdict; a fatal signal is reported as the shell reports it,
 * because the status the parent namespace reads is itself the oracle. */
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

/* ---- A page a thread rewrites and calls, so the shared translation cache
 * turns over while the kernel is refusing creations. */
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

static volatile uint32_t rewrite_rounds, rewrite_stop, rewrite_bad;

static void *rewriter(void *unused)
{
    (void)unused;
    uint32_t *page = code_page();
    require(page);
    while (!__atomic_load_n(&rewrite_stop, __ATOMIC_ACQUIRE)) {
        uint32_t round = __atomic_load_n(&rewrite_rounds, __ATOMIC_RELAXED);
        int want = (int)(round & 0xfff);
        if (emit_and_call(page, want) != want)
            __atomic_fetch_add(&rewrite_bad, 1, __ATOMIC_RELEASE);
        __atomic_store_n(&rewrite_rounds, round + 1, __ATOMIC_RELEASE);
        futex_wake(&rewrite_rounds);
        /* One guest CPU and simulated time: a userspace loop that never
         * enters the kernel lets nothing else run and advances no time. */
        sched_yield();
    }
    require(!munmap(page, 4096));
    return NULL;
}

/* Wait until the sibling has rewritten and run its page at least once more. */
static void rewrote_again(void)
{
    futex_wait_while(&rewrite_rounds, __atomic_load_n(&rewrite_rounds, __ATOMIC_ACQUIRE));
}

static volatile uint32_t park_release, park_entered;

static void *parked(void *unused)
{
    (void)unused;
    __atomic_store_n(&park_entered, 1, __ATOMIC_RELEASE);
    futex_wake(&park_entered);
    futex_wait_while(&park_release, 0);
    return NULL;
}

static void *echo(void *argument)
{
    return argument;
}

/* ===================================================================
 * Facilities. A kernel that does not offer one names it on the report
 * line instead of passing its cases silently.
 * =================================================================== */
static struct {
    int pidns, userns, cgroups, clone3, nproc;
} offered;

static int probe_pidns(void)
{
    return unshare(CLONE_NEWPID) ? 1 : 0;
}

static int probe_userns(void)
{
    return unshare(CLONE_NEWUSER) ? 1 : 0;
}

/* Whether this kernel has cgroups at all, which is what makes RLIMIT_NPROC
 * the substitute for the original's pids.max. CLONE_NEWCGROUP is no use for
 * the question -- without CONFIG_CGROUPS Linux takes the flag and does
 * nothing -- but the mount table is: the kernel looks a filesystem type up
 * before it looks at the mount point, so a kernel that knows no cgroup2
 * answers ENODEV, while one that does gets as far as refusing a mount point
 * that is not a directory. Neither mounts anything or creates anything. */
static int probe_cgroups(void)
{
    require(mount("none", "/settings", "cgroup2", 0, NULL) < 0);
    return errno != ENODEV;
}

struct clone3_args {
    uint64_t flags, pidfd, child_tid, parent_tid, exit_signal, stack, stack_size,
        tls, set_tid, set_tid_size, cgroup;
};

static long clone3_child(struct clone3_args *arguments)
{
    long rc = syscall(SYS_clone3, arguments, sizeof(*arguments));
    return rc < 0 ? -errno : rc;
}

static int probe_clone3(void)
{
    /* An argument table the kernel must reject, so the probe creates
     * nothing: a child cannot carry both an exit signal and a thread. */
    struct clone3_args arguments = {.flags = CLONE_THREAD, .exit_signal = SIGCHLD};
    long rc = clone3_child(&arguments);
    require(rc < 0);
    return rc != -ENOSYS;
}

/* ===================================================================
 * Init signal semantics.
 * =================================================================== */

/* The init publishes readiness here and waits for a release, so a row can
 * send it a signal from the parent namespace at a known point. */
static int ready[2], gate[2];

static volatile sig_atomic_t caught_signal, caught_count;

static void catcher(int sig)
{
    caught_signal = sig;
    caught_count++;
}

/* Default-disposition signals a process sends to a namespace init are
 * discarded, itself included, and SIGKILL from inside the namespace with
 * it. Each of these would end an ordinary process. */
static int init_discards_sent_signals(void)
{
    static const int sent[] = {SIGSEGV, SIGILL, SIGTRAP, SIGTERM, SIGKILL};
    check("the namespace's first process is its PID 1", getpid() == 1);
    for (int i = 0; i < COUNT(sent); i++) {
        /* SIGKILL's disposition is the default and cannot be set. */
        require(sent[i] == SIGKILL || signal(sent[i], SIG_DFL) != SIG_ERR);
        require(!raise(sent[i]) && !kill(1, sent[i]));
    }
    return 41;
}

/* A handler PID 1 installs receives both a signal it raises at itself and
 * one the parent namespace sends while it is blocked in a system call. */
static int init_delivers_to_handler(void)
{
    struct sigaction action = {.sa_handler = catcher};
    require(!sigemptyset(&action.sa_mask));
    /* No SA_RESTART: the blocking read below must return once the handler
     * has run, rather than be restarted into another wait. */
    require(!sigaction(SIGUSR1, &action, NULL));
    require(!raise(SIGUSR1));
    check("PID 1 handles a signal it raised", caught_count == 1);
    require(write_byte(ready[1]));
    char byte;
    require(read(gate[0], &byte, 1) < 0 && errno == EINTR);
    return caught_count == 2 && caught_signal == SIGUSR1 ? 42 : 43;
}

static void send_usr1(pid_t init)
{
    require(read_byte(ready[0]));
    require(!kill(init, SIGUSR1));
}

/* SIGTERM from the parent namespace is discarded as well; SIGKILL from
 * there is the one signal that ends a namespace init. */
static int init_waits_for_the_outside(void)
{
    require(write_byte(ready[1]));
    require(read_byte(gate[0]));
    /* Still running, so the SIGTERM was discarded. */
    require(write_byte(ready[1]));
    require(read_byte(gate[0]));
    return 44;
}

static void term_then_kill(pid_t init)
{
    require(read_byte(ready[0]));
    require(!kill(init, SIGTERM));
    require(write_byte(gate[1]) && read_byte(ready[0]));
    require(!kill(init, SIGKILL));
}

/* ---- Genuine synchronous faults. Each is the real instruction, not a
 * signal sent, and must be fatal with its own signal wherever it runs. */
static int fault_segv(void)
{
    void *page = mmap(NULL, 4096, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(page != MAP_FAILED);
    ((void (*)(void))(void *)page)();
    return 45;
}

static int fault_ill(void)
{
#if defined(__aarch64__)
    __asm__ volatile(".inst 0x00000000");
#else
    __asm__ volatile("ud2");
#endif
    return 46;
}

static int fault_trap(void)
{
#if defined(__aarch64__)
    __asm__ volatile("brk #0");
#else
    __asm__ volatile("int3");
#endif
    return 47;
}

/* The control for the discarded-signal row: the same raise() in an
 * ordinary process. */
static int raised;

static int raise_default(void)
{
    require(signal(raised, SIG_DFL) != SIG_ERR);
    require(!raise(raised));
    return 48;
}

/* Run `body` as PID 1 of a fresh pid namespace and report what the parent
 * namespace reads: its exit status, or 128 plus the signal that ended it.
 * `outer` runs in the parent namespace once the init has published
 * readiness. unshare moves this process's children rather than the process
 * itself, so the first child created afterwards is the namespace's init. */
static int namespace_flags;
static int (*namespace_body)(void);
static void (*namespace_outer)(pid_t);

static int namespace_launch(void)
{
    require(!pipe(ready) && !pipe(gate));
    if (unshare(CLONE_NEWPID | namespace_flags))
        return 70;
    pid_t init = fork();
    require(init >= 0);
    if (!init)
        _exit(namespace_body());
    if (namespace_outer)
        namespace_outer(init);
    int status = -1;
    require(waitpid(init, &status, 0) == init);
    if (WIFEXITED(status))
        return WEXITSTATUS(status);
    return 128 + (WIFSIGNALED(status) ? WTERMSIG(status) : 0);
}

static int as_namespace_init(int flags, int (*body)(void), void (*outer)(pid_t))
{
    namespace_flags = flags;
    namespace_body = body;
    namespace_outer = outer;
    return in_child(namespace_launch);
}

static void init_signals(void)
{
    static const struct {
        const char *name;
        int (*body)(void);
        int signal;
    } fatal[] = {
        {"an inaccessible instruction fetch", fault_segv, SIGSEGV},
        {"an undefined instruction", fault_ill, SIGILL},
        {"a breakpoint", fault_trap, SIGTRAP},
    };
    static const int raises[] = {SIGSEGV, SIGILL, SIGTRAP};
    char what[96];

    check("PID 1 discards the default-disposition signals sent to it",
          as_namespace_init(0, init_discards_sent_signals, NULL) == 41);
    if (offered.userns)
        check("PID 1 of a user namespace's own pid namespace discards them too",
              as_namespace_init(CLONE_NEWUSER, init_discards_sent_signals, NULL) == 41);
    check("PID 1 delivers a caught signal to its handler",
          as_namespace_init(0, init_delivers_to_handler, send_usr1) == 42);
    check("only SIGKILL from the parent namespace ends PID 1",
          as_namespace_init(0, init_waits_for_the_outside, term_then_kill) ==
              128 + SIGKILL);

    for (int i = 0; i < COUNT(fatal); i++) {
        snprintf(what, sizeof(what), "%s is fatal at PID 1", fatal[i].name);
        check(what, as_namespace_init(0, fatal[i].body, NULL) == 128 + fatal[i].signal);
        snprintf(what, sizeof(what), "%s is fatal in an ordinary process",
                 fatal[i].name);
        check(what, in_child(fatal[i].body) == 128 + fatal[i].signal);
    }
    /* The control that makes the discarded-signal row mean something: an
     * ordinary process dies of the very signals PID 1 discarded. */
    for (int i = 0; i < COUNT(raises); i++) {
        raised = raises[i];
        snprintf(what, sizeof(what), "a raised signal %d is fatal in an ordinary process",
                 raised);
        check(what, in_child(raise_default) == 128 + raised);
    }
}

/* ===================================================================
 * Nested namespaces: reaping orphans, and a namespace that is dying.
 * =================================================================== */
#define NESTED_ROUNDS 3

/* The orphan arms a parent-death signal, tells its parent it is armed and
 * waits for it. Linux reparents a child before it sends that signal, so
 * the parent it reads afterwards is the one it was given, with nothing
 * polled for and no interval waited on. */
static int armed_pipe[2];

static int orphan(void)
{
    sigset_t death;
    require(!sigemptyset(&death) && !sigaddset(&death, SIGUSR2) &&
            !sigprocmask(SIG_BLOCK, &death, NULL));
    require(!prctl(PR_SET_PDEATHSIG, SIGUSR2, 0, 0, 0));
    check("an orphan is still its own parent's child when it arms",
          getppid() != 1);
    require(write_byte(armed_pipe[1]));
    siginfo_t info;
    while (sigwaitinfo(&death, &info) < 0)
        require(errno == EINTR);
    shared->round.orphan_parent = getppid();
    return 9;
}

static int orphan_parent(void)
{
    pid_t child = fork();
    require(child >= 0);
    if (!child)
        _exit(orphan());
    require(read_byte(armed_pipe[0]));
    return 5;
}

/* PID 1 of the namespace: an ordinary child it reaps itself, then a child
 * that leaves an orphan behind for it to inherit and reap. */
static int nested_init(void)
{
    int status = -1;
    shared->round.init_pid = getpid();
    shared->round.init_ppid = getppid();
    pid_t child = fork();
    require(child >= 0);
    if (!child)
        _exit(7);
    require(waitpid(child, &status, 0) == child);
    shared->round.child_status = WIFEXITED(status) ? WEXITSTATUS(status) : -1;

    pid_t middle = fork();
    require(middle >= 0);
    if (!middle)
        _exit(orphan_parent());
    int reaped = 0, sum = 0;
    for (;;) {
        pid_t done = wait(&status);
        if (done < 0)
            break;
        reaped++;
        sum += WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    }
    shared->round.reaped = reaped;
    shared->round.status_sum = sum;
    return 3;
}

/* One round, in a process of its own: Linux lets a process unshare the pid
 * namespace of its children once, so a second round needs a second
 * process. The round's own children are the namespace's init and, once the
 * namespace is dying, the fork Linux must refuse. */
static int nested_round(void)
{
    if (unshare(CLONE_NEWPID))
        return 70;
    pid_t init = fork();
    require(init >= 0);
    if (!init)
        _exit(nested_init());
    int status = -1;
    require(waitpid(init, &status, 0) == init);
    shared->round.init_exit = WIFEXITED(status) ? WEXITSTATUS(status) : -1;
    errno = 0;
    pid_t again = fork();
    if (!again)
        _exit(0);
    shared->round.fork_errno = again < 0 ? errno : 0;
    if (again > 0)
        require(waitpid(again, NULL, 0) == again);
    return 0;
}

static int nested_rounds(void)
{
    for (int round = 0; round < NESTED_ROUNDS; round++) {
        memset(&shared->round, 0, sizeof(shared->round));
        require(!pipe(armed_pipe));
        int rc = in_child(nested_round);
        require(!close(armed_pipe[0]) && !close(armed_pipe[1]));
        if (rc)
            return rc;
        if (!round)
            shared->first = shared->round;
        shared->good_rounds += shared->round.init_pid == 1 &&
            shared->round.init_ppid == 0 && shared->round.child_status == 7 &&
            shared->round.orphan_parent == 1 && shared->round.reaped == 2 &&
            shared->round.status_sum == 14 && shared->round.init_exit == 3 &&
            shared->round.fork_errno == ENOMEM;
    }
    return 0;
}

/* ===================================================================
 * A refused creation rolls back, and capacity returns.
 * =================================================================== */
/* A uid of this guest's own, so the limit counts only what the row makes. */
#define EAGAIN_UID 4242
#define EAGAIN_LIMIT 8
#define FILLERS 32
/* Bounded, and generous: a grace period is some tens of milliseconds of
 * simulated time and every pass costs one system call. Attempting is far
 * dearer than yielding, so only every sixty-fourth pass tries again. */
#define RECOVERY_PASSES 400000

static int filler_gate[2], filler_ack[2];

static int filler(void)
{
    require(write_byte(filler_ack[1]) && read_byte(filler_gate[0]));
    return 7;
}

/* Release one filler and reap it. A byte on the gate wakes whichever of
 * them the kernel chooses, so the wait is for any child of this process,
 * which at this point can only be a filler. */
static int release_one_filler(void)
{
    int status = -1;
    if (!write_byte(filler_gate[1]))
        return 0;
    return waitpid(-1, &status, 0) > 0 && WIFEXITED(status) && WEXITSTATUS(status) == 7;
}

/* Each attempt returns 1 once the kernel granted the creation, 0 while it
 * still refuses it for want of capacity, and -1 for anything else. */
static int attempt_fork(void)
{
    pid_t pid = fork();
    if (!pid)
        _exit(7);
    if (pid < 0)
        return errno == EAGAIN ? 0 : -1;
    int status = -1;
    return waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
            WEXITSTATUS(status) == 7
        ? 1
        : -1;
}

static int attempt_thread(void)
{
    pthread_t thread;
    int error = pthread_create(&thread, NULL, echo, (void *)7);
    if (error == EAGAIN)
        return 0;
    void *value = NULL;
    return !error && !pthread_join(thread, &value) && value == (void *)7 ? 1 : -1;
}

static int attempt_clone3(void)
{
    struct clone3_args arguments = {.exit_signal = SIGCHLD};
    long child = clone3_child(&arguments);
    if (!child)
        _exit(7);
    if (child < 0)
        return child == -EAGAIN ? 0 : -1;
    int status = -1;
    return waitpid((pid_t)child, &status, 0) == (pid_t)child && WIFEXITED(status) &&
            WEXITSTATUS(status) == 7
        ? 1
        : -1;
}

static int recovers(int (*attempt)(void))
{
    for (long pass = 0; pass < RECOVERY_PASSES; pass++) {
        if (!(pass % 64)) {
            int rc = attempt();
            if (rc)
                return rc > 0;
        }
        sched_yield();
    }
    return 0;
}

/* A raw thread clone, so the flags are exactly the ones the C library
 * passes and nothing of its per-thread state is involved. The child, were
 * the kernel ever to grant one, leaves through the exit system call alone
 * without touching the caller's stack or any library state. */
static long raw_thread_clone(unsigned long flags, void *stack_top)
{
#if defined(__aarch64__)
    register unsigned long x0 __asm__("x0") = flags;
    register void *x1 __asm__("x1") = stack_top;
    register long x8 __asm__("x8") = SYS_clone;
    __asm__ volatile("svc #0\n cbnz x0, 1f\n"
                     " mov x8, #93\n mov x0, #0\n svc #0\n1:"
                     : "+r"(x0)
                     : "r"(x1), "r"(x8)
                     : "memory", "cc");
    return (long)x0;
#else
    long rc;
    __asm__ volatile("syscall\n test %%rax,%%rax\n jnz 1f\n"
                     " mov $60,%%eax\n xor %%edi,%%edi\n syscall\n1:"
                     : "=a"(rc)
                     : "0"(SYS_clone), "D"(flags), "S"(stack_top)
                     : "rcx", "r11", "memory", "cc");
    return rc;
#endif
}

static int eagain_rollback(void)
{
    struct rlimit nproc = {EAGAIN_LIMIT, EAGAIN_LIMIT};
    pthread_t rewrite, park;
    int fillers = 0, good = 0;

    require(!pipe(filler_gate) && !pipe(filler_ack));
    require(!setrlimit(RLIMIT_NPROC, &nproc));
    /* The limit binds only a uid holding neither CAP_SYS_RESOURCE nor
     * CAP_SYS_ADMIN, and setuid from root drops both. Threads come after
     * it, so every task of this row is counted against the same uid. */
    require(!setuid(EAGAIN_UID) && getuid() == (uid_t)EAGAIN_UID);
    require(!pthread_create(&rewrite, NULL, rewriter, NULL));
    rewrote_again();
    require(!pthread_create(&park, NULL, parked, NULL));
    futex_wait_while(&park_entered, 0);

    uint64_t compiled = compiled_now();
    while (fillers < FILLERS) {
        pid_t pid = fork();
        if (!pid)
            _exit(filler());
        if (pid < 0)
            break;
        fillers++;
    }
    if (fillers == FILLERS) {
        /* This kernel does not enforce the limit for this uid; the
         * facilities line says so rather than the rows passing silently. */
        while (fillers--)
            require(release_one_filler());
        return 71;
    }
    check("a process is refused for want of capacity, not for another reason",
          errno == EAGAIN && fillers > 0);
    for (int i = 0; i < fillers; i++)
        good += read_byte(filler_ack[0]);
    check("every process the kernel did grant is running", good == fillers);
    check("the refused creation left nothing to reap",
          waitpid(-1, NULL, WNOHANG | __WALL) == 0);

    /* Every creation shape meets the same limit and the same rollback. */
    pthread_t refused;
    check("a thread is refused for want of capacity",
          pthread_create(&refused, NULL, echo, NULL) == EAGAIN);
    void *stack = mmap(NULL, 1 << 16, PROT_READ | PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_STACK, -1, 0);
    require(stack != MAP_FAILED);
    check("a raw thread clone is refused for want of capacity",
          raw_thread_clone(CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND |
                               CLONE_THREAD | CLONE_SYSVSEM,
                           (char *)stack + (1 << 16)) == -EAGAIN);
    require(!munmap(stack, 1 << 16));
    if (offered.clone3) {
        struct clone3_args arguments = {.exit_signal = SIGCHLD};
        check("a clone3 argument table is refused for want of capacity",
              clone3_child(&arguments) == -EAGAIN);
    }

    /* The sibling kept rewriting and calling its own page throughout, so a
     * rollback that disturbed the shared cache shows up here. */
    rewrote_again();
    check("the sibling's rewritten page kept returning its own value", !rewrite_bad);
    check("the shared cache kept compiling through the refusals",
          !armed() || compiled_now() > compiled);
    /* Its work is done, and the recovery rows below yield many times over:
     * leave them the processor. */
    __atomic_store_n(&rewrite_stop, 1, __ATOMIC_RELEASE);
    require(!pthread_join(rewrite, NULL));

    /* Free one task's worth of capacity for each shape in turn. */
    __atomic_store_n(&park_release, 1, __ATOMIC_RELEASE);
    futex_wake(&park_release);
    require(!pthread_join(park, NULL));
    check("a thread is granted again once a thread has been joined",
          recovers(attempt_thread));
    fillers--;
    require(release_one_filler());
    check("a process is granted again once a process has been reaped",
          recovers(attempt_fork));
    if (offered.clone3)
        check("a clone3 argument table is granted again", recovers(attempt_clone3));

    good = 0;
    for (int i = 0; i < fillers; i++)
        good += release_one_filler();
    check("every filler left with its own exit status", good == fillers);
    return 0;
}

int main(void)
{
    setbuf(stdout, NULL);
    shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1, 0);
    require(shared != MAP_FAILED && sizeof(*shared) <= 4096);
    /* No row may leave a dump behind: several of them die on purpose. */
    struct rlimit none = {0, 0};
    require(!setrlimit(RLIMIT_CORE, &none));

    int active = armed();
    require(stats() == active);
    uint64_t compiled = stats_values[STAT_COMPILED], debits = stats_values[STAT_DEBITS];
    require(!active || (compiled && debits));
    offered.pidns = in_child(probe_pidns) == 0;
    offered.userns = in_child(probe_userns) == 0;
    offered.cgroups = probe_cgroups();
    offered.clone3 = probe_clone3();
    puts("DYNAMIC READY");

    check("the image's own metered loop keeps its value",
          metered(METERED_ROUNDS) == METERED_TOTAL);
    if (offered.pidns) {
        init_signals();
        check("a namespace init reaps orphans and a dying namespace takes no process",
              in_child(nested_rounds) == 0);
        check("every round agreed", shared->good_rounds == NESTED_ROUNDS);
    }
    int rc = in_child(eagain_rollback);
    offered.nproc = rc != 71;
    if (offered.nproc)
        check("a refused creation rolls back and capacity returns", rc == 0);

    require(stats() == active);
    /* The counter oracle: an unarmed run would pass every check above. */
    require(!active ||
            (stats_values[STAT_COMPILED] > compiled && stats_values[STAT_DEBITS] > debits));
    printf("DYNAMIC PID1 FACILITIES pidns=%d userns=%d cgroups=%d clone3=%d nproc=%d\n",
           offered.pidns, offered.userns, offered.cgroups, offered.clone3, offered.nproc);
    printf("DYNAMIC PID1 NAMESPACE init %d %d child %d orphanParent %d reaped %d %d "
           "initExit %d forkAfterInit %s rounds %d/%d\n",
           shared->first.init_pid, shared->first.init_ppid, shared->first.child_status,
           shared->first.orphan_parent, shared->first.reaped, shared->first.status_sum,
           shared->first.init_exit,
           shared->first.fork_errno == ENOMEM ? "ENOMEM" : "other",
           shared->good_rounds, NESTED_ROUNDS);
    if (shared->failures) {
        fprintf(stderr, "PID1 failures=%d of %d\n", shared->failures, shared->checks);
        return 86;
    }
    printf("DYNAMIC PID1 %d checks\n", shared->checks);
    return 0;
}
