/* Syscall restart and interrupted waits.
 *
 * Eighteen blocking system calls -- the seventeen of the original restart
 * table plus a signalfd read -- are each entered from the application's own
 * three-instruction syscall site and interrupted in three signal modes: a
 * handler without SA_RESTART, a handler with SA_RESTART, and an SA_RESTART
 * handler that raises a second signal and so runs nested above the
 * interrupted frame. Every interruption follows a positive observation
 * through /proc/self/task/<tid>/syscall that the subject thread really is
 * inside that call, and that Linux holds the application's own successor
 * address as the blocked thread's return PC. Nothing is paced or timed.
 *
 * For each cell the handler's frame must be one Linux can produce: the
 * application's syscall instruction with the application's syscall number,
 * for a restart; or its successor with -EINTR; or, for an interrupted write
 * that already moved bytes, its successor with that count. A translator
 * address in either place is silent data corruption, which is what this
 * fixture exists to find. The call must then complete with its payload
 * intact, the nested handler must have run exactly once per outer handler in
 * the nested mode and never otherwise, and a mode without SA_RESTART must
 * produce no restart frame at all.
 *
 * Which of EINTR and restart Linux chooses is a property of each call, so the
 * fixture prints one letter per selector per mode and the host pins the
 * table: E for EINTR, R for a restart, P for a partial write, S for a
 * selector this kernel does not offer, which is a named skip and never a
 * silent pass. Three further phases follow the matrix: a bounded sleep as the
 * regression subject, where the frame, the handler's masks and the remainder
 * or absolute deadline input are checked; stop and continue while blocked,
 * which is Linux's other restart path and runs beside a thread compiling
 * fresh blocks, plus a relative timeout the application rewrites after the
 * kernel copied it; and the temporary-mask waits that return at once for an
 * already pending signal.
 *
 * The fixture checks itself and prints only its table and a check count, so
 * the same binary at period 0 (no translation), period 1 and period 97 must
 * print identical bytes; the readiness marker precedes the metered work for
 * the host's mid-run checkpoint. The statistics prctl is the counter oracle:
 * it must refuse an untranslated run and report growing compiled blocks and
 * debits in a translated one.
 *
 * Expiry counts over elapsed time -- the original timerfd and itimer
 * populations -- are not here: in a guest whose only clock is simulated time
 * their oracle is determinism, which belongs with the timer family.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/futex.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/file.h>
#include <sys/ipc.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/select.h>
#include <sys/sem.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <ucontext.h>
#include <unistd.h>
#include <linux/io_uring.h>
#if defined(__aarch64__)
#include "dynamic.h"
/* hits, misses, compilations, resets, charges, ..., debits, undefined. */
#define STAT_COMPILED 2
#define STAT_DEBITS 14
#define FRAME_PC(uc) ((uintptr_t)((const ucontext_t *)(uc))->uc_mcontext.pc)
#define FRAME_RESULT(uc) ((long)((const ucontext_t *)(uc))->uc_mcontext.regs[0])
#define FRAME_NUMBER(uc) ((long)((const ucontext_t *)(uc))->uc_mcontext.regs[8])
#else
#include "amd64.h"
#define SB_STATS SB_AMD64_STATS
#define SB_STATS_BYTES SB_AMD64_STATS_BYTES
/* charges, compiled, hits, links, resets, draws, pieces, debits. */
#define STAT_COMPILED 1
#define STAT_DEBITS 7
#define FRAME_PC(uc) ((uintptr_t)((const ucontext_t *)(uc))->uc_mcontext.gregs[REG_RIP])
#define FRAME_RESULT(uc) ((long)((const ucontext_t *)(uc))->uc_mcontext.gregs[REG_RAX])
/* A restart restores the syscall number to the result register. */
#define FRAME_NUMBER(uc) FRAME_RESULT(uc)
#endif

/* The same numbers on both architectures; older libc headers omit them. */
#ifndef SYS_epoll_pwait2
#define SYS_epoll_pwait2 441
#endif
#ifndef SYS_io_uring_setup
#define SYS_io_uring_setup 425
#endif
#ifndef SYS_io_uring_enter
#define SYS_io_uring_enter 426
#endif
#ifndef SYS_futex_waitv
#define SYS_futex_waitv 449
#endif
#ifndef FUTEX2_SIZE_U32
#define FUTEX2_SIZE_U32 0x02
#endif
#ifndef FUTEX2_PRIVATE
#define FUTEX2_PRIVATE 128
#endif

static int failures, checks, skipped;
static void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "RESTART FAIL %s\n", what);
        failures++;
    }
}

static void check_cell(const char *what, const char *selector, int mode, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "RESTART FAIL %s %s mode%d\n", what, selector, mode);
        failures++;
    }
}

/* A broken prerequisite of the fixture, not a translator result. */
#define require(test) do { if (!(test)) { \
    fprintf(stderr, "restart prerequisite at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

static uint64_t stats_values[SB_STATS_BYTES / 8];
static int stats(void)
{
    int rc = prctl(SB_STATS, stats_values, sizeof(stats_values), 0, 0);
    require(!rc || errno == EINVAL);
    return !rc;
}

/* ---- The application's own syscall site.
 *
 * Every subject call below is issued from these three instructions, so
 * `call_at` is the syscall instruction and `call_after` its successor.
 * Arguments are the first six; the last is the syscall number. */
long call_raw(long, long, long, long, long, long, long);
extern const char call_at[], call_after[];
#if defined(__aarch64__)
__asm__(".text\n.p2align 2\n"
        ".globl call_raw\n.type call_raw,%function\n"
        "call_raw:\n mov x8, x6\n"
        ".globl call_at\n"
        "call_at: svc #0\n"
        ".globl call_after\n"
        "call_after: ret\n");
#else
__asm__(".text\n.p2align 4\n"
        ".globl call_raw\n.type call_raw,@function\n"
        "call_raw:\n mov 8(%rsp),%rax\n mov %rcx,%r10\n"
        ".globl call_at\n"
        "call_at: syscall\n"
        ".globl call_after\n"
        "call_after: ret\n");
#endif

enum {
    SEL_READ, SEL_WRITE, SEL_NANOSLEEP, SEL_CLOCKABS, SEL_FUTEX, SEL_PPOLL,
    SEL_EPOLL, SEL_ACCEPT, SEL_CONNECT, SEL_RECVMSG, SEL_WAIT4, SEL_FLOCK,
    SEL_SIGWAIT, SEL_SEMOP, SEL_URING, SEL_WAITV, SEL_PAUSE, SEL_SIGNALFD,
    SEL_N
};
static const char *const selector_name[SEL_N] = {
    "read", "write", "nanosleep", "clockNanosleepAbs", "futexWait", "ppoll",
    "epollPwait2", "accept4", "connect", "recvmsg", "wait4", "flock",
    "sigtimedwait", "semop", "ioUringEnter", "futexWaitv", "sigsuspendPause",
    "signalfdRead"};
static const long selector_number[SEL_N] = {
    SYS_read, SYS_write, SYS_nanosleep, SYS_clock_nanosleep, SYS_futex,
    SYS_ppoll, SYS_epoll_pwait2, SYS_accept4, SYS_connect, SYS_recvmsg,
    SYS_wait4, SYS_flock, SYS_rt_sigtimedwait, SYS_semop, SYS_io_uring_enter,
    SYS_futex_waitv, SYS_rt_sigsuspend, SYS_read};
static const char *const mode_name[3] = {"EINTR", "RESTART", "NESTED"};
static char letters[3][SEL_N + 1];

/* The sleep the matrix interrupts is short enough that the guest's own
 * charges cannot reach it while a thread is runnable, and short enough that
 * resuming its remainder costs one idle clock advance. */
#define SLEEP_NS 50000000L
/* A full pipe, then one payload larger than it, so a write blocks having
 * moved nothing and later interruptions land on partial ones. */
#define WRITE_TOTAL (16 * 1024)
#define WRITE_PIPE 4096
#define RT_WAITED (SIGRTMIN + 5)
#define RT_QUEUED (SIGRTMIN + 6)

static unsigned char stream[WRITE_TOTAL + 65536];
/* Linux arms a relative sleep to expire anywhere in [request, request+slack],
 * and writes back what remains of that range, so a remainder may exceed the
 * request by it. */
static long timer_slack_ns;
static int selector, nested, restarts, eintrs, partials, bad_frame, bad_entry;
static int blocked, handled, nested_handled, subject_done, kicker_go, kicker_done;
static int stream_ok;
static pid_t subject_tid;
static struct {
    int pipes[2], epoll, listener, client, filler, socket, memfd, alias, semid;
    int pair[2], child_pipe[2], ring, signalfd, reaped;
    unsigned int word;
    size_t prefill, sq_bytes, cq_bytes, sqe_bytes;
    struct sockaddr_un address;
    socklen_t address_length;
    char *sq, *cq;
    struct io_uring_sqe *sqe;
    struct io_uring_params params;
    pid_t child;
} fixture;

/* ---- Positive evidence that the subject is inside its system call, and
 * that Linux kept the application's successor as its return PC. Returns 0
 * only once the subject has left the call for good. */
static int observe(pid_t pid, pid_t tid, long number, unsigned long argument, int match)
{
    char path[80], text[512];
    snprintf(path, sizeof(path), "/proc/%d/task/%d/syscall", (int)pid, (int)tid);
    for (;;) {
        if (__atomic_load_n(&subject_done, __ATOMIC_ACQUIRE))
            return 0;
        int fd = open(path, O_RDONLY | O_CLOEXEC);
        require(fd >= 0);
        ssize_t length = read(fd, text, sizeof(text) - 1);
        require(length >= 0 && !close(fd));
        text[length] = 0;
        long seen = -1;
        unsigned long arguments[6], sp, pc;
        if (sscanf(text, "%ld %lx %lx %lx %lx %lx %lx %lx %lx", &seen, &arguments[0],
                   &arguments[1], &arguments[2], &arguments[3], &arguments[4],
                   &arguments[5], &sp, &pc) == 9 &&
            (seen == number || seen == SYS_restart_syscall) &&
            (!match || seen == SYS_restart_syscall || arguments[0] == argument)) {
            if (pc != (uintptr_t)call_after)
                __atomic_add_fetch(&bad_entry, 1, __ATOMIC_RELEASE);
            __atomic_add_fetch(&blocked, 1, __ATOMIC_RELEASE);
            return 1;
        }
        require(!sched_yield());
    }
}

static void kick(void)
{
    int before = __atomic_load_n(&handled, __ATOMIC_ACQUIRE);
    require(!syscall(SYS_tgkill, getpid(), subject_tid, SIGUSR1));
    while (__atomic_load_n(&handled, __ATOMIC_ACQUIRE) == before)
        require(!sched_yield());
}

static void on_signal(int sig, siginfo_t *info, void *context)
{
    int saved = errno;
    uintptr_t pc = FRAME_PC(context);
    long result = FRAME_RESULT(context);
    if (sig != SIGUSR1 || info->si_code != SI_TKILL)
        __atomic_add_fetch(&bad_frame, 1, __ATOMIC_RELEASE);
    if (pc == (uintptr_t)call_at && FRAME_NUMBER(context) == selector_number[selector])
        __atomic_add_fetch(&restarts, 1, __ATOMIC_RELEASE);
    else if (pc == (uintptr_t)call_after && result == -EINTR)
        __atomic_add_fetch(&eintrs, 1, __ATOMIC_RELEASE);
    else if (pc == (uintptr_t)call_after && selector == SEL_WRITE && result > 0 &&
             result <= WRITE_TOTAL)
        __atomic_add_fetch(&partials, 1, __ATOMIC_RELEASE);
    else
        __atomic_add_fetch(&bad_frame, 1, __ATOMIC_RELEASE);
    /* The nested mode's own signal is raised from inside the handler, so its
     * frame sits above this one and is taken before this handler returns. */
    if (nested && syscall(SYS_tgkill, getpid(), subject_tid, SIGUSR2))
        _exit(2);
    __atomic_add_fetch(&handled, 1, __ATOMIC_RELEASE);
    errno = saved;
}

static void on_nested(int sig)
{
    if (sig != SIGUSR2)
        _exit(3);
    __atomic_add_fetch(&nested_handled, 1, __ATOMIC_RELEASE);
}

/* ---- The drain for the write selector. It keeps the original's interrupt
 * opportunity every fourth read, qualified by a writer that is still
 * blocked, and verifies every byte of the stream on the way through. */
static void drain(void)
{
    static unsigned char buffer[1024];
    size_t total = fixture.prefill + WRITE_TOTAL, got = 0;
    int ok = 1, reads = 0;
    while (got < total) {
        ssize_t count = read(fixture.pipes[0], buffer, sizeof(buffer));
        if (count <= 0) {
            if (count < 0 && errno == EINTR)
                continue;
            ok = 0;
            break;
        }
        for (ssize_t i = 0; i < count; i++)
            ok &= buffer[i] == (unsigned char)((got + (size_t)i) % 251);
        got += (size_t)count;
        if (++reads % 4 == 0 && got < total &&
            observe(getpid(), subject_tid, SYS_write, (unsigned long)fixture.pipes[1], 1))
            kick();
    }
    stream_ok = ok && got == total;
}

/* The one positive event that lets the subject finish. It runs only after
 * the interruption threshold, so no cell's outcome depends on a race. */
static void complete(void)
{
    char byte = 'z';
    struct sembuf operation = {0, 1, 0};
    union sigval value;
    switch (selector) {
    case SEL_READ:
    case SEL_PPOLL:
    case SEL_EPOLL:
    case SEL_URING:
        require(write(fixture.pipes[1], &byte, 1) == 1);
        break;
    case SEL_WRITE:
        drain();
        break;
    case SEL_FUTEX:
    case SEL_WAITV:
        __atomic_store_n(&fixture.word, 1, __ATOMIC_RELEASE);
        require(syscall(SYS_futex, &fixture.word, FUTEX_WAKE_PRIVATE, INT_MAX, NULL, NULL,
                        0) >= 0);
        break;
    case SEL_ACCEPT:
        fixture.client = socket(AF_UNIX, SOCK_STREAM, 0);
        require(fixture.client >= 0 &&
                !connect(fixture.client, (struct sockaddr *)&fixture.address,
                         fixture.address_length));
        break;
    case SEL_CONNECT: {
        /* Accepting the filler leaves room in the backlog again. */
        int accepted = accept(fixture.listener, NULL, NULL);
        require(accepted >= 0 && !close(accepted));
        break;
    }
    case SEL_RECVMSG:
        require(write(fixture.pair[1], &byte, 1) == 1);
        break;
    case SEL_WAIT4:
        require(write(fixture.child_pipe[1], &byte, 1) == 1);
        break;
    case SEL_FLOCK:
        require(!flock(fixture.memfd, LOCK_UN));
        break;
    case SEL_SIGWAIT:
        require(!syscall(SYS_tgkill, getpid(), subject_tid, RT_WAITED));
        break;
    case SEL_SEMOP:
        require(!semop(fixture.semid, &operation, 1));
        break;
    case SEL_SIGNALFD:
        value.sival_int = 0x5eed;
        require(!sigqueue(getpid(), RT_QUEUED, value));
        break;
    default:
        break;
    }
}

static void *kicker(void *unused)
{
    (void)unused;
    while (!__atomic_load_n(&kicker_go, __ATOMIC_ACQUIRE))
        require(!sched_yield());
    /* The original threshold: the first EINTR, or three restart frames. */
    while (__atomic_load_n(&eintrs, __ATOMIC_ACQUIRE) < 1 &&
           __atomic_load_n(&restarts, __ATOMIC_ACQUIRE) < 3) {
        unsigned long argument = 0;
        int match = 1;
        switch (selector) {
        case SEL_READ: argument = (unsigned long)fixture.pipes[0]; break;
        case SEL_WRITE: argument = (unsigned long)fixture.pipes[1]; break;
        case SEL_FUTEX: argument = (unsigned long)(uintptr_t)&fixture.word; break;
        case SEL_PPOLL: match = 0; break;
        case SEL_EPOLL: argument = (unsigned long)fixture.epoll; break;
        case SEL_ACCEPT: argument = (unsigned long)fixture.listener; break;
        case SEL_CONNECT: argument = (unsigned long)fixture.socket; break;
        case SEL_RECVMSG: argument = (unsigned long)fixture.pair[0]; break;
        case SEL_WAIT4: argument = (unsigned long)fixture.child; break;
        case SEL_FLOCK: argument = (unsigned long)fixture.alias; break;
        case SEL_SEMOP: argument = (unsigned long)fixture.semid; break;
        case SEL_URING: argument = (unsigned long)fixture.ring; break;
        case SEL_SIGNALFD: argument = (unsigned long)fixture.signalfd; break;
        default: match = 0; break;
        }
        if (!observe(getpid(), subject_tid, selector_number[selector], argument, match))
            break;
        kick();
    }
    complete();
    __atomic_store_n(&kicker_done, 1, __ATOMIC_RELEASE);
    return NULL;
}

/* ---- Per-selector setup. Zero means this kernel does not offer the call,
 * which the caller reports as a named skip; anything else aborts. */
static int unsupported(void)
{
    return errno == ENOSYS || errno == EAFNOSUPPORT || errno == EPROTONOSUPPORT ||
        errno == ENOTSUP || errno == EOPNOTSUPP;
}

static int setup(void)
{
    struct epoll_event event;
    struct timespec immediate = {0, 0};
    struct { uint64_t value, address; uint32_t flags, reserved; } waiter;
    sigset_t set;
    char path[64];
    fixture.word = 0;
    fixture.client = fixture.filler = fixture.socket = -1;
    switch (selector) {
    case SEL_READ:
    case SEL_PPOLL:
        return !pipe(fixture.pipes);
    case SEL_WRITE: {
        if (pipe(fixture.pipes))
            return 0;
        require(fcntl(fixture.pipes[1], F_SETPIPE_SZ, WRITE_PIPE) > 0);
        require(!fcntl(fixture.pipes[1], F_SETFL, O_NONBLOCK));
        ssize_t count;
        fixture.prefill = 0;
        while (fixture.prefill < 65536 &&
               (count = write(fixture.pipes[1], stream + fixture.prefill, 4096)) > 0)
            fixture.prefill += (size_t)count;
        require(!fcntl(fixture.pipes[1], F_SETFL, 0) && fixture.prefill);
        return 1;
    }
    case SEL_EPOLL:
        if (pipe(fixture.pipes))
            return 0;
        fixture.epoll = epoll_create1(0);
        memset(&event, 0, sizeof(event));
        event.events = EPOLLIN;
        require(fixture.epoll >= 0 &&
                !epoll_ctl(fixture.epoll, EPOLL_CTL_ADD, fixture.pipes[0], &event));
        if (syscall(SYS_epoll_pwait2, fixture.epoll, &event, 1, &immediate, NULL, 8) < 0)
            return 0;
        return 1;
    case SEL_ACCEPT:
    case SEL_CONNECT: {
        fixture.listener = socket(AF_UNIX, SOCK_STREAM, 0);
        if (fixture.listener < 0)
            return 0;
        memset(&fixture.address, 0, sizeof(fixture.address));
        fixture.address.sun_family = AF_UNIX;
        int length = snprintf(fixture.address.sun_path + 1,
                              sizeof(fixture.address.sun_path) - 1, "restart-%d",
                              selector);
        fixture.address_length =
            (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + (size_t)length);
        require(!bind(fixture.listener, (struct sockaddr *)&fixture.address,
                      fixture.address_length) &&
                !listen(fixture.listener, selector == SEL_CONNECT ? 0 : 4));
        if (selector == SEL_CONNECT) {
            /* A backlog of zero accepts the filler and holds the next. */
            fixture.filler = socket(AF_UNIX, SOCK_STREAM, 0);
            fixture.socket = socket(AF_UNIX, SOCK_STREAM, 0);
            require(fixture.filler >= 0 && fixture.socket >= 0 &&
                    !connect(fixture.filler, (struct sockaddr *)&fixture.address,
                             fixture.address_length));
        }
        return 1;
    }
    case SEL_RECVMSG:
        return !socketpair(AF_UNIX, SOCK_STREAM, 0, fixture.pair);
    case SEL_WAIT4:
        if (pipe(fixture.child_pipe))
            return 0;
        fixture.reaped = 0;
        fixture.child = fork();
        require(fixture.child >= 0);
        if (!fixture.child) {
            char byte;
            _exit(read(fixture.child_pipe[0], &byte, 1) == 1 ? 5 : 6);
        }
        return 1;
    case SEL_FLOCK:
        fixture.memfd = memfd_create("restart-lock", 0);
        if (fixture.memfd < 0)
            return 0;
        require(!flock(fixture.memfd, LOCK_EX));
        snprintf(path, sizeof(path), "/proc/self/fd/%d", fixture.memfd);
        /* Another open file description of the same file, so its own
         * exclusive lock waits for the first to be released. */
        fixture.alias = open(path, O_RDWR);
        require(fixture.alias >= 0);
        return 1;
    case SEL_SIGWAIT:
        sigemptyset(&set);
        sigaddset(&set, RT_WAITED);
        /* A signal the wait does not see must not kill the process. */
        require(signal(RT_WAITED, SIG_IGN) != SIG_ERR &&
                !pthread_sigmask(SIG_BLOCK, &set, NULL));
        return 1;
    case SEL_SEMOP: {
        fixture.semid = semget(IPC_PRIVATE, 1, IPC_CREAT | 0600);
        if (fixture.semid < 0)
            return 0;
        require(!semctl(fixture.semid, 0, SETVAL, 0));
        return 1;
    }
    case SEL_URING: {
        static char target[8];
        if (pipe(fixture.pipes))
            return 0;
        memset(&fixture.params, 0, sizeof(fixture.params));
        fixture.ring = (int)syscall(SYS_io_uring_setup, 4, &fixture.params);
        if (fixture.ring < 0) {
            require(unsupported() || errno == EPERM);
            require(!close(fixture.pipes[0]) && !close(fixture.pipes[1]));
            errno = ENOSYS;
            return 0;
        }
        fixture.sq_bytes = fixture.params.sq_off.array + 4 * fixture.params.sq_entries;
        fixture.cq_bytes = fixture.params.cq_off.cqes +
            sizeof(struct io_uring_cqe) * fixture.params.cq_entries;
        fixture.sqe_bytes = sizeof(struct io_uring_sqe) * fixture.params.sq_entries;
        fixture.sq = mmap(NULL, fixture.sq_bytes, PROT_READ | PROT_WRITE, MAP_SHARED,
                          fixture.ring, IORING_OFF_SQ_RING);
        fixture.cq = mmap(NULL, fixture.cq_bytes, PROT_READ | PROT_WRITE, MAP_SHARED,
                          fixture.ring, IORING_OFF_CQ_RING);
        fixture.sqe = mmap(NULL, fixture.sqe_bytes, PROT_READ | PROT_WRITE, MAP_SHARED,
                           fixture.ring, IORING_OFF_SQES);
        require(fixture.sq != MAP_FAILED && fixture.cq != MAP_FAILED &&
                fixture.sqe != MAP_FAILED);
        uint32_t *tail = (uint32_t *)(fixture.sq + fixture.params.sq_off.tail);
        uint32_t mask = *(uint32_t *)(fixture.sq + fixture.params.sq_off.ring_mask);
        uint32_t index = *tail & mask;
        memset(&fixture.sqe[index], 0, sizeof(fixture.sqe[index]));
        fixture.sqe[index].opcode = IORING_OP_READ;
        fixture.sqe[index].fd = fixture.pipes[0];
        fixture.sqe[index].addr = (uintptr_t)target;
        fixture.sqe[index].len = 1;
        fixture.sqe[index].user_data = 77;
        ((uint32_t *)(fixture.sq + fixture.params.sq_off.array))[index] = index;
        __atomic_store_n(tail, *tail + 1, __ATOMIC_RELEASE);
        require(syscall(SYS_io_uring_enter, fixture.ring, 1, 0, 0, NULL, 0) == 1);
        return 1;
    }
    case SEL_WAITV:
        waiter.value = 1;
        waiter.address = (uintptr_t)&fixture.word;
        waiter.flags = FUTEX2_SIZE_U32 | FUTEX2_PRIVATE;
        waiter.reserved = 0;
        /* A mismatched value proves the call and the address before use. */
        if (syscall(SYS_futex_waitv, &waiter, 1, 0, NULL, CLOCK_MONOTONIC) != -1)
            return 0;
        return errno == EAGAIN;
    case SEL_SIGNALFD:
        sigemptyset(&set);
        sigaddset(&set, RT_QUEUED);
        require(!pthread_sigmask(SIG_BLOCK, &set, NULL));
        fixture.signalfd = signalfd(-1, &set, 0);
        if (fixture.signalfd < 0)
            return 0;
        return 1;
    default:
        return 1;
    }
}

static void teardown(void)
{
    sigset_t set;
    switch (selector) {
    case SEL_READ:
    case SEL_PPOLL:
    case SEL_WRITE:
        require(!close(fixture.pipes[0]) && !close(fixture.pipes[1]));
        break;
    case SEL_EPOLL:
        require(!close(fixture.epoll) && !close(fixture.pipes[0]) &&
                !close(fixture.pipes[1]));
        break;
    case SEL_ACCEPT:
    case SEL_CONNECT:
        require(!close(fixture.listener));
        if (fixture.client >= 0)
            require(!close(fixture.client));
        if (fixture.filler >= 0)
            require(!close(fixture.filler));
        if (fixture.socket >= 0)
            require(!close(fixture.socket));
        break;
    case SEL_RECVMSG:
        require(!close(fixture.pair[0]) && !close(fixture.pair[1]));
        break;
    case SEL_WAIT4:
        require(!close(fixture.child_pipe[0]) && !close(fixture.child_pipe[1]));
        if (!fixture.reaped)
            require(waitpid(fixture.child, NULL, 0) == fixture.child);
        break;
    case SEL_FLOCK:
        require(!close(fixture.alias) && !close(fixture.memfd));
        break;
    case SEL_SIGWAIT:
        sigemptyset(&set);
        sigaddset(&set, RT_WAITED);
        require(!pthread_sigmask(SIG_UNBLOCK, &set, NULL) &&
                signal(RT_WAITED, SIG_DFL) != SIG_ERR);
        break;
    case SEL_SEMOP:
        require(!semctl(fixture.semid, 0, IPC_RMID));
        break;
    case SEL_URING:
        require(!munmap(fixture.sq, fixture.sq_bytes) &&
                !munmap(fixture.cq, fixture.cq_bytes) &&
                !munmap(fixture.sqe, fixture.sqe_bytes) && !close(fixture.ring) &&
                !close(fixture.pipes[0]) && !close(fixture.pipes[1]));
        break;
    case SEL_SIGNALFD:
        sigemptyset(&set);
        sigaddset(&set, RT_QUEUED);
        require(!close(fixture.signalfd) && !pthread_sigmask(SIG_UNBLOCK, &set, NULL));
        break;
    default:
        break;
    }
}

/* ---- The subject. Runs its selector to completion and returns the first
 * call's raw result; `ok` reports the payload. */
static long subject(int *ok)
{
    long first = LONG_MIN, result = 0;
    int issued = 0;
#define CALL(...) do { \
    result = call_raw(__VA_ARGS__); \
    if (!issued++) \
        first = result; \
} while (0)
    *ok = 0;
    switch (selector) {
    case SEL_READ: {
        char byte = 0;
        do
            CALL(fixture.pipes[0], (long)&byte, 1, 0, 0, 0, SYS_read);
        while (result == -EINTR);
        *ok = result == 1 && byte == 'z';
        break;
    }
    case SEL_WRITE: {
        size_t done = 0;
        while (done < WRITE_TOTAL) {
            CALL(fixture.pipes[1], (long)(stream + fixture.prefill + done),
                 (long)(WRITE_TOTAL - done), 0, 0, 0, SYS_write);
            if (result > 0)
                done += (size_t)result;
            else if (result != -EINTR)
                break;
        }
        *ok = done == WRITE_TOTAL;
        break;
    }
    case SEL_NANOSLEEP: {
        struct timespec request = {0, SLEEP_NS}, remainder = {0, 0};
        /* seedbox-syscall-subject: nanosleep; bound-ms=50; invariant=an interruption qualified by an actual blocked entry reports EINTR at the application successor and writes back a remainder above zero and at most the original request. */
        CALL((long)&request, (long)&remainder, 0, 0, 0, 0, SYS_nanosleep);
        int remainder_ok = 1;
        if (result == -EINTR) {
            remainder_ok = !remainder.tv_sec && remainder.tv_nsec > 0 &&
                remainder.tv_nsec <= SLEEP_NS + timer_slack_ns;
            /* seedbox-syscall-subject: nanosleep; bound-ms=50; invariant=the remainder written back by an interrupted sleep resumes to completion; no elapsed time is asserted. */
            while (nanosleep(&remainder, &remainder) && errno == EINTR) {
            }
        }
        *ok = remainder_ok && (!result || result == -EINTR);
        break;
    }
    case SEL_CLOCKABS: {
        struct timespec deadline;
        require(!clock_gettime(CLOCK_MONOTONIC, &deadline));
        deadline.tv_nsec += SLEEP_NS;
        if (deadline.tv_nsec >= 1000000000L) {
            deadline.tv_nsec -= 1000000000L;
            deadline.tv_sec++;
        }
        const struct timespec original = deadline;
        /* seedbox-syscall-subject: clock_nanosleep; bound-ms=50; invariant=an absolute monotonic deadline interrupted after an actual blocked entry reports EINTR at the application successor, leaves its deadline input unchanged and completes when retried. */
        do
            CALL(CLOCK_MONOTONIC, TIMER_ABSTIME, (long)&deadline, 0, 0, 0,
                 SYS_clock_nanosleep);
        while (result == -EINTR);
        *ok = !result && deadline.tv_sec == original.tv_sec &&
            deadline.tv_nsec == original.tv_nsec;
        break;
    }
    case SEL_FUTEX:
        while (!__atomic_load_n(&fixture.word, __ATOMIC_ACQUIRE)) {
            CALL((long)&fixture.word, FUTEX_WAIT_PRIVATE, 0, 0, 0, 0, SYS_futex);
            if (result && result != -EINTR && result != -EAGAIN)
                break;
        }
        /* The wake can land between the last restart and its re-entry, and
         * the waiter then reports the value it found instead of sleeping on
         * it. Either way the restart itself is what the frames recorded. */
        if (first == -EAGAIN)
            first = 0;
        *ok = fixture.word == 1;
        break;
    case SEL_WAITV: {
        struct { uint64_t value, address; uint32_t flags, reserved; } waiter = {
            0, (uintptr_t)&fixture.word, FUTEX2_SIZE_U32 | FUTEX2_PRIVATE, 0};
        while (!__atomic_load_n(&fixture.word, __ATOMIC_ACQUIRE)) {
            CALL((long)&waiter, 1, 0, 0, CLOCK_MONOTONIC, 0, SYS_futex_waitv);
            if (result < 0 && result != -EINTR && result != -EAGAIN)
                break;
        }
        if (first == -EAGAIN)
            first = 0;
        *ok = fixture.word == 1;
        break;
    }
    case SEL_PPOLL: {
        struct pollfd watched = {fixture.pipes[0], POLLIN, 0};
        do
            CALL((long)&watched, 1, 0, 0, 8, 0, SYS_ppoll);
        while (result == -EINTR);
        *ok = result == 1 && watched.revents == POLLIN;
        break;
    }
    case SEL_EPOLL: {
        struct epoll_event event;
        memset(&event, 0, sizeof(event));
        do
            CALL(fixture.epoll, (long)&event, 1, 0, 0, 8, SYS_epoll_pwait2);
        while (result == -EINTR);
        *ok = result == 1 && event.events == EPOLLIN;
        break;
    }
    case SEL_ACCEPT:
        do
            CALL(fixture.listener, 0, 0, SOCK_CLOEXEC, 0, 0, SYS_accept4);
        while (result == -EINTR);
        *ok = result >= 0 && !close((int)result);
        break;
    case SEL_CONNECT:
        do
            CALL(fixture.socket, (long)&fixture.address, fixture.address_length, 0, 0, 0,
                 SYS_connect);
        while (result == -EINTR);
        *ok = !result;
        break;
    case SEL_RECVMSG: {
        char byte = 0;
        struct iovec vector = {&byte, 1};
        struct msghdr message;
        memset(&message, 0, sizeof(message));
        message.msg_iov = &vector;
        message.msg_iovlen = 1;
        do
            CALL(fixture.pair[0], (long)&message, 0, 0, 0, 0, SYS_recvmsg);
        while (result == -EINTR);
        *ok = result == 1 && byte == 'z';
        break;
    }
    case SEL_WAIT4: {
        int status = 0;
        do
            CALL(fixture.child, (long)&status, 0, 0, 0, 0, SYS_wait4);
        while (result == -EINTR);
        fixture.reaped = result == fixture.child;
        *ok = fixture.reaped && WIFEXITED(status) && WEXITSTATUS(status) == 5;
        break;
    }
    case SEL_FLOCK:
        do
            CALL(fixture.alias, LOCK_EX, 0, 0, 0, 0, SYS_flock);
        while (result == -EINTR);
        *ok = !result;
        break;
    case SEL_SIGWAIT: {
        uint64_t set = UINT64_C(1) << (RT_WAITED - 1);
        /* Bounds a signal the wait does not see; never a pacing device. */
        struct timespec limit = {5, 0};
        siginfo_t information;
        memset(&information, 0, sizeof(information));
        do
            CALL((long)&set, (long)&information, (long)&limit, 8, 0, 0,
                 SYS_rt_sigtimedwait);
        while (result == -EINTR);
        *ok = result == RT_WAITED && information.si_code == SI_TKILL;
        break;
    }
    case SEL_SEMOP: {
        struct sembuf operation = {0, -1, 0};
        do
            CALL(fixture.semid, (long)&operation, 1, 0, 0, 0, SYS_semop);
        while (result == -EINTR);
        *ok = !result;
        break;
    }
    case SEL_URING:
        for (;;) {
            uint32_t *head = (uint32_t *)(fixture.cq + fixture.params.cq_off.head);
            uint32_t *tail = (uint32_t *)(fixture.cq + fixture.params.cq_off.tail);
            uint32_t seen = __atomic_load_n(head, __ATOMIC_ACQUIRE);
            if (seen != __atomic_load_n(tail, __ATOMIC_ACQUIRE)) {
                uint32_t mask = *(uint32_t *)(fixture.cq + fixture.params.cq_off.ring_mask);
                const struct io_uring_cqe *entry =
                    (const struct io_uring_cqe *)(fixture.cq + fixture.params.cq_off.cqes) +
                    (seen & mask);
                *ok = entry->user_data == 77 && entry->res == 1;
                __atomic_store_n(head, seen + 1, __ATOMIC_RELEASE);
                break;
            }
            CALL(fixture.ring, 0, 1, IORING_ENTER_GETEVENTS, 0, 0, SYS_io_uring_enter);
            if (result < 0 && result != -EINTR)
                break;
        }
        break;
    case SEL_SIGNALFD: {
        struct signalfd_siginfo information;
        memset(&information, 0, sizeof(information));
        do
            CALL(fixture.signalfd, (long)&information, (long)sizeof(information), 0, 0, 0,
                 SYS_read);
        while (result == -EINTR);
        *ok = result == (long)sizeof(information) &&
            information.ssi_signo == (uint32_t)RT_QUEUED && information.ssi_int == 0x5eed;
        break;
    }
    default: {
        /* pause(), as sigsuspend with the current mask. The EINTR is itself
         * this selector's completion. */
        uint64_t current = 0;
        require(!syscall(SYS_rt_sigprocmask, SIG_SETMASK, NULL, &current, 8));
        CALL((long)&current, 8, 0, 0, 0, 0, SYS_rt_sigsuspend);
        *ok = result == -EINTR;
        break;
    }
    }
#undef CALL
    return first;
}

static char classify(long first)
{
    if (first == -EINTR && !restarts)
        return 'E';
    if (first >= 0 && restarts >= 3 && !eintrs)
        return 'R';
    if (selector == SEL_WRITE && first > 0 && first < WRITE_TOTAL && !eintrs)
        return 'P';
    return 'X';
}

static void cell(int mode)
{
    struct sigaction action;
    const char *name = selector_name[selector];
    restarts = eintrs = partials = bad_frame = bad_entry = blocked = 0;
    handled = nested_handled = subject_done = kicker_go = kicker_done = 0;
    stream_ok = 1;
    nested = mode == 2;
    subject_tid = (pid_t)syscall(SYS_gettid);
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = on_signal;
    action.sa_flags = SA_SIGINFO | (mode ? SA_RESTART : 0);
    sigemptyset(&action.sa_mask);
    require(!sigaction(SIGUSR1, &action, NULL));

    pthread_t helper;
    require(!pthread_create(&helper, NULL, kicker, NULL));
    __atomic_store_n(&kicker_go, 1, __ATOMIC_RELEASE);
    int ok = 0;
    long first = subject(&ok);
    __atomic_store_n(&subject_done, 1, __ATOMIC_RELEASE);
    require(!pthread_join(helper, NULL));
    if (selector == SEL_WRITE)
        ok &= stream_ok;

    char letter = classify(first);
    letters[mode][selector] = letter;
    check_cell("frames", name, mode, !bad_frame && letter != 'X');
    check_cell("blocked entry", name, mode, blocked > 0 && !bad_entry);
    check_cell("completion", name, mode, ok && kicker_done);
    check_cell("nesting", name, mode,
               nested ? nested_handled == handled && handled > 0 : !nested_handled);
    /* Without SA_RESTART Linux restarts nothing at all. */
    check_cell("no restart without SA_RESTART", name, mode, mode || !restarts);
    if (letter == 'X' || !ok || bad_entry)
        fprintf(stderr,
                "restart %s mode%d first=%ld restarts=%d eintr=%d partial=%d ok=%d "
                "blocked=%d entry=%d done=%d\n",
                name, mode, first, restarts, eintrs, partials, ok, blocked, bad_entry,
                kicker_done);
}

static void matrix(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = on_nested;
    action.sa_flags = SA_RESTART;
    sigemptyset(&action.sa_mask);
    require(!sigaction(SIGUSR2, &action, NULL));
    for (selector = 0; selector < SEL_N; selector++) {
        for (int mode = 0; mode < 3; mode++) {
            errno = 0;
            if (!setup()) {
                require(mode == 0 && unsupported());
                printf("DYNAMIC RESTART SKIP %s %d\n", selector_name[selector], errno);
                for (int all = 0; all < 3; all++)
                    letters[all][selector] = 'S';
                skipped++;
                break;
            }
            cell(mode);
            teardown();
        }
    }
}

/* ---- A bounded sleep as the regression subject.
 *
 * The frame of the final signal must be the application's successor with
 * -EINTR, the handler must run with the delivered signal and its sa_mask
 * added to the mask it interrupted, the interrupted mask must be what
 * uc_sigmask reports, and a relative sleep must write back a usable
 * remainder -- into its own object or into the request it aliases -- while
 * an absolute one leaves its deadline input exactly as given. */
static struct {
    struct timespec request, remainder, original;
    long result;
    int handlers, inner, frame_ok, mask_ok, absolute, alias, ready;
} sleeper;

static void on_sleep_inner(int sig)
{
    if (sig != SIGUSR2)
        _exit(3);
    sleeper.inner++;
}

static void on_sleep(int sig, siginfo_t *info, void *context)
{
    sigset_t current;
    const ucontext_t *frame = context;
    require(!pthread_sigmask(SIG_SETMASK, NULL, &current));
    sleeper.mask_ok = sigismember(&current, SIGUSR1) == 1 &&
        sigismember(&current, SIGHUP) == 1 && sigismember(&current, SIGWINCH) == 1 &&
        sigismember(&frame->uc_sigmask, SIGWINCH) == 1 &&
        sigismember(&frame->uc_sigmask, SIGUSR1) == 0;
    sleeper.frame_ok = FRAME_PC(context) == (uintptr_t)call_after &&
        FRAME_RESULT(context) == -EINTR && sig == SIGUSR1 &&
        info->si_code == SI_TKILL && info->si_pid == getpid();
    if (nested && syscall(SYS_tgkill, getpid(), subject_tid, SIGUSR2))
        _exit(2);
    sleeper.handlers++;
}

static void *sleep_waiter(void *unused)
{
    (void)unused;
    sigset_t blocked_signals;
    subject_tid = (pid_t)syscall(SYS_gettid);
    sigemptyset(&blocked_signals);
    sigaddset(&blocked_signals, SIGWINCH);
    require(!pthread_sigmask(SIG_BLOCK, &blocked_signals, NULL));
    __atomic_store_n(&sleeper.ready, 1, __ATOMIC_RELEASE);
    if (sleeper.absolute)
        /* seedbox-syscall-subject: clock_nanosleep; bound-ms=60000; invariant=a deadline far beyond the run is interrupted only by the handled signal, which reports EINTR at the application successor and leaves the deadline input unchanged. */
        sleeper.result = call_raw(CLOCK_MONOTONIC, TIMER_ABSTIME, (long)&sleeper.request, 0,
                                  0, 0, SYS_clock_nanosleep);
    else
        /* seedbox-syscall-subject: nanosleep; bound-ms=60000; invariant=a request far beyond the run is interrupted only by the handled signal, which reports EINTR at the application successor and writes a usable remainder into the separate or aliased object. */
        sleeper.result = call_raw((long)&sleeper.request,
                                  (long)(sleeper.alias ? &sleeper.request
                                                       : &sleeper.remainder),
                                  0, 0, 0, 0,
                                  SYS_nanosleep);
    __atomic_store_n(&subject_done, 1, __ATOMIC_RELEASE);
    return NULL;
}

static void sleeps(void)
{
    static const char *const subjects[3] = {"relative", "absolute", "alias"};
    struct sigaction action, inner;
    memset(&inner, 0, sizeof(inner));
    inner.sa_handler = on_sleep_inner;
    sigemptyset(&inner.sa_mask);
    require(!sigaction(SIGUSR2, &inner, NULL));
    for (int which = 0; which < 3; which++) {
        for (int mode = 0; mode < 3; mode++) {
            char what[64];
            memset(&sleeper, 0, sizeof(sleeper));
            bad_entry = 0;
            sleeper.absolute = which == 1;
            sleeper.alias = which == 2;
            selector = sleeper.absolute ? SEL_CLOCKABS : SEL_NANOSLEEP;
            nested = mode == 2;
            subject_done = 0;
            sleeper.request.tv_sec = 60;
            if (sleeper.absolute) {
                require(!clock_gettime(CLOCK_MONOTONIC, &sleeper.request));
                sleeper.request.tv_sec += 60;
            }
            sleeper.original = sleeper.request;
            memset(&action, 0, sizeof(action));
            action.sa_sigaction = on_sleep;
            action.sa_flags = SA_SIGINFO | (mode ? SA_RESTART : 0);
            sigemptyset(&action.sa_mask);
            sigaddset(&action.sa_mask, SIGHUP);
            require(!sigaction(SIGUSR1, &action, NULL));
            pthread_t thread;
            require(!pthread_create(&thread, NULL, sleep_waiter, NULL));
            while (!__atomic_load_n(&sleeper.ready, __ATOMIC_ACQUIRE))
                require(!sched_yield());
            require(observe(getpid(), subject_tid, selector_number[selector],
                            (unsigned long)(uintptr_t)&sleeper.request,
                            !sleeper.absolute));
            require(!syscall(SYS_tgkill, getpid(), subject_tid, SIGUSR1));
            require(!pthread_join(thread, NULL));

            const struct timespec left = sleeper.alias ? sleeper.request : sleeper.remainder;
            int remainder_ok = sleeper.absolute
                ? sleeper.request.tv_sec == sleeper.original.tv_sec &&
                    sleeper.request.tv_nsec == sleeper.original.tv_nsec
                : left.tv_sec >= 0 && left.tv_sec <= 60 && left.tv_nsec >= 0 &&
                    left.tv_nsec < 1000000000L && (left.tv_sec || left.tv_nsec);
            snprintf(what, sizeof(what), "sleep %s mode%d", subjects[which], mode);
            check(what, sleeper.result == -EINTR && sleeper.handlers == 1 &&
                            sleeper.inner == nested && sleeper.frame_ok &&
                            sleeper.mask_ok && remainder_ok && !bad_entry);
            if (sleeper.result != -EINTR || !sleeper.frame_ok || !remainder_ok)
                fprintf(stderr,
                        "sleep %s mode%d result=%ld handlers=%d frame=%d mask=%d rem=%lld.%09ld\n",
                        subjects[which], mode, sleeper.result, sleeper.handlers,
                        sleeper.frame_ok, sleeper.mask_ok, (long long)left.tv_sec,
                        left.tv_nsec);
        }
    }
}

/* ---- Stop and continue while blocked, and a timeout rewritten after the
 * kernel copied it.
 *
 * A child blocks in one of these waits from the same application syscall
 * site. The parent observes the blocked entry, stops and continues the child
 * against positive waitid receipts -- Linux's other restart path, re-entered
 * as restart_syscall -- then releases a thread in the child that compiles a
 * hundred fresh blocks while the wait is still blocked, and only then
 * completes the wait. No hidden runtime work may surface as EINTR; only
 * epoll reports one, which Linux does after a stop even with no handler
 * installed. The snapshot case rewrites the relative futex timeout to an
 * invalid one once the kernel has copied it, which cannot change anything,
 * and the two sleep cases must complete with result zero. */
enum { WAIT_READ, WAIT_PPOLL, WAIT_PSELECT, WAIT_EPOLL, WAIT_FUTEX, WAIT_SNAPSHOT,
       WAIT_SLEEP, WAIT_SLEEP_ABS, WAIT_N };
static const char *const wait_name[WAIT_N] = {"read", "ppoll", "pselect", "epoll",
                                              "futex", "snapshot", "stopsleep",
                                              "stopsleepAbs"};
struct wait_shared {
    unsigned int word;
    struct timespec timeout;
};
struct wait_result {
    long value;
    int payload, interrupted;
};
static struct wait_shared *shared;
static int release_pipe[2], confirmed_pipe[2], result_pipe[2], data_pipe[2], wait_epoll;
static int wait_case;

static long wait_number(void)
{
    switch (wait_case) {
    case WAIT_PPOLL: return SYS_ppoll;
    case WAIT_PSELECT: return SYS_pselect6;
    case WAIT_EPOLL: return SYS_epoll_pwait2;
    case WAIT_FUTEX:
    case WAIT_SNAPSHOT: return SYS_futex;
    case WAIT_SLEEP: return SYS_nanosleep;
    case WAIT_SLEEP_ABS: return SYS_clock_nanosleep;
    default: return SYS_read;
    }
}

/* Fresh blocks to compile while the wait is blocked, so that a runtime's own
 * work cannot interrupt it. One page is rewritten and re-executed a hundred
 * times, which also invalidates whatever was compiled from it. */
static void compile_fresh_blocks(void)
{
    uint32_t *page = mmap(NULL, 4096, PROT_READ | PROT_WRITE | PROT_EXEC,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(page != MAP_FAILED);
    for (unsigned round = 0; round < 100; round++) {
#if defined(__aarch64__)
        page[0] = 0x52800000u | (round & 0xffff) << 5; /* mov w0, #round */
        page[1] = 0xd65f03c0u;                         /* ret */
#else
        unsigned char *bytes = (unsigned char *)page;
        unsigned value = round;
        bytes[0] = 0xb8; /* mov $round,%eax */
        memcpy(bytes + 1, &value, 4);
        bytes[5] = 0xc3; /* ret */
#endif
        __builtin___clear_cache((char *)page, (char *)page + 8);
        require(((unsigned (*)(void))(uintptr_t)page)() == round);
    }
    require(!munmap(page, 4096));
}

static void *wait_controller(void *unused)
{
    char byte;
    (void)unused;
    require(read(release_pipe[0], &byte, 1) == 1);
    compile_fresh_blocks();
    require(write(confirmed_pipe[1], "C", 1) == 1);
    return NULL;
}

static struct wait_result wait_once(void)
{
    struct wait_result outcome;
    memset(&outcome, 0, sizeof(outcome));
    switch (wait_case) {
    case WAIT_PPOLL: {
        struct pollfd watched = {data_pipe[0], POLLIN, 0};
        outcome.value = call_raw((long)&watched, 1, (long)&shared->timeout, 0, 8, 0,
                                 SYS_ppoll);
        outcome.payload = watched.revents == POLLIN;
        break;
    }
    case WAIT_PSELECT: {
        fd_set readable;
        FD_ZERO(&readable);
        FD_SET(data_pipe[0], &readable);
        outcome.value = call_raw(data_pipe[0] + 1, (long)&readable, 0, 0,
                                 (long)&shared->timeout, 0, SYS_pselect6);
        outcome.payload = FD_ISSET(data_pipe[0], &readable) != 0;
        break;
    }
    case WAIT_EPOLL: {
        struct epoll_event event;
        memset(&event, 0, sizeof(event));
        outcome.value = call_raw(wait_epoll, (long)&event, 1, 0, 0, 8, SYS_epoll_pwait2);
        outcome.payload = event.data.u64 == 0x5eed && event.events == EPOLLIN;
        break;
    }
    case WAIT_FUTEX:
    case WAIT_SNAPSHOT:
        outcome.value = call_raw((long)&shared->word, FUTEX_WAIT, 0,
                                 (long)&shared->timeout, 0, 0, SYS_futex);
        outcome.payload = __atomic_load_n(&shared->word, __ATOMIC_ACQUIRE) == 1;
        break;
    case WAIT_SLEEP:
        /* seedbox-syscall-subject: nanosleep; bound-ms=20; invariant=a sleep stopped and continued while blocked completes through its restart block with result zero and no EINTR. */
        outcome.value = call_raw((long)&shared->timeout, 0, 0, 0, 0, 0, SYS_nanosleep);
        outcome.payload = 1;
        break;
    case WAIT_SLEEP_ABS:
        /* seedbox-syscall-subject: clock_nanosleep; bound-ms=20; invariant=an absolute sleep stopped and continued while blocked completes at its own deadline with result zero and no EINTR. */
        outcome.value = call_raw(CLOCK_MONOTONIC, TIMER_ABSTIME, (long)&shared->timeout, 0,
                                 0, 0, SYS_clock_nanosleep);
        outcome.payload = 1;
        break;
    default: {
        char byte = 0;
        outcome.value = call_raw(data_pipe[0], (long)&byte, 1, 0, 0, 0, SYS_read);
        outcome.payload = byte == 'W';
        break;
    }
    }
    if (outcome.value == -EINTR)
        outcome.interrupted = 1;
    return outcome;
}

static void waits(void)
{
    for (wait_case = 0; wait_case < WAIT_N; wait_case++) {
        char what[64];
        const int sleeping = wait_case == WAIT_SLEEP || wait_case == WAIT_SLEEP_ABS;
        struct epoll_event event;
        shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, -1,
                      0);
        require(shared != MAP_FAILED && !pipe(release_pipe) && !pipe(confirmed_pipe) &&
                !pipe(result_pipe) && !pipe(data_pipe));
        shared->word = 0;
        shared->timeout.tv_sec = 600;
        shared->timeout.tv_nsec = 0;
        if (sleeping) {
            shared->timeout.tv_sec = 0;
            shared->timeout.tv_nsec = 20000000L;
            if (wait_case == WAIT_SLEEP_ABS) {
                require(!clock_gettime(CLOCK_MONOTONIC, &shared->timeout));
                shared->timeout.tv_nsec += 20000000L;
                if (shared->timeout.tv_nsec >= 1000000000L) {
                    shared->timeout.tv_nsec -= 1000000000L;
                    shared->timeout.tv_sec++;
                }
            }
        }
        wait_epoll = epoll_create1(0);
        memset(&event, 0, sizeof(event));
        event.events = EPOLLIN;
        event.data.u64 = 0x5eed;
        require(wait_epoll >= 0 &&
                !epoll_ctl(wait_epoll, EPOLL_CTL_ADD, data_pipe[0], &event));

        pid_t child = fork();
        require(child >= 0);
        if (!child) {
            pthread_t controller;
            require(!close(result_pipe[0]) &&
                    !pthread_create(&controller, NULL, wait_controller, NULL));
            struct wait_result outcome = wait_once();
            if (wait_case == WAIT_EPOLL && outcome.value == -EINTR) {
                /* Linux returns EINTR from epoll after a stop and continue
                 * even with no handler installed. Keep that API result. */
                outcome = wait_once();
                outcome.interrupted = 1;
            }
            require(write(result_pipe[1], &outcome, sizeof(outcome)) ==
                        (ssize_t)sizeof(outcome) &&
                    !pthread_join(controller, NULL));
            _exit(0);
        }
        require(!close(result_pipe[1]));
        subject_done = 0;
        bad_entry = 0;
        require(observe(child, child, wait_number(), 0, 0));
        if (wait_case == WAIT_SNAPSHOT) {
            /* The kernel has copied the timeout; the application's own copy
             * becomes invalid, which cannot change the outcome. */
            shared->timeout.tv_sec = -1;
        } else {
            siginfo_t information;
            memset(&information, 0, sizeof(information));
            require(!kill(child, SIGSTOP) &&
                    !waitid(P_PID, child, &information, WSTOPPED) &&
                    information.si_code == CLD_STOPPED &&
                    information.si_status == SIGSTOP);
            memset(&information, 0, sizeof(information));
            require(!kill(child, SIGCONT) &&
                    !waitid(P_PID, child, &information, WCONTINUED) &&
                    information.si_code == CLD_CONTINUED &&
                    information.si_status == SIGCONT);
            if (!sleeping)
                require(observe(child, child, wait_number(), 0, 0));
        }
        require(write(release_pipe[1], "G", 1) == 1);
        char byte;
        require(read(confirmed_pipe[0], &byte, 1) == 1);
        if (!sleeping) {
            require(observe(child, child, wait_number(), 0, 0));
            if (wait_case == WAIT_FUTEX || wait_case == WAIT_SNAPSHOT) {
                __atomic_store_n(&shared->word, 1, __ATOMIC_RELEASE);
                require(syscall(SYS_futex, &shared->word, FUTEX_WAKE, 1, NULL, NULL, 0) ==
                        1);
            } else {
                require(write(data_pipe[1], "W", 1) == 1);
            }
        }
        struct wait_result outcome;
        int status = 0;
        require(read(result_pipe[0], &outcome, sizeof(outcome)) ==
                    (ssize_t)sizeof(outcome) &&
                waitpid(child, &status, 0) == child && WIFEXITED(status) &&
                !WEXITSTATUS(status));
        long want = wait_case == WAIT_FUTEX || wait_case == WAIT_SNAPSHOT || sleeping ? 0 : 1;
        snprintf(what, sizeof(what), "wait %s", wait_name[wait_case]);
        check(what, outcome.value == want && outcome.payload && !bad_entry &&
                        outcome.interrupted == (wait_case == WAIT_EPOLL));
        if (outcome.value != want || !outcome.payload)
            fprintf(stderr, "wait %s value=%ld payload=%d interrupted=%d\n",
                    wait_name[wait_case], outcome.value, outcome.payload,
                    outcome.interrupted);
        require(!close(wait_epoll) && !close(release_pipe[0]) && !close(release_pipe[1]) &&
                !close(confirmed_pipe[0]) && !close(confirmed_pipe[1]) &&
                !close(result_pipe[0]) && !close(data_pipe[0]) && !close(data_pipe[1]) &&
                !munmap(shared, 4096));
    }
}

/* ---- Temporary masks that unblock an already pending signal.
 *
 * pselect6 and rt_sigsuspend must take the pending signal at once, run the
 * handler and report EINTR, without ever blocking; a runtime that services
 * the temporary mask itself would lose the signal or the result. */
static int pending_handled;
static void on_pending(int sig)
{
    if (sig != SIGUSR2)
        _exit(3);
    pending_handled++;
}

static void properties(void)
{
    enum { ROUNDS = 50 };
    struct sigaction action;
    sigset_t blocked_signals, empty;
    int eintr[2] = {0, 0};
    memset(&action, 0, sizeof(action));
    action.sa_handler = on_pending;
    sigemptyset(&action.sa_mask);
    require(!sigaction(SIGUSR2, &action, NULL));
    sigemptyset(&blocked_signals);
    sigaddset(&blocked_signals, SIGUSR2);
    sigemptyset(&empty);
    require(!pthread_sigmask(SIG_BLOCK, &blocked_signals, NULL));
    for (int round = 0; round < ROUNDS; round++) {
        struct timespec limit = {5, 0};
        require(!raise(SIGUSR2));
        eintr[0] += pselect(0, NULL, NULL, NULL, &limit, &empty) < 0 && errno == EINTR;
        require(!raise(SIGUSR2));
        eintr[1] += sigsuspend(&empty) < 0 && errno == EINTR;
    }
    require(!pthread_sigmask(SIG_UNBLOCK, &blocked_signals, NULL));
    check("pselect6 takes a pending signal under its temporary mask",
          eintr[0] == ROUNDS);
    check("rt_sigsuspend takes a pending signal under its temporary mask",
          eintr[1] == ROUNDS);
    check("every temporary-mask wait ran its handler",
          pending_handled == 2 * ROUNDS);
}

int main(void)
{
    uint32_t settings[2] = {0};
    char path[80];
    setbuf(stdout, NULL);
    int fd = open("/settings", O_RDONLY | O_CLOEXEC);
    require(fd >= 0 && read(fd, settings, sizeof(settings)) == sizeof(settings) &&
            !close(fd));
    int active = settings[0] != 0;
    require(stats() == active);
    uint64_t compiled = stats_values[STAT_COMPILED], debits = stats_values[STAT_DEBITS];
    require(!active || (compiled && debits));
    /* The guest's root is flat, so procfs has to be mounted here. A host
     * container used to pre-check the fixture already has one and refuses;
     * the readable file below is the actual requirement either way. */
    if (!mkdir("/proc", 0755) || errno == EEXIST)
        (void)mount("proc", "/proc", "proc", 0, NULL);
    /* Every blocked-entry observation in this fixture rests on this file. */
    snprintf(path, sizeof(path), "/proc/self/task/%d/syscall", (int)syscall(SYS_gettid));
    fd = open(path, O_RDONLY | O_CLOEXEC);
    require(fd >= 0 && !close(fd));
    timer_slack_ns = prctl(PR_GET_TIMERSLACK);
    require(timer_slack_ns >= 0);
    for (size_t i = 0; i < sizeof(stream); i++)
        stream[i] = (unsigned char)(i % 251);
    for (int mode = 0; mode < 3; mode++)
        memset(letters[mode], '.', SEL_N);
    puts("DYNAMIC READY");

    matrix();
    sleeps();
    waits();
    properties();

    require(stats() == active);
    /* The counter oracle: an unarmed run would pass every check above. */
    require(!active || (stats_values[STAT_COMPILED] > compiled &&
                        stats_values[STAT_DEBITS] > debits));
    for (int mode = 0; mode < 3; mode++)
        printf("DYNAMIC RESTART %s %s\n", mode_name[mode], letters[mode]);
    if (failures) {
        fprintf(stderr, "RESTART failures=%d of %d\n", failures, checks);
        return 86;
    }
    printf("DYNAMIC RESTART %d checks %d skipped\n", checks, skipped);
    return 0;
}
