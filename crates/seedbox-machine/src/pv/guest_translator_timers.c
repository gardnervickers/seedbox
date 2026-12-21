/* Timers and clocks, as determinism oracles.
 *
 * The translator runs the application's instructions from a private cache and
 * charges simulated time for the work it does, so every timer the application
 * arms expires against a clock whose rate the translator itself decides. The
 * original native corpus compared two independent real clocks against each
 * other; inside this guest there is exactly one clock -- simulated time -- and
 * comparing it with itself proves nothing. The populations are kept and the
 * oracle changes, which splits what this fixture reports into two classes that
 * are deliberately never mixed.
 *
 * CLASS ONE, period-invariant facts, the first report line. Counts, orderings,
 * errno results and state transitions that do not depend on how much simulated
 * time a stretch of user code consumes: every armed timer fired exactly once,
 * the thread a SIGEV_THREAD_ID timer named is the thread that ran its handler,
 * a disarmed ITIMER_REAL forgets its interval while the CPU itimers keep
 * theirs, timer_settime hands back the value it replaced, a dead thread id is
 * refused with EINVAL, queued realtime signals are delivered once each with no
 * loss and no duplicates, and overrun accounting holds together: one signal
 * is pending however many times a blocked periodic timer expired, the two
 * interfaces that report its overruns (si_overrun and timer_getoverrun) agree,
 * and over the same window a period five times as long accounts for strictly
 * fewer expirations, because the ratio of window to period decides that and no
 * host time does. The same binary at period 0 (no translation), period 1 and
 * period 97 must print this line identically.
 *
 * CLASS TWO, time-dependent observations, the second report line. The exact
 * expiry counts, the delivery order, the overrun values, the remaining times
 * timer_settime and getitimer hand back, the CPU time a loop accrued and the
 * monotonic clock at the finish. These legitimately differ between an
 * untranslated and a translated run and between periods, because the charge
 * model differs: at period 0 a pure userspace spin advances no simulated time
 * at all, while under translation every logical block charges. They are
 * therefore never compared across periods. They are the determinism oracle
 * instead: the host replays one translated period from a checkpoint taken at a
 * different stop spacing, and the fresh boot, the restored checkpoint and a
 * second fresh boot must print this line byte for byte. A difference between
 * those legs is a determinism defect -- host interruption or stop spacing
 * leaking into guest time -- not a reason to move an observation out of the
 * oracle.
 *
 * What advances simulated time here, since one guest CPU runs everything and a
 * userspace spin advances nothing at period 0:
 *   - A deadline reached while every thread is blocked in the kernel. Waiting
 *     for a timer therefore means blocking in read() on a timerfd, in
 *     rt_sigtimedwait with no deadline, in ppoll or on a futex -- never
 *     spinning. advance_us() below is the fixture's one-shot timerfd: its
 *     positive signal is the expiry of the timer that is this family's own
 *     subject.
 *   - A system call's charge. Loops that poll kernel state (sigpending, a
 *     liveness tgkill) make one syscall an iteration, so they advance time and
 *     terminate; a timer armed for a microsecond is pending after one or two.
 *   - A CPU-time timer needs CPU time, which only accrues on ticks that
 *     interrupt a running task, so the one group whose subject is a CPU clock
 *     spends a bounded count of priced system calls deliberately. The count,
 *     not any elapsed time, bounds the loop.
 *
 * Populations ported, from the native corpus:
 *   - setitimer REAL/VIRTUAL/PROF disarmed-state reads: three whiches by ten
 *     argument shapes, with the errno, the retained state and the old value
 *     checked for each.
 *   - Concurrent old-value chains: three kinds, two writing threads and one
 *     thread issuing only rejected calls, 128 transactions each; the observed
 *     previous intervals must be exactly the chain that was installed.
 *   - The generated itimer program: 7 cases and 42 operations, embedded below
 *     as a C table rather than parsed from JSON. Its microsecond waits are
 *     divided by POP_DIVISOR so the whole fixture fits the host's simulated
 *     boot budget; nothing else about the program is changed. The wait is a
 *     monotonic deadline, so the six CPU-clock cases do not expire during it
 *     and their checked invariants are the state transitions. Actual CPU-time
 *     delivery is the cpu_clocks group's subject instead.
 *   - POSIX timer targets and replacement: rounds of SIGEV_SIGNAL,
 *     SIGEV_THREAD and SIGEV_THREAD_ID timers aimed at two threads blocked in
 *     read(), one of which is replaced on alternate rounds, after which its
 *     old thread id is refused.
 *   - A thread-directed timer signal that stays with its thread while that
 *     thread blocks it behind a lower-numbered signal's nested handlers, with
 *     a second thread that has everything unblocked and must never run it.
 *   - timerfd reads with expiry counts, re-arm, disarm and the argument
 *     errors; CPU clocks and a CPU-time timer; timer_getoverrun and si_overrun
 *     for a periodic timer whose signal was blocked across many periods.
 *   - The signal storm: rounds of queued realtime signals interleaved with
 *     waiters blocked in read() and ppoll(), each interrupted by its own
 *     thread-directed periodic timer, plus a periodic timer whose overruns are
 *     accounted.
 *
 * Left out, with reasons: the runtime's own interval-timer multiplexing model
 * and its client timers, which have no analogue here; every comparison of two
 * real clocks, along with the stalled/inconclusive machinery and the
 * tolerances that existed only to absorb their noise; and SIGEV_THREAD at the
 * original scale, because each notification costs a thread and the invariant
 * it carries -- one callback per expiry, on none of the known threads -- is
 * already pinned by a handful. Round and timer counts are smaller than the
 * native corpus's throughout: a guest boot pays for each deadline in simulated
 * time, and the invariants above are per-timer, not per-population-size.
 *
 * The fixture checks itself and prints its two lines; the readiness marker
 * before the metered work is there for the host's mid-run checkpoint. The
 * statistics prctl is the counter oracle: it must refuse an untranslated run
 * and report growing compiled blocks and debits in a translated one. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/futex.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/timerfd.h>
#include <time.h>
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

/* musl exposes the thread-id member of struct sigevent as a macro; glibc
 * names it inside its own union. */
#ifndef sigev_notify_thread_id
#define sigev_notify_thread_id _sigev_un._tid
#endif

static int failures, checks;
static void check(const char *what, int ok)
{
    checks++;
    if (!ok) {
        fprintf(stderr, "TIMERS FAIL %s\n", what);
        failures++;
    }
}

/* A broken prerequisite of the fixture, not a translator result. */
#define require(test) do { if (!(test)) { \
    fprintf(stderr, "timers prerequisite at line %d failed, errno=%d\n", __LINE__, errno); \
    _exit(1); \
} } while (0)

static uint64_t stats_values[SB_STATS_BYTES / 8];
static int stats(void)
{
    int rc = prctl(SB_STATS, stats_values, sizeof(stats_values), 0, 0);
    require(!rc || errno == EINVAL);
    return !rc;
}

/* ---- Class two. Every time-dependent observation is folded into one
 * digest and a few named totals, so the replay legs compare them exactly
 * without the console carrying thousands of timestamps. */
static uint64_t observed = 0xcbf29ce484222325ull;
static void note(uint64_t value)
{
    observed = (observed ^ value) * 0x100000001b3ull;
}

static long seen_expiries, seen_overrun, seen_eintr, seen_accounted, seen_cpu_loops;
static unsigned long long seen_timerfd;

/* ---- Small kernel primitives the fixture uses everywhere. */
static pid_t this_thread(void)
{
    return (pid_t)syscall(SYS_gettid);
}

static uint64_t now_ns(clockid_t clock)
{
    struct timespec spec;
    require(!clock_gettime(clock, &spec));
    return (uint64_t)spec.tv_sec * 1000000000ull + (uint64_t)spec.tv_nsec;
}

static void futex_wake_all(volatile uint32_t *word)
{
    syscall(SYS_futex, word, FUTEX_WAKE_PRIVATE, INT_MAX, NULL, NULL, 0);
}

/* Blocks until the word reaches `target`. The waker is a signal handler or
 * another thread; the kernel wait is the positive signal. */
static void futex_wait_until(volatile uint32_t *word, uint32_t target)
{
    for (;;) {
        const uint32_t value = __atomic_load_n(word, __ATOMIC_ACQUIRE);
        if (value >= target)
            return;
        syscall(SYS_futex, word, FUTEX_WAIT_PRIVATE, value, NULL, NULL, 0);
    }
}

/* The all-zero registration that disarms, in each interface's own type. */
static const struct itimerval itimer_off;
static const struct itimerspec timer_off;

/* Arming ITIMER_VIRTUAL or ITIMER_PROF adds one tick to the requested value,
 * so the timer cannot fire before the time asked for has been spent; a read
 * taken straight afterwards therefore reports more than was asked. The guest
 * runs at 100 Hz, and a host with a shorter tick rounds up by less, so this
 * bounds the round-up everywhere. */
#define ITIMER_TICK_SLACK_US 10000

/* The fixture's own one-shot timerfd. Its read blocks in the kernel until the
 * timer expires, which is how simulated time reaches a deadline with no
 * thread running: the positive signal is the expiry itself. */
static int clock_fd = -1;
static void advance_us(long microseconds)
{
    if (microseconds <= 0)
        return;
    const struct itimerspec once = {
        {0, 0}, {microseconds / 1000000, (microseconds % 1000000) * 1000}};
    uint64_t count = 0;
    require(!timerfd_settime(clock_fd, 0, &once, NULL));
    require(read(clock_fd, &count, sizeof(count)) == (ssize_t)sizeof(count));
    require(count == 1);
}

static uint64_t mask_of(int signal)
{
    return 1ull << (signal - 1);
}

/* The kernel's own view of the blocked mask: the C library hides the signals
 * it reserves for itself from sigprocmask. */
static void block_signal(int signal, int blocked)
{
    const uint64_t one = mask_of(signal);
    require(!syscall(SYS_rt_sigprocmask, blocked ? SIG_BLOCK : SIG_UNBLOCK, &one, NULL, 8));
}

/* Every signal this fixture uses, for masking a thread that must not take
 * one. The C library's own reserved signals are deliberately left alone and
 * the mask goes in through the raw system call: musl drives its SIGEV_THREAD
 * timers with a reserved realtime signal of its own, and blocking that in one
 * of its notification threads stops the timer it belongs to from being
 * deleted. */
static uint64_t fixture_signals(void)
{
    uint64_t mask = mask_of(SIGALRM) | mask_of(SIGVTALRM) | mask_of(SIGPROF);
    for (int signal = SIGRTMIN; signal <= SIGRTMIN + 15; signal++)
        mask |= mask_of(signal);
    return mask;
}

/* The C libraries disagree about how timer_delete reports a refusal: glibc
 * returns -1 with errno set, musl hands back the kernel's negative errno. Both
 * are the kernel refusing the call. */
static int refused(long result, int expected)
{
    return result == -expected || (result == -1 && errno == expected);
}

static int pending_signal(int signal)
{
    uint64_t pending = 0;
    require(!syscall(SYS_rt_sigpending, &pending, 8));
    return (pending & mask_of(signal)) != 0;
}

static void install(int signal, void (*handler)(int, siginfo_t *, void *), int flags)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = handler;
    action.sa_flags = SA_SIGINFO | flags;
    sigemptyset(&action.sa_mask);
    require(!sigaction(signal, &action, NULL));
}

static void restore_default(int signal)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_handler = SIG_DFL;
    require(!sigaction(signal, &action, NULL));
}

/* ---- Group one: disarmed setitimer state. Three whiches by ten argument
 * shapes. No timer is ever armed, so nothing here depends on time; the
 * contrast the group pins down is that disarming ITIMER_REAL clears its
 * interval while the two CPU itimers retain theirs. */
static void itimer_state(void)
{
    const size_t page = (size_t)sysconf(_SC_PAGESIZE);
    void *readonly = mmap(NULL, page, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    require(readonly != MAP_FAILED);
    long errnos = 0, states = 0, olds = 0, shapes = 0;
    for (int which = 0; which < 3; which++) {
        const long keeps_interval = which != ITIMER_REAL;
        for (int shape = 0; shape < 10; shape++) {
            const struct itimerval first = {{17, 1234}, {0, 0}};
            struct itimerval second = {{29, 5678}, {0, 0}};
            require(!setitimer(which, &first, NULL));
            struct itimerval old = {{-1, -1}, {-1, -1}}, invalid = second;
            const void *in = &second;
            void *out = &old;
            int target = which, want_errno = 0;
            long want_usec = 5678, want_sec = 29;
            switch (shape) {
            case 0: break; /* valid-old */
            case 1: in = (void *)1; want_errno = EFAULT; want_sec = 17; want_usec = 1234; break;
            case 2: out = (void *)1; want_errno = EFAULT; break;
            case 3: out = readonly; want_errno = EFAULT; break;
            case 4: target = 3; want_errno = EINVAL; want_sec = 17; want_usec = 1234; break;
            case 5:
                invalid.it_interval.tv_usec = 1000000;
                in = &invalid;
                want_errno = EINVAL;
                want_sec = 17;
                want_usec = 1234;
                break;
            case 6:
                in = (void *)1;
                target = -1;
                want_errno = EFAULT;
                want_sec = 17;
                want_usec = 1234;
                break;
            case 7:
                invalid.it_value.tv_sec = -1;
                in = &invalid;
                out = (void *)1;
                want_errno = EINVAL;
                want_sec = 17;
                want_usec = 1234;
                break;
            case 8: in = NULL; want_sec = 0; want_usec = 0; break;
            default: out = &second; break; /* aliased-input-old */
            }
            shapes++;
            errno = 0;
            const long rc = syscall(SYS_setitimer, target, in, out);
            const int failed = errno;
            errnos += want_errno ? (rc == -1 && failed == want_errno) : rc == 0;
            struct itimerval got;
            require(!getitimer(which, &got));
            states += got.it_interval.tv_sec == (keeps_interval ? want_sec : 0) &&
                got.it_interval.tv_usec == (keeps_interval ? want_usec : 0) &&
                !got.it_value.tv_sec && !got.it_value.tv_usec;
            if (!rc) {
                const struct itimerval *previous = out;
                olds += previous->it_interval.tv_sec == (keeps_interval ? 17 : 0) &&
                    previous->it_interval.tv_usec == (keeps_interval ? 1234 : 0) &&
                    !previous->it_value.tv_sec && !previous->it_value.tv_usec;
            }
        }
        require(!setitimer(which, &itimer_off, NULL));
    }
    require(!munmap(readonly, page));
    check("every setitimer argument shape reports its own errno", errnos == 30 && shapes == 30);
    check("a disarmed REAL itimer forgets its interval and the CPU itimers keep theirs",
          states == 30);
    /* Three of the ten shapes per which succeed and write an old value: the
     * plain one, the null input that disarms, and the aliased buffer. */
    check("a successful setitimer hands back the interval it replaced", olds == 9);
}

/* ---- Group two: concurrent old-value chains. Two threads install intervals
 * on a disarmed itimer and read back the one they replaced; a third issues
 * only rejected calls. Whatever the interleaving, the previous values the
 * successful calls observed are exactly the chain that was installed, so
 * every interval appears once. */
#define CHAIN_N 128
static long chain_previous[2][CHAIN_N];
static int chain_kind;
static volatile uint32_t chain_gate;
static long chain_rejected, chain_queried;

static void *chain_worker(void *argument)
{
    const long id = (long)(intptr_t)argument;
    __atomic_add_fetch(&chain_gate, 1, __ATOMIC_RELEASE);
    futex_wake_all(&chain_gate);
    futex_wait_until(&chain_gate, 3);
    for (int i = 0; i < CHAIN_N; i++) {
        if (id == 2) {
            const struct itimerval bad = {{0, 1000000}, {0, 0}};
            errno = 0;
            const long rejected = syscall(SYS_setitimer, chain_kind, &bad, NULL) == -1 &&
                errno == EINVAL;
            errno = 0;
            const long faulted = syscall(SYS_setitimer, chain_kind, (void *)1, NULL) == -1 &&
                errno == EFAULT;
            __atomic_add_fetch(&chain_rejected, rejected + faulted, __ATOMIC_RELAXED);
        } else {
            struct itimerval set = {{id * CHAIN_N + i + 1, 0}, {0, 0}}, old;
            require(!setitimer(chain_kind, &set, &old));
            require(!old.it_value.tv_sec && !old.it_value.tv_usec && !old.it_interval.tv_usec);
            chain_previous[id][i] = old.it_interval.tv_sec;
        }
        struct itimerval got;
        require(!getitimer(chain_kind, &got));
        require(!got.it_value.tv_sec && !got.it_value.tv_usec && !got.it_interval.tv_usec);
        require(got.it_interval.tv_sec >= 0 && got.it_interval.tv_sec <= 2 * CHAIN_N);
        __atomic_add_fetch(&chain_queried, 1, __ATOMIC_RELAXED);
    }
    return NULL;
}

static void itimer_chains(void)
{
    long chains = 0;
    chain_rejected = chain_queried = 0;
    for (chain_kind = 0; chain_kind < 3; chain_kind++) {
        pthread_t threads[3];
        struct itimerval last;
        require(!setitimer(chain_kind, &itimer_off, NULL));
        chain_gate = 0;
        for (long i = 0; i < 3; i++)
            require(!pthread_create(&threads[i], NULL, chain_worker, (void *)(intptr_t)i));
        for (int i = 0; i < 3; i++)
            require(!pthread_join(threads[i], NULL));
        require(!getitimer(chain_kind, &last));
        int counted[2 * CHAIN_N + 1];
        memset(counted, 0, sizeof(counted));
        require(!last.it_value.tv_sec && !last.it_value.tv_usec && !last.it_interval.tv_usec);
        require(last.it_interval.tv_sec >= 0 && last.it_interval.tv_sec <= 2 * CHAIN_N);
        counted[last.it_interval.tv_sec]++;
        for (int t = 0; t < 2; t++)
            for (int i = 0; i < CHAIN_N; i++) {
                require(chain_previous[t][i] >= 0 && chain_previous[t][i] <= 2 * CHAIN_N);
                counted[chain_previous[t][i]]++;
            }
        long chained = 1;
        if (chain_kind == ITIMER_REAL) {
            /* A disarmed REAL itimer never keeps an interval, so every
             * observation in the chain is zero. */
            chained = counted[0] == 2 * CHAIN_N + 1;
        } else {
            for (int i = 0; i <= 2 * CHAIN_N; i++)
                chained &= counted[i] == 1;
        }
        chains += chained;
        require(!setitimer(chain_kind, &itimer_off, NULL));
    }
    check("the observed previous intervals are exactly the chain installed", chains == 3);
    check("concurrent rejected calls change nothing", chain_rejected == 3 * 2 * CHAIN_N);
    check("every transaction read the state back", chain_queried == 3 * 3 * CHAIN_N);
}

/* ---- Group three: the generated itimer program, 7 cases and 42 operations.
 *
 * Source: the native corpus's population.json, itself generated from
 * gen_itcase. kind 0 sets, 1 gets, 2 calls alarm(); `other` runs the
 * operation on a second thread. The value, interval and alarm columns are the
 * generated ones; the wait column is divided by POP_DIVISOR and spent on a
 * monotonic deadline. */
#define POP_CASES 7
#define POP_DIVISOR 8
enum { IT_SET, IT_GET, IT_ALARM };

struct operation {
    int which_case, kind, other, alarm_sec;
    long value_us, interval_us, wait_us;
};

static const int pop_which[POP_CASES] = {ITIMER_REAL, ITIMER_VIRTUAL, ITIMER_VIRTUAL,
                                         ITIMER_VIRTUAL, ITIMER_VIRTUAL, ITIMER_VIRTUAL,
                                         ITIMER_VIRTUAL};

static const struct operation pop_program[] = {
    /* case 0, ITIMER_REAL, seven generated operations */
    {0, IT_ALARM, 0, 1, 0, 0, 97556},
    {0, IT_SET, 1, 0, 92586, 0, 84091},
    {0, IT_ALARM, 0, 0, 0, 0, 72936},
    {0, IT_SET, 1, 0, 57685, 20320, 40134},
    {0, IT_SET, 1, 0, 79342, 0, 62021},
    {0, IT_SET, 0, 0, 52398, 0, 65162},
    {0, IT_SET, 0, 0, 84258, 0, 33039},
    /* case 1, six generated operations */
    {1, IT_GET, 0, 0, 0, 0, 97556},
    {1, IT_SET, 0, 0, 92586, 0, 96013},
    {1, IT_SET, 0, 0, 0, 0, 27281},
    {1, IT_SET, 0, 0, 56044, 0, 96630},
    {1, IT_SET, 0, 0, 0, 0, 40134},
    {1, IT_SET, 0, 0, 79342, 0, 100522},
    /* case 2, five generated operations */
    {2, IT_SET, 0, 0, 22470, 0, 14864},
    {2, IT_SET, 0, 0, 68011, 0, 72936},
    {2, IT_SET, 0, 0, 57685, 20320, 2413},
    {2, IT_SET, 0, 0, 99646, 0, 78278},
    {2, IT_GET, 0, 0, 0, 0, 62021},
    /* case 3, four generated operations */
    {3, IT_SET, 0, 0, 92586, 0, 96013},
    {3, IT_SET, 0, 0, 0, 0, 27281},
    {3, IT_SET, 0, 0, 56044, 0, 96630},
    {3, IT_SET, 0, 0, 0, 0, 40134},
    /* case 4, six generated operations */
    {4, IT_SET, 0, 0, 80864, 17091, 97011},
    {4, IT_SET, 0, 0, 85158, 0, 18685},
    {4, IT_SET, 0, 0, 7413, 18949, 81646},
    {4, IT_GET, 0, 0, 0, 0, 78278},
    {4, IT_GET, 0, 0, 0, 0, 62021},
    {4, IT_SET, 0, 0, 52398, 0, 78576},
    /* case 5, three generated operations */
    {5, IT_SET, 0, 0, 4013, 0, 97011},
    {5, IT_SET, 0, 0, 85158, 0, 18685},
    {5, IT_SET, 0, 0, 7413, 18949, 81646},
    /* case 6, four generated operations */
    {6, IT_SET, 0, 0, 0, 0, 84091},
    {6, IT_SET, 0, 0, 90936, 0, 3044},
    {6, IT_SET, 0, 0, 66320, 38134, 100949},
    {6, IT_SET, 0, 0, 49278, 25021, 72254},
};

/* The helper thread runs the operations the program marks `other`. */
static volatile uint32_t pop_request, pop_reply;
static const struct operation *pop_pending;
static int pop_which_pending;
static struct itimerval pop_result_old;
static unsigned pop_result_alarm;
static volatile uint32_t pop_quit;

static int run_operation(const struct operation *o, int which, struct itimerval *old,
                         unsigned *alarm_old)
{
    if (o->kind == IT_ALARM) {
        *alarm_old = alarm((unsigned)o->alarm_sec);
        return 0;
    }
    if (o->kind == IT_GET)
        return getitimer(which, old);
    const struct itimerval value = {
        {o->interval_us / 1000000, o->interval_us % 1000000},
        {o->value_us / 1000000, o->value_us % 1000000}};
    return setitimer(which, &value, old);
}

static void *pop_helper(void *argument)
{
    (void)argument;
    uint32_t served = 0;
    for (;;) {
        futex_wait_until(&pop_request, served + 1);
        if (__atomic_load_n(&pop_quit, __ATOMIC_ACQUIRE))
            return NULL;
        served++;
        memset(&pop_result_old, 0, sizeof(pop_result_old));
        pop_result_alarm = 0;
        require(!run_operation(pop_pending, pop_which_pending, &pop_result_old,
                               &pop_result_alarm));
        __atomic_store_n(&pop_reply, served, __ATOMIC_RELEASE);
        futex_wake_all(&pop_reply);
    }
}

static volatile sig_atomic_t pop_deliveries[3];
static volatile sig_atomic_t pop_wrong_thread;
static pid_t pop_main;

static void pop_handler(int signal, siginfo_t *info, void *context)
{
    (void)info;
    (void)context;
    if (this_thread() != pop_main) {
        pop_wrong_thread++;
        return;
    }
    pop_deliveries[signal == SIGALRM ? 0 : signal == SIGVTALRM ? 1 : 2]++;
}

static void population(void)
{
    pop_main = this_thread();
    install(SIGALRM, pop_handler, SA_RESTART);
    install(SIGVTALRM, pop_handler, SA_RESTART);
    install(SIGPROF, pop_handler, SA_RESTART);
    pthread_t helper;
    uint32_t issued = 0;
    /* The helper inherits this fixture's signals blocked, so every
     * process-directed itimer signal the group raises belongs to the main
     * thread. */
    const uint64_t ours = fixture_signals();
    uint64_t previous = 0;
    require(!syscall(SYS_rt_sigprocmask, SIG_BLOCK, &ours, &previous, 8));
    require(!pthread_create(&helper, NULL, pop_helper, NULL));
    require(!syscall(SYS_rt_sigprocmask, SIG_SETMASK, &previous, NULL, 8));
    long operations = 0, intervals = 0, remainders = 0, alarms = 0;
    const size_t total = sizeof(pop_program) / sizeof(pop_program[0]);
    size_t index = 0;
    for (int which_case = 0; which_case < POP_CASES; which_case++) {
        const int which = pop_which[which_case];
        require(!setitimer(which, &itimer_off, NULL));
        long expected_interval = 0, armed = 0;
        for (;;) {
            const struct operation final = {
                which_case, IT_SET, 0, 0, 0, 0, which == ITIMER_REAL ? 50000 : 100000};
            const int last = index >= total || pop_program[index].which_case != which_case;
            const struct operation *o = last ? &final : &pop_program[index];
            struct itimerval old;
            unsigned alarm_old = 0;
            memset(&old, 0, sizeof(old));
            if (o->other) {
                pop_pending = o;
                pop_which_pending = which;
                issued++;
                __atomic_store_n(&pop_request, issued, __ATOMIC_RELEASE);
                futex_wake_all(&pop_request);
                futex_wait_until(&pop_reply, issued);
                old = pop_result_old;
                alarm_old = pop_result_alarm;
            } else {
                require(!run_operation(o, which, &old, &alarm_old));
            }
            operations++;
            if (o->kind == IT_ALARM) {
                /* alarm() rounds any sub-second remainder up, so the only
                 * period-invariant fact is the bound; the value is class two. */
                alarms += alarm_old <= 1;
                note((uint64_t)alarm_old);
                /* alarm() installs a REAL itimer with no interval. */
                expected_interval = 0;
                armed = (long)o->alarm_sec * 1000000;
            } else {
                intervals += old.it_interval.tv_sec * 1000000 + old.it_interval.tv_usec ==
                    expected_interval;
                const long remaining = old.it_value.tv_sec * 1000000 + old.it_value.tv_usec;
                const long ceiling = armed + (which == ITIMER_REAL ? 0 : ITIMER_TICK_SLACK_US);
                remainders += remaining >= 0 && remaining <= ceiling &&
                    old.it_value.tv_usec >= 0 && old.it_value.tv_usec < 1000000;
                note((uint64_t)remaining);
                if (o->kind != IT_GET) {
                    expected_interval = o->interval_us;
                    armed = o->value_us;
                }
            }
            if (!last)
                index++;
            advance_us(o->wait_us / POP_DIVISOR);
            if (last)
                break;
        }
        require(!setitimer(which, &itimer_off, NULL));
    }
    __atomic_store_n(&pop_quit, 1, __ATOMIC_RELEASE);
    issued++;
    __atomic_store_n(&pop_request, issued, __ATOMIC_RELEASE);
    futex_wake_all(&pop_request);
    require(!pthread_join(helper, NULL));
    restore_default(SIGALRM);
    restore_default(SIGVTALRM);
    restore_default(SIGPROF);
    check("the program ran its 7 cases and 42 operations", operations == 42);
    check("every operation handed back the interval the previous one installed",
          intervals == 40);
    check("every remaining time is within the value that was armed", remainders == 40);
    check("alarm reports at most the second it had left", alarms == 2);
    check("no itimer signal reached another thread", !pop_wrong_thread);
    for (int i = 0; i < 3; i++) {
        seen_expiries += pop_deliveries[i];
        note((uint64_t)pop_deliveries[i]);
    }
}

/* ---- Group four: POSIX timer state, old values and argument errors. */
/* The two groups that use this signal keep it blocked and dequeue it with
 * sigtimedwait, so the handler exists only to keep the disposition off the
 * default, and a delivery through it is itself a failure. */
static volatile sig_atomic_t state_unexpected;

static void state_handler(int signal, siginfo_t *info, void *context)
{
    (void)signal;
    (void)info;
    (void)context;
    state_unexpected++;
}

#define STATE_SIGNAL (SIGRTMIN + 3)

static void posix_state(void)
{
    install(STATE_SIGNAL, state_handler, 0);
    struct sigevent event;
    memset(&event, 0, sizeof(event));
    event.sigev_notify = SIGEV_SIGNAL;
    event.sigev_signo = STATE_SIGNAL;
    timer_t timer;
    require(!timer_create(CLOCK_MONOTONIC, &event, &timer));

    /* Arm, replace and disarm: each call reports the one before it. */
    const struct itimerspec first = {{0, 20000000}, {0, 30000000}};
    const struct itimerspec second = {{0, 11000000}, {0, 40000000}};
    struct itimerspec old;
    long chained = 0;
    require(!timer_settime(timer, 0, &first, NULL));
    memset(&old, 0, sizeof(old));
    require(!timer_settime(timer, 0, &second, &old));
    chained += old.it_interval.tv_nsec == 20000000 && old.it_value.tv_nsec > 0 &&
        old.it_value.tv_nsec <= 30000000 && !old.it_value.tv_sec;
    note((uint64_t)old.it_value.tv_nsec);
    memset(&old, 0, sizeof(old));
    require(!timer_gettime(timer, &old));
    chained += old.it_interval.tv_nsec == 11000000 && old.it_value.tv_nsec > 0 &&
        old.it_value.tv_nsec <= 40000000;
    note((uint64_t)old.it_value.tv_nsec);
    memset(&old, 0, sizeof(old));
    require(!timer_settime(timer, 0, &timer_off, &old));
    chained += old.it_interval.tv_nsec == 11000000 && old.it_value.tv_nsec > 0;
    note((uint64_t)old.it_value.tv_nsec);
    check("a POSIX timer reports the value and interval each call replaced", chained == 3);

    /* Unlike setitimer on a CPU itimer, disarming a POSIX timer clears the
     * interval the kernel would have rearmed with. */
    memset(&old, 0, sizeof(old));
    require(!timer_gettime(timer, &old));
    check("a disarmed POSIX timer keeps no interval",
          !old.it_interval.tv_sec && !old.it_interval.tv_nsec && !old.it_value.tv_sec &&
              !old.it_value.tv_nsec);

    long rejected = 0;
    struct itimerspec bad = first;
    bad.it_value.tv_nsec = 1000000000;
    errno = 0;
    rejected += timer_settime(timer, 0, &bad, NULL) == -1 && errno == EINVAL;
    bad = first;
    bad.it_interval.tv_nsec = -1;
    errno = 0;
    rejected += timer_settime(timer, 0, &bad, NULL) == -1 && errno == EINVAL;
    bad = first;
    bad.it_value.tv_sec = -1;
    errno = 0;
    rejected += timer_settime(timer, 0, &bad, NULL) == -1 && errno == EINVAL;
    errno = 0;
    memset(&event, 0, sizeof(event));
    event.sigev_notify = SIGEV_SIGNAL;
    event.sigev_signo = STATE_SIGNAL;
    timer_t unmade;
    /* A negative clock id encodes a process or thread CPU clock, so the
     * unknown id has to be a large positive one. */
    rejected += timer_create((clockid_t)1000, &event, &unmade) == -1 && errno == EINVAL;
    errno = 0;
    event.sigev_signo = 4096;
    rejected += timer_create(CLOCK_MONOTONIC, &event, &unmade) == -1 && errno == EINVAL;
    check("a POSIX timer refuses out-of-range arguments", rejected == 5);

    /* An absolute deadline already in the past expires at once; its delivery
     * reports no overrun and the timer is a one-shot. */
    state_unexpected = 0;
    block_signal(STATE_SIGNAL, 1);
    struct itimerspec past;
    memset(&past, 0, sizeof(past));
    past.it_value.tv_nsec = 1;
    require(!timer_settime(timer, TIMER_ABSTIME, &past, NULL));
    siginfo_t info;
    uint64_t waited = mask_of(STATE_SIGNAL);
    require(syscall(SYS_rt_sigtimedwait, &waited, &info, NULL, 8) == STATE_SIGNAL);
    check("an absolute deadline in the past expires once with no overrun",
          info.si_code == SI_TIMER && info.si_overrun == 0 && !pending_signal(STATE_SIGNAL));
    check("the two overrun interfaces agree",
          timer_getoverrun(timer) == info.si_overrun && !state_unexpected);
    block_signal(STATE_SIGNAL, 0);

    require(!timer_delete(timer));
    errno = 0;
    long gone = refused(timer_delete(timer), EINVAL);
    errno = 0;
    gone += refused(timer_getoverrun(timer), EINVAL);
    errno = 0;
    gone += refused(timer_gettime(timer, &old), EINVAL);
    check("a deleted timer is refused by every interface", gone == 3);
    restore_default(STATE_SIGNAL);
    seen_expiries++;
}

/* ---- Group five: POSIX timer targets and replacement. Two threads block in
 * read() on their own pipe with the directed signal unblocked; the main thread
 * takes the process-directed one. Alternate rounds replace the first thread
 * and then offer its dead id to timer_create. */
#define TARGET_ROUNDS 4
#define TARGET_SIGNAL (SIGRTMIN + 5)
#define TARGET_DIRECTED (SIGRTMIN + 6)
#define TARGET_PROCESS 20
#define TARGET_NOTIFY 4
#define TARGET_EACH 6
#define TARGET_N (TARGET_PROCESS + TARGET_NOTIFY + 2 * TARGET_EACH)

static volatile uint32_t target_total;
static volatile int target_seen[TARGET_N];
static volatile long target_wrong, target_code_bad, target_order;
static volatile pid_t target_main, target_a, target_b;
static int target_pipe[2][2];
static volatile uint32_t target_ready;

static void target_record(int value, int notify)
{
    const pid_t self = this_thread();
    if (value >= 0 && value < TARGET_N) {
        __atomic_add_fetch(&target_seen[value], 1, __ATOMIC_RELAXED);
        int wrong;
        if (notify)
            wrong = self == target_main || self == target_a || self == target_b;
        else if (value < TARGET_PROCESS)
            /* Process-directed: any thread that has not blocked it may take
             * it -- a C library notification thread included -- but never one
             * of the two waiters, which both block it. */
            wrong = self == target_a || self == target_b;
        else if (value < TARGET_PROCESS + TARGET_NOTIFY)
            wrong = 1; /* a notification must not arrive as a signal */
        else
            wrong = self != (value < TARGET_PROCESS + TARGET_NOTIFY + TARGET_EACH
                                 ? target_a
                                 : target_b);
        if (wrong)
            __atomic_add_fetch(&target_wrong, 1, __ATOMIC_RELAXED);
        /* The order deliveries arrive in follows the deadlines, which the
         * charge model decides: class two. */
        __atomic_store_n(&target_order,
                         (__atomic_load_n(&target_order, __ATOMIC_RELAXED) ^ (value + 1)) *
                             0x100000001b3ull,
                         __ATOMIC_RELAXED);
    }
    __atomic_add_fetch(&target_total, 1, __ATOMIC_RELEASE);
    futex_wake_all(&target_total);
}

static void target_handler(int signal, siginfo_t *info, void *context)
{
    (void)signal;
    (void)context;
    if (info->si_code != SI_TIMER)
        __atomic_add_fetch(&target_code_bad, 1, __ATOMIC_RELAXED);
    target_record(info->si_value.sival_int, 0);
}

static void target_notify(union sigval value)
{
    /* Mask this fixture's signals before recording: a notification thread on
     * its way out must not take one belonging to a later group. */
    const uint64_t ours = fixture_signals();
    syscall(SYS_rt_sigprocmask, SIG_BLOCK, &ours, NULL, 8);
    target_record(value.sival_int, 1);
}

/* Blocks in read() until the round ends. Its own directed timers interrupt
 * it; a spurious EINTR is counted and the read reissued. */
static void *target_waiter(void *argument)
{
    const long slot = (long)(intptr_t)argument;
    block_signal(TARGET_SIGNAL, 1);
    block_signal(TARGET_DIRECTED, 0);
    if (slot == 0)
        __atomic_store_n(&target_a, this_thread(), __ATOMIC_RELEASE);
    else
        __atomic_store_n(&target_b, this_thread(), __ATOMIC_RELEASE);
    __atomic_add_fetch(&target_ready, 1, __ATOMIC_RELEASE);
    futex_wake_all(&target_ready);
    for (;;) {
        char byte;
        const ssize_t got = read(target_pipe[slot][0], &byte, 1);
        if (got == 1)
            return NULL;
        require(got < 0 && errno == EINTR);
        __atomic_add_fetch(&seen_eintr, 1, __ATOMIC_RELAXED);
    }
}

static void posix_targets(void)
{
    install(TARGET_SIGNAL, target_handler, SA_RESTART);
    install(TARGET_DIRECTED, target_handler, 0);
    block_signal(TARGET_DIRECTED, 1);
    require(!pipe2(target_pipe[0], 0) && !pipe2(target_pipe[1], 0));
    target_main = this_thread();
    pthread_t waiters[2];
    target_ready = 0;
    for (long slot = 0; slot < 2; slot++)
        require(!pthread_create(&waiters[slot], NULL, target_waiter, (void *)(intptr_t)slot));
    futex_wait_until(&target_ready, 2);

    long created = 0, armed = 0, once = 0, missing = 0, duplicated = 0, replaced = 0,
         dead_einval = 0;
    for (int round = 0; round < TARGET_ROUNDS; round++) {
        for (int i = 0; i < TARGET_N; i++)
            target_seen[i] = 0;
        target_total = 0;
        timer_t timers[TARGET_N];
        int made[TARGET_N];
        for (int i = 0; i < TARGET_N; i++) {
            struct sigevent event;
            memset(&event, 0, sizeof(event));
            event.sigev_value.sival_int = i;
            if (i < TARGET_PROCESS) {
                event.sigev_notify = SIGEV_SIGNAL;
                event.sigev_signo = TARGET_SIGNAL;
            } else if (i < TARGET_PROCESS + TARGET_NOTIFY) {
                event.sigev_notify = SIGEV_THREAD;
                event.sigev_notify_function = target_notify;
            } else {
                event.sigev_notify = SIGEV_THREAD_ID;
                event.sigev_signo = TARGET_DIRECTED;
                event.sigev_notify_thread_id =
                    i < TARGET_PROCESS + TARGET_NOTIFY + TARGET_EACH ? target_a : target_b;
            }
            made[i] = !timer_create(CLOCK_MONOTONIC, &event, &timers[i]);
            created += made[i];
        }
        for (int i = 0; i < TARGET_N; i++) {
            const struct itimerspec once_only = {{0, 0}, {0, 1000000 + (i % 20) * 100000}};
            if (made[i])
                armed += !timer_settime(timers[i], 0, &once_only, NULL);
        }
        futex_wait_until(&target_total, TARGET_N);
        for (int i = 0; i < TARGET_N; i++) {
            once += target_seen[i] == 1;
            missing += target_seen[i] == 0;
            duplicated += target_seen[i] > 1;
            if (made[i])
                require(!timer_delete(timers[i]));
        }
        if (round & 1) {
            /* Replace the first waiter, then offer its dead id to the kernel. */
            const pid_t old = target_a;
            char byte = 1;
            require(write(target_pipe[0][1], &byte, 1) == 1);
            require(!pthread_join(waiters[0], NULL));
            target_ready = 1;
            require(!pthread_create(&waiters[0], NULL, target_waiter, (void *)(intptr_t)0));
            futex_wait_until(&target_ready, 2);
            replaced += target_a != old;
            /* pthread_join returns before the kernel released the thread; a
             * directed signal of zero reports when it has. */
            for (;;) {
                errno = 0;
                if (syscall(SYS_tgkill, getpid(), old, 0) == -1 && errno == ESRCH)
                    break;
            }
            struct sigevent event;
            memset(&event, 0, sizeof(event));
            event.sigev_notify = SIGEV_THREAD_ID;
            event.sigev_signo = TARGET_DIRECTED;
            event.sigev_notify_thread_id = old;
            timer_t unmade;
            errno = 0;
            dead_einval += timer_create(CLOCK_MONOTONIC, &event, &unmade) == -1 &&
                errno == EINVAL;
        }
    }
    for (long slot = 0; slot < 2; slot++) {
        char byte = 1;
        require(write(target_pipe[slot][1], &byte, 1) == 1);
        require(!pthread_join(waiters[slot], NULL));
        require(!close(target_pipe[slot][0]) && !close(target_pipe[slot][1]));
    }
    block_signal(TARGET_DIRECTED, 0);
    restore_default(TARGET_SIGNAL);
    restore_default(TARGET_DIRECTED);
    const long total = (long)TARGET_ROUNDS * TARGET_N;
    check("every timer in every round was created and armed",
          created == total && armed == total);
    check("every armed timer expired exactly once",
          once == total && !missing && !duplicated);
    check("every delivery named its own thread and timer",
          !target_wrong && !target_code_bad);
    check("a replaced thread's id is refused",
          replaced == TARGET_ROUNDS / 2 && dead_einval == TARGET_ROUNDS / 2);
    seen_expiries += total;
    note((uint64_t)target_order);
}

/* ---- Group six: a thread-directed timer signal waits for its thread.
 *
 * The main thread holds a lower-numbered signal and its timer's signal pending
 * while blocking both, then unblocks them at once. The lower signal's handler
 * runs first with the timer's signal blocked by its sa_mask, sends itself a
 * second signal whose handler nests and sends a third one it blocks, so that
 * one runs as the nested handler returns -- all while the timer's signal is
 * still pending. Another thread with all four unblocked waits in read() and
 * must never run the timer's handler. */
#define DIRECTED_ROUNDS 50
#define DIR_LOW (SIGRTMIN + 7)
#define DIR_NESTED (SIGRTMIN + 8)
#define DIR_TIMER (SIGRTMIN + 10)
#define DIR_AFTER (SIGRTMIN + 11)

static volatile long dir_low, dir_nested, dir_after, dir_timer, dir_elsewhere, dir_inside;
static volatile int dir_in_low;
static pid_t dir_main;
static int dir_quit[2], dir_ready[2];

static void dir_low_handler(int signal, siginfo_t *info, void *context)
{
    (void)info;
    (void)context;
    dir_in_low = 1;
    dir_low++;
    /* Delivered before tgkill returns; its sigreturn restores this mask,
     * which blocks the timer's signal. */
    const long before = dir_after;
    require(!syscall(SYS_tgkill, getpid(), dir_main, DIR_NESTED));
    require(dir_after == before + 1);
    (void)signal;
    dir_in_low = 0;
}

static void dir_nested_handler(int signal, siginfo_t *info, void *context)
{
    (void)signal;
    (void)info;
    (void)context;
    dir_nested++;
    /* Blocked here by sa_mask: delivered as this handler returns. */
    require(!syscall(SYS_tgkill, getpid(), dir_main, DIR_AFTER));
}

static void dir_after_handler(int signal, siginfo_t *info, void *context)
{
    (void)signal;
    (void)info;
    (void)context;
    dir_after++;
}

static void dir_timer_handler(int signal, siginfo_t *info, void *context)
{
    (void)signal;
    (void)context;
    if (info->si_code != SI_TIMER)
        return;
    if (this_thread() != dir_main)
        dir_elsewhere++;
    else if (dir_in_low)
        dir_inside++;
    else
        dir_timer++;
}

static void *dir_other(void *argument)
{
    (void)argument;
    const uint64_t none = 0;
    require(!syscall(SYS_rt_sigprocmask, SIG_SETMASK, &none, NULL, 8));
    char byte = 1;
    require(write(dir_ready[1], &byte, 1) == 1);
    for (;;) {
        const ssize_t got = read(dir_quit[0], &byte, 1);
        if (got == 1)
            return NULL;
        require(got < 0 && errno == EINTR);
    }
}

/* Polls kernel state, one syscall an iteration, so simulated time advances
 * and the timer this waits for expires. */
static void wait_pending(int signal)
{
    while (!pending_signal(signal)) {
    }
}

static void thread_directed(void)
{
    struct sigaction action;
    memset(&action, 0, sizeof(action));
    action.sa_sigaction = dir_low_handler;
    action.sa_flags = SA_SIGINFO;
    sigemptyset(&action.sa_mask);
    sigaddset(&action.sa_mask, DIR_TIMER);
    require(!sigaction(DIR_LOW, &action, NULL));
    action.sa_sigaction = dir_nested_handler;
    sigemptyset(&action.sa_mask);
    sigaddset(&action.sa_mask, DIR_AFTER);
    require(!sigaction(DIR_NESTED, &action, NULL));
    install(DIR_AFTER, dir_after_handler, 0);
    install(DIR_TIMER, dir_timer_handler, 0);
    require(!pipe2(dir_quit, 0) && !pipe2(dir_ready, 0));
    dir_main = this_thread();

    const uint64_t both = mask_of(DIR_LOW) | mask_of(DIR_TIMER), none = 0;
    require(!syscall(SYS_rt_sigprocmask, SIG_BLOCK, &both, NULL, 8));
    pthread_t other;
    require(!pthread_create(&other, NULL, dir_other, NULL));
    char byte;
    require(read(dir_ready[0], &byte, 1) == 1);

    struct sigevent event;
    memset(&event, 0, sizeof(event));
    event.sigev_notify = SIGEV_THREAD_ID;
    event.sigev_signo = DIR_TIMER;
    event.sigev_notify_thread_id = dir_main;
    timer_t timer;
    require(!timer_create(CLOCK_MONOTONIC, &event, &timer));
    long rounds = 0;
    for (long round = 0; round < DIRECTED_ROUNDS; round++) {
        const struct itimerspec once = {{0, 0}, {0, 1000}};
        require(!timer_settime(timer, 0, &once, NULL));
        wait_pending(DIR_TIMER);
        require(!syscall(SYS_tgkill, getpid(), dir_main, DIR_LOW));
        wait_pending(DIR_LOW);
        require(!syscall(SYS_rt_sigprocmask, SIG_SETMASK, &none, NULL, 8));
        require(!syscall(SYS_rt_sigprocmask, SIG_BLOCK, &both, NULL, 8));
        rounds += dir_low == round + 1 && dir_nested == round + 1 && dir_after == round + 1 &&
            dir_timer == round + 1 && !dir_elsewhere && !dir_inside;
    }
    require(!timer_delete(timer));
    byte = 1;
    require(write(dir_quit[1], &byte, 1) == 1);
    require(!pthread_join(other, NULL));
    require(!syscall(SYS_rt_sigprocmask, SIG_SETMASK, &none, NULL, 8));
    require(!close(dir_quit[0]) && !close(dir_quit[1]));
    require(!close(dir_ready[0]) && !close(dir_ready[1]));
    restore_default(DIR_LOW);
    restore_default(DIR_NESTED);
    restore_default(DIR_AFTER);
    restore_default(DIR_TIMER);
    check("the lower signal's nested handlers all ran, in order, every round",
          rounds == DIRECTED_ROUNDS);
    check("the timer's signal waited for the handler that blocked it", !dir_inside);
    check("the timer's signal never reached the unblocked thread", !dir_elsewhere);
    check("the timer's own thread ran every delivery", dir_timer == DIRECTED_ROUNDS);
    seen_expiries += dir_timer;
}

/* ---- Group seven: timerfd. */
#define TIMERFD_READS 8

static void timerfds(void)
{
    const int fd = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC);
    require(fd >= 0);
    const struct itimerspec periodic = {{0, 1000000}, {0, 1000000}};
    struct itimerspec old;
    require(!timerfd_settime(fd, 0, &periodic, NULL));
    long counted = 0;
    unsigned long long expiries = 0;
    for (int i = 0; i < TIMERFD_READS; i++) {
        uint64_t count = 0;
        require(read(fd, &count, sizeof(count)) == (ssize_t)sizeof(count));
        counted += count > 0;
        expiries += count;
    }
    check("every timerfd read reports at least one expiry", counted == TIMERFD_READS);

    memset(&old, 0, sizeof(old));
    require(!timerfd_gettime(fd, &old));
    check("a periodic timerfd reports its interval and a remainder inside it",
          old.it_interval.tv_nsec == 1000000 && !old.it_interval.tv_sec &&
              old.it_value.tv_nsec > 0 && old.it_value.tv_nsec <= 1000000 &&
              !old.it_value.tv_sec);
    note((uint64_t)old.it_value.tv_nsec);

    /* Re-arming reports the registration it replaced. */
    const struct itimerspec slower = {{0, 4000000}, {0, 7000000}};
    memset(&old, 0, sizeof(old));
    require(!timerfd_settime(fd, 0, &slower, &old));
    check("re-arming a timerfd reports the interval it replaced",
          old.it_interval.tv_nsec == 1000000);
    memset(&old, 0, sizeof(old));
    require(!timerfd_settime(fd, 0, &timer_off, &old));
    check("disarming a timerfd reports the interval it replaced",
          old.it_interval.tv_nsec == 4000000);
    memset(&old, 0, sizeof(old));
    require(!timerfd_gettime(fd, &old));
    check("a disarmed timerfd reports no interval and no remainder",
          !old.it_interval.tv_sec && !old.it_interval.tv_nsec && !old.it_value.tv_sec &&
              !old.it_value.tv_nsec);

    long rejected = 0;
    uint32_t narrow = 0;
    errno = 0;
    rejected += read(fd, &narrow, sizeof(narrow)) == -1 && errno == EINVAL;
    struct itimerspec bad = periodic;
    bad.it_value.tv_nsec = 1000000000;
    errno = 0;
    rejected += timerfd_settime(fd, 0, &bad, NULL) == -1 && errno == EINVAL;
    errno = 0;
    rejected += timerfd_create((clockid_t)1000, 0) == -1 && errno == EINVAL;
    const int nonblocking = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK);
    require(nonblocking >= 0);
    const struct itimerspec distant = {{0, 0}, {30, 0}};
    require(!timerfd_settime(nonblocking, 0, &distant, NULL));
    uint64_t count = 0;
    errno = 0;
    rejected += read(nonblocking, &count, sizeof(count)) == -1 && errno == EAGAIN;
    check("a timerfd refuses a narrow read, a bad value, a bad clock and an early read",
          rejected == 4);
    require(!close(nonblocking));

    /* An absolute deadline already in the past has expired on arrival. One
     * nanosecond is certainly behind this guest's monotonic clock, and an
     * all-zero it_value would disarm instead. */
    struct itimerspec past;
    memset(&past, 0, sizeof(past));
    past.it_value.tv_nsec = 1;
    require(!timerfd_settime(fd, TFD_TIMER_ABSTIME, &past, NULL));
    count = 0;
    require(read(fd, &count, sizeof(count)) == (ssize_t)sizeof(count));
    check("an absolute timerfd deadline in the past reports one expiry", count == 1);
    require(!close(fd));
    seen_timerfd = expiries + count;
    note(expiries);
}

/* ---- Group eight: CPU clocks and a CPU-time timer.
 *
 * Simulated time advances inside the kernel, so a tick lands there and the
 * work the loop below does accrues as process CPU time. The loop is bounded by
 * a count of priced system calls, never by an elapsed duration; how many it
 * actually takes is class two. ITIMER_VIRTUAL counts user time alone, which a
 * translated guest need not accrue at every period, so only its arm and disarm
 * semantics are a period-invariant fact here. */
#define CPU_BOUND 400000
#define CPU_SIGNAL (SIGRTMIN + 12)

static volatile sig_atomic_t cpu_fired, cpu_code_bad, cpu_prof;

static void cpu_handler(int signal, siginfo_t *info, void *context)
{
    (void)signal;
    (void)context;
    if (info->si_code != SI_TIMER)
        cpu_code_bad++;
    cpu_fired++;
}

static void prof_handler(int signal, siginfo_t *info, void *context)
{
    (void)signal;
    (void)info;
    (void)context;
    cpu_prof++;
}

static void cpu_clocks(void)
{
    clockid_t process = 0, thread = 0;
    require(!clock_getcpuclockid(0, &process));
    require(!pthread_getcpuclockid(pthread_self(), &thread));
    struct timespec resolution;
    require(!clock_getres(CLOCK_PROCESS_CPUTIME_ID, &resolution));
    const uint64_t before = now_ns(CLOCK_PROCESS_CPUTIME_ID);
    const uint64_t thread_before = now_ns(CLOCK_THREAD_CPUTIME_ID);
    const uint64_t aliased = now_ns(process), thread_aliased = now_ns(thread);
    check("the process and thread CPU clocks read through their own ids too",
          aliased >= before && thread_aliased >= thread_before && resolution.tv_nsec > 0);

    install(CPU_SIGNAL, cpu_handler, 0);
    struct sigevent event;
    memset(&event, 0, sizeof(event));
    event.sigev_notify = SIGEV_SIGNAL;
    event.sigev_signo = CPU_SIGNAL;
    timer_t timer;
    require(!timer_create(CLOCK_PROCESS_CPUTIME_ID, &event, &timer));
    const struct itimerspec ticking = {{0, 2000000}, {0, 2000000}};
    require(!timer_settime(timer, 0, &ticking, NULL));
    long loops = 0;
    while (!cpu_fired && loops < CPU_BOUND) {
        syscall(SYS_getppid);
        loops++;
    }
    const uint64_t after = now_ns(CLOCK_PROCESS_CPUTIME_ID);
    struct itimerspec remaining;
    memset(&remaining, 0, sizeof(remaining));
    require(!timer_settime(timer, 0, &timer_off, &remaining));
    check("a process CPU-time timer expires once its process has spent the time",
          cpu_fired > 0 && !cpu_code_bad);
    check("the CPU clock advanced over the work that drove it", after > before);
    check("disarming reports a remainder inside the interval that was armed",
          remaining.it_value.tv_nsec >= 0 && remaining.it_value.tv_nsec <= 2000000 &&
              !remaining.it_value.tv_sec);
    note(remaining.it_value.tv_nsec);
    note(after - before);
    require(!timer_delete(timer));
    restore_default(CPU_SIGNAL);
    seen_cpu_loops = loops;
    seen_expiries += cpu_fired;

    /* setitimer's two CPU whiches: PROF counts user and system time, so the
     * same loop drives it; VIRTUAL counts user time alone and is checked for
     * its registration only. */
    install(SIGPROF, prof_handler, SA_RESTART);
    struct itimerval prof = {{0, 2000}, {0, 2000}};
    require(!setitimer(ITIMER_PROF, &prof, NULL));
    loops = 0;
    while (!cpu_prof && loops < CPU_BOUND) {
        syscall(SYS_getppid);
        loops++;
    }
    require(!setitimer(ITIMER_PROF, &itimer_off, NULL));
    check("ITIMER_PROF expires over the same work", cpu_prof > 0);
    seen_cpu_loops += loops;
    note((uint64_t)loops);
    restore_default(SIGPROF);

    struct itimerval old;
    const struct itimerval virtual_timer = {{0, 5000}, {0, 9000}};
    install(SIGVTALRM, prof_handler, SA_RESTART);
    require(!setitimer(ITIMER_VIRTUAL, &virtual_timer, &old));
    memset(&old, 0, sizeof(old));
    require(!setitimer(ITIMER_VIRTUAL, &itimer_off, &old));
    restore_default(SIGVTALRM);
    check("ITIMER_VIRTUAL reports the registration it replaced",
          old.it_interval.tv_usec == 5000 && old.it_value.tv_usec > 0 &&
              old.it_value.tv_usec <= 9000 + ITIMER_TICK_SLACK_US && !old.it_value.tv_sec);
    note((uint64_t)old.it_value.tv_usec);
}

/* ---- Group nine: overrun accounting. A periodic timer whose signal is
 * blocked expires many times while every thread waits in the kernel; the
 * kernel queues one signal and reports the rest as overruns.
 *
 * Class one: exactly one signal is pending however many times the timer
 * expired, its si_code and value are the timer's, the overrun is positive, the
 * two interfaces that report it agree, the count stays readable afterwards,
 * and -- the accounting identity -- a window of the same length over a period
 * five times as long accounts for strictly fewer expirations, because what
 * decides the count is the ratio of window to period and not any host time.
 * Class two: the counts themselves. */
#define OVERRUN_PERIOD_NS 1000000
#define OVERRUN_WINDOW_US 20000

/* Runs one window and returns the overrun the single delivery reported. */
static int overrun_window(long period_ns, long *agreed, long *stable, long *once)
{
    struct sigevent event;
    memset(&event, 0, sizeof(event));
    event.sigev_notify = SIGEV_SIGNAL;
    event.sigev_signo = STATE_SIGNAL;
    event.sigev_value.sival_int = 999;
    timer_t timer;
    require(!timer_create(CLOCK_MONOTONIC, &event, &timer));
    const struct itimerspec ticking = {{0, period_ns}, {0, period_ns}};
    require(!timer_settime(timer, 0, &ticking, NULL));
    /* Every thread is in the kernel for this window, so simulated time reaches
     * each of the timer's deadlines in turn and nothing consumes the signal. */
    advance_us(OVERRUN_WINDOW_US);
    const int pending = pending_signal(STATE_SIGNAL);
    siginfo_t info;
    uint64_t waited = mask_of(STATE_SIGNAL);
    require(syscall(SYS_rt_sigtimedwait, &waited, &info, NULL, 8) == STATE_SIGNAL);
    const int reported = timer_getoverrun(timer);
    *once += pending && info.si_code == SI_TIMER && info.si_value.sival_int == 999 &&
        info.si_overrun > 0 && !pending_signal(STATE_SIGNAL);
    *agreed += reported == info.si_overrun;
    *stable += timer_getoverrun(timer) == reported;
    require(!timer_settime(timer, 0, &timer_off, NULL));
    require(!timer_delete(timer));
    seen_expiries += 1 + reported;
    note((uint64_t)reported);
    return reported;
}

static void overruns(void)
{
    install(STATE_SIGNAL, state_handler, 0);
    block_signal(STATE_SIGNAL, 1);
    state_unexpected = 0;
    long agreed = 0, stable = 0, once = 0;
    const int dense = overrun_window(OVERRUN_PERIOD_NS, &agreed, &stable, &once);
    const int sparse = overrun_window(5 * OVERRUN_PERIOD_NS, &agreed, &stable, &once);
    block_signal(STATE_SIGNAL, 0);
    restore_default(STATE_SIGNAL);
    check("one blocked signal carried every expiry its timer made, each window",
          once == 2 && !state_unexpected);
    check("si_overrun and timer_getoverrun report the same number", agreed == 2);
    check("the overrun count stays readable until the next expiry", stable == 2);
    check("a period five times as long accounts for fewer expirations in the same window",
          sparse > 0 && dense > sparse);
    seen_overrun = dense + sparse;
}

/* ---- Group ten: the signal storm. Each round queues realtime signals with
 * values, one in flight at a time, while two threads wait in read() and
 * ppoll() of their own empty pipes and are interrupted by their own
 * thread-directed periodic timers; a third periodic timer's expiries are
 * accounted through si_overrun. */
#define STORM_ROUNDS 4
#define STORM_QUEUED 24
#define STORM_WAITERS 2
#define STORM_EINTR_FLOOR 10
#define STORM_QUEUE_SIGNAL (SIGRTMIN + 13)
#define STORM_WAIT_SIGNAL (SIGRTMIN + 14)
#define STORM_ACCOUNT_SIGNAL (SIGRTMIN + 15)

static volatile uint32_t storm_acknowledged, storm_progress, storm_ready;
static volatile long storm_duplicated, storm_lost, storm_accounted;
static volatile uint8_t storm_seen[STORM_QUEUED + 1];
static volatile long storm_eintr[STORM_WAITERS];
static int storm_pipe[STORM_WAITERS][2];
static __thread int storm_slot = -1;

static void storm_queue_handler(int signal, siginfo_t *info, void *context)
{
    (void)signal;
    (void)context;
    const int value = info->si_value.sival_int;
    if (value < 1 || value > STORM_QUEUED)
        return;
    if (__atomic_exchange_n(&storm_seen[value], 1, __ATOMIC_ACQ_REL))
        __atomic_add_fetch(&storm_duplicated, 1, __ATOMIC_RELAXED);
    __atomic_add_fetch(&storm_acknowledged, 1, __ATOMIC_RELEASE);
    futex_wake_all(&storm_acknowledged);
}

/* A thread-directed timer's signal may only reach the thread it names. */
static void storm_wait_handler(int signal, siginfo_t *info, void *context)
{
    (void)signal;
    (void)context;
    if (storm_slot < 0 && info->si_code == SI_TIMER)
        __atomic_add_fetch(&storm_lost, 1, __ATOMIC_RELAXED);
}

static void storm_account_handler(int signal, siginfo_t *info, void *context)
{
    (void)signal;
    (void)context;
    __atomic_add_fetch(&storm_accounted, 1 + info->si_overrun, __ATOMIC_RELAXED);
}

static void *storm_waiter(void *argument)
{
    const long slot = (long)(intptr_t)argument;
    storm_slot = (int)slot;
    block_signal(STORM_QUEUE_SIGNAL, 1);
    block_signal(STORM_ACCOUNT_SIGNAL, 1);
    block_signal(STORM_WAIT_SIGNAL, 0);
    struct sigevent event;
    memset(&event, 0, sizeof(event));
    event.sigev_notify = SIGEV_THREAD_ID;
    event.sigev_signo = STORM_WAIT_SIGNAL;
    event.sigev_notify_thread_id = this_thread();
    timer_t timer;
    require(!timer_create(CLOCK_MONOTONIC, &event, &timer));
    const long period = 200000 + slot * 100000;
    const struct itimerspec ticking = {{0, period}, {0, period}};
    require(!timer_settime(timer, 0, &ticking, NULL));
    /* Published only once the masks are set and the timer is armed, so no
     * queued signal can reach a waiter that has not finished blocking it. */
    __atomic_add_fetch(&storm_ready, 1, __ATOMIC_RELEASE);
    futex_wake_all(&storm_ready);
    for (int iteration = 0;; iteration++) {
        char byte;
        ssize_t got;
        if ((iteration + slot) % 2 == 0) {
            got = read(storm_pipe[slot][0], &byte, 1);
        } else {
            struct pollfd descriptor = {storm_pipe[slot][0], POLLIN, 0};
            got = syscall(SYS_ppoll, &descriptor, 1, NULL, NULL, 0);
            if (got == 1)
                got = read(storm_pipe[slot][0], &byte, 1);
        }
        if (got == 1)
            break;
        require(got < 0 && errno == EINTR);
        __atomic_add_fetch(&storm_eintr[slot], 1, __ATOMIC_RELAXED);
        __atomic_add_fetch(&storm_progress, 1, __ATOMIC_RELEASE);
        futex_wake_all(&storm_progress);
    }
    require(!timer_settime(timer, 0, &timer_off, NULL));
    require(!timer_delete(timer));
    storm_slot = -1;
    return NULL;
}

static void storm(void)
{
    install(STORM_QUEUE_SIGNAL, storm_queue_handler, SA_RESTART);
    install(STORM_WAIT_SIGNAL, storm_wait_handler, 0);
    install(STORM_ACCOUNT_SIGNAL, storm_account_handler, SA_RESTART);
    block_signal(STORM_WAIT_SIGNAL, 1);
    block_signal(STORM_ACCOUNT_SIGNAL, 1);
    long rounds = 0, queued = 0, delivered = 0, interrupted = 0;
    for (int round = 0; round < STORM_ROUNDS; round++) {
        for (int slot = 0; slot < STORM_WAITERS; slot++) {
            require(!pipe2(storm_pipe[slot], 0));
            storm_eintr[slot] = 0;
        }
        memset((void *)storm_seen, 0, sizeof(storm_seen));
        storm_acknowledged = 0;
        storm_progress = 0;
        storm_ready = 0;
        pthread_t waiters[STORM_WAITERS];
        for (long slot = 0; slot < STORM_WAITERS; slot++)
            require(!pthread_create(&waiters[slot], NULL, storm_waiter,
                                    (void *)(intptr_t)slot));
        futex_wait_until(&storm_ready, STORM_WAITERS);
        struct sigevent event;
        memset(&event, 0, sizeof(event));
        event.sigev_notify = SIGEV_SIGNAL;
        event.sigev_signo = STORM_ACCOUNT_SIGNAL;
        timer_t accounting;
        require(!timer_create(CLOCK_MONOTONIC, &event, &accounting));
        const struct itimerspec ticking = {{0, 300000}, {0, 300000}};
        require(!timer_settime(accounting, 0, &ticking, NULL));
        for (int q = 1; q <= STORM_QUEUED; q++) {
            union sigval value;
            memset(&value, 0, sizeof(value));
            value.sival_int = q;
            require(!sigqueue(getpid(), STORM_QUEUE_SIGNAL, value));
            queued++;
            /* One signal in flight at a time: the next is not sent until this
             * one has been acknowledged, whichever thread the kernel chose. */
            futex_wait_until(&storm_acknowledged, (uint32_t)q);
            delivered += storm_acknowledged == (uint32_t)q;
            /* Interleave each queued signal with the waiters' own timers,
             * blocking on their progress rather than spinning. */
            futex_wait_until(&storm_progress, (uint32_t)q * STORM_WAITERS);
        }
        /* Both waiters must have taken their own timer's signal often enough
         * that the round exercised the interrupted-wait path. */
        for (int slot = 0; slot < STORM_WAITERS; slot++) {
            while (__atomic_load_n(&storm_eintr[slot], __ATOMIC_ACQUIRE) < STORM_EINTR_FLOOR)
                futex_wait_until(&storm_progress,
                                 __atomic_load_n(&storm_progress, __ATOMIC_ACQUIRE) + 1);
            interrupted += __atomic_load_n(&storm_eintr[slot], __ATOMIC_ACQUIRE) >=
                STORM_EINTR_FLOOR;
        }
        for (int slot = 0; slot < STORM_WAITERS; slot++) {
            char byte = 1;
            require(write(storm_pipe[slot][1], &byte, 1) == 1);
            require(!pthread_join(waiters[slot], NULL));
            require(!close(storm_pipe[slot][0]) && !close(storm_pipe[slot][1]));
        }
        /* Dequeue whatever the accounting timer queued while it was blocked. */
        require(!timer_settime(accounting, 0, &timer_off, NULL));
        if (pending_signal(STORM_ACCOUNT_SIGNAL)) {
            siginfo_t info;
            uint64_t waited = mask_of(STORM_ACCOUNT_SIGNAL);
            require(syscall(SYS_rt_sigtimedwait, &waited, &info, NULL, 8) ==
                    STORM_ACCOUNT_SIGNAL);
            __atomic_add_fetch(&storm_accounted, 1 + info.si_overrun, __ATOMIC_RELAXED);
        }
        require(!timer_delete(accounting));
        long complete = 1;
        for (int q = 1; q <= STORM_QUEUED; q++)
            complete &= storm_seen[q] == 1;
        rounds += complete;
        for (int slot = 0; slot < STORM_WAITERS; slot++)
            seen_eintr += storm_eintr[slot];
    }
    block_signal(STORM_WAIT_SIGNAL, 0);
    block_signal(STORM_ACCOUNT_SIGNAL, 0);
    restore_default(STORM_QUEUE_SIGNAL);
    restore_default(STORM_WAIT_SIGNAL);
    restore_default(STORM_ACCOUNT_SIGNAL);
    check("every queued realtime signal was delivered, once",
          queued == STORM_ROUNDS * STORM_QUEUED && delivered == queued);
    check("no queued value arrived twice and none was lost",
          !storm_duplicated && rounds == STORM_ROUNDS);
    check("no thread took another thread's directed timer signal", !storm_lost);
    check("every waiter's own timer interrupted its wait",
          interrupted == STORM_ROUNDS * STORM_WAITERS);
    check("the accounting timer's expiries were all accounted",
          storm_accounted >= STORM_ROUNDS);
    seen_accounted = storm_accounted;
    note((uint64_t)storm_accounted);
}

int main(void)
{
    uint32_t settings[2] = {0};
    setbuf(stdout, NULL);
    const int fd = open("/settings", O_RDONLY | O_CLOEXEC);
    require(fd >= 0 && read(fd, settings, sizeof(settings)) == sizeof(settings) && !close(fd));
    const int active = settings[0] != 0;
    require(stats() == active);
    const uint64_t compiled = stats_values[STAT_COMPILED], debits = stats_values[STAT_DEBITS];
    require(!active || (compiled && debits));
    clock_fd = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC);
    require(clock_fd >= 0);
    require(SIGRTMIN + 15 <= SIGRTMAX);
    puts("DYNAMIC READY");
    itimer_state();
    itimer_chains();
    population();
    posix_state();
    posix_targets();
    thread_directed();
    timerfds();
    cpu_clocks();
    overruns();
    storm();
    require(!close(clock_fd));
    require(stats() == active);
    /* The counter oracle: an unarmed run would pass every check above. */
    require(!active ||
            (stats_values[STAT_COMPILED] > compiled && stats_values[STAT_DEBITS] > debits));
    if (failures) {
        fprintf(stderr, "TIMERS failures=%d of %d\n", failures, checks);
        return 86;
    }
    /* Class one: compared across periods 0, 1 and 97. */
    printf("DYNAMIC TIMERS %d\n", checks);
    /* Class two: compared only between the legs of one replay, where every
     * leg is the same period of the same binary. */
    note(now_ns(CLOCK_MONOTONIC));
    printf("DYNAMIC EXPIRIES %ld overrun=%ld eintr=%ld accounted=%ld cpu=%ld timerfd=%llu"
           " digest=%016llx\n",
           seen_expiries, seen_overrun, seen_eintr, seen_accounted, seen_cpu_loops,
           seen_timerfd, (unsigned long long)observed);
    return 0;
}
